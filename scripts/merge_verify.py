#!/usr/bin/env python3
"""合并多个配对验证 `games.csv`（如本机半程 + Colab 半程），去重冲突校验并输出 JSON + Markdown 统计摘要。

用法：
    python scripts/merge_verify.py local/games.csv colab/games.csv \\
        [--json logs/verify/merged_summary.json] \\
        [--md logs/verify/merged_summary.md] \\
        [--merged-csv logs/verify/merged_games.csv] \\
        [--bootstrap 2000] [--seed 42]
"""

from __future__ import annotations

import argparse
import csv
import json
import math
from pathlib import Path
import random
import statistics
import sys

ROLE_ALIASES = {
    "current": "current",
    "control": "current",
    "base": "current",
    "a0": "current",
    "new": "new",
    "treatment": "new",
    "candidate": "new",
    "cand": "new",
    "a2": "new",
}

# 双侧 95% Student's t 临界值表（df = 1..30）
_T_CRIT_95 = {
    1: 12.706204736432095,
    2: 4.302652729911275,
    3: 3.182446305284263,
    4: 2.7764451051977987,
    5: 2.5705818366147395,
    6: 2.4469118487916806,
    7: 2.3646242510102993,
    8: 2.3060041350333704,
    9: 2.2621571627409915,
    10: 2.2281388519649385,
    11: 2.200985160082949,
    12: 2.1788128296634177,
    13: 2.1603686564610127,
    14: 2.1447866879169273,
    15: 2.131449545559323,
    16: 2.1199052992210112,
    17: 2.1098155778331806,
    18: 2.10092204024096,
    19: 2.093024054408263,
    20: 2.0859634472658364,
    21: 2.079613844727662,
    22: 2.0738730679040147,
    23: 2.0686576104190406,
    24: 2.0638985616280205,
    25: 2.059538552753294,
    26: 2.055529438642871,
    27: 2.0518305164802833,
    28: 2.048407141795244,
    29: 2.045229642132703,
    30: 2.0422724563012373,
}

QUANTILE_POINTS = (("p50", 0.50), ("p90", 0.90), ("p95", 0.95), ("p99", 0.99))


def t_critical_95(df: int) -> float:
    """返回双侧 95% Student's t 临界值（df >= 1）。"""
    if df <= 0:
        return 0.0
    if df in _T_CRIT_95:
        return _T_CRIT_95[df]
    z = 1.959963984540054
    z3 = z ** 3
    z5 = z ** 5
    z7 = z ** 7
    return (
        z
        + (z3 + z) / (4.0 * df)
        + (5.0 * z5 + 16.0 * z3 + 3.0 * z) / (96.0 * df * df)
        + (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / (384.0 * df * df * df)
    )


def quantile(values: list[float], q: float) -> float:
    """线性插值分位数（与 numpy.quantile method='linear' 一致）。"""
    if not values:
        raise ValueError("空序列无法计算分位数")
    s = sorted(values)
    if len(s) == 1:
        return float(s[0])
    pos = q * (len(s) - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(s[lo])
    frac = pos - lo
    return float(s[lo] + (s[hi] - s[lo]) * frac)


def bootstrap_mean_ci95(diffs: list[float], iters: int = 2000, seed: int = 42) -> list[float]:
    """确定性百分位自助法 95% 置信区间。"""
    n = len(diffs)
    if n == 0:
        return [0.0, 0.0]
    if n == 1 or iters <= 0:
        val = float(diffs[0])
        return [val, val]
    rng = random.Random(seed)
    means = []
    for _ in range(iters):
        sample_sum = 0.0
        for _ in range(n):
            sample_sum += diffs[rng.randrange(n)]
        means.append(sample_sum / n)
    return [quantile(means, 0.025), quantile(means, 0.975)]


def normalize_role(raw: str) -> str:
    """将 arm / role 列值归一化为 'current'（Control）或 'new'（Treatment）。"""
    key = raw.strip().lower()
    if key not in ROLE_ALIASES:
        raise ValueError(f"无法识别的角色/臂名称：{raw!r}")
    return ROLE_ALIASES[key]


def load_and_merge_csvs(paths: list[Path]) -> tuple[list[dict], dict]:
    """读取多个 games.csv，校验无冲突重复 `(check, deck, seed, role)` 并去重。"""
    seen: dict[tuple[str, str, int, str], dict] = {}
    exact_dups = 0
    total_rows = 0
    field_order: list[str] = []

    for path in paths:
        if not path.exists():
            raise FileNotFoundError(f"找不到输入 CSV：{path}")
        with path.open(encoding="utf-8", newline="") as fh:
            reader = csv.DictReader(fh)
            if reader.fieldnames is None:
                continue
            for f in reader.fieldnames:
                if f not in field_order:
                    field_order.append(f)
            role_col = "arm" if "arm" in reader.fieldnames else ("role" if "role" in reader.fieldnames else None)
            if role_col is None:
                raise ValueError(f"{path}: 缺少 'arm' 或 'role' 列")
            for required in ("check", "seed", "score"):
                if required not in reader.fieldnames:
                    raise ValueError(f"{path}: 缺少必需列 {required!r}")

            for raw in reader:
                total_rows += 1
                check = raw["check"].strip()
                deck = raw.get("deck", "").strip()
                seed = int(raw["seed"])
                role = normalize_role(raw[role_col])
                row = {
                    "check": check,
                    "arm": role,
                    "seed": seed,
                    "deck": deck,
                    "score": float(raw["score"]),
                }
                if "uma" in raw and raw["uma"] != "":
                    row["uma"] = str(raw["uma"]).strip()
                if "sire" in raw and raw["sire"] != "":
                    row["sire"] = str(raw["sire"]).strip()
                if "pt" in raw and raw["pt"] != "":
                    row["pt"] = float(raw["pt"])
                if "turn" in raw and raw["turn"] != "":
                    row["turn"] = int(raw["turn"])
                if "elapsed_us" in raw and raw["elapsed_us"] != "":
                    row["elapsed_us"] = int(raw["elapsed_us"])

                key = (check, deck, seed, role)
                if key in seen:
                    prev = seen[key]
                    compare_keys = ("score", "pt", "turn", "uma", "sire")
                    diffs = {
                        k: (prev.get(k), row.get(k))
                        for k in compare_keys
                        if prev.get(k) != row.get(k)
                    }
                    if diffs:
                        raise ValueError(
                            f"检测到冲突重复行 key={key}（来自 {path}）：差异 {diffs}"
                        )
                    exact_dups += 1
                else:
                    seen[key] = row

    meta = {
        "files": [str(p) for p in paths],
        "total_rows_read": total_rows,
        "unique_rows": len(seen),
        "exact_duplicates_dropped": exact_dups,
    }
    return list(seen.values()), meta


def compute_pair_stats(
    pairs: list[tuple[dict, dict]],
    bootstrap_iters: int = 2000,
    bootstrap_seed: int = 42,
) -> dict:
    """对一组 `(control_row, treatment_row)` 完整配对计算完整统计量。"""
    n = len(pairs)
    if n == 0:
        return {"paired_count": 0}

    ctrl_scores = [c["score"] for c, _ in pairs]
    treat_scores = [t["score"] for _, t in pairs]
    diffs = [t - c for c, t in zip(ctrl_scores, treat_scores)]

    ctrl_mean = statistics.mean(ctrl_scores)
    treat_mean = statistics.mean(treat_scores)
    mean_diff = statistics.mean(diffs)
    diff_sd = statistics.stdev(diffs) if n > 1 else 0.0
    se = diff_sd / math.sqrt(n) if n > 1 else 0.0
    t_stat = mean_diff / se if se > 0 else 0.0
    t_crit = t_critical_95(n - 1) if n > 1 else 0.0
    ci95_t = [mean_diff - t_crit * se, mean_diff + t_crit * se]
    ci95_boot = bootstrap_mean_ci95(diffs, iters=bootstrap_iters, seed=bootstrap_seed)

    ctrl_sd = statistics.stdev(ctrl_scores) if n > 1 else 0.0
    treat_sd = statistics.stdev(treat_scores) if n > 1 else 0.0

    quantiles = {}
    diff_quantiles = {}
    for label, q in QUANTILE_POINTS:
        q_c = quantile(ctrl_scores, q)
        q_t = quantile(treat_scores, q)
        quantiles[label] = {"control": q_c, "treatment": q_t, "diff": q_t - q_c}
        diff_quantiles[label] = quantile(diffs, q)

    entry = {
        "paired_count": n,
        "control_mean": ctrl_mean,
        "treatment_mean": treat_mean,
        "mean_diff": mean_diff,
        "se": se,
        "t_stat": t_stat,
        "ci95_t": ci95_t,
        "ci95_bootstrap": ci95_boot,
        "quantiles": quantiles,
        "diff_quantiles": diff_quantiles,
        "stdev": {
            "control": ctrl_sd,
            "treatment": treat_sd,
            "diff": treat_sd - ctrl_sd,
        },
        "wins": sum(d > 0 for d in diffs),
        "losses": sum(d < 0 for d in diffs),
        "ties": sum(d == 0 for d in diffs),
    }
    if all("pt" in c and "pt" in t for c, t in pairs):
        entry["pt_diff_mean"] = statistics.mean(t["pt"] - c["pt"] for c, t in pairs)
    if all("elapsed_us" in c and "elapsed_us" in t for c, t in pairs):
        entry["secs_per_game"] = statistics.mean(
            v["elapsed_us"] for pair in pairs for v in pair
        ) / 1e6
    return entry


def merge_and_analyze(
    paths: list[Path],
    bootstrap_iters: int = 2000,
    bootstrap_seed: int = 42,
) -> tuple[dict, list[dict]]:
    """合并 CSV、仅保留完整配对并输出报告字典及合并后的配对行列表。"""
    rows, meta = load_and_merge_csvs(paths)

    by_check: dict[str, dict[tuple[str, int], dict[str, dict]]] = {}
    for row in rows:
        by_check.setdefault(row["check"], {}).setdefault((row["deck"], row["seed"]), {})[row["arm"]] = row

    checks_report: dict[str, dict] = {}
    paired_rows: list[dict] = []
    total_incomplete = 0
    total_paired = 0

    for check_name in sorted(by_check):
        seed_map = by_check[check_name]
        complete: list[tuple[dict, dict]] = []
        incomplete = 0
        for (_, _seed), arms in sorted(seed_map.items()):
            if "current" in arms and "new" in arms:
                complete.append((arms["current"], arms["new"]))
                paired_rows.append(arms["current"])
                paired_rows.append(arms["new"])
            else:
                incomplete += 1
        total_incomplete += incomplete
        total_paired += len(complete)

        stats = compute_pair_stats(complete, bootstrap_iters=bootstrap_iters, bootstrap_seed=bootstrap_seed)
        stats["incomplete_dropped"] = incomplete

        # 按 deck / uma / sire 拆分（仅当该列存在且有值时输出）
        for col in ("deck", "uma", "sire"):
            groups: dict[str, list[tuple[dict, dict]]] = {}
            for ctrl, treat in complete:
                val = ctrl.get(col, "")
                if val != "":
                    groups.setdefault(str(val), []).append((ctrl, treat))
            if groups:
                stats[f"by_{col}"] = {
                    k: compute_pair_stats(v, bootstrap_iters=bootstrap_iters, bootstrap_seed=bootstrap_seed)
                    for k, v in sorted(groups.items())
                }
        checks_report[check_name] = stats

    report = {
        "meta": meta | {
            "total_paired": total_paired,
            "total_incomplete_dropped": total_incomplete,
            "bootstrap_iters": bootstrap_iters,
            "bootstrap_seed": bootstrap_seed,
        },
        "checks": checks_report,
    }
    return report, paired_rows


def format_markdown(report: dict) -> str:
    """将统计结果格式化为简洁 Markdown 报告。"""
    meta = report["meta"]
    lines = [
        "# 配对验证合并报告",
        "",
        f"- 输入文件数：{len(meta['files'])} | 读取行数：{meta['total_rows_read']} | "
        f"完整配对：{meta['total_paired']} | 丢弃未配对：{meta['total_incomplete_dropped']} | "
        f"完全重复去重：{meta['exact_duplicates_dropped']}",
        "",
        "| Check | N | Control | Treatment | Mean Diff | 95% t-CI | 95% Boot-CI | P50 Δ | P90 Δ | P95 Δ | P99 Δ | Stdev Δ | W/L/T |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for name, s in report["checks"].items():
        n = s["paired_count"]
        if n == 0:
            lines.append(f"| {name} | 0 | - | - | - | - | - | - | - | - | - | - | - |")
            continue
        q = s["quantiles"]
        ci_t = s["ci95_t"]
        ci_b = s["ci95_bootstrap"]
        sd = s["stdev"]
        lines.append(
            f"| {name} | {n} | {s['control_mean']:.1f} | {s['treatment_mean']:.1f} | "
            f"{s['mean_diff']:+.1f} (t={s['t_stat']:.2f}) | "
            f"[{ci_t[0]:+.1f}, {ci_t[1]:+.1f}] | "
            f"[{ci_b[0]:+.1f}, {ci_b[1]:+.1f}] | "
            f"{q['p50']['diff']:+.1f} | {q['p90']['diff']:+.1f} | "
            f"{q['p95']['diff']:+.1f} | {q['p99']['diff']:+.1f} | "
            f"{sd['diff']:+.1f} ({sd['control']:.1f}→{sd['treatment']:.1f}) | "
            f"{s['wins']}/{s['losses']}/{s['ties']} |"
        )

    for name, s in report["checks"].items():
        if s["paired_count"] == 0:
            continue
        for col in ("deck", "uma"):
            key = f"by_{col}"
            if key not in s:
                continue
            lines.append("")
            lines.append(f"### `{name}` 按 `{col}` 拆分")
            lines.append("")
            lines.append(f"| {col} | N | Mean Diff | 95% t-CI | P50 Δ | P90 Δ | P95 Δ | P99 Δ | Stdev Δ |")
            lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
            for gname, gs in s[key].items():
                gq = gs["quantiles"]
                gci = gs["ci95_t"]
                gsd = gs["stdev"]
                lines.append(
                    f"| {gname} | {gs['paired_count']} | {gs['mean_diff']:+.1f} | "
                    f"[{gci[0]:+.1f}, {gci[1]:+.1f}] | "
                    f"{gq['p50']['diff']:+.1f} | {gq['p90']['diff']:+.1f} | "
                    f"{gq['p95']['diff']:+.1f} | {gq['p99']['diff']:+.1f} | {gsd['diff']:+.1f} |"
                )
    return "\n".join(lines) + "\n"


def write_merged_csv(path: Path, rows: list[dict]) -> None:
    """写出合并去重且仅含完整配对的 CSV。"""
    base_fields = ["check", "arm", "seed", "uma", "deck", "sire", "score", "pt", "turn", "elapsed_us"]
    present = [f for f in base_fields if any(f in r for r in rows)]
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as fh:
        writer = csv.DictWriter(fh, fieldnames=present, extrasaction="ignore")
        writer.writeheader()
        for row in rows:
            writer.writerow(row)


def build_parser() -> argparse.ArgumentParser:
    """构建命令行参数解析器。"""
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("csvs", nargs="+", type=Path, help="待合并的一个或多个 games.csv 路径")
    p.add_argument("--json", dest="json_out", type=Path, default=None, help="输出 JSON 汇总路径")
    p.add_argument("--md", dest="md_out", type=Path, default=None, help="输出 Markdown 汇总路径")
    p.add_argument("--merged-csv", type=Path, default=None, help="可选：写出合并后的完整配对 games.csv")
    p.add_argument("--bootstrap", type=int, default=2000, help="Bootstrap 抽样次数（默认 2000）")
    p.add_argument("--seed", type=int, default=42, help="Bootstrap 随机种子（默认 42）")
    p.add_argument("--format", choices=["md", "json"], default="md", help="标准输出格式（默认 md）")
    return p


def main(argv: list[str] | None = None) -> None:
    """命令行入口。"""
    args = build_parser().parse_args(argv)
    try:
        report, paired_rows = merge_and_analyze(
            args.csvs,
            bootstrap_iters=args.bootstrap,
            bootstrap_seed=args.seed,
        )
    except (FileNotFoundError, ValueError) as exc:
        sys.exit(f"错误：{exc}")

    md_text = format_markdown(report)
    json_text = json.dumps(report, ensure_ascii=False, indent=2)

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json_text + "\n", encoding="utf-8")
    if args.md_out is not None:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md_text, encoding="utf-8")
    if args.merged_csv is not None:
        write_merged_csv(args.merged_csv, paired_rows)

    print(json_text if args.format == "json" else md_text, end="")


if __name__ == "__main__":
    main()
