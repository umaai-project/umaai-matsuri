#!/usr/bin/env python3
"""搜索档（FlatSearch）配对验收：同场景、同种子，Control（current）vs Treatment（new），逐局跑 `bench game`。

用法（仓根执行，依赖 numpy（经 ga_trainer）；先 `cargo build --release -p matsuri-tools --bin bench`）：
    # 1. 兼容旧用法：现行默认层 vs 候选 GA 片段
    python scripts/search_check.py --out benchmark/_local/ga/search3 \\
        --check speed=benchmark/decks/speed_build.csv,benchmark/_local/ga/run2/ok_g0269.toml \\
        [--search-n 8192] [--seed 30000000] [--pairs 400] [--workers 8] [--rayon 1] [--max-minutes 20]

    # 2. 任意完整配置 / 命令行参数对照（如 --no-distilled 或双完整 matsuri_config.toml）
    python scripts/search_check.py --out logs/verify/run1 \\
        --current-config data/matsuri_config.toml \\
        --check speed=benchmark/decks/speed_build.csv,data/cand.toml \\
        --current-args "--no-distilled" --candidate-args "" \\
        --search-n 8192 --seed 30000000 --pairs 200 --workers 8 --rayon 1 --max-minutes 30

口径：
- 每个 check = 夹具（主卡组 + 可选 `*_shadow` 影子卡组）+ 候选配置（GA 片段 / 完整 matsuri_config.toml / 空）。
- 第 i 对用种子 seed + i，场景按 i 轮转：马娘（`--umas`，去掉卡组里带本人卡的）× 卡组（主 / 影子）
  × 种马（ga_trainer.SIRES），各维度边际均衡；同一对的两臂同种子同场景（CRN）。
- 按对交错调度：超时软截断（`--max-minutes`）后不再开启新种子，但已开跑的配对会补齐两臂（current + new）。
- 逐局刷新追加 `games.csv`（`--sync` 同步、重跑即续跑）；`summary.json` = 每个 check 的总体配对 Δ / SE / t
  与按马娘 / 卡组 / 种马拆分的 Δ。引擎并行与串行结果一致，`--workers × --rayon` 只影响吞吐。
"""

from __future__ import annotations

import argparse
from collections import deque
from collections.abc import Callable
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
import csv
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import shlex
import shutil
import statistics
import subprocess
import sys
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ga_trainer as ga  # noqa: E402

EXE_NAME = "bench.exe" if sys.platform == "win32" else "bench"
DEFAULT_EXE = ga.ROOT / "target" / "release" / EXE_NAME
FIELDS = ["check", "arm", "seed", "uma", "deck", "sire", "score", "pt", "turn", "elapsed_us"]
ARMS = ("current", "new")
DEFAULT_UMAS = "105902,102102,100101,112901,114101,106301"

# 严格对齐 crates/matsuri-tools/src/bin/bench.rs 中 `bench game` 实际支持的 CLI 标志
BENCH_GAME_VALUE_FLAGS = frozenset({
    "--matsuri-config",
    "--deck-profile",
    "--uma",
    "--cards",
    "--qie",
    "--shield",
    "--games",
    "--seed",
    "--warmup",
    "--search-n",
    "--scheme",
    "--distilled-policy",
})
BENCH_GAME_BOOL_FLAGS = frozenset({
    "--no-distilled",
    "--darc",
    "--no-darc",
})


@dataclass(frozen=True)
class Check:
    """一项配对验收：名字 + 卡组（主 / 影子）+ 候选配置策略。

    candidate_mode:
    - "variant": 使用 check_cfg.toml 并为 new 臂传 `--deck-profile <candidate_target>`（旧 GA 片段模式）
    - "config": 为 new 臂传 `--matsuri-config <candidate_target>`（完整 matsuri_config.toml）
    - "same": new 臂与 current 臂共用同一配置文件（差异由 `--current-args` / `--candidate-args` 提供）
    """

    name: str
    decks: dict[str, ga.Deck]
    profile: str
    umas: list[int]
    candidate_mode: str = "variant"


@dataclass(frozen=True)
class Scene:
    """一对局面的固定条件。"""

    uma: int
    deck: str
    sire: str


@dataclass(frozen=True)
class PairJob:
    """同一 check × seed 的配对任务（包含待跑的 1 或 2 个臂）。"""

    check: Check
    seed: int
    scene: Scene
    arms: tuple[str, ...]


def scene_of(index: int, umas: list[int], decks: list[str]) -> Scene:
    """第 index 对的场景：马娘最快轮转，其次卡组，再次种马（混合进制，边际均衡）。"""
    sires = list(ga.SIRES)
    return Scene(
        umas[index % len(umas)],
        decks[(index // len(umas)) % len(decks)],
        sires[(index // (len(umas) * len(decks))) % len(sires)],
    )


def allowed_umas(umas: list[int], decks: list[ga.Deck]) -> list[int]:
    """去掉卡组里带本人卡的马娘（编成规则：担当马娘本人不能入卡组；角色 id = 马娘 id // 100）。"""
    with ga.CARD_DB.open(encoding="utf-8") as fh:
        db = json.load(fh)
    charas = {db[str(int(card) // 10)]["charaId"] for deck in decks for card in deck.cards.split(",")}
    return [uma for uma in umas if uma // 100 not in charas]


def parse_extra_bench_args(raw: str) -> list[str]:
    """解析并校验传给 `bench game` 的额外参数字符串。"""
    tokens = shlex.split(raw) if raw and raw.strip() else []
    validate_bench_args(tokens)
    return tokens


def validate_bench_args(tokens: list[str]) -> None:
    """校验额外参数均属于 `bench game` 真实支持的标志，防止无效参数静默失效。"""
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in BENCH_GAME_BOOL_FLAGS:
            i += 1
        elif tok in BENCH_GAME_VALUE_FLAGS:
            if i + 1 >= len(tokens):
                raise ValueError(f"bench 参数缺少取值：{tok}")
            i += 2
        else:
            valid = ", ".join(sorted(BENCH_GAME_VALUE_FLAGS | BENCH_GAME_BOOL_FLAGS))
            raise ValueError(f"不支持的 bench game 参数：{tok}（可用：{valid}）")


def apply_extra_bench_args(cmd: list[str], extra: list[str]) -> list[str]:
    """将额外参数合并进 bench 命令；同名值参数覆盖前值（因 bench.rs 取首次出现）。"""
    path_flags = {"--matsuri-config", "--distilled-policy"}
    result = list(cmd)
    i = 0
    while i < len(extra):
        tok = extra[i]
        if tok in BENCH_GAME_BOOL_FLAGS:
            if tok not in result:
                result.append(tok)
            i += 1
        elif tok in BENCH_GAME_VALUE_FLAGS:
            val = extra[i + 1]
            if tok in path_flags:
                p = Path(val)
                if p.exists():
                    val = str(p.resolve())
            if tok in result:
                idx = result.index(tok)
                result[idx + 1] = val
            else:
                result.extend([tok, val])
            i += 2
        else:
            raise ValueError(f"不支持的 bench game 参数：{tok}")
    return result


def _format_toml_value(value: object) -> str:
    """将常见 TOML 标量或数组序列化为合法 TOML 文本。"""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ", ".join(_format_toml_value(v) for v in value) + "]"
    raise TypeError(f"不支持的 TOML 值类型：{type(value).__name__}")


def _dump_toml(data: dict[str, object], prefix: tuple[str, ...] = ()) -> str:
    """将嵌套字典序列化为 TOML（无外部依赖，支持多层表）。"""
    lines: list[str] = []
    scalars = [(k, v) for k, v in data.items() if not isinstance(v, dict)]
    tables = [(k, v) for k, v in data.items() if isinstance(v, dict)]
    if prefix and scalars:
        lines.append(f"[{'.'.join(prefix)}]")
    for k, v in scalars:
        lines.append(f"{k} = {_format_toml_value(v)}")
    for k, v in tables:
        sub = _dump_toml(v, (*prefix, k))
        if sub:
            if lines:
                lines.append("")
            lines.append(sub.rstrip("\n"))
    return "\n".join(lines) + "\n" if lines else ""


def merge_ai_config(
    cards: list[int],
    blue: list[int],
    extra: list[int],
    overlay_path: Path | None,
) -> str:
    """将场景 `[sim]`（卡组/种马）与可选 `ai_config.toml` 覆盖片段合并为合法 TOML。"""
    merged: dict[str, object] = {}
    if overlay_path is not None:
        with overlay_path.open("rb") as fh:
            raw = tomllib.load(fh)
        merged = json.loads(json.dumps(raw))
    sim = merged.get("sim")
    if not isinstance(sim, dict):
        sim = {}
    sim["cards"] = list(cards)
    sim["blue_count"] = list(blue)
    sim["extra_count"] = list(extra)
    merged["sim"] = sim
    return _dump_toml(merged)


def arm_cwd(out: Path, check_name: str, scene: Scene, arm: str, per_arm_ai: bool) -> Path:
    """返回单局运行的工作目录；启用臂级 ai_config 覆盖时按臂隔离。"""
    if per_arm_ai:
        return out / f"{check_name}_{scene.deck}_{scene.sire}_{arm}"
    return out / f"{check_name}_{scene.deck}_{scene.sire}"


def is_deck_snippet(path: Path) -> bool:
    """判断 TOML 是否为仅含单个 `[decks.<name>]` 的 GA 片段（而非完整 matsuri_config.toml）。"""
    with path.open("rb") as fh:
        data = tomllib.load(fh)
    decks = data.get("decks")
    top_other = set(data.keys()) - {"decks"}
    return isinstance(decks, dict) and len(decks) == 1 and not top_other


def parse_check_spec(spec: str) -> tuple[str, str, str]:
    """解析 `--check name=deck_csv[,candidate_config]`。"""
    name, sep, rest = spec.partition("=")
    if not sep or not name.strip():
        raise ValueError(f"--check 格式为 名字=夹具.csv[,候选.toml]：{spec}")
    fixture, _, candidate = rest.partition(",")
    if not fixture.strip():
        raise ValueError(f"--check 缺少卡组夹具 CSV 路径：{spec}")
    return name.strip(), fixture.strip(), candidate.strip()


def prepare(args: argparse.Namespace, out: Path, umas: list[int]) -> tuple[Path, list[Check]]:
    """写配置（默认层 + 各候选 variant）与每个 check × 卡组 × 种马的覆盖层目录。"""
    parts: list[str] = []
    checks: list[Check] = []
    for spec in args.check:
        try:
            name, fixture, candidate = parse_check_spec(spec)
        except ValueError as exc:
            sys.exit(str(exc))
        if any(c.name == name for c in checks):
            sys.exit(f"--check 名字重复：{name}")
        main_deck, shadow = ga.load_decks(Path(fixture))
        decks = {"main": main_deck}
        if shadow is not None:
            decks["shadow"] = shadow

        if not candidate:
            candidate_mode = "same"
            profile = ""
        elif args.current_config is not None:
            candidate_mode = "config"
            profile = str(Path(candidate).resolve(strict=True))
        else:
            cand_path = Path(candidate).resolve(strict=True)
            if is_deck_snippet(cand_path):
                candidate_mode = "variant"
                profile = f"chk_{name}"
                parts.append(ga.deck_toml(profile, ga.load_point(cand_path), main_deck.comp))
            else:
                candidate_mode = "config"
                profile = str(cand_path)

        current_ai = args.current_ai_config.resolve(strict=True) if args.current_ai_config is not None else None
        candidate_ai = args.candidate_ai_config.resolve(strict=True) if args.candidate_ai_config is not None else None
        per_arm_ai = current_ai is not None or candidate_ai is not None

        for kind, deck in decks.items():
            cards = [int(c) for c in deck.cards.split(",")]
            for sire, (blue, extra) in ga.SIRES.items():
                if per_arm_ai:
                    for arm, overlay in (("current", current_ai), ("new", candidate_ai)):
                        cwd = out / f"{name}_{kind}_{sire}_{arm}"
                        cwd.mkdir(parents=True, exist_ok=True)
                        (cwd / "ai_config.toml").write_text(
                            merge_ai_config(cards, blue, extra, overlay),
                            encoding="utf-8",
                        )
                else:
                    cwd = out / f"{name}_{kind}_{sire}"
                    cwd.mkdir(parents=True, exist_ok=True)
                    (cwd / "ai_config.toml").write_text(
                        merge_ai_config(cards, blue, extra, None),
                        encoding="utf-8",
                    )
        usable = allowed_umas(umas, list(decks.values()))
        if usable != umas:
            print(f"# {name}：卡组含本人卡，排除马娘 {sorted(set(umas) - set(usable))}", flush=True)
        checks.append(Check(name, decks, profile, usable, candidate_mode))

    cfg = out / "check_cfg.toml"
    base_src = args.current_config.resolve(strict=True) if args.current_config is not None else ga.BASE_CONFIG
    cfg.write_text(base_src.read_text(encoding="utf-8") + "".join(parts), encoding="utf-8")
    return cfg, checks


def build_bench_cmd(
    exe: Path,
    cfg: Path,
    check: Check,
    arm: str,
    seed: int,
    scene: Scene,
    search_n: int,
    current_config: Path | None = None,
    current_args: list[str] | None = None,
    candidate_args: list[str] | None = None,
) -> list[str]:
    """构造单局 `bench game` 命令行。"""
    if arm == "current":
        matsuri_cfg = str(current_config.resolve(strict=True)) if current_config is not None else str(cfg)
    elif check.candidate_mode == "config":
        matsuri_cfg = check.profile
    elif current_config is not None:
        matsuri_cfg = str(current_config.resolve(strict=True))
    else:
        matsuri_cfg = str(cfg)

    exe_str = str(exe.resolve()) if exe.exists() else str(exe)
    cmd = [
        exe_str,
        "game",
        "--matsuri-config",
        matsuri_cfg,
        "--search-n",
        str(search_n),
        "--games",
        "1",
        "--warmup",
        "0",
        "--seed",
        str(seed),
        "--uma",
        str(scene.uma),
    ]
    if arm == "new" and check.candidate_mode == "variant" and check.profile:
        cmd.extend(["--deck-profile", check.profile])

    extra = current_args if arm == "current" else candidate_args
    if extra:
        cmd = apply_extra_bench_args(cmd, extra)
    return cmd


def play(
    args: argparse.Namespace,
    out: Path,
    cfg: Path,
    check: Check,
    arm: str,
    seed: int,
    scene: Scene,
    current_args: list[str],
    candidate_args: list[str],
) -> dict:
    """跑一局，返回 games.csv 的一行。"""
    cmd = build_bench_cmd(
        exe=args.exe,
        cfg=cfg,
        check=check,
        arm=arm,
        seed=seed,
        scene=scene,
        search_n=args.search_n,
        current_config=args.current_config,
        current_args=current_args,
        candidate_args=candidate_args,
    )
    per_arm_ai = args.current_ai_config is not None or args.candidate_ai_config is not None
    proc = subprocess.run(
        cmd,
        cwd=arm_cwd(out, check.name, scene, arm, per_arm_ai),
        env=dict(os.environ, RAYON_NUM_THREADS=str(args.rayon)),
        capture_output=True,
        text=True,
        encoding="utf-8",
        creationflags=ga.BELOW_NORMAL if sys.platform == "win32" else 0,
    )
    line = next((l for l in proc.stdout.splitlines() if l.startswith(f"{seed},")), None)
    if proc.returncode != 0 or line is None:
        raise RuntimeError(f"bench 失败（{check.name}/{arm}/{seed}/{scene}）：\n{proc.stdout}\n{proc.stderr}")
    _, score, pt, turn, elapsed = line.split(",")
    return {
        "check": check.name,
        "arm": arm,
        "seed": seed,
        "uma": scene.uma,
        "deck": scene.deck,
        "sire": scene.sire,
        "score": int(score),
        "pt": int(pt),
        "turn": int(turn),
        "elapsed_us": int(elapsed),
    }


def build_pair_schedule(
    checks: list[Check],
    start_seed: int,
    pairs: int,
    done: set[tuple[str, str, int]],
) -> list[PairJob]:
    """生成按种子交错各 check 的配对调度表（每对含未完成的 current/new 臂）。"""
    schedule: list[PairJob] = []
    for i in range(pairs):
        seed = start_seed + i
        for check in checks:
            remaining = tuple(arm for arm in ARMS if (check.name, arm, seed) not in done)
            if remaining:
                scene = scene_of(i, check.umas, list(check.decks.keys()))
                schedule.append(PairJob(check=check, seed=seed, scene=scene, arms=remaining))
    return schedule


def run_paired_schedule(
    pair_jobs: list[PairJob],
    workers: int,
    max_minutes: float,
    runner: Callable[[Check, str, int, Scene], dict],
    on_row: Callable[[dict], None],
    clock: Callable[[], float] = time.monotonic,
) -> list[dict]:
    """按配对单元并发执行：超软截断时间后不开新种子，但已开启配对的两臂全部跑完。"""
    started = clock()
    pair_iter = iter(pair_jobs)
    committed: deque[tuple[Check, str, int, Scene]] = deque()
    running: dict = {}
    rows: list[dict] = []

    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        def submit() -> None:
            # 1. 优先派发已开启配对的剩余臂（不受 max_minutes 截断影响）
            while len(running) < workers and committed:
                job = committed.popleft()
                running[pool.submit(runner, *job)] = job
            # 2. 仅在未超软截断时间时开启新配对（整对入队）
            while len(running) < workers and (clock() - started) / 60.0 < max_minutes:
                pair = next(pair_iter, None)
                if pair is None:
                    return
                for arm in pair.arms:
                    committed.append((pair.check, arm, pair.seed, pair.scene))
                while len(running) < workers and committed:
                    job = committed.popleft()
                    running[pool.submit(runner, *job)] = job

        submit()
        while running:
            finished, _ = wait(running, return_when=FIRST_COMPLETED)
            for future in finished:
                running.pop(future)
                row = future.result()
                rows.append(row)
                on_row(row)
            submit()
    return rows


def read_rows(path: Path) -> list[dict]:
    """读已完成的局（续跑用）。"""
    if not path.exists():
        return []
    text = {"check", "arm", "deck", "sire"}
    with path.open(encoding="utf-8") as fh:
        return [{k: (v if k in text else int(v)) for k, v in row.items()} for row in csv.DictReader(fh)]


def paired(diff: list[int]) -> dict:
    """一组配对差的均值 / SE / t。"""
    mean = statistics.mean(diff)
    se = statistics.stdev(diff) / math.sqrt(len(diff)) if len(diff) > 1 else 0.0
    return {"n": len(diff), "delta": mean, "se": se, "t": mean / se if se > 0 else 0.0}


def summarize(rows: list[dict], checks: list[Check]) -> dict:
    """每个 check：总体配对 Δ（new − current）+ 按马娘 / 卡组 / 种马拆分。"""
    report = {}
    for check in checks:
        by: dict[int, dict[str, dict]] = {}
        for row in rows:
            if row["check"] == check.name:
                by.setdefault(row["seed"], {})[row["arm"]] = row
        pairs = [v for v in by.values() if len(v) == 2]
        if len(pairs) < 2:
            report[check.name] = {"n": len(pairs)}
            continue
        diff = [p["new"]["score"] - p["current"]["score"] for p in pairs]
        entry = paired(diff) | {
            "wins": sum(d > 0 for d in diff),
            "losses": sum(d < 0 for d in diff),
            "current": statistics.mean(p["current"]["score"] for p in pairs),
            "new": statistics.mean(p["new"]["score"] for p in pairs),
            "pt_delta": statistics.mean(p["new"]["pt"] - p["current"]["pt"] for p in pairs),
            "secs_per_game": statistics.mean(r["elapsed_us"] for p in pairs for r in p.values()) / 1e6,
        }
        for key in ("uma", "deck", "sire"):
            groups: dict[str, list[int]] = {}
            for p, d in zip(pairs, diff):
                groups.setdefault(str(p["new"][key]), []).append(d)
            entry[f"by_{key}"] = {k: paired(v) for k, v in sorted(groups.items())}
        report[check.name] = entry
    return report


def sync(args: argparse.Namespace, out: Path, names: list[str]) -> None:
    """复制结果到 `--sync`。"""
    if args.sync is not None:
        args.sync.mkdir(parents=True, exist_ok=True)
        for name in names:
            if (out / name).exists():
                shutil.copy2(out / name, args.sync / name)


def show(report: dict) -> None:
    """打印总体表 + 拆分。"""
    print(f"{'check':8s} {'对数':>4s} | {'现行':>8s} {'候选':>8s} | {'配对 Δ':>16s} | {'t':>6s} | 胜/负 | PT Δ | 秒/局")
    for name, r in report.items():
        if "delta" not in r:
            print(f"{name:8s} {r['n']:4d} | 配对不足")
            continue
        print(
            f"{name:8s} {r['n']:4d} | {r['current']:8.0f} {r['new']:8.0f} | {r['delta']:+8.1f} ± {r['se']:5.1f} | "
            f"{r['t']:6.2f} | {r['wins']}/{r['losses']} | {r['pt_delta']:+.0f} | {r['secs_per_game']:.0f}"
        )
        for key in ("uma", "deck", "sire"):
            cells = "  ".join(f"{k} {v['delta']:+.0f}(n{v['n']})" for k, v in r[f"by_{key}"].items())
            print(f"    {key:5s} {cells}")


def build_parser() -> argparse.ArgumentParser:
    """构建命令行参数解析器。"""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--check", action="append", required=True, help="名字=夹具.csv[,候选.toml]（可多次）")
    parser.add_argument("--sync", type=Path, default=None)
    parser.add_argument(
        "--current-config",
        type=Path,
        default=None,
        help="Control 臂完整 matsuri_config.toml（指定后 --check 逗号后路径亦作为完整配置；留空则复用此文件）",
    )
    parser.add_argument(
        "--current-args",
        default="",
        help="传给 Control（current）臂 `bench game` 的额外 CLI 参数（如 '--no-distilled'）",
    )
    parser.add_argument(
        "--candidate-args",
        default="",
        help="传给 Treatment（new）臂 `bench game` 的额外 CLI 参数（如 '--qie none'）",
    )
    parser.add_argument(
        "--current-ai-config",
        type=Path,
        default=None,
        help="Control（current）臂 `ai_config.toml` 覆盖片段（与场景 [sim] 合并写入按臂隔离的 cwd）",
    )
    parser.add_argument(
        "--candidate-ai-config",
        type=Path,
        default=None,
        help="Treatment（new）臂 `ai_config.toml` 覆盖片段（与场景 [sim] 合并写入按臂隔离的 cwd）",
    )
    parser.add_argument("--exe", type=Path, default=DEFAULT_EXE)
    parser.add_argument("--umas", default=DEFAULT_UMAS, help="轮转的马娘（逗号分隔）")
    parser.add_argument("--search-n", type=int, default=8192, help="与线上默认一致")
    parser.add_argument("--seed", type=int, default=30_000_000)
    parser.add_argument("--pairs", type=int, default=400, help="每个 check 的配对数上限")
    parser.add_argument("--workers", type=int, default=8, help="并发 bench 进程数")
    parser.add_argument("--rayon", type=int, default=1, help="每个进程的搜索线程数")
    parser.add_argument("--max-minutes", type=float, default=20.0, help="软截断时长（分）：到时不开新种子，已开配对跑完")
    return parser


_PASSTHROUGH_FLAGS = frozenset({"--current-args", "--candidate-args"})


def normalize_argv(argv: list[str]) -> list[str]:
    """将 `--current-args "--no-distilled"` 形式规范为 `--current-args=--no-distilled`，避免 argparse 误判前导 `-`。"""
    out: list[str] = []
    i = 0
    while i < len(argv):
        tok = argv[i]
        if tok in _PASSTHROUGH_FLAGS and i + 1 < len(argv):
            out.append(f"{tok}={argv[i + 1]}")
            i += 2
        else:
            out.append(tok)
            i += 1
    return out


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """解析命令行参数（兼容以 `-` 开头的透传参数值）。"""
    raw = sys.argv[1:] if argv is None else list(argv)
    return build_parser().parse_args(normalize_argv(raw))


def main(argv: list[str] | None = None) -> None:
    """命令行入口。"""
    args = parse_args(argv)
    try:
        current_args = parse_extra_bench_args(args.current_args)
        candidate_args = parse_extra_bench_args(args.candidate_args)
    except ValueError as exc:
        sys.exit(str(exc))

    if not args.exe.exists():
        sys.exit(f"找不到 {args.exe}；先 cargo build --release -p matsuri-tools --bin bench")
    umas = [int(u) for u in args.umas.split(",")]
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    if args.sync is not None and not (out / "games.csv").exists() and (args.sync / "games.csv").exists():
        shutil.copy2(args.sync / "games.csv", out / "games.csv")
    cfg, checks = prepare(args, out, umas)
    rows = read_rows(out / "games.csv")
    done = {(r["check"], r["arm"], r["seed"]) for r in rows}
    pair_jobs = build_pair_schedule(checks, args.seed, args.pairs, done)
    pending_games = sum(len(p.arms) for p in pair_jobs)
    print(
        f"# search_n={args.search_n} checks={[c.name for c in checks]} umas={umas} 已有 {len(rows)} 局，"
        f"待跑 {len(pair_jobs)} 对（{pending_games} 局） workers={args.workers} rayon={args.rayon} 限时 {args.max_minutes} 分",
        flush=True,
    )
    games = out / "games.csv"
    if not games.exists():
        games.write_text(",".join(FIELDS) + "\n", encoding="utf-8")

    started = time.monotonic()

    def on_row(row: dict) -> None:
        rows.append(row)
        with games.open("a", encoding="utf-8", newline="") as fh:
            fh.write(",".join(str(row[k]) for k in FIELDS) + "\n")
            fh.flush()
        print(
            f"{(time.monotonic() - started) / 60:5.1f} 分  {row['check']:8s} {row['arm']:7s} {row['seed']}  "
            f"{row['uma']} {row['deck']:6s} {row['sire']}  {row['score']}  {row['elapsed_us'] / 1e6:.0f}s",
            flush=True,
        )
        sync(args, out, ["games.csv"])

    run_paired_schedule(
        pair_jobs=pair_jobs,
        workers=args.workers,
        max_minutes=args.max_minutes,
        runner=lambda c, arm, seed, scene: play(args, out, cfg, c, arm, seed, scene, current_args, candidate_args),
        on_row=on_row,
    )
    report = summarize(rows, checks)
    (out / "summary.json").write_text(json.dumps(report, ensure_ascii=False, indent=1), encoding="utf-8")
    sync(args, out, ["games.csv", "summary.json"])
    show(report)


if __name__ == "__main__":
    main()
