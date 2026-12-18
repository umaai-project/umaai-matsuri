#!/usr/bin/env python3
"""Export static card/uma/scenario skill pool asset (`data/cardSkillPool.json`).

Reads:
  1. Umamusume `master.mdb` (strictly read-only SQLite URI) for:
     - Purchasable non-negative skill catalog (`skill_data` JOIN `single_mode_skill_need_point`
       with `group_rate > 0` AND `need_skill_point > 0`)
     - Support card hint skills (`single_mode_hint_gain` where `hint_gain_type = 0`)
     - Uma fixed/awakening skills (`card_data` JOIN `available_skill_set`)
     - Story-to-card/chara/scenario mappings (`single_mode_story_data`)
     - Skill names (`text_data` where `category = 47`)
  2. UmaSimData `events.br` (local file or HTTP(S) URL; brotli-decompressed via
     `brotli`/`brotlicffi` if installed, else Node.js `zlib.brotliDecompressSync`)
     for support card & scenario event skills with mutually exclusive choice branch dedup.
  3. Optional `data/scenario_matsuri.json` for Matsuri (scenario 15) fixed checkpoint &
     career-end reward skills (merged with any scenario 15 skills found in `events.br`).

Usage:
  python scripts/export_card_skill_pool.py --self-test
  python scripts/export_card_skill_pool.py \\
      --master-mdb "D:\\...\\master.mdb" \\
      --events-br "https://raw.githubusercontent.com/umaai-project/UmaSimData/master/ura_data/events.br" \\
      --out data/cardSkillPool.json
"""

from __future__ import annotations

import argparse
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import urllib.request
from collections import defaultdict
from pathlib import Path
from typing import Any

DEFAULT_MASTER_MDB = (
    r"D:\SteamLibrary\steamapps\common\UmamusumePrettyDerby_Jpn"
    r"\UmamusumePrettyDerby_Jpn_Data\Persistent\master\master.mdb"
)
DEFAULT_EVENTS_BR = (
    "https://raw.githubusercontent.com/umaai-project/UmaSimData/master/ura_data/events.br"
)
REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT_PATH = REPO_ROOT / "data" / "cardSkillPool.json"
DEFAULT_SCENARIO_MATSURI_PATH = REPO_ROOT / "data" / "scenario_matsuri.json"

SCHEMA_VERSION = 1
MATSURI_SCENARIO_ID = 15


def normalize_skill_name(name: str) -> str:
    """Normalize circle variants and fullwidth ASCII punctuation for Japanese skill matching."""
    return (
        name.strip()
        .replace("\u25ef", "\u25cb")  # ◯ -> ○
        .replace("\u3007", "\u25cb")  # 〇 -> ○
        .replace("\uff08", "(")
        .replace("\uff09", ")")
        .replace("\uff01", "!")
        .replace("\uff1f", "?")
        .replace("\uff05", "%")
        .replace("\uff06", "&")
    )


class SkillCatalog:
    """Purchasable non-negative skill catalog with AddWithSuperiors expansion & name lookup."""

    def __init__(
        self,
        entries: dict[int, dict[str, int]],
        group_rates: dict[int, int],
        names_by_id: dict[int, str],
    ) -> None:
        self.entries = entries
        self.group_rates = group_rates
        self.names_by_id = names_by_id

        self._low_rarity_by_group: dict[int, list[tuple[int, int]]] = defaultdict(list)
        for sid, info in entries.items():
            if info["rarity"] < 2:
                self._low_rarity_by_group[info["groupId"]].append((group_rates[sid], sid))
        for gid in self._low_rarity_by_group:
            self._low_rarity_by_group[gid].sort(key=lambda item: (item[0], item[1]))

        # Exact & normalized Japanese skill name -> skill_id (prefer lowest ID on any duplicate).
        self._exact_name_to_id: dict[str, int] = {}
        self._norm_name_to_id: dict[str, int] = {}
        self.duplicate_names: list[tuple[str, list[int]]] = []

        grouped_exact: dict[str, list[int]] = defaultdict(list)
        for sid in sorted(entries.keys()):
            raw = names_by_id.get(sid)
            if not raw:
                continue
            grouped_exact[raw].append(sid)
            if raw not in self._exact_name_to_id:
                self._exact_name_to_id[raw] = sid
            nk = normalize_skill_name(raw)
            if nk not in self._norm_name_to_id:
                self._norm_name_to_id[nk] = sid

        for raw, sids in sorted(grouped_exact.items()):
            if len(sids) > 1:
                self.duplicate_names.append((raw, sids))

    def add_with_superiors(self, skill_id: int) -> list[int]:
        """Match SendGameStatusPlugin::BuildSkillHints AddWithSuperiors semantics.

        For a catalog skill with `rarity < 2`, expand to all catalog skills in the same
        `group_id` with `rarity < 2` and `group_rate >= skill.group_rate` (e.g. ○ -> ○ + ◎).
        For `rarity >= 2`, keep `[skill_id]`. Non-catalog skills return `[]`.
        """
        info = self.entries.get(skill_id)
        if info is None:
            return []
        if info["rarity"] < 2:
            min_rate = self.group_rates[skill_id]
            return sorted(
                sid
                for rate, sid in self._low_rarity_by_group[info["groupId"]]
                if rate >= min_rate
            )
        return [skill_id]

    def resolve_name(self, raw_name: str) -> int | None:
        """Resolve a Japanese skill name from events.br / scenario JSON to a catalog skill ID."""
        if not raw_name:
            return None
        sid = self._exact_name_to_id.get(raw_name)
        if sid is not None:
            return sid
        nk = normalize_skill_name(raw_name)
        sid = self._norm_name_to_id.get(nk)
        if sid is not None:
            return sid
        # Safe fallbacks for minor scraper typos (missing/extra ○ or trailing !)
        for candidate in (nk + "\u25cb", nk.rstrip("\u25cb"), nk + "!"):
            sid = self._norm_name_to_id.get(candidate)
            if sid is not None:
                return sid
        return None


def pick_representative_branch(
    choices: list[list[dict[str, Any]]] | None,
    catalog: SkillCatalog,
    unmatched_counter: dict[str, int] | None = None,
) -> list[int]:
    """Deduplicate mutually exclusive player choice branches in an event.

    Each element of `choices` is a mutually exclusive player choice branch (containing one or
    more sub-outcome dicts). Extract the unique valid catalog skill IDs from each non-empty
    branch's `SuccessEffectValue.SkillNames`, sort non-empty branches by total `baseCost`
    (breaking ties deterministically by sorted skill IDs), and return the representative
    branch at the upper median index `len(branches) // 2`.
    """
    branches: list[tuple[int, list[int]]] = []
    for branch in choices or []:
        branch_ids: set[int] = set()
        for sub in branch or []:
            sev = sub.get("SuccessEffectValue") or {}
            for raw_name in sev.get("SkillNames") or []:
                sid = catalog.resolve_name(raw_name)
                if sid is not None:
                    branch_ids.add(sid)
                elif unmatched_counter is not None:
                    unmatched_counter[raw_name] = unmatched_counter.get(raw_name, 0) + 1
        if branch_ids:
            sorted_ids = sorted(branch_ids)
            total_cost = sum(catalog.entries[sid]["baseCost"] for sid in sorted_ids)
            branches.append((total_cost, sorted_ids))

    if not branches:
        return []
    branches.sort(key=lambda item: (item[0], item[1]))
    # Upper median on ties / even length: len=1->0, len=2->1, len=3->1, len=4->2
    return branches[len(branches) // 2][1]


def decompress_brotli(raw: bytes) -> bytes:
    """Decompress brotli bytes using brotli/brotlicffi if available, else Node.js zlib."""
    for mod_name in ("brotli", "brotlicffi"):
        try:
            mod = __import__(mod_name)
            return mod.decompress(raw)
        except ImportError:
            continue

    proc = subprocess.run(
        [
            "node",
            "-e",
            (
                "const zlib=require('zlib');"
                "const chunks=[];"
                "process.stdin.on('data',c=>chunks.push(c));"
                "process.stdin.on('end',()=>{"
                "process.stdout.write(zlib.brotliDecompressSync(Buffer.concat(chunks)));"
                "});"
            ),
        ],
        input=raw,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        err_msg = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"Node brotli decompression failed (exit {proc.returncode}): {err_msg}")
    return proc.stdout


def load_events_br(source: str) -> list[dict[str, Any]]:
    """Load events JSON from a local file path or HTTP(S) URL (.br or plain .json)."""
    if source.startswith(("http://", "https://")):
        req = urllib.request.Request(source, headers={"User-Agent": "umaai-matsuri-pool-exporter/1"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = resp.read()
    else:
        raw = Path(source).read_bytes()

    if source.lower().endswith(".json") or raw[:1] in (b"[", b"{"):
        text = raw.decode("utf-8-sig")
    else:
        text = decompress_brotli(raw).decode("utf-8-sig")

    data = json.loads(text)
    if not isinstance(data, list):
        raise ValueError(f"Expected events list from {source}, got {type(data).__name__}")
    return data


def open_master_readonly(mdb_path: str | Path) -> sqlite3.Connection:
    """Open master.mdb strictly read-only via SQLite URI."""
    resolved = Path(mdb_path).resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f"master.mdb not found: {resolved}")
    uri = resolved.as_uri() + "?mode=ro"
    return sqlite3.connect(uri, uri=True)


def load_catalog_from_conn(conn: sqlite3.Connection) -> SkillCatalog:
    """Build SkillCatalog from an open SQLite connection."""
    cur = conn.cursor()
    entries: dict[int, dict[str, int]] = {}
    group_rates: dict[int, int] = {}
    for sid, group_id, group_rate, rarity, grade_value, base_cost in cur.execute(
        """
        SELECT s.id, s.group_id, s.group_rate, s.rarity, s.grade_value, n.need_skill_point
        FROM skill_data s
        JOIN single_mode_skill_need_point n ON s.id = n.id
        WHERE s.group_rate > 0 AND n.need_skill_point > 0
        ORDER BY s.id
        """
    ):
        entries[int(sid)] = {
            "groupId": int(group_id),
            "rarity": int(rarity),
            "baseCost": int(base_cost),
            "gradeValue": int(grade_value),
        }
        group_rates[int(sid)] = int(group_rate)

    names_by_id: dict[int, str] = {
        int(idx): str(text)
        for idx, text in cur.execute("SELECT [index], text FROM text_data WHERE category = 47")
    }
    return SkillCatalog(entries=entries, group_rates=group_rates, names_by_id=names_by_id)


def load_matsuri_scenario_fixed_skills(
    scenario_matsuri_path: Path | None,
    catalog: SkillCatalog,
) -> set[int]:
    """Extract Matsuri (scenario 15) fixed checkpoint & career-end reward skills.

    Prefers the `great_success` outcome rows when a checkpoint has mutually exclusive
    `success` vs `great_success` skill lists (all standard Matsuri runs aim for great
    success), while also including any skills in `hints_all_great`.
    """
    if scenario_matsuri_path is None or not scenario_matsuri_path.is_file():
        return set()
    raw = json.loads(scenario_matsuri_path.read_text(encoding="utf-8"))
    result: set[int] = set()
    for section in ("check_point_rewards", "career_end_rewards"):
        rows = raw.get(section) or []
        great_rows = [r for r in rows if r.get("result") == "great_success"]
        selected_rows = great_rows if great_rows else rows
        for row in selected_rows:
            for item in (row.get("hints") or []) + (row.get("hints_all_great") or []):
                sid = catalog.resolve_name(item.get("skill", ""))
                if sid is not None:
                    result.update(catalog.add_with_superiors(sid))
    return result


def export_skill_pool(
    conn: sqlite3.Connection,
    events: list[dict[str, Any]],
    scenario_matsuri_path: Path | None = None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Build the complete `cardSkillPool.json` payload and diagnostic stats."""
    cur = conn.cursor()
    catalog = load_catalog_from_conn(conn)

    # Support card metadata (ensure all support cards in support_card_data are emitted).
    support_cards_meta: dict[int, tuple[int, int, int]] = {}
    chara_to_support_cards: dict[int, list[int]] = defaultdict(list)
    for sc_id, chara_id, rarity, sc_type in cur.execute(
        "SELECT id, chara_id, rarity, support_card_type FROM support_card_data ORDER BY id"
    ):
        sc_id_i = int(sc_id)
        chara_i = int(chara_id)
        support_cards_meta[sc_id_i] = (chara_i, int(rarity), int(sc_type))
        chara_to_support_cards[chara_i].append(sc_id_i)

    # 1. Support card hint skills (single_mode_hint_gain where hint_gain_type = 0).
    hint_skills_by_card: dict[int, set[int]] = defaultdict(set)
    for sc_id, skill_id in cur.execute(
        """
        SELECT support_card_id, hint_value_1
        FROM single_mode_hint_gain
        WHERE hint_gain_type = 0
        """
    ):
        sc_id_i = int(sc_id)
        if sc_id_i in support_cards_meta:
            hint_skills_by_card[sc_id_i].update(catalog.add_with_superiors(int(skill_id)))

    # 2. Uma fixed/awakening skills (card_data JOIN available_skill_set).
    uma_fixed_by_id: dict[int, set[int]] = defaultdict(set)
    all_uma_ids = [int(r[0]) for r in cur.execute("SELECT id FROM card_data ORDER BY id")]
    for uma_id, skill_id in cur.execute(
        """
        SELECT c.id, a.skill_id
        FROM card_data c
        JOIN available_skill_set a ON c.available_skill_set_id = a.available_skill_set_id
        """
    ):
        uma_fixed_by_id[int(uma_id)].update(catalog.add_with_superiors(int(skill_id)))

    # 3. Story mappings from single_mode_story_data.
    story_to_sc: dict[int, set[int]] = defaultdict(set)
    story_to_chara: dict[int, set[int]] = defaultdict(set)
    story_to_scen: dict[int, set[int]] = defaultdict(set)
    for story_id, sc_id, sc_chara, g_scen in cur.execute(
        """
        SELECT story_id, support_card_id, support_chara_id, gallery_main_scenario
        FROM single_mode_story_data
        """
    ):
        st = int(story_id)
        if sc_id and int(sc_id) > 0:
            story_to_sc[st].add(int(sc_id))
        if sc_chara and int(sc_chara) > 0:
            story_to_chara[st].add(int(sc_chara))
        if g_scen and int(g_scen) > 0:
            story_to_scen[st].add(int(g_scen))

    # 4. Event skills from events.br (support cards + scenario 15).
    event_skills_by_card: dict[int, set[int]] = defaultdict(set)
    scenario_15_skills: set[int] = set()
    unmatched_support_names: dict[str, int] = {}
    mapped_support_events = 0
    mapped_scenario15_events = 0

    for ev in events:
        eid = int(ev["Id"])
        s_eid = str(eid)

        # Resolve target support cards or scenario 15.
        direct_targets = set(story_to_sc.get(eid, set()))
        shared_chara_targets: set[int] = set()
        is_scenario_15 = (
            MATSURI_SCENARIO_ID in story_to_scen.get(eid, set())
            or s_eid.startswith("400015")
        )

        # Friend/card-specific stories like 830036001/830021001 encode 8 + 5-digit support_card_id
        # even when single_mode_story_data only fills support_chara_id.
        if not direct_targets and len(s_eid) == 9 and s_eid[0] == "8":
            maybe_sc = int(s_eid[1:6])
            if maybe_sc in support_cards_meta:
                direct_targets.add(maybe_sc)

        if not direct_targets and eid in story_to_chara:
            for ch_id in story_to_chara[eid]:
                shared_chara_targets.update(chara_to_support_cards.get(ch_id, ()))

        if not direct_targets and not shared_chara_targets and not is_scenario_15:
            continue

        chosen_raw = pick_representative_branch(
            ev.get("Choices"),
            catalog,
            unmatched_counter=unmatched_support_names if (direct_targets or shared_chara_targets) else None,
        )
        if not chosen_raw:
            continue

        expanded: list[int] = []
        for sid in chosen_raw:
            expanded.extend(catalog.add_with_superiors(sid))

        if direct_targets:
            mapped_support_events += 1
            for sc_id in direct_targets:
                if sc_id in support_cards_meta:
                    event_skills_by_card[sc_id].update(expanded)
        elif shared_chara_targets:
            mapped_support_events += 1
            for sc_id in shared_chara_targets:
                _, sc_rarity, sc_type = support_cards_meta[sc_id]
                for sid in expanded:
                    # R friend cards (support_card_type == 2, rarity < 3) do not grant SSR outing gold skills.
                    if sc_type == 2 and sc_rarity < 3 and catalog.entries[sid]["rarity"] >= 2:
                        continue
                    event_skills_by_card[sc_id].add(sid)

        if is_scenario_15:
            mapped_scenario15_events += 1
            scenario_15_skills.update(expanded)

    # Merge scenario 15 checkpoint & career-end fixed skills from scenario_matsuri.json.
    matsuri_json_skills = load_matsuri_scenario_fixed_skills(scenario_matsuri_path, catalog)
    scenario_15_skills.update(matsuri_json_skills)

    payload: dict[str, Any] = {
        "schemaVersion": SCHEMA_VERSION,
        "skills": {str(sid): catalog.entries[sid] for sid in sorted(catalog.entries.keys())},
        "supportCards": {
            f"{sc_id:05d}": {
                "hintSkills": sorted(hint_skills_by_card.get(sc_id, set())),
                "eventSkills": sorted(event_skills_by_card.get(sc_id, set())),
            }
            for sc_id in sorted(support_cards_meta.keys())
        },
        "umaFixedSkills": {
            str(uma_id): sorted(uma_fixed_by_id.get(uma_id, set()))
            for uma_id in sorted(all_uma_ids)
        },
        "scenarioFixedSkills": {
            str(MATSURI_SCENARIO_ID): sorted(scenario_15_skills),
        },
    }

    stats: dict[str, Any] = {
        "totalSkills": len(payload["skills"]),
        "duplicateSkillNames": len(catalog.duplicate_names),
        "totalSupportCards": len(payload["supportCards"]),
        "supportCardsWithHints": sum(
            1 for v in payload["supportCards"].values() if v["hintSkills"]
        ),
        "supportCardsWithEvents": sum(
            1 for v in payload["supportCards"].values() if v["eventSkills"]
        ),
        "totalUmaFixedSkills": len(payload["umaFixedSkills"]),
        "scenario15Skills": len(payload["scenarioFixedSkills"]["15"]),
        "scenario15FromEventsBr": mapped_scenario15_events,
        "scenario15FromMatsuriJson": len(matsuri_json_skills),
        "mappedSupportEvents": mapped_support_events,
        "unmatchedSupportSkillNames": dict(
            sorted(unmatched_support_names.items(), key=lambda kv: (-kv[1], kv[0]))
        ),
    }
    return payload, stats


class ExportCardSkillPoolTests(unittest.TestCase):
    """Self-tests verifying AddWithSuperiors, negative filtering, and branch dedup."""

    def _make_sample_db(self) -> sqlite3.Connection:
        conn = sqlite3.connect(":memory:")
        cur = conn.cursor()
        cur.executescript(
            """
            CREATE TABLE skill_data (
                id INTEGER PRIMARY KEY,
                group_id INTEGER,
                group_rate INTEGER,
                rarity INTEGER,
                grade_value INTEGER
            );
            CREATE TABLE single_mode_skill_need_point (
                id INTEGER PRIMARY KEY,
                need_skill_point INTEGER
            );
            CREATE TABLE text_data (
                category INTEGER,
                [index] INTEGER,
                text TEXT
            );
            CREATE TABLE support_card_data (
                id INTEGER PRIMARY KEY,
                chara_id INTEGER,
                rarity INTEGER,
                support_card_type INTEGER
            );
            CREATE TABLE single_mode_hint_gain (
                support_card_id INTEGER,
                hint_gain_type INTEGER,
                hint_value_1 INTEGER
            );
            CREATE TABLE card_data (
                id INTEGER PRIMARY KEY,
                available_skill_set_id INTEGER
            );
            CREATE TABLE available_skill_set (
                available_skill_set_id INTEGER,
                skill_id INTEGER
            );
            CREATE TABLE single_mode_story_data (
                story_id INTEGER,
                support_card_id INTEGER,
                support_chara_id INTEGER,
                gallery_main_scenario INTEGER
            );
            """
        )
        # Skills:
        # - 200012 (右回り○, gr=1, rar=1, cost=90) and 200011 (右回り◎, gr=2, rar=1, cost=110)
        # - 200013 (右回り×, gr=-1, rar=1, cost=50) -> MUST be filtered (group_rate <= 0)
        # - 202141 (zero-cost negative, gr=-1, cost=0) -> MUST be filtered
        # - 209999 (zero-cost positive, gr=1, cost=0) -> MUST be filtered (need_skill_point <= 0)
        # - Gold skills sharing group_id=20036 with white 200362:
        #   200362 (直線巧者, rar=1, cost=160), 200361 (ハヤテ一文字, rar=2, cost=170)
        # - Almond Eye golds: 200351 (弧線のプロフェッサー, cost=180),
        #   204001 (シンギュラリティ, cost=200), 204002 (才気煥発, cost=190)
        # - Friend outing skills: 202552 (快速, rar=1, cost=160), 202551 (神速, rar=2, cost=160)
        skills = [
            (200012, 20001, 1, 1, 129, 90, "右回り○"),
            (200011, 20001, 2, 1, 174, 110, "右回り◎"),
            (200013, 20001, -1, 1, -129, 50, "右回り×"),
            (202141, 20214, -1, 1, -174, 0, "空回り"),
            (209999, 20999, 1, 1, 100, 0, "無料スキル"),
            (200362, 20036, 1, 1, 217, 160, "直線巧者"),
            (200361, 20036, 2, 2, 508, 170, "ハヤテ一文字"),
            (200351, 20035, 2, 2, 508, 180, "弧線のプロフェッサー"),
            (204001, 20400, 2, 2, 508, 200, "シンギュラリティ"),
            (204002, 20401, 2, 2, 508, 190, "才気煥発"),
            (202552, 20255, 1, 1, 217, 160, "快速"),
            (202551, 20255, 2, 2, 508, 160, "神速"),
        ]
        for sid, gid, gr, rar, gv, cost, name in skills:
            cur.execute("INSERT INTO skill_data VALUES (?, ?, ?, ?, ?)", (sid, gid, gr, rar, gv))
            cur.execute("INSERT INTO single_mode_skill_need_point VALUES (?, ?)", (sid, cost))
            cur.execute("INSERT INTO text_data VALUES (47, ?, ?)", (sid, name))

        # Support cards: 30242 (Almond Eye SSR), 30323 (Azuma SSR friend), 10149 (Azuma R friend),
        #                30999 (card with no hints & no events -> must still appear in output).
        cur.executemany(
            "INSERT INTO support_card_data VALUES (?, ?, ?, ?)",
            [
                (30242, 1129, 3, 1),
                (30323, 9052, 3, 2),
                (10149, 9052, 1, 2),
                (30999, 1999, 3, 1),
            ],
        )
        # Hint gains: ○ expands to ○+◎; negative skill ignored; hint_gain_type=1 ignored.
        cur.executemany(
            "INSERT INTO single_mode_hint_gain VALUES (?, ?, ?)",
            [
                (30242, 0, 200012),
                (30242, 0, 200013),  # negative -> filtered
                (30242, 1, 200362),  # type != 0 -> ignored
            ],
        )
        # Uma 105902 with 右回り○ and ハヤテ一文字.
        cur.execute("INSERT INTO card_data VALUES (105902, 5902)")
        cur.executemany(
            "INSERT INTO available_skill_set VALUES (?, ?)",
            [(5902, 200012), (5902, 200361), (5902, 200013)],
        )
        # Story mappings
        cur.executemany(
            "INSERT INTO single_mode_story_data VALUES (?, ?, ?, ?)",
            [
                (830242003, 30242, 0, 0),
                (809052012, 0, 9052, 0),
                (809052015, 0, 9052, 0),
                (400015099, 0, 0, 15),
            ],
        )
        conn.commit()
        return conn

    def test_negative_and_zero_cost_filtering(self) -> None:
        conn = self._make_sample_db()
        catalog = load_catalog_from_conn(conn)
        self.assertIn(200012, catalog.entries)
        self.assertIn(200011, catalog.entries)
        self.assertNotIn(200013, catalog.entries)  # group_rate < 0
        self.assertNotIn(202141, catalog.entries)  # group_rate < 0 & cost == 0
        self.assertNotIn(209999, catalog.entries)  # cost == 0

    def test_add_with_superiors(self) -> None:
        conn = self._make_sample_db()
        catalog = load_catalog_from_conn(conn)
        # ○ (group_rate=1, rarity=1) -> ○ + ◎
        self.assertEqual(catalog.add_with_superiors(200012), [200011, 200012])
        # ◎ (group_rate=2, rarity=1) -> ◎ only
        self.assertEqual(catalog.add_with_superiors(200011), [200011])
        # White skill sharing group_id with gold (rarity=2) -> must NOT include gold!
        self.assertEqual(catalog.add_with_superiors(200362), [200362])
        # Gold skill (rarity=2) -> itself only
        self.assertEqual(catalog.add_with_superiors(200361), [200361])
        # Filtered/unknown skill -> empty
        self.assertEqual(catalog.add_with_superiors(200013), [])

    def test_mutually_exclusive_branch_dedup_and_circle_normalization(self) -> None:
        conn = self._make_sample_db()
        catalog = load_catalog_from_conn(conn)

        # Almond Eye style: choice A (cost 390) vs choice B (cost 350) -> upper median = choice A only.
        almond_choices = [
            [{"SuccessEffectValue": {"SkillNames": ["シンギュラリティ", "才気煥発"]}}],
            [{"SuccessEffectValue": {"SkillNames": ["ハヤテ一文字", "弧線のプロフェッサー"]}}],
        ]
        picked_2 = pick_representative_branch(almond_choices, catalog)
        self.assertEqual(picked_2, [204001, 204002])

        # 3 choices (costs 90, 160, 390) + 1 empty choice -> median among non-empty = 160 ([200362]).
        three_choices = [
            [{"SuccessEffectValue": {"SkillNames": []}}],
            [{"SuccessEffectValue": {"SkillNames": ["右回り◯"]}}],  # U+25EF circle variant
            [{"SuccessEffectValue": {"SkillNames": ["直線巧者"]}}],
            [{"SuccessEffectValue": {"SkillNames": ["シンギュラリティ", "才気煥発"]}}],
        ]
        picked_3 = pick_representative_branch(three_choices, catalog)
        self.assertEqual(picked_3, [200362])

        # Circle variant 〇 (U+3007) also resolves cleanly
        self.assertEqual(catalog.resolve_name("右回り〇"), 200012)

    def test_end_to_end_export_structure(self) -> None:
        conn = self._make_sample_db()
        events = [
            {
                "Id": 830242003,
                "Choices": [
                    [{"SuccessEffectValue": {"SkillNames": ["シンギュラリティ", "才気煥発"]}}],
                    [{"SuccessEffectValue": {"SkillNames": ["ハヤテ一文字", "弧線のプロフェッサー"]}}],
                ],
            },
            {
                "Id": 809052012,
                "Choices": [[{"SuccessEffectValue": {"SkillNames": ["快速"]}}]],
            },
            {
                "Id": 809052015,
                "Choices": [[{"SuccessEffectValue": {"SkillNames": ["神速"]}}]],
            },
            {
                "Id": 400015099,
                "Choices": [[{"SuccessEffectValue": {"SkillNames": ["右回り◯"]}}]],
            },
        ]
        payload, _stats = export_skill_pool(conn, events, scenario_matsuri_path=None)
        self.assertEqual(payload["schemaVersion"], 1)
        # All 4 support cards present including empty 30999
        self.assertEqual(list(payload["supportCards"].keys()), ["10149", "30242", "30323", "30999"])
        self.assertEqual(payload["supportCards"]["30999"], {"hintSkills": [], "eventSkills": []})
        # 30242 hints expanded ○ -> ○+◎; events picked ONE branch (2 golds, not 4)
        self.assertEqual(payload["supportCards"]["30242"]["hintSkills"], [200011, 200012])
        self.assertEqual(payload["supportCards"]["30242"]["eventSkills"], [204001, 204002])
        # Friend SSR 30323 gets both 快速 + 神速; R 10149 gets only white 快速 (not SSR gold 神速)
        self.assertEqual(payload["supportCards"]["30323"]["eventSkills"], [202551, 202552])
        self.assertEqual(payload["supportCards"]["10149"]["eventSkills"], [202552])
        # Uma fixed expanded ○ -> ○+◎ and filtered negative
        self.assertEqual(payload["umaFixedSkills"]["105902"], [200011, 200012, 200361])
        # Scenario 15 expanded ○ -> ○+◎
        self.assertEqual(payload["scenarioFixedSkills"]["15"], [200011, 200012])


def run_self_test() -> int:
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(ExportCardSkillPoolTests)
    runner = unittest.TextTestRunner(verbosity=2)
    result = runner.run(suite)
    return 0 if result.wasSuccessful() else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Export cardSkillPool.json from master.mdb + events.br")
    parser.add_argument("--master-mdb", default=DEFAULT_MASTER_MDB, help="Path to master.mdb (opened read-only)")
    parser.add_argument(
        "--events-br",
        default=DEFAULT_EVENTS_BR,
        help="Path or URL to UmaSimData events.br (or plain .json)",
    )
    parser.add_argument(
        "--scenario-matsuri",
        default=str(DEFAULT_SCENARIO_MATSURI_PATH),
        help="Optional path to scenario_matsuri.json for Matsuri (15) checkpoint/career-end fixed skills",
    )
    parser.add_argument("--out", default=str(DEFAULT_OUT_PATH), help="Output JSON path")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    conn = open_master_readonly(args.master_mdb)
    try:
        events = load_events_br(args.events_br)
        sm_path = Path(args.scenario_matsuri) if args.scenario_matsuri else None
        payload, stats = export_skill_pool(conn, events, scenario_matsuri_path=sm_path)
    finally:
        conn.close()

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    serialized = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    # Atomic write via temporary file in the same directory
    with tempfile.NamedTemporaryFile(
        mode="w",
        encoding="utf-8",
        dir=str(out_path.parent),
        prefix=out_path.name + ".",
        suffix=".tmp",
        delete=False,
    ) as tmp:
        tmp.write(serialized)
        tmp.write("\n")
        tmp_path = Path(tmp.name)
    os.replace(tmp_path, out_path)

    print(f"Exported {out_path} ({out_path.stat().st_size:,} bytes)")
    print(
        f"  skills={stats['totalSkills']} (dupNames={stats['duplicateSkillNames']}), "
        f"supportCards={stats['totalSupportCards']} "
        f"(withHints={stats['supportCardsWithHints']}, withEvents={stats['supportCardsWithEvents']}), "
        f"umaFixedSkills={stats['totalUmaFixedSkills']}, "
        f"scenario15Skills={stats['scenario15Skills']} "
        f"(eventsBr={stats['scenario15FromEventsBr']}, matsuriJson={stats['scenario15FromMatsuriJson']}), "
        f"mappedSupportEvents={stats['mappedSupportEvents']}"
    )
    if stats["unmatchedSupportSkillNames"]:
        print(
            f"  unmatched support SkillNames ({len(stats['unmatchedSupportSkillNames'])} distinct, "
            f"{sum(stats['unmatchedSupportSkillNames'].values())} mentions): "
            f"{list(stats['unmatchedSupportSkillNames'].items())[:10]}"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
