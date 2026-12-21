#!/usr/bin/env python3
"""Part A 离线诊断聚合脚本：管线 1（分歧聚类）+ 管线 2（蒸馏残差印证）+ 管线 3（守门审计预览）+ 管线 4（分位归因）。

用法：
    python scripts/analyze_diverge.py logs/diverge/speed logs/diverge/stamina --distilled data/distilled.toml --out benchmark/_local/heuristics_audit/PHASE1_DIAG.md
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import csv
from pathlib import Path
import statistics
import tomllib


GROUP_NAMES = [
    "TrainSpd", "TrainSta", "TrainPow", "TrainGut", "TrainWiz",
    "ActSpd", "ActSta", "ActPow", "ActGut", "ActWiz",
    "Race", "Rest", "NormalOuting", "FriendOuting", "Clinic",
]
STATE_NAMES = ["1.0", "turn/77", "vital/max", "cp_gap"]
BOARD_NAMES = [
    "spd/hr", "sta/hr", "pow/hr", "gut/hr", "wiz/hr",
    "pt/100", "vital/max", "fail", "shining", "act_gap",
]


def turn_stage(turn: int) -> str:
    if turn <= 23:
        return "Y1(0-23)"
    if turn <= 47:
        return "Y2(24-47)"
    if turn <= 67:
        return "Y3(48-67)"
    return "End(68-77)"


def coarse_group(name: str) -> str:
    if name.startswith("Train"):
        return "Train"
    if name.startswith("Act"):
        return "ActTrain"
    return name


def state_bucket(row: dict[str, str]) -> str:
    vital = int(row["vital"])
    max_v = max(int(row["max_vital"]), 1)
    ratio = vital / max_v
    mot = int(row["motivation"])
    camp = int(row["camp"])
    fat = int(row["ill_fat"])
    parts = []
    if camp:
        parts.append("camp")
    if ratio < 0.35:
        parts.append("V<35%")
    elif ratio < 0.70:
        parts.append("V35-70%")
    else:
        parts.append("V>=70%")
    parts.append("M<=3" if mot <= 3 else ("M4" if mot == 4 else "M5"))
    if fat:
        parts.append("FAT")
    return "/".join(parts)


def load_dirs(dirs: list[Path]) -> tuple[list[dict[str, str]], list[dict[str, str]]]:
    decisions: list[dict[str, str]] = []
    summaries: list[dict[str, str]] = []
    for d in dirs:
        dec_f = d / "decisions.csv"
        sum_f = d / "summary.csv"
        if dec_f.exists():
            with dec_f.open(encoding="utf-8", newline="") as fh:
                decisions.extend(csv.DictReader(fh))
        if sum_f.exists():
            with sum_f.open(encoding="utf-8", newline="") as fh:
                summaries.extend(csv.DictReader(fh))
    return decisions, summaries


def analyze_divergence(
    decisions: list[dict[str, str]],
    mode: str,
    min_delta: float,
    min_z: float,
    coarse: bool = False,
) -> tuple[dict, list[tuple]]:
    hand_col = "hand_plain" if mode == "plain" else "hand_distilled"
    dq_col = "delta_q_plain" if mode == "plain" else "delta_q_distilled"
    se_col = "se_plain" if mode == "plain" else "se_distilled"
    off_col = "delta_off_plain" if mode == "plain" else "delta_off_distilled"

    total = len(decisions)
    diverged = 0
    sig = 0
    total_dq = 0.0
    sig_dq = 0.0
    buckets: dict[tuple[str, str, str, str, str], list[tuple[float, float]]] = defaultdict(list)

    for r in decisions:
        h = r[hand_col]
        s = r["search_chosen"]
        dq = float(r[dq_col])
        se = float(r[se_col])
        doff = float(r[off_col])
        if h != s:
            diverged += 1
            total_dq += max(dq, 0.0)
        is_sig = (h != s) and (dq >= min_delta) and (se <= 0.0 or dq >= min_z * se)
        if is_sig:
            sig += 1
            sig_dq += dq
            sg = coarse_group(s) if coarse else s
            hg = coarse_group(h) if coarse else h
            key = (turn_stage(int(r["turn"])), r["guardrail"], sg, hg, state_bucket(r))
            buckets[key].append((dq, doff))

    ranked = []
    for key, vals in buckets.items():
        cnt = len(vals)
        mean_dq = sum(v[0] for v in vals) / cnt
        mean_off = sum(v[1] for v in vals) / cnt
        ranked.append((cnt * mean_dq, cnt, mean_dq, mean_off, key))
    ranked.sort(key=lambda x: x[0], reverse=True)
    meta = {
        "total": total,
        "diverged": diverged,
        "sig": sig,
        "mean_dq_all": total_dq / max(total, 1),
        "sig_dq_total": sig_dq,
    }
    return meta, ranked


def analyze_guardrails(decisions: list[dict[str, str]], mode: str, min_delta: float, min_z: float) -> list[dict]:
    hand_col = "hand_plain" if mode == "plain" else "hand_distilled"
    dq_col = "delta_q_plain" if mode == "plain" else "delta_q_distilled"
    se_col = "se_plain" if mode == "plain" else "se_distilled"

    by_gr: dict[str, list[tuple[bool, bool, float, str, str]]] = defaultdict(list)
    for r in decisions:
        gr = r["guardrail"]
        h = r[hand_col]
        s = r["search_chosen"]
        dq = float(r[dq_col])
        se = float(r[se_col])
        div = h != s
        is_sig = div and (dq >= min_delta) and (se <= 0.0 or dq >= min_z * se)
        by_gr[gr].append((div, is_sig, dq, h, s))

    rows = []
    for gr, items in sorted(by_gr.items(), key=lambda kv: sum(x[2] for x in kv[1] if x[1]), reverse=True):
        n = len(items)
        div_n = sum(1 for x in items if x[0])
        sig_items = [x for x in items if x[1]]
        sig_n = len(sig_items)
        sig_tot = sum(x[2] for x in sig_items)
        mean_all = sum(max(x[2], 0.0) for x in items if x[0]) / max(n, 1)
        mean_sig = sig_tot / max(sig_n, 1)
        top_pairs: dict[str, int] = defaultdict(int)
        for x in sig_items:
            top_pairs[f"{coarse_group(x[3])}->{coarse_group(x[4])}"] += 1
        top_pair_str = ", ".join(
            f"{k}({v})" for k, v in sorted(top_pairs.items(), key=lambda kv: kv[1], reverse=True)[:3]
        )
        rows.append({
            "guardrail": gr,
            "n": n,
            "div_n": div_n,
            "sig_n": sig_n,
            "mean_all": mean_all,
            "mean_sig": mean_sig,
            "sig_tot": sig_tot,
            "top_pairs": top_pair_str or "-",
        })
    return rows


def analyze_distilled(path: Path) -> list[tuple[float, str, float]]:
    if not path.exists():
        return []
    with path.open("rb") as fh:
        data = tomllib.load(fh)
    items: list[tuple[float, str, float]] = []
    for g_idx, row in enumerate(data.get("groups", [])):
        g_name = GROUP_NAMES[g_idx] if g_idx < len(GROUP_NAMES) else f"G{g_idx}"
        for s_idx, val in enumerate(row):
            s_name = STATE_NAMES[s_idx] if s_idx < len(STATE_NAMES) else f"s{s_idx}"
            items.append((abs(float(val)), f"groups[{g_idx}:{g_name}].{s_name}", float(val)))
    for b_row_idx, row in enumerate(data.get("board", [])):
        prefix = "const" if b_row_idx == 0 else "turn/77"
        for b_idx, val in enumerate(row):
            b_name = BOARD_NAMES[b_idx] if b_idx < len(BOARD_NAMES) else f"b{b_idx}"
            items.append((abs(float(val)), f"board[{prefix}].{b_name}", float(val)))
    items.sort(key=lambda x: x[0], reverse=True)
    return items


def analyze_tails(summaries: list[dict[str, str]]) -> dict[str, dict[str, float]]:
    if len(summaries) < 10:
        return {}
    ordered = sorted(summaries, key=lambda r: int(r["score"]))
    n = len(ordered)
    k = max(1, n // 10)
    mid_lo = int(n * 0.4)
    mid_hi = max(mid_lo + 1, int(n * 0.6))
    groups = {
        "Bottom 10%": ordered[:k],
        "Mid 40-60%": ordered[mid_lo:mid_hi],
        "Top 10%": ordered[-k:],
        "All": ordered,
    }
    result: dict[str, dict[str, float]] = {}
    for label, rows in groups.items():
        def avg(col: str, skip_neg: bool = False) -> float:
            vals = [float(r[col]) for r in rows if not (skip_neg and float(r[col]) < 0)]
            return statistics.mean(vals) if vals else float("nan")
        result[label] = {
            "n": float(len(rows)),
            "score": avg("score"),
            "pt": avg("pt"),
            "stat_cap_hits": avg("stat_cap_hits"),
            "vital_near_cap": avg("vital_near_cap_turns"),
            "vital_waste_est": avg("vital_waste_est"),
            "cp23_reach": avg("cp23_reach_turn", skip_neg=True),
            "cp47_reach": avg("cp47_reach_turn", skip_neg=True),
            "cp67_reach": avg("cp67_reach_turn", skip_neg=True),
            "pre_camp1_v": avg("pre_camp1_vital", skip_neg=True),
            "pre_camp2_v": avg("pre_camp2_vital", skip_neg=True),
            "pre_camp3_v": avg("pre_camp3_vital", skip_neg=True),
            "friend_used": avg("friend_used"),
        }
    return result


def fmt_num(v: float, digits: int = 1) -> str:
    if v != v:
        return "-"
    return f"{v:.{digits}f}"


def main() -> None:
    ap = argparse.ArgumentParser(description="Part A 离线分歧/残差/守门/分位聚合分析")
    ap.add_argument("dirs", nargs="+", type=Path, help="bench diverge 输出目录列表")
    ap.add_argument("--distilled", type=Path, default=Path("data/distilled_darc.toml"))
    ap.add_argument("--min-delta", type=float, default=150.0)
    ap.add_argument("--min-z", type=float, default=2.0)
    ap.add_argument("--top", type=int, default=15)
    ap.add_argument("--out", type=Path, default=None)
    args = ap.parse_args()

    decisions, summaries = load_dirs(args.dirs)
    lines: list[str] = []
    decks = sorted({r["deck_tag"] for r in decisions})
    lines.append("# Phase 1（Part A）启发式短板综合诊断报告\n")
    lines.append(f"- 样本目录：`{', '.join(str(d) for d in args.dirs)}`")
    lines.append(f"- 卡组覆盖：`{', '.join(decks)}`；总局数：`{len(summaries)}`；总决策点：`{len(decisions)}`")
    lines.append(f"- 显著分歧门槛：`ΔQ >= {args.min_delta:.0f}` 且 `ΔQ >= {args.min_z:.1f} * paired_se`\n")

    for mode, title in [("plain", "纯手写（--no-distilled）vs 搜索"), ("distilled", "生产手写（含蒸馏）vs 搜索")]:
        meta, ranked_coarse = analyze_divergence(decisions, mode, args.min_delta, args.min_z, coarse=True)
        _, ranked_fine = analyze_divergence(decisions, mode, args.min_delta, args.min_z, coarse=False)
        lines.append(f"## 管线 1：{title}\n")
        lines.append(
            f"- 分歧率：{meta['diverged']}/{meta['total']} ({100.0 * meta['diverged'] / max(meta['total'], 1):.1f}%)；"
            f"显著分歧：{meta['sig']} ({100.0 * meta['sig'] / max(meta['total'], 1):.1f}%)；"
            f"全决策均遗憾：`{meta['mean_dq_all']:.1f}`；显著总遗憾：`{meta['sig_dq_total']:.0f}`\n"
        )
        lines.append("### Top 粗粒度动作组遗憾桶（按 `count × mean_regret` 降序）\n")
        lines.append("| # | 阶段 | 守门 | 搜索选 | 手写选 | 状态桶 | 次数 | 均ΔQ | 均ΔOff | 总遗憾 |")
        lines.append("|---:|---|---|---|---|---|---:|---:|---:|---:|")
        for idx, (tot, cnt, mdq, moff, key) in enumerate(ranked_coarse[:args.top], 1):
            st, gr, sg, hg, sb = key
            lines.append(f"| {idx} | {st} | {gr} | {sg} | {hg} | {sb} | {cnt} | {mdq:.0f} | {moff:.0f} | {tot:.0f} |")
        lines.append("")
        lines.append("### Top 10 细粒度动作遗憾桶\n")
        lines.append("| # | 阶段 | 守门 | 搜索选 | 手写选 | 状态桶 | 次数 | 均ΔQ | 总遗憾 |")
        lines.append("|---:|---|---|---|---|---|---:|---:|---:|")
        for idx, (tot, cnt, mdq, _, key) in enumerate(ranked_fine[:10], 1):
            st, gr, sg, hg, sb = key
            lines.append(f"| {idx} | {st} | {gr} | {sg} | {hg} | {sb} | {cnt} | {mdq:.0f} | {tot:.0f} |")
        lines.append("")

        gr_rows = analyze_guardrails(decisions, mode, args.min_delta, args.min_z)
        lines.append(f"### 管线 3 预览：守门链触发与显著分歧（{mode}）\n")
        lines.append("| 守门 | 触发数 | 分歧数 | 显著分歧数 | 显著率 | 显著均ΔQ | 显著总遗憾 | 主导分歧(手写->搜索) |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---|")
        for g in gr_rows:
            rate = 100.0 * g["sig_n"] / max(g["n"], 1)
            lines.append(
                f"| `{g['guardrail']}` | {g['n']} | {g['div_n']} | {g['sig_n']} | {rate:.1f}% | "
                f"{g['mean_sig']:.0f} | {g['sig_tot']:.0f} | {g['top_pairs']} |"
            )
        lines.append("")

    dist_items = analyze_distilled(args.distilled)
    if dist_items:
        lines.append("## 管线 2：当前 `distilled.toml` Top-15 极端残差权重\n")
        lines.append("| # | 权重项 | 数值 |")
        lines.append("|---:|---|---:|")
        for idx, (_, name, val) in enumerate(dist_items[:15], 1):
            lines.append(f"| {idx} | `{name}` | `{val:+.2f}` |")
        lines.append("")

    tails = analyze_tails(summaries)
    if tails:
        lines.append("## 管线 4：高分尾（Top 10%）vs 中位（40–60%）vs 低分尾（Bottom 10%）终局归因\n")
        lines.append(
            "| 分组 | 局数 | 均分 | PT | 触顶维数 | 近满体回合 | 估算溢出体 | T23达标 | T47达标 | T67达标 | 合宿1前体 | 合宿2前体 | 合宿3前体 | 友人段 |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
        for label in ["Top 10%", "Mid 40-60%", "Bottom 10%", "All"]:
            t = tails[label]
            lines.append(
                f"| {label} | {int(t['n'])} | {fmt_num(t['score'], 0)} | {fmt_num(t['pt'], 0)} | "
                f"{fmt_num(t['stat_cap_hits'], 2)} | {fmt_num(t['vital_near_cap'], 1)} | {fmt_num(t['vital_waste_est'], 1)} | "
                f"T{fmt_num(t['cp23_reach'], 1)} | T{fmt_num(t['cp47_reach'], 1)} | T{fmt_num(t['cp67_reach'], 1)} | "
                f"{fmt_num(t['pre_camp1_v'], 1)} | {fmt_num(t['pre_camp2_v'], 1)} | {fmt_num(t['pre_camp3_v'], 1)} | "
                f"{fmt_num(t['friend_used'], 2)} |"
            )
        lines.append("")

    report = "\n".join(lines)
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(report, encoding="utf-8")
        print(f"Wrote {args.out} ({len(report)} chars)")
    else:
        print(report)


if __name__ == "__main__":
    main()
