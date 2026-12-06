#!/usr/bin/env python3
"""从 master.mdb 生成「场地 × 距离」比赛等级预设，写入 data/ai_config.toml 的 [presets.race_grades]。

口径：取 grade 100-400（G1/G2/G3/OP）与 700（Pre-OP），折成 1-4（Pre-OP 记 4），
0 = 该回合无同类比赛。未胜利（800）与新马战（900，固定 T11 出道战）不计入自选赛等级表。
距离 <=1400 短、
<=1800 英里、<=2400 中、其余长；场地 ground 1=芝、2=ダート。年龄按 race_permission 分年
（1-24 回合 2 岁年只算 permission=1，25-48 用 {2,3}，49-72 用 {3,4,5}），第一年 6 月后半前
按未出道置 0。

用法：
    python scripts/gen_race_grades.py            # 打印 TOML 片段
    python scripts/gen_race_grades.py --write    # 写回 data/ai_config.toml
    python scripts/gen_race_grades.py --check    # 与 standard 的并集一致率
"""

from __future__ import annotations

import argparse
import re
import sqlite3
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
CONFIG = REPO / "data" / "ai_config.toml"
DEFAULT_MDB = Path.home() / "AppData/LocalLow/Cygames/umamusume/master/master.mdb"

# (起回合, 止回合, 可用 permission)；回合为 0 基
AGES = ((0, 24, {1}), (24, 48, {2, 3}), (48, 72, {3, 4}))
MONTHS = [(month, half) for month in range(1, 13) for half in (1, 2)]
GROUPS = [(ground, cat)
          for ground in ("turf", "dirt")
          for cat in ("short", "mile", "mid", "long")]
GROUNDS = {1: "turf", 2: "dirt"}


def category(distance: int) -> str:
    """距离米数 → 短/英里/中/长。"""
    if distance <= 1400:
        return "short"
    if distance <= 1800:
        return "mile"
    if distance <= 2400:
        return "mid"
    return "long"


def grade_rank(grade: int) -> int:
    """grade 原值 → 1-4 档：G1/G2/G3/OP 直接除 100；700（Pre-OP）记 4。"""
    return 4 if grade == 700 else grade // 100


def load_best(mdb: Path) -> dict[tuple[int, int, int, str, str], int]:
    """(permission, 月, 半, 场地, 距离) → 最高等级（1=G1；Pre-OP 记 4）。"""
    query = """
        select p.race_permission, p.month, p.half, r.grade, c.ground, c.distance
        from single_mode_program p
        join race_instance i on i.id = p.race_instance_id
        join race r on r.id = i.race_id
        join race_course_set c on c.id = r.course_set
        where r.grade in (100, 200, 300, 400, 700)
    """
    best: dict[tuple[int, int, int, str, str], int] = {}
    with sqlite3.connect(mdb) as con:
        for perm, month, half, grade, ground, distance in con.execute(query):
            key = (perm, month, half, GROUNDS.get(ground, ""), category(distance))
            best[key] = min(best.get(key, 9), grade_rank(grade))
    return best


def table(best: dict[tuple[int, int, int, str, str], int], ground: str, cat: str) -> list[int]:
    """72 项：每回合该组合可选的最高等级。"""
    out = []
    for turn in range(72):
        month, half = MONTHS[turn % 24]
        perms = next(p for start, stop, p in AGES if start <= turn < stop)
        # 第一年 6 月后半才是出道战，之前不能自选比赛
        out.append(0 if (turn < 24 and (month, half) < (6, 2))
                   else min([best.get((perm, month, half, ground, cat), 9) for perm in perms]))
    return [0 if v == 9 else v for v in out]


def write_presets(presets: dict[str, list[int]]) -> None:
    """把预设写进 [presets.race_grades] 段：同名替换，未提及的保留。"""
    lines = CONFIG.read_text(encoding="utf-8").splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == "[presets.race_grades]")
    end = next((i for i in range(start + 1, len(lines)) if lines[i].lstrip().startswith("[")), len(lines))
    blocks: list[tuple[str | None, list[str]]] = []
    for line in lines[start + 1:end]:
        match = re.match(r"^([A-Za-z0-9_]+)\s*=", line)
        if match:
            blocks.append((match.group(1), [line]))
        elif blocks:
            blocks[-1][1].append(line)
        else:
            blocks.append((None, [line]))
    # 八张组合表全由本脚本管理：先清旧键，再只写非空表
    pattern = re.compile(r"^(turf|dirt)_(short|mile|mid|long)$")
    blocks = [(key, chunk) for key, chunk in blocks if not (key and pattern.match(key))]
    for name, values in presets.items():
        if any(values):
            blocks.append((name, [f"{name} = [{', '.join(str(v) for v in values)}]"]))
    body: list[str] = []
    for _, chunk in blocks:
        body.extend(chunk)
    lines[start + 1:end] = body
    CONFIG.write_text("\n".join(lines) + "\n", encoding="utf-8")


def check(presets: dict[str, list[int]]) -> None:
    """八表并集与 standard 的一致性（standard 是全场地口径，泥地 G1 也算）。

    standard 由人工维护，这里只在测试时对比差异；生产流程不读比对结果。"""
    standard = tomllib.loads(CONFIG.read_text(encoding="utf-8"))["presets"]["race_grades"]["standard"]
    union = []
    for i in range(72):
        values = [presets[f"{g}_{c}"][i] for g in ("turf", "dirt")
                  for c in ("short", "mile", "mid", "long") if presets[f"{g}_{c}"][i]]
        union.append(min(values) if values else 0)
    hits = sum(1 for a, b in zip(union, standard) if a == b)
    print(f"union vs standard: {hits}/72")
    for i, (a, b) in enumerate(zip(standard, union)):
        if a != b:
            print(f"  T{i + 1}: standard={a} generated={b}")


def main() -> int:
    parser = argparse.ArgumentParser(description="生成「场地 × 距离」比赛等级预设")
    parser.add_argument("--mdb", type=Path, default=DEFAULT_MDB)
    parser.add_argument("--write", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    best = load_best(args.mdb)
    presets = {f"{ground}_{cat}": table(best, ground, cat) for ground, cat in GROUPS}
    for name, values in presets.items():
        print(f"{name} = {values}" if any(values) else f"# {name} 全 0，跳过")
    if args.check:
        check(presets)
    if args.write:
        write_presets(presets)
        print(f"已写入 {CONFIG}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
