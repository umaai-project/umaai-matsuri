#!/usr/bin/env python3
"""合并本地与 Colab 的 `bench luck --per-turn` 输出并执行独立逐局零漂移门禁与离线 P90 回放校准分析。

用法：
    python scripts/merge_luck.py logs/verify/luck_local.csv logs/verify/luck_colab.csv \\
        --deck default --json logs/verify/luck_default.json --md logs/verify/luck_default.md
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import statistics
import sys

# 与 scripts/merge_verify.py 一致的双侧 95% Student-t 临界值查表
_T_CRIT_95 = {
    1: 12.706, 2: 4.303, 3: 3.182, 4: 2.776, 5: 2.571,
    6: 2.447, 7: 2.365, 8: 2.306, 9: 2.262, 10: 2.228,
    11: 2.201, 12: 2.179, 13: 2.160, 14: 2.145, 15: 2.131,
    16: 2.120, 17: 2.110, 18: 2.101, 19: 2.093, 20: 2.086,
    25: 2.060, 30: 2.042, 40: 2.021, 50: 2.009, 60: 2.000,
    80: 1.990, 100: 1.984, 120: 1.980,
}

DEFAULT_T_COLS = [
    "tag", "seed", "turn", "surface", "expected", "stdev", "candidates",
    "baseline", "selected", "hand", "best", "pure_luck_total",
    "pure_luck_delta", "skill_total", "luck_z", "p90_prob", "sigma_rem",
    "quit_status",
]

Z_P90 = 1.2815515655446004
DEFAULT_DARC_Z_CUT = 0.20


def _parse_bool(value: str) -> bool:
    """将 `0`/`1`/`true`/`false`（大小写不敏感）解析为布尔值。"""
    v = value.strip().lower()
    if v in ("1", "true"):
        return True
    if v in ("0", "false"):
        return False
    raise ValueError(f"无法解析布尔字段：{value!r}")


def normal_survival(z: float) -> float:
    """标准正态分布生存函数 1 - Phi(z) = erfc(z / sqrt(2)) / 2。"""
    return 0.5 * math.erfc(z / math.sqrt(2.0))


def t_critical_95(df: int) -> float:
    """返回自由度 `df` 对应的双侧 95% t 临界值。"""
    if df <= 0:
        return 1.96
    if df in _T_CRIT_95:
        return _T_CRIT_95[df]
    if df > 120:
        return 1.96
    keys = sorted(_T_CRIT_95)
    for lo, hi in zip(keys, keys[1:]):
        if lo < df < hi:
            frac = (df - lo) / (hi - lo)
            return _T_CRIT_95[lo] + frac * (_T_CRIT_95[hi] - _T_CRIT_95[lo])
    return 1.96


def quantile_linear(values: list[float], q: float) -> float:
    """线性插值分位数（q in [0, 1]）。"""
    if not values:
        return 0.0
    xs = sorted(values)
    if len(xs) == 1:
        return xs[0]
    pos = q * (len(xs) - 1)
    lo = int(math.floor(pos))
    hi = min(lo + 1, len(xs) - 1)
    frac = pos - lo
    return xs[lo] + frac * (xs[hi] - xs[lo])


def parse_luck_file(path: Path) -> tuple[list[dict], list[dict]]:
    """解析单份 `bench luck --per-turn` 输出，返回 `(game_rows, turn_rows)`。"""
    game_cols: list[str] | None = None
    t_cols: list[str] = list(DEFAULT_T_COLS)
    game_rows: list[dict] = []
    turn_rows: list[dict] = []

    with path.open(encoding="utf-8-sig") as fh:
        for raw in fh:
            line = raw.strip()
            if not line:
                continue
            if line.startswith("# per-turn "):
                header = line[len("# per-turn "):].strip()
                parts = [p.strip() for p in header.split(",")]
                if parts and parts[0] == "T":
                    t_cols = ["tag", *parts[1:]]
                continue
            if line.startswith("#"):
                continue
            if line.startswith("seed,"):
                game_cols = [p.strip() for p in line.split(",")]
                continue
            if line.startswith("A,"):
                continue
            if line.startswith("T,"):
                parts = [p.strip() for p in line.split(",")]
                if len(parts) != len(t_cols):
                    raise ValueError(
                        f"{path}: T 行列数不匹配（期望 {len(t_cols)}，实得 {len(parts)}）：{line}"
                    )
                rec = dict(zip(t_cols, parts))
                row = {
                    "seed": int(rec["seed"]),
                    "turn": int(rec["turn"]),
                    "surface": rec.get("surface", "train"),
                    "stdev": float(rec["stdev"]),
                    "pure_luck_total": float(rec["pure_luck_total"]),
                    "pure_luck_delta": float(rec["pure_luck_delta"]),
                    "skill_total": float(rec["skill_total"]),
                    "luck_z": float(rec["luck_z"]),
                    "p90_prob": float(rec["p90_prob"]),
                    "sigma_rem": float(rec["sigma_rem"]),
                    "quit_status": rec["quit_status"],
                }
                if "darc_lambda" in rec:
                    row["darc_lambda"] = float(rec["darc_lambda"])
                if "darc_gate_safe" in rec:
                    row["darc_gate_safe"] = _parse_bool(rec["darc_gate_safe"])
                if "darc_flipped" in rec:
                    row["darc_flipped"] = _parse_bool(rec["darc_flipped"])
                turn_rows.append(row)
                continue

            if game_cols is None:
                raise ValueError(f"{path}: 在遇到 `seed,...` 表头前出现数据行：{line}")
            parts = [p.strip() for p in line.split(",")]
            if len(parts) != len(game_cols):
                raise ValueError(
                    f"{path}: 整局行列数不匹配（期望 {len(game_cols)}，实得 {len(parts)}）：{line}"
                )
            rec = dict(zip(game_cols, parts))
            first_turn = int(rec["first_turn"]) if "first_turn" in rec else 0
            last_turn = int(rec["last_turn"]) if "last_turn" in rec else 76
            game_rows.append({
                "seed": int(rec["seed"]),
                "first_turn": first_turn,
                "last_turn": last_turn,
                "turn_span": max(1, last_turn - first_turn),
                "score": int(rec["score"]),
                "pt": int(rec["pt"]),
                "decisions": int(rec["decisions"]),
                "pure_luck_total": float(rec["pure_luck_total"]) if "pure_luck_total" in rec else 0.0,
                "skill_total": float(rec["skill_total"]) if "skill_total" in rec else 0.0,
                "luck_z": float(rec["luck_z"]) if "luck_z" in rec else 0.0,
                "p90_prob": float(rec["p90_prob"]) if "p90_prob" in rec else 1.0,
                "quit_status": rec.get("quit_status", "ok"),
                "source": str(path),
            })
    return game_rows, turn_rows


def replay_p90_modes(
    all_games: list[dict],
    train_turns_by_seed: dict[int, list[dict]],
    prior_variance_shrink: float = 0.70,
    guard_turn: int = 12,
    confirm_turns: int = 2,
    restart_overhead_turns: float = 12.0,
    optimal_yield_lambda: float = 0.12,
) -> dict[str, dict]:
    """在零幽灵遗憾（regret=0）口径下，离线回放 conservative / balanced / time_optimal 三档 P90 重开表现。"""
    scores = [float(g["score"]) for g in all_games]
    if not scores:
        return {}
    emp_p90 = quantile_linear(scores, 0.90)
    top10_seeds = {g["seed"] for g in all_games if float(g["score"]) >= emp_p90}

    def threshold_of(mode: str, turn: int) -> float:
        if mode == "conservative":
            return 0.01
        if mode == "balanced":
            return 0.02
        return min(0.08, optimal_yield_lambda * max(1.0, 78.0 - turn) / (78.0 + restart_overhead_turns))

    gamma0 = prior_variance_shrink
    beta = gamma0 * gamma0
    unexp = math.sqrt(max(0.0, 1.0 - gamma0 * gamma0))
    baseline_turns = len(all_games) * (77.0 + restart_overhead_turns)
    baseline_yield = (len(top10_seeds) / baseline_turns * 1000.0) if baseline_turns > 0.0 else 0.0

    out: dict[str, dict] = {}
    for mode in ("conservative", "balanced", "time_optimal"):
        quit_turns: list[int] = []
        non_p90_saved: list[int] = []
        false_quit_top10 = 0
        kept_top10 = 0
        total_turns_played = 0.0
        cal_1_3_total = 0
        cal_1_3_hits = 0
        for g in all_games:
            seed = g["seed"]
            seq = train_turns_by_seed.get(seed, [])
            if not seq:
                continue
            init_sd = next((r["stdev"] for r in seq if r["stdev"] > 0.0), 0.0)
            sigma_final = gamma0 * init_sd
            streak = 0
            quit_turn: int | None = None
            for r in seq:
                turn = r["turn"]
                rem_frac = max(0, 77 - turn) / 77.0
                gamma_t = 1.0 - (1.0 - gamma0) * rem_frac
                sigma_rem = (
                    gamma_t * r["stdev"]
                    if r["stdev"] > 0.0
                    else sigma_final * math.sqrt(max(1, 77 - turn) / 77.0)
                )
                unexp_sd = unexp * sigma_final * math.sqrt(min(1.0, max(0.0, turn / 77.0)))
                sigma_eff = max(1.0, math.hypot(sigma_rem, unexp_sd))
                delta = Z_P90 * sigma_final - beta * r["pure_luck_total"]
                prob = normal_survival(delta / sigma_eff)
                if turn >= guard_turn and 0.01 <= prob <= 0.03:
                    cal_1_3_total += 1
                    if seed in top10_seeds:
                        cal_1_3_hits += 1
                if turn < guard_turn:
                    streak = 0
                    continue
                if prob < threshold_of(mode, turn):
                    streak += 1
                    if streak >= confirm_turns:
                        quit_turn = turn
                        break
                else:
                    streak = 0
            if quit_turn is not None:
                quit_turns.append(quit_turn)
                total_turns_played += float(quit_turn) + restart_overhead_turns
                if seed in top10_seeds:
                    false_quit_top10 += 1
                else:
                    non_p90_saved.append(max(0, 77 - quit_turn))
            else:
                total_turns_played += 77.0 + restart_overhead_turns
                if seed in top10_seeds:
                    kept_top10 += 1
                else:
                    non_p90_saved.append(0)

        turns_saved_per_quit = [max(0, 77 - t) for t in quit_turns]
        mode_yield = (kept_top10 / total_turns_played * 1000.0) if total_turns_played > 0.0 else 0.0
        yield_gain_pct = ((mode_yield - baseline_yield) / baseline_yield * 100.0) if baseline_yield > 0.0 else 0.0
        out[mode] = {
            "games": len(all_games),
            "quit_count": len(quit_turns),
            "quit_rate": len(quit_turns) / len(all_games),
            "top10_count": len(top10_seeds),
            "top10_false_quit": false_quit_top10,
            "top10_false_quit_rate": false_quit_top10 / len(top10_seeds) if top10_seeds else 0.0,
            "median_quit_turn": statistics.median(quit_turns) if quit_turns else None,
            "avg_turns_saved_on_quit": statistics.mean(turns_saved_per_quit) if turns_saved_per_quit else 0.0,
            "avg_turns_saved_non_p90": statistics.mean(non_p90_saved) if non_p90_saved else 0.0,
            "avg_turns_saved_overall": sum(turns_saved_per_quit) / len(all_games),
            "p90_yield_per_1000_turns": mode_yield,
            "baseline_p90_yield_per_1000_turns": baseline_yield,
            "yield_gain_pct": yield_gain_pct,
            "cal_1_3_hits": cal_1_3_hits,
            "cal_1_3_total": cal_1_3_total,
            "cal_1_3_rate": (cal_1_3_hits / cal_1_3_total) if cal_1_3_total > 0 else 0.0,
        }
    return out


def compute_darc_summary(
    turn_rows: list[dict],
    deadzone_z_cut: float = DEFAULT_DARC_Z_CUT,
) -> dict | None:
    """汇总逐回合 D-ARC 诊断列（λ 曲线、早盘 λ、门控关闭率、翻转率与死区零偏离检验）。"""
    darc_rows = [
        r
        for r in turn_rows
        if "darc_lambda" in r or "darc_gate_safe" in r or "darc_flipped" in r
    ]
    if not darc_rows:
        return None

    turns_count = len(darc_rows)
    lambdas = [float(r.get("darc_lambda", 0.0)) for r in darc_rows]
    early_lambdas = [
        float(r.get("darc_lambda", 0.0))
        for r in darc_rows
        if 3 <= r["turn"] <= 15
    ]
    gate_closed_count = sum(1 for r in darc_rows if not r.get("darc_gate_safe", True))
    flip_count = sum(1 for r in darc_rows if r.get("darc_flipped", False))
    deadzone_flips = sum(
        1
        for r in darc_rows
        if r["luck_z"] <= deadzone_z_cut and r.get("darc_flipped", False)
    )

    train_by_turn: dict[int, list[dict]] = defaultdict(list)
    for r in darc_rows:
        if r.get("surface") == "train":
            train_by_turn[r["turn"]].append(r)

    lambda_by_turn: dict[str, dict] = {}
    for turn in sorted(train_by_turn):
        rows_t = train_by_turn[turn]
        n_t = len(rows_t)
        lambda_by_turn[str(turn)] = {
            "n": n_t,
            "mean_lambda": statistics.mean(float(r.get("darc_lambda", 0.0)) for r in rows_t),
            "flip_rate": sum(1 for r in rows_t if r.get("darc_flipped", False)) / n_t,
            "gate_closed_rate": sum(1 for r in rows_t if not r.get("darc_gate_safe", True)) / n_t,
        }

    return {
        "turns_count": turns_count,
        "mean_lambda": statistics.mean(lambdas),
        "max_lambda": max(lambdas),
        "early_t3_t15_mean_lambda": statistics.mean(early_lambdas) if early_lambdas else 0.0,
        "early_t3_t15_max_lambda": max(early_lambdas) if early_lambdas else 0.0,
        "gate_closed_rate": gate_closed_count / turns_count,
        "flip_rate": flip_count / turns_count,
        "deadzone_z_cut": deadzone_z_cut,
        "deadzone_flips": deadzone_flips,
        "deadzone_zero_deviation_ok": deadzone_flips == 0,
        "lambda_by_turn": lambda_by_turn,
    }


def merge_and_analyze_luck(paths: list[Path], deck: str = "default") -> dict:
    """合并多份 `bench luck` 输出，拒绝重复种子，基于独立逐局统计计算零漂移门禁与离线 P90 回放。"""
    if not paths:
        raise ValueError("至少需要一个输入 CSV 文件")

    seen_seeds: dict[int, str] = {}
    all_games: list[dict] = []
    all_turns: list[dict] = []

    for path in paths:
        g_rows, t_rows = parse_luck_file(path)
        for g in g_rows:
            seed = g["seed"]
            if seed in seen_seeds:
                raise ValueError(
                    f"检测到重复种子 seed={seed}（已在 {seen_seeds[seed]} 出现，又见于 {path}）"
                )
            seen_seeds[seed] = str(path)
            all_games.append(g)
        all_turns.extend(t_rows)

    valid_seeds = set(seen_seeds.keys())
    valid_turns: list[dict] = []
    by_turn: dict[int, list[float]] = defaultdict(list)
    train_turns_by_seed: dict[int, list[dict]] = defaultdict(list)
    ever_quit_seeds: set[int] = set()
    ever_warn_seeds: set[int] = set()
    for row in all_turns:
        if row["seed"] not in valid_seeds:
            continue
        valid_turns.append(row)
        if row["surface"] == "train":
            by_turn[row["turn"]].append(row["pure_luck_total"])
            train_turns_by_seed[row["seed"]].append(row)
        if row["quit_status"] == "quit":
            ever_quit_seeds.add(row["seed"])
        elif row["quit_status"] == "warn":
            ever_warn_seeds.add(row["seed"])

    for seq in train_turns_by_seed.values():
        seq.sort(key=lambda r: r["turn"])

    # 1. 独立逐局零漂移检验（每局一条独立观测，无自相关低估 SE）
    final_lucks = [float(g["pure_luck_total"]) for g in all_games]
    game_slopes = [float(g["pure_luck_total"]) / float(g["turn_span"]) for g in all_games]
    n_games = len(all_games)
    final_luck_mean = statistics.mean(final_lucks) if n_games >= 1 else 0.0
    final_luck_sd = statistics.stdev(final_lucks) if n_games >= 2 else 0.0
    final_luck_se = final_luck_sd / math.sqrt(n_games) if n_games >= 2 else 0.0
    final_luck_t = final_luck_mean / final_luck_se if final_luck_se > 0.0 else 0.0

    slope_mean = statistics.mean(game_slopes) if n_games >= 1 else 0.0
    slope_se = statistics.stdev(game_slopes) / math.sqrt(n_games) if n_games >= 2 else 0.0
    t_crit = t_critical_95(n_games - 1) if n_games >= 2 else 1.96
    ci_lo = slope_mean - t_crit * slope_se
    ci_hi = slope_mean + t_crit * slope_se
    slope_ci_contains_zero = (ci_lo <= 0.0 <= ci_hi) if n_games >= 2 else False

    # 2. 逐回合诊断指标（within 2*SE）
    turn_stats: dict[str, dict] = {}
    max_abs_mean = 0.0
    max_abs_z = 0.0
    worst_turn: int | None = None
    exceed_2se_count = 0
    for turn in sorted(by_turn):
        vals = by_turn[turn]
        if len(vals) < 2:
            continue
        mean = statistics.mean(vals)
        sd = statistics.stdev(vals)
        se = sd / math.sqrt(len(vals))
        abs_z = abs(mean) / se if se > 0.0 else 0.0
        within_2se = abs_z <= 2.0
        if not within_2se:
            exceed_2se_count += 1
        if abs(mean) > max_abs_mean:
            max_abs_mean = abs(mean)
        if abs_z > max_abs_z:
            max_abs_z = abs_z
            worst_turn = turn
        turn_stats[str(turn)] = {
            "n": len(vals),
            "mean": mean,
            "sd": sd,
            "se": se,
            "abs_z": abs_z,
            "within_2se": within_2se,
        }

    turns_analyzed = len(turn_stats)
    within_2se_rate = (
        (turns_analyzed - exceed_2se_count) / turns_analyzed if turns_analyzed > 0 else 0.0
    )
    verdict = "PASS" if (n_games >= 2 and slope_ci_contains_zero and abs(final_luck_t) <= 2.0) else "FAIL"

    # 3. P90 校准摘要 + 零遗憾三档离线回放
    scores = [float(g["score"]) for g in all_games]
    p90_calibration: dict | None = None
    p90_replay: dict[str, dict] = {}
    if scores:
        emp_p90 = quantile_linear(scores, 0.90)
        top10 = [g for g in all_games if float(g["score"]) >= emp_p90]
        rest = [g for g in all_games if float(g["score"]) < emp_p90]
        false_quit_top10 = sum(1 for g in top10 if g["seed"] in ever_quit_seeds)
        p90_calibration = {
            "games": len(all_games),
            "mean_score": statistics.mean(scores),
            "empirical_p90": emp_p90,
            "actual_top10_count": len(top10),
            "ever_quit_count": len(ever_quit_seeds),
            "ever_warn_count": len(ever_warn_seeds),
            "false_quit_on_top10": false_quit_top10,
            "false_quit_rate": false_quit_top10 / len(top10) if top10 else 0.0,
            "mean_final_p90_prob_top10": statistics.mean(g["p90_prob"] for g in top10) if top10 else 0.0,
            "mean_final_p90_prob_rest": statistics.mean(g["p90_prob"] for g in rest) if rest else 0.0,
        }
        p90_replay = replay_p90_modes(all_games, train_turns_by_seed)

    darc_summary = compute_darc_summary(valid_turns)

    return {
        "deck": deck,
        "files": [str(p) for p in paths],
        "games_count": n_games,
        "turns_analyzed": turns_analyzed,
        "final_luck_mean": final_luck_mean,
        "final_luck_se": final_luck_se,
        "final_luck_t": final_luck_t,
        "per_game_slope": slope_mean,
        "per_game_slope_se": slope_se,
        "per_game_slope_ci95": [ci_lo, ci_hi],
        "slope_ci_contains_zero": slope_ci_contains_zero,
        "max_abs_mean": max_abs_mean,
        "max_abs_z": max_abs_z,
        "worst_turn": worst_turn,
        "exceed_2se_count": exceed_2se_count,
        "within_2se_rate": within_2se_rate,
        "verdict": verdict,
        "p90_calibration": p90_calibration,
        "p90_replay": p90_replay,
        "darc_summary": darc_summary,
        "per_turn": turn_stats,
    }


def format_markdown(report: dict) -> str:
    """将独立逐局零漂移与离线 P90 回放报告格式化为简洁 Markdown 摘要。"""
    ci_lo, ci_hi = report["per_game_slope_ci95"]
    lines = [
        f"# Zero-Drift Luck & P90 Report (`{report['deck']}`)",
        "",
        "| Deck | Games | Mean Final `L_pure` (±SE, t) | Per-Game Slope (pts/turn) | 95% t-CI | Max |Mean| | Max |Z| (Worst) | Within 2*SE | Verdict |",
        "|---|---:|---|---:|---|---:|---|---:|---|",
        f"| `{report['deck']}` | {report['games_count']} | "
        f"{report['final_luck_mean']:+.1f} ± {report['final_luck_se']:.1f} (t={report['final_luck_t']:+.2f}) | "
        f"{report['per_game_slope']:+.3f} | [{ci_lo:+.3f}, {ci_hi:+.3f}] | "
        f"{report['max_abs_mean']:.1f} | {report['max_abs_z']:.2f} (T{report['worst_turn']}) | "
        f"{report['within_2se_rate'] * 100:.1f}% | **{report['verdict']}** |",
    ]
    cal = report.get("p90_calibration")
    if cal is not None:
        lines += [
            "",
            "## P90 Calibration (Recorded)",
            f"- Mean Score: `{cal['mean_score']:.1f}`, Empirical P90: `{cal['empirical_p90']:.1f}` (Top-10% runs: `{cal['actual_top10_count']}`)",
            f"- Ever Quit: `{cal['ever_quit_count']}`, Ever Warn: `{cal['ever_warn_count']}`, "
            f"False Quit on Top-10%: `{cal['false_quit_on_top10']}` (`{cal['false_quit_rate'] * 100:.1f}%`)",
        ]
    replay = report.get("p90_replay") or {}
    if replay:
        lines += [
            "",
            "## Offline P90 Replay (Zero Phantom Regret, MMSE Scale-Aligned, guard=12, confirm=2)",
            "| Mode | Quits | Quit Rate | Top-10% False Quit | Median Quit Turn | Saved (Non-P90) | P90 Yield / 1k Turns (vs Base) | Cal `[1%,3%]` |",
            "|---|---:|---:|---|---:|---:|---|---|",
        ]
        for mode in ("conservative", "balanced", "time_optimal"):
            m = replay[mode]
            med = f"T{m['median_quit_turn']:.0f}" if m["median_quit_turn"] is not None else "-"
            lines.append(
                f"| `{mode}` | {m['quit_count']}/{m['games']} | {m['quit_rate'] * 100:.1f}% | "
                f"{m['top10_false_quit']}/{m['top10_count']} ({m['top10_false_quit_rate'] * 100:.1f}%) | "
                f"{med} | {m['avg_turns_saved_non_p90']:.1f} | "
                f"{m['p90_yield_per_1000_turns']:.2f} vs {m['baseline_p90_yield_per_1000_turns']:.2f} ({m['yield_gain_pct']:+.1f}%) | "
                f"{m['cal_1_3_hits']}/{m['cal_1_3_total']} ({m['cal_1_3_rate'] * 100:.1f}%) |"
            )
    darc = report.get("darc_summary")
    if darc:
        dz_status = "PASS" if darc["deadzone_zero_deviation_ok"] else "FAIL"
        lines += [
            "",
            "## D-ARC Diagnostics",
            f"- Turns: `{darc['turns_count']}`, Mean λ: `{darc['mean_lambda']:.4f}`, Max λ: `{darc['max_lambda']:.4f}`",
            f"- Early T3–T15 Mean λ: `{darc['early_t3_t15_mean_lambda']:.4f}`, Max λ: `{darc['early_t3_t15_max_lambda']:.4f}`",
            f"- Gate Closed Rate: `{darc['gate_closed_rate'] * 100:.1f}%`, Flip Rate: `{darc['flip_rate'] * 100:.1f}%`",
            f"- Deadzone (`luck_z <= {darc['deadzone_z_cut']:.2f}`) Flips: `{darc['deadzone_flips']}` (**{dz_status}**)",
        ]
    return "\n".join(lines) + "\n"


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("inputs", nargs="+", type=Path, help="输入 `bench luck --per-turn` CSV 文件（1 个或多个）")
    p.add_argument("--deck", default="default", help="卡组标签（默认 default）")
    p.add_argument("--json", type=Path, default=None, help="输出 JSON 路径")
    p.add_argument("--md", type=Path, default=None, help="输出 Markdown 路径")
    return p


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    try:
        report = merge_and_analyze_luck(args.inputs, deck=args.deck)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    md = format_markdown(report)
    if args.json is not None:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    if args.md is not None:
        args.md.parent.mkdir(parents=True, exist_ok=True)
        args.md.write_text(md, encoding="utf-8")
    print(md, end="")


if __name__ == "__main__":
    main()
