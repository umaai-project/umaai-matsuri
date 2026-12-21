#!/usr/bin/env python3
"""CRN paired statistical analysis for Apex Reference (`bench game`) experiments.

Zero third-party dependencies (Python standard library only).

Usage:
    python scripts/analyze_apex_ref.py \\
        --dir benchmark/_local/apex_ref/results \\
        --arms baseline,p0,apex \\
        --decks default,stamina_build,wisdom_build,stamina_shadow,wisdom_shadow \\
        --baseline baseline \\
        --out benchmark/_local/apex_ref/report.md \\
        [--json-out benchmark/_local/apex_ref/report.json] \\
        [--bon-k 20] [--bootstrap 4000] [--seed 42]

Self-test:
    python scripts/analyze_apex_ref.py --self-test
"""

from __future__ import annotations

import argparse
from contextlib import redirect_stdout
import csv
from dataclasses import dataclass
import io
import itertools
import json
import math
from operator import itemgetter, mul
from pathlib import Path
import random
import re
import statistics
import sys
import tempfile
import unittest
from typing import Any, Sequence

EARLY_END_TURN_THRESHOLD = 77
DEFAULT_ARMS = "baseline,p0,apex"
DEFAULT_DECKS = "default,stamina_build,wisdom_build,stamina_shadow,wisdom_shadow"
DEFAULT_SHADOW_DECKS = "stamina_shadow,wisdom_shadow"
QUANTILE_POINTS: tuple[tuple[str, float], ...] = (
    ("p50", 0.50),
    ("p90", 0.90),
    ("p95", 0.95),
    ("p99", 0.99),
)
PRIMARY_METRICS: tuple[str, ...] = ("bon", "p90", "p95", "p99")
UCVAR_ALPHA = 0.10
Z_CRIT_95 = 1.959963984540054

# Two-sided 95% Student's t critical values (df = 1..30)
_T_CRIT_95: dict[int, float] = {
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

_RE_FLOAT = r"[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?"
_RE_ESS = re.compile(rf"\bESS\s*=\s*({_RE_FLOAT})")
_RE_SURFACE_ROLLOUTS = re.compile(
    rf"\b(train|advice|fusion|event)=({_RE_FLOAT})\(({_RE_FLOAT})c\)"
)


@dataclass(frozen=True)
class GameRow:
    """Single game outcome row from `bench game` stdout."""

    seed: int
    score: int
    pt: int
    turn: int
    elapsed_us: int | None = None
    rollouts: float | None = None


@dataclass(frozen=True)
class ArmDeckRun:
    """Parsed `bench game` run for one `(arm, deck)` pair."""

    arm: str
    deck: str
    path: Path
    err_path: Path | None
    rows_by_seed: dict[int, GameRow]
    header_meta: dict[str, Any]
    mean_ms: float | None
    total_s: float | None
    rollouts_per_game: float | None
    rollout_breakdown: dict[str, dict[str, float]]
    early_end_seeds: tuple[int, ...]
    ess_values: tuple[float, ...]

    @property
    def games_count(self) -> int:
        return len(self.rows_by_seed)

    @property
    def early_end_count(self) -> int:
        return len(self.early_end_seeds)

    @property
    def zero_restart_ok(self) -> bool:
        return self.early_end_count == 0


def read_text_auto_encoding(path: Path) -> str:
    """Read text supporting UTF-8, UTF-8 BOM, and PowerShell UTF-16 BOM files."""
    raw = path.read_bytes()
    if raw.startswith((b"\xff\xfe", b"\xfe\xff")):
        return raw.decode("utf-16")
    if raw.startswith(b"\xef\xbb\xbf"):
        return raw.decode("utf-8-sig")
    return raw.decode("utf-8")


def parse_ess_file(err_path: Path) -> tuple[float, ...]:
    """Parse finite `ESS=<val>` diagnostics from an optional `.err.txt` file."""
    if not err_path.exists():
        return ()
    text = read_text_auto_encoding(err_path)
    vals: list[float] = []
    for match in _RE_ESS.finditer(text):
        v = float(match.group(1))
        if math.isfinite(v):
            vals.append(v)
    return tuple(vals)


def summarize_ess(values: Sequence[float]) -> dict[str, Any] | None:
    """Summarize parsed ESS values (count, min, p10, median, mean, max)."""
    if not values:
        return None
    s = sorted(values)
    return {
        "count": len(s),
        "min": float(s[0]),
        "p10": quantile_sorted(s, 0.10),
        "median": quantile_sorted(s, 0.50),
        "mean": float(math.fsum(s) / len(s)),
        "max": float(s[-1]),
    }


def _match_int(text: str, key: str) -> int | None:
    m = re.search(rf"\b{re.escape(key)}=(\d+)\b", text)
    return int(m.group(1)) if m else None


def _match_float(text: str, key: str) -> float | None:
    m = re.search(rf"\b{re.escape(key)}=({_RE_FLOAT})", text)
    return float(m.group(1)) if m else None


def _match_word(text: str, key: str) -> str | None:
    m = re.search(rf"\b{re.escape(key)}=(\S+)", text)
    return m.group(1) if m else None


def parse_bench_game_file(
    path: Path,
    arm: str,
    deck: str,
    err_path: Path | None = None,
) -> ArmDeckRun:
    """Strictly parse a `bench game` output file (`<arm>_<deck>.txt`)."""
    if not path.exists():
        raise FileNotFoundError(f"Missing bench game output file for ({arm}, {deck}): {path}")

    text = read_text_auto_encoding(path)
    header_meta: dict[str, Any] = {}
    mean_ms: float | None = None
    total_s: float | None = None
    rollouts_per_game: float | None = None
    rollout_breakdown: dict[str, dict[str, float]] = {}
    csv_lines: list[tuple[int, str]] = []

    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("#"):
            if "search_n=" in line and "games=" in line:
                for key in ("search_n", "games", "seed", "uma", "shield"):
                    iv = _match_int(line, key)
                    if iv is not None:
                        header_meta[key] = iv
                qie = _match_word(line, "qie")
                if qie is not None:
                    header_meta["qie"] = qie
            if "mean_ms=" in line:
                mean_ms = _match_float(line, "mean_ms")
                total_s = _match_float(line, "total_s")
                score_mean = _match_float(line, "score_mean")
                pt_mean = _match_float(line, "pt_mean")
                if score_mean is not None:
                    header_meta["footer_score_mean"] = score_mean
                if pt_mean is not None:
                    header_meta["footer_pt_mean"] = pt_mean
            if "rollouts_per_game=" in line:
                rollouts_per_game = _match_float(line, "rollouts_per_game")
                for m in _RE_SURFACE_ROLLOUTS.finditer(line):
                    rollout_breakdown[m.group(1)] = {
                        "rollouts": float(m.group(2)),
                        "calls": float(m.group(3)),
                    }
            continue
        csv_lines.append((lineno, line))

    if not csv_lines:
        raise ValueError(f"{path}: no CSV header or game rows found")

    header_lineno, header_line = csv_lines[0]
    fieldnames = [col.strip() for col in next(csv.reader([header_line]))]
    required_cols = ("seed", "score", "pt", "turn")
    missing_cols = [c for c in required_cols if c not in fieldnames]
    if missing_cols:
        raise ValueError(
            f"{path}:{header_lineno}: missing required CSV columns {missing_cols}; "
            f"got header {fieldnames}"
        )

    rows_by_seed: dict[int, GameRow] = {}
    for lineno, line in csv_lines[1:]:
        parts = next(csv.reader([line]))
        if len(parts) != len(fieldnames):
            raise ValueError(
                f"{path}:{lineno}: expected {len(fieldnames)} CSV columns, got {len(parts)}: {line!r}"
            )
        rec = dict(zip(fieldnames, (p.strip() for p in parts)))
        try:
            seed = int(rec["seed"])
            score = int(rec["score"])
            pt = int(rec["pt"])
            turn = int(rec["turn"])
            elapsed_us = (
                int(rec["elapsed_us"])
                if "elapsed_us" in rec and rec["elapsed_us"] != ""
                else None
            )
            rollouts = (
                float(rec["rollouts"])
                if "rollouts" in rec and rec["rollouts"] != ""
                else None
            )
        except ValueError as exc:
            raise ValueError(f"{path}:{lineno}: malformed numeric value in row {line!r}") from exc

        if seed in rows_by_seed:
            raise ValueError(
                f"{path}:{lineno}: duplicate seed {seed} in ({arm}, {deck})"
            )
        rows_by_seed[seed] = GameRow(
            seed=seed,
            score=score,
            pt=pt,
            turn=turn,
            elapsed_us=elapsed_us,
            rollouts=rollouts,
        )

    if not rows_by_seed:
        raise ValueError(f"{path}: CSV header present but 0 game rows found")

    expected_games = header_meta.get("games")
    if expected_games is not None and len(rows_by_seed) != expected_games:
        raise ValueError(
            f"{path}: header declares games={expected_games}, "
            f"but parsed {len(rows_by_seed)} game rows"
        )

    ordered_rows = [rows_by_seed[s] for s in sorted(rows_by_seed)]
    if mean_ms is None and all(r.elapsed_us is not None for r in ordered_rows):
        mean_ms = math.fsum(r.elapsed_us for r in ordered_rows if r.elapsed_us is not None) / (
            1000.0 * len(ordered_rows)
        )
    if rollouts_per_game is None and all(r.rollouts is not None for r in ordered_rows):
        rollouts_per_game = math.fsum(
            r.rollouts for r in ordered_rows if r.rollouts is not None
        ) / len(ordered_rows)

    early_end_seeds = tuple(
        r.seed for r in ordered_rows if r.turn < EARLY_END_TURN_THRESHOLD
    )
    resolved_err = err_path if (err_path is not None and err_path.exists()) else None
    ess_values = parse_ess_file(resolved_err) if resolved_err is not None else ()

    return ArmDeckRun(
        arm=arm,
        deck=deck,
        path=path,
        err_path=resolved_err,
        rows_by_seed=rows_by_seed,
        header_meta=header_meta,
        mean_ms=mean_ms,
        total_s=total_s,
        rollouts_per_game=rollouts_per_game,
        rollout_breakdown=rollout_breakdown,
        early_end_seeds=early_end_seeds,
        ess_values=ess_values,
    )


def validate_seed_alignment(
    deck: str,
    runs_by_arm: dict[str, ArmDeckRun],
    baseline: str,
) -> list[int]:
    """Verify exact seed alignment across all arms for one deck; return sorted seeds."""
    if baseline not in runs_by_arm:
        raise ValueError(f"Deck {deck!r}: baseline arm {baseline!r} not loaded")
    base_seeds = set(runs_by_arm[baseline].rows_by_seed.keys())
    for arm, run in runs_by_arm.items():
        if arm == baseline:
            continue
        arm_seeds = set(run.rows_by_seed.keys())
        if arm_seeds != base_seeds:
            missing = sorted(base_seeds - arm_seeds)
            extra = sorted(arm_seeds - base_seeds)
            raise ValueError(
                f"Seed mismatch on deck {deck!r} between baseline {baseline!r} "
                f"(n={len(base_seeds)}) and arm {arm!r} (n={len(arm_seeds)}): "
                f"missing={missing[:10]}{'...' if len(missing) > 10 else ''} "
                f"(total {len(missing)}), "
                f"extra={extra[:10]}{'...' if len(extra) > 10 else ''} "
                f"(total {len(extra)})"
            )
    return sorted(base_seeds)


def t_critical_95(df: int) -> float:
    """Return two-sided 95% Student's t critical value for `df >= 1`."""
    if df <= 0:
        return 0.0
    if df in _T_CRIT_95:
        return _T_CRIT_95[df]
    z = Z_CRIT_95
    z3 = z**3
    z5 = z**5
    z7 = z**7
    return (
        z
        + (z3 + z) / (4.0 * df)
        + (5.0 * z5 + 16.0 * z3 + 3.0 * z) / (96.0 * df * df)
        + (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / (384.0 * df * df * df)
    )


def quantile_sorted(sorted_values: Sequence[float], q: float) -> float:
    """Linear-interpolation quantile on a pre-sorted non-empty sequence (numpy method='linear')."""
    n = len(sorted_values)
    if n == 0:
        raise ValueError("Cannot compute quantile of an empty sequence")
    if not (0.0 <= q <= 1.0):
        raise ValueError(f"Quantile q must be in [0, 1], got {q}")
    if n == 1:
        return float(sorted_values[0])
    pos = q * (n - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_values[lo])
    return float(sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * (pos - lo))


def quantile(values: Sequence[float], q: float) -> float:
    """Linear-interpolation quantile matching `numpy.quantile(..., method='linear')`."""
    if not values:
        raise ValueError("Cannot compute quantile of an empty sequence")
    return quantile_sorted(sorted(values), q)


def bon_weights(n: int, k: int) -> tuple[float, ...]:
    """Exact U-statistic weights `w_i = C(i-1, k-1) / C(n, k)` for `i = k..n`.

    Computed via the exact downward ratio recurrence starting from `w_n = k / n`:
        w_{i-1} = w_i * (i - k) / (i - 1)
    which stays strictly within `[0, 1]` and never overflows for any `n, k`.
    Returns a tuple of length `n - k + 1` aligned with `sorted_scores[k - 1 : n]`.
    """
    if k < 1:
        raise ValueError(f"BoN K must be >= 1, got {k}")
    if n < k:
        raise ValueError(f"Cannot compute BoN({k}) with only n={n} samples")
    m = n - k + 1
    weights = [0.0] * m
    w = k / n
    weights[m - 1] = w
    for idx in range(m - 2, -1, -1):
        i = k + idx + 1  # 1-based index of previous (higher) weight
        w *= (i - k) / (i - 1)
        weights[idx] = w
    return tuple(weights)


def bon_u_stat_sorted(sorted_values: Sequence[float], k: int, weights: Sequence[float] | None = None) -> float:
    """Exact unbiased Best-of-K U-statistic on pre-sorted values."""
    n = len(sorted_values)
    if n < k:
        raise ValueError(f"Cannot compute BoN({k}) with only n={n} samples")
    w = bon_weights(n, k) if weights is None else weights
    return float(math.fsum(map(mul, w, sorted_values[k - 1 :])))


def bon_u_stat(values: Sequence[float], k: int) -> float:
    """Exact unbiased Best-of-K U-statistic `rho(n, k)` on arbitrary values."""
    if k < 1:
        raise ValueError(f"BoN K must be >= 1, got {k}")
    if len(values) < k:
        raise ValueError(f"Cannot compute BoN({k}) with only n={len(values)} samples")
    return bon_u_stat_sorted(sorted(values), k)


def ucvar_sorted(sorted_values: Sequence[float], alpha: float = UCVAR_ALPHA) -> float:
    """Exact continuous empirical upper-CVaR (mean of top `alpha` tail) on ascending values."""
    n = len(sorted_values)
    if n == 0:
        raise ValueError("Cannot compute UCVaR of empty sequence")
    if not (0.0 < alpha <= 1.0):
        raise ValueError(f"UCVaR alpha must be in (0, 1], got {alpha}")
    m = alpha * n
    k_full = int(math.floor(m))
    rem = m - k_full
    if k_full >= n:
        return float(math.fsum(sorted_values) / n)
    total = math.fsum(sorted_values[n - k_full :]) if k_full > 0 else 0.0
    if rem > 0.0:
        total += rem * float(sorted_values[n - k_full - 1])
    return float(total / m)


def _quantile_plan(n: int, q: float) -> tuple[int, int, float]:
    pos = q * (n - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    return lo, hi, pos - lo


def paired_bootstrap_ci95(
    base_scores: Sequence[float],
    arm_scores: Sequence[float],
    bon_k: int,
    iters: int,
    seed: int,
) -> dict[str, list[float] | None]:
    """Paired CRN bootstrap 95% percentile CIs for `(arm_stat - base_stat)` on quantiles and BoN(K)."""
    n = len(base_scores)
    if n != len(arm_scores):
        raise ValueError(f"Paired lengths differ: {n} vs {len(arm_scores)}")
    if n == 0:
        raise ValueError("Cannot bootstrap empty paired series")

    has_bon = n >= bon_k
    base_sorted = sorted(base_scores)
    arm_sorted = sorted(arm_scores)
    weights = bon_weights(n, bon_k) if has_bon else None

    if n == 1 or iters <= 0:
        out: dict[str, list[float] | None] = {}
        for label, q in QUANTILE_POINTS:
            d = quantile_sorted(arm_sorted, q) - quantile_sorted(base_sorted, q)
            out[label] = [d, d]
        uc_d = ucvar_sorted(arm_sorted, UCVAR_ALPHA) - ucvar_sorted(base_sorted, UCVAR_ALPHA)
        out["ucvar10"] = [uc_d, uc_d]
        if has_bon and weights is not None:
            bd = bon_u_stat_sorted(arm_sorted, bon_k, weights) - bon_u_stat_sorted(
                base_sorted, bon_k, weights
            )
            out["bon"] = [bd, bd]
        else:
            out["bon"] = None
        return out

    q_plans = [(label, *_quantile_plan(n, q)) for label, q in QUANTILE_POINTS]
    q_diffs: dict[str, list[float]] = {label: [] for label, _, _, _ in q_plans}
    bon_diffs: list[float] = []
    ucvar_diffs: list[float] = []
    uc_m = UCVAR_ALPHA * n
    uc_k = int(math.floor(uc_m))
    uc_rem = uc_m - uc_k
    uc_tail_start = n - uc_k
    uc_rem_idx = uc_tail_start - 1

    pairs = list(zip(base_scores, arm_scores))
    rng = random.Random(seed)
    choices = rng.choices
    get0 = itemgetter(0)
    get1 = itemgetter(1)
    k_offset = bon_k - 1

    for _ in range(iters):
        sample = choices(pairs, k=n)
        b_s = sorted(map(get0, sample))
        a_s = sorted(map(get1, sample))
        for label, lo, hi, frac in q_plans:
            qb = b_s[lo] if lo == hi else b_s[lo] + (b_s[hi] - b_s[lo]) * frac
            qa = a_s[lo] if lo == hi else a_s[lo] + (a_s[hi] - a_s[lo]) * frac
            q_diffs[label].append(qa - qb)
        ub = (sum(b_s[uc_tail_start:]) if uc_k > 0 else 0.0) + (uc_rem * b_s[uc_rem_idx] if uc_rem > 0.0 else 0.0)
        ua = (sum(a_s[uc_tail_start:]) if uc_k > 0 else 0.0) + (uc_rem * a_s[uc_rem_idx] if uc_rem > 0.0 else 0.0)
        ucvar_diffs.append((ua - ub) / uc_m)
        if has_bon and weights is not None:
            bb = sum(map(mul, weights, b_s[k_offset:]))
            ba = sum(map(mul, weights, a_s[k_offset:]))
            bon_diffs.append(ba - bb)

    result: dict[str, list[float] | None] = {}
    for label, _, _, _ in q_plans:
        s_diffs = sorted(q_diffs[label])
        result[label] = [quantile_sorted(s_diffs, 0.025), quantile_sorted(s_diffs, 0.975)]
    s_uc = sorted(ucvar_diffs)
    result["ucvar10"] = [quantile_sorted(s_uc, 0.025), quantile_sorted(s_uc, 0.975)]
    if has_bon:
        s_bon = sorted(bon_diffs)
        result["bon"] = [quantile_sorted(s_bon, 0.025), quantile_sorted(s_bon, 0.975)]
    else:
        result["bon"] = None
    return result


def compute_paired_mean_stats(
    base_vals: Sequence[float],
    arm_vals: Sequence[float],
) -> dict[str, Any]:
    """Paired mean difference with exact Student's t and normal 95% CIs."""
    n = len(base_vals)
    if n != len(arm_vals) or n == 0:
        raise ValueError(f"Invalid paired series lengths: {n} vs {len(arm_vals)}")
    diffs = [a - b for b, a in zip(base_vals, arm_vals)]
    base_mean = math.fsum(base_vals) / n
    arm_mean = math.fsum(arm_vals) / n
    mean_diff = math.fsum(diffs) / n
    sd_diff = statistics.stdev(diffs) if n > 1 else 0.0
    se = sd_diff / math.sqrt(n) if n > 1 else 0.0
    t_stat = mean_diff / se if se > 0.0 else 0.0
    t_crit = t_critical_95(n - 1) if n > 1 else 0.0
    ci95_t = [mean_diff - t_crit * se, mean_diff + t_crit * se]
    ci95_normal = [mean_diff - Z_CRIT_95 * se, mean_diff + Z_CRIT_95 * se]
    return {
        "n": n,
        "base": base_mean,
        "arm": arm_mean,
        "diff": mean_diff,
        "sd_diff": sd_diff,
        "se": se,
        "t_stat": t_stat,
        "ci95_t": ci95_t,
        "ci95_normal": ci95_normal,
        "wins": sum(1 for d in diffs if d > 0),
        "losses": sum(1 for d in diffs if d < 0),
        "ties": sum(1 for d in diffs if d == 0),
    }


def compute_paired_comparison(
    base_scores: Sequence[float],
    arm_scores: Sequence[float],
    base_pts: Sequence[float],
    arm_pts: Sequence[float],
    bon_k: int,
    bootstrap_iters: int,
    bootstrap_seed: int,
    base_mean_ms: float | None,
    arm_mean_ms: float | None,
    base_rollouts: float | None,
    arm_rollouts: float | None,
    arm_ess: dict[str, Any] | None,
    base_early_end: int,
    arm_early_end: int,
) -> dict[str, Any]:
    """Compute complete paired CRN primary + secondary metrics for `arm` vs `baseline`."""
    n = len(base_scores)
    base_sorted = sorted(base_scores)
    arm_sorted = sorted(arm_scores)
    boot_cis = paired_bootstrap_ci95(
        base_scores=base_scores,
        arm_scores=arm_scores,
        bon_k=bon_k,
        iters=bootstrap_iters,
        seed=bootstrap_seed,
    )

    quantiles: dict[str, dict[str, Any]] = {}
    for label, q in QUANTILE_POINTS:
        qb = quantile_sorted(base_sorted, q)
        qa = quantile_sorted(arm_sorted, q)
        quantiles[label] = {
            "base": qb,
            "arm": qa,
            "diff": qa - qb,
            "ci95_bootstrap": boot_cis[label],
        }

    bon_entry: dict[str, Any]
    if n >= bon_k:
        weights = bon_weights(n, bon_k)
        bb = bon_u_stat_sorted(base_sorted, bon_k, weights)
        ba = bon_u_stat_sorted(arm_sorted, bon_k, weights)
        bon_entry = {
            "k": bon_k,
            "available": True,
            "base": bb,
            "arm": ba,
            "diff": ba - bb,
            "ci95_bootstrap": boot_cis["bon"],
        }
    else:
        bon_entry = {
            "k": bon_k,
            "available": False,
            "base": None,
            "arm": None,
            "diff": None,
            "ci95_bootstrap": None,
        }

    uc_b = ucvar_sorted(base_sorted, UCVAR_ALPHA)
    uc_a = ucvar_sorted(arm_sorted, UCVAR_ALPHA)
    ucvar10_entry = {
        "alpha": UCVAR_ALPHA,
        "base": uc_b,
        "arm": uc_a,
        "diff": uc_a - uc_b,
        "ci95_bootstrap": boot_cis["ucvar10"],
    }

    mean_stats = compute_paired_mean_stats(base_scores, arm_scores)
    pt_stats = compute_paired_mean_stats(base_pts, arm_pts)

    wall_ms: dict[str, float | None] = {
        "base": base_mean_ms,
        "arm": arm_mean_ms,
        "diff": (
            arm_mean_ms - base_mean_ms
            if (base_mean_ms is not None and arm_mean_ms is not None)
            else None
        ),
        "ratio": (
            arm_mean_ms / base_mean_ms
            if (base_mean_ms is not None and arm_mean_ms is not None and base_mean_ms > 0.0)
            else None
        ),
    }

    rollouts: dict[str, float | None] = {
        "base": base_rollouts,
        "arm": arm_rollouts,
        "diff": (
            arm_rollouts - base_rollouts
            if (base_rollouts is not None and arm_rollouts is not None)
            else None
        ),
        "ratio": (
            arm_rollouts / base_rollouts
            if (base_rollouts is not None and arm_rollouts is not None and base_rollouts > 0.0)
            else None
        ),
    }

    return {
        "n": n,
        "bon": bon_entry,
        "ucvar10": ucvar10_entry,
        "quantiles": quantiles,
        "mean": mean_stats,
        "pt": {
            "base": pt_stats["base"],
            "arm": pt_stats["arm"],
            "diff": pt_stats["diff"],
            "se": pt_stats["se"],
            "ci95_t": pt_stats["ci95_t"],
        },
        "mean_ms": wall_ms,
        "rollouts_per_game": rollouts,
        "ess": arm_ess,
        "early_end": {
            "base": base_early_end,
            "arm": arm_early_end,
            "zero_restart_ok": (base_early_end == 0 and arm_early_end == 0),
        },
    }


def _weighted_optional_mean(items: Sequence[tuple[float | None, int]]) -> float | None:
    if not items or any(v is None for v, _ in items):
        return None
    total_w = sum(w for _, w in items)
    if total_w <= 0:
        return None
    return math.fsum(float(v) * w for v, w in items if v is not None) / total_w


def _metric_value_and_ci(comp: dict[str, Any], metric: str) -> tuple[float | None, list[float] | None]:
    if metric == "bon":
        b = comp["bon"]
        return b["diff"], b["ci95_bootstrap"]
    if metric == "ucvar10":
        u = comp["ucvar10"]
        return u["diff"], u["ci95_bootstrap"]
    if metric in comp["quantiles"]:
        q = comp["quantiles"][metric]
        return q["diff"], q["ci95_bootstrap"]
    if metric == "mean":
        m = comp["mean"]
        return m["diff"], m["ci95_t"]
    raise KeyError(f"Unknown metric {metric!r}")


def evaluate_shadow_directional_check(
    arm: str,
    present_shadow_decks: Sequence[str],
    per_deck_comp: dict[str, dict[str, Any]],
    shadow_agg_comp: dict[str, Any] | None,
    shadow_centered_comp: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Directional check on blind shadow decks (`stamina_shadow`, `wisdom_shadow`)."""
    metrics = ("bon", "ucvar10", "p90", "p95", "p99", "mean", "p50")
    per_metric: dict[str, dict[str, Any]] = {}
    any_primary_sig_reg = False
    all_primary_positive = bool(present_shadow_decks)

    for metric in metrics:
        deck_signs: dict[str, str] = {}
        deck_diffs: dict[str, float | None] = {}
        deck_sig_reg: dict[str, bool] = {}
        for deck in present_shadow_decks:
            diff, ci = _metric_value_and_ci(per_deck_comp[deck], metric)
            deck_diffs[deck] = diff
            if diff is None:
                deck_signs[deck] = "N/A"
                deck_sig_reg[deck] = False
                if metric in PRIMARY_METRICS:
                    all_primary_positive = False
            else:
                deck_signs[deck] = "+" if diff > 0 else ("-" if diff < 0 else "0")
                sig_reg = ci is not None and ci[1] < 0.0
                deck_sig_reg[deck] = sig_reg
                if metric in PRIMARY_METRICS:
                    if diff <= 0:
                        all_primary_positive = False
                    if sig_reg:
                        any_primary_sig_reg = True

        pooled_diff = None
        pooled_ci = None
        if shadow_agg_comp is not None:
            pooled_diff, pooled_ci = _metric_value_and_ci(shadow_agg_comp, metric)
        centered_diff = None
        centered_ci = None
        if shadow_centered_comp is not None:
            centered_diff, centered_ci = _metric_value_and_ci(shadow_centered_comp, metric)

        all_pos = bool(present_shadow_decks) and all(
            d is not None and d > 0 for d in deck_diffs.values()
        )
        any_reg = any(deck_sig_reg.values())
        per_metric[metric] = {
            "deck_diffs": deck_diffs,
            "deck_signs": deck_signs,
            "deck_sig_regression": deck_sig_reg,
            "all_positive": all_pos,
            "any_sig_regression": any_reg,
            "pooled_diff": pooled_diff,
            "pooled_ci95": pooled_ci,
            "centered_diff": centered_diff,
            "centered_ci95": centered_ci,
        }

    if not present_shadow_decks:
        verdict = "NOT_APPLICABLE"
    elif any_primary_sig_reg:
        verdict = "REGRESSION_FLAGGED"
    elif all_primary_positive:
        verdict = "ALL_POSITIVE"
    else:
        verdict = "MIXED_NO_SIG_REGRESSION"

    return {
        "arm": arm,
        "shadow_decks": list(present_shadow_decks),
        "verdict": verdict,
        "all_primary_positive": all_primary_positive,
        "any_primary_sig_regression": any_primary_sig_reg,
        "metrics": per_metric,
        "pooled": shadow_agg_comp,
    }


def analyze_experiment(
    result_dir: Path,
    arms: Sequence[str],
    decks: Sequence[str],
    baseline: str,
    bon_k: int = 20,
    bootstrap_iters: int = 4000,
    bootstrap_seed: int = 42,
    shadow_decks: Sequence[str] = ("stamina_shadow", "wisdom_shadow"),
) -> dict[str, Any]:
    """Load, strictly validate, and analyze all `<arm>_<deck>.txt` files in `result_dir`."""
    if not arms:
        raise ValueError("--arms must contain at least one arm")
    if len(set(arms)) != len(arms):
        raise ValueError(f"Duplicate arm names in --arms: {list(arms)}")
    if baseline not in arms:
        raise ValueError(f"--baseline {baseline!r} must be one of --arms {list(arms)}")
    if not decks:
        raise ValueError("--decks must contain at least one deck")
    if len(set(decks)) != len(decks):
        raise ValueError(f"Duplicate deck names in --decks: {list(decks)}")
    if bon_k < 1:
        raise ValueError(f"--bon-k must be >= 1, got {bon_k}")
    if bootstrap_iters < 0:
        raise ValueError(f"--bootstrap must be >= 0, got {bootstrap_iters}")

    candidate_arms = [a for a in arms if a != baseline]
    runs: dict[str, dict[str, ArmDeckRun]] = {}
    seeds_by_deck: dict[str, list[int]] = {}

    for deck in decks:
        runs[deck] = {}
        for arm in arms:
            txt_path = result_dir / f"{arm}_{deck}.txt"
            err_path = result_dir / f"{arm}_{deck}.err.txt"
            runs[deck][arm] = parse_bench_game_file(txt_path, arm=arm, deck=deck, err_path=err_path)
        seeds_by_deck[deck] = validate_seed_alignment(deck, runs[deck], baseline=baseline)

    # Validation & per-(deck, arm) audit table
    audit_by_deck: dict[str, dict[str, Any]] = {}
    any_early_end = False
    any_ess = False
    arm_totals: dict[str, dict[str, Any]] = {}

    for arm in arms:
        all_ess: list[float] = []
        total_games = 0
        total_early = 0
        ms_items: list[tuple[float | None, int]] = []
        rollout_items: list[tuple[float | None, int]] = []
        all_scores: list[int] = []
        all_pts: list[int] = []

        for deck in decks:
            run = runs[deck][arm]
            n = run.games_count
            total_games += n
            total_early += run.early_end_count
            if run.early_end_count > 0:
                any_early_end = True
            ms_items.append((run.mean_ms, n))
            rollout_items.append((run.rollouts_per_game, n))
            all_ess.extend(run.ess_values)
            for s in seeds_by_deck[deck]:
                row = run.rows_by_seed[s]
                all_scores.append(row.score)
                all_pts.append(row.pt)

        ess_sum = summarize_ess(all_ess)
        if ess_sum is not None:
            any_ess = True

        sorted_scores = sorted(all_scores)
        arm_totals[arm] = {
            "games": total_games,
            "early_end_count": total_early,
            "zero_restart_ok": total_early == 0,
            "mean_score": math.fsum(all_scores) / total_games,
            "mean_pt": math.fsum(all_pts) / total_games,
            "bon": (
                bon_u_stat_sorted(sorted_scores, bon_k)
                if total_games >= bon_k
                else None
            ),
            "ucvar10": ucvar_sorted(sorted_scores, UCVAR_ALPHA),
            "quantiles": {
                label: quantile_sorted(sorted_scores, q)
                for label, q in QUANTILE_POINTS
            },
            "mean_ms": _weighted_optional_mean(ms_items),
            "rollouts_per_game": _weighted_optional_mean(rollout_items),
            "ess": ess_sum,
        }

    for deck in decks:
        seeds = seeds_by_deck[deck]
        audit_by_deck[deck] = {
            "n": len(seeds),
            "seed_min": seeds[0],
            "seed_max": seeds[-1],
            "seed_aligned": True,
            "arms": {},
        }
        for arm in arms:
            run = runs[deck][arm]
            ess_sum = summarize_ess(run.ess_values)
            if ess_sum is not None:
                any_ess = True
            audit_by_deck[deck]["arms"][arm] = {
                "file": run.path.name,
                "err_file": run.err_path.name if run.err_path is not None else None,
                "games": run.games_count,
                "early_end_count": run.early_end_count,
                "early_end_seeds": list(run.early_end_seeds[:20]),
                "zero_restart_ok": run.zero_restart_ok,
                "mean_ms": run.mean_ms,
                "rollouts_per_game": run.rollouts_per_game,
                "rollout_breakdown": run.rollout_breakdown,
                "ess": ess_sum,
                "header_meta": run.header_meta,
            }

    # Paired CRN comparisons per candidate arm
    present_shadow = [d for d in shadow_decks if d in decks]
    comparisons: dict[str, dict[str, Any]] = {}

    for arm in candidate_arms:
        per_deck: dict[str, dict[str, Any]] = {}
        agg_base_scores: list[int] = []
        agg_arm_scores: list[int] = []
        agg_base_centered: list[float] = []
        agg_arm_centered: list[float] = []
        agg_base_pts: list[int] = []
        agg_arm_pts: list[int] = []
        agg_base_ms: list[tuple[float | None, int]] = []
        agg_arm_ms: list[tuple[float | None, int]] = []
        agg_base_ro: list[tuple[float | None, int]] = []
        agg_arm_ro: list[tuple[float | None, int]] = []
        agg_ess: list[float] = []
        agg_base_early = 0
        agg_arm_early = 0

        for deck in decks:
            seeds = seeds_by_deck[deck]
            base_run = runs[deck][baseline]
            arm_run = runs[deck][arm]
            b_scores = [base_run.rows_by_seed[s].score for s in seeds]
            a_scores = [arm_run.rows_by_seed[s].score for s in seeds]
            b_pts = [base_run.rows_by_seed[s].pt for s in seeds]
            a_pts = [arm_run.rows_by_seed[s].pt for s in seeds]

            per_deck[deck] = compute_paired_comparison(
                base_scores=b_scores,
                arm_scores=a_scores,
                base_pts=b_pts,
                arm_pts=a_pts,
                bon_k=bon_k,
                bootstrap_iters=bootstrap_iters,
                bootstrap_seed=bootstrap_seed,
                base_mean_ms=base_run.mean_ms,
                arm_mean_ms=arm_run.mean_ms,
                base_rollouts=base_run.rollouts_per_game,
                arm_rollouts=arm_run.rollouts_per_game,
                arm_ess=summarize_ess(arm_run.ess_values),
                base_early_end=base_run.early_end_count,
                arm_early_end=arm_run.early_end_count,
            )

            agg_base_scores.extend(b_scores)
            agg_arm_scores.extend(a_scores)
            deck_base_mean = math.fsum(b_scores) / len(b_scores)
            agg_base_centered.extend(s - deck_base_mean for s in b_scores)
            agg_arm_centered.extend(s - deck_base_mean for s in a_scores)
            agg_base_pts.extend(b_pts)
            agg_arm_pts.extend(a_pts)
            agg_base_ms.append((base_run.mean_ms, len(seeds)))
            agg_arm_ms.append((arm_run.mean_ms, len(seeds)))
            agg_base_ro.append((base_run.rollouts_per_game, len(seeds)))
            agg_arm_ro.append((arm_run.rollouts_per_game, len(seeds)))
            agg_ess.extend(arm_run.ess_values)
            agg_base_early += base_run.early_end_count
            agg_arm_early += arm_run.early_end_count

        aggregate = compute_paired_comparison(
            base_scores=agg_base_scores,
            arm_scores=agg_arm_scores,
            base_pts=agg_base_pts,
            arm_pts=agg_arm_pts,
            bon_k=bon_k,
            bootstrap_iters=bootstrap_iters,
            bootstrap_seed=bootstrap_seed,
            base_mean_ms=_weighted_optional_mean(agg_base_ms),
            arm_mean_ms=_weighted_optional_mean(agg_arm_ms),
            base_rollouts=_weighted_optional_mean(agg_base_ro),
            arm_rollouts=_weighted_optional_mean(agg_arm_ro),
            arm_ess=summarize_ess(agg_ess),
            base_early_end=agg_base_early,
            arm_early_end=agg_arm_early,
        )

        aggregate_centered = compute_paired_comparison(
            base_scores=agg_base_centered,
            arm_scores=agg_arm_centered,
            base_pts=agg_base_pts,
            arm_pts=agg_arm_pts,
            bon_k=bon_k,
            bootstrap_iters=bootstrap_iters,
            bootstrap_seed=bootstrap_seed,
            base_mean_ms=_weighted_optional_mean(agg_base_ms),
            arm_mean_ms=_weighted_optional_mean(agg_arm_ms),
            base_rollouts=_weighted_optional_mean(agg_base_ro),
            arm_rollouts=_weighted_optional_mean(agg_arm_ro),
            arm_ess=summarize_ess(agg_ess),
            base_early_end=agg_base_early,
            arm_early_end=agg_arm_early,
        )

        # Unweighted macro-average of per-deck point deltas (diagnostic complement to pooled aggregate)
        macro_avg_diffs: dict[str, float | None] = {}
        for metric in ("bon", "ucvar10", "p90", "p95", "p99", "mean", "p50"):
            vals = [_metric_value_and_ci(per_deck[d], metric)[0] for d in decks]
            macro_avg_diffs[metric] = (
                math.fsum(float(v) for v in vals if v is not None) / len(vals)
                if all(v is not None for v in vals)
                else None
            )

        # Blind shadow decks pooled + deck-centered aggregate + directional check
        shadow_agg: dict[str, Any] | None = None
        shadow_centered: dict[str, Any] | None = None
        if present_shadow:
            sh_b_scores: list[int] = []
            sh_a_scores: list[int] = []
            sh_b_centered: list[float] = []
            sh_a_centered: list[float] = []
            sh_b_pts: list[int] = []
            sh_a_pts: list[int] = []
            sh_b_ms: list[tuple[float | None, int]] = []
            sh_a_ms: list[tuple[float | None, int]] = []
            sh_b_ro: list[tuple[float | None, int]] = []
            sh_a_ro: list[tuple[float | None, int]] = []
            sh_ess: list[float] = []
            sh_b_early = 0
            sh_a_early = 0
            for deck in present_shadow:
                seeds = seeds_by_deck[deck]
                base_run = runs[deck][baseline]
                arm_run = runs[deck][arm]
                b_sc = [base_run.rows_by_seed[s].score for s in seeds]
                a_sc = [arm_run.rows_by_seed[s].score for s in seeds]
                sh_b_scores.extend(b_sc)
                sh_a_scores.extend(a_sc)
                d_mean = math.fsum(b_sc) / len(b_sc)
                sh_b_centered.extend(x - d_mean for x in b_sc)
                sh_a_centered.extend(x - d_mean for x in a_sc)
                sh_b_pts.extend(base_run.rows_by_seed[s].pt for s in seeds)
                sh_a_pts.extend(arm_run.rows_by_seed[s].pt for s in seeds)
                sh_b_ms.append((base_run.mean_ms, len(seeds)))
                sh_a_ms.append((arm_run.mean_ms, len(seeds)))
                sh_b_ro.append((base_run.rollouts_per_game, len(seeds)))
                sh_a_ro.append((arm_run.rollouts_per_game, len(seeds)))
                sh_ess.extend(arm_run.ess_values)
                sh_b_early += base_run.early_end_count
                sh_a_early += arm_run.early_end_count

            shadow_agg = compute_paired_comparison(
                base_scores=sh_b_scores,
                arm_scores=sh_a_scores,
                base_pts=sh_b_pts,
                arm_pts=sh_a_pts,
                bon_k=bon_k,
                bootstrap_iters=bootstrap_iters,
                bootstrap_seed=bootstrap_seed,
                base_mean_ms=_weighted_optional_mean(sh_b_ms),
                arm_mean_ms=_weighted_optional_mean(sh_a_ms),
                base_rollouts=_weighted_optional_mean(sh_b_ro),
                arm_rollouts=_weighted_optional_mean(sh_a_ro),
                arm_ess=summarize_ess(sh_ess),
                base_early_end=sh_b_early,
                arm_early_end=sh_a_early,
            )
            shadow_centered = compute_paired_comparison(
                base_scores=sh_b_centered,
                arm_scores=sh_a_centered,
                base_pts=sh_b_pts,
                arm_pts=sh_a_pts,
                bon_k=bon_k,
                bootstrap_iters=bootstrap_iters,
                bootstrap_seed=bootstrap_seed,
                base_mean_ms=_weighted_optional_mean(sh_b_ms),
                arm_mean_ms=_weighted_optional_mean(sh_a_ms),
                base_rollouts=_weighted_optional_mean(sh_b_ro),
                arm_rollouts=_weighted_optional_mean(sh_a_ro),
                arm_ess=summarize_ess(sh_ess),
                base_early_end=sh_b_early,
                arm_early_end=sh_a_early,
            )

        shadow_check = evaluate_shadow_directional_check(
            arm=arm,
            present_shadow_decks=present_shadow,
            per_deck_comp=per_deck,
            shadow_agg_comp=shadow_agg,
            shadow_centered_comp=shadow_centered,
        )

        comparisons[arm] = {
            "per_deck": per_deck,
            "aggregate": aggregate,
            "aggregate_centered": aggregate_centered,
            "macro_avg_diffs": macro_avg_diffs,
            "shadow_check": shadow_check,
        }

    return {
        "meta": {
            "result_dir": str(result_dir),
            "arms": list(arms),
            "baseline": baseline,
            "candidate_arms": candidate_arms,
            "decks": list(decks),
            "shadow_decks": present_shadow,
            "bon_k": bon_k,
            "bootstrap_iters": bootstrap_iters,
            "bootstrap_seed": bootstrap_seed,
            "early_end_turn_threshold": EARLY_END_TURN_THRESHOLD,
            "total_paired_games": sum(len(seeds_by_deck[d]) for d in decks),
            "all_zero_restart_ok": not any_early_end,
            "has_ess_diagnostics": any_ess,
        },
        "audit": audit_by_deck,
        "arm_totals": arm_totals,
        "comparisons": comparisons,
    }


def _fmt_diff_ci(diff: float | None, ci: Sequence[float] | None, decimals: int = 1) -> str:
    if diff is None:
        return "N/A"
    if ci is None:
        return f"{diff:+.{decimals}f}"
    return f"{diff:+.{decimals}f} [{ci[0]:+.{decimals}f}, {ci[1]:+.{decimals}f}]"


def _fmt_opt_float(val: float | None, decimals: int = 1) -> str:
    return "-" if val is None else f"{val:.{decimals}f}"


def _fmt_ms_with_ratio(ms_entry: dict[str, float | None]) -> str:
    arm_ms = ms_entry["arm"]
    if arm_ms is None:
        return "-"
    ratio = ms_entry["ratio"]
    if ratio is None:
        return f"{arm_ms:.1f}"
    pct = (ratio - 1.0) * 100.0
    return f"{arm_ms:.1f} ({pct:+.1f}%)"


def _fmt_ess_compact(ess: dict[str, Any] | None) -> str:
    if ess is None:
        return "-"
    return f"med={ess['median']:.3f} p10={ess['p10']:.3f} min={ess['min']:.3f} (n={ess['count']})"


def format_markdown(report: dict[str, Any]) -> str:
    """Format the full CRN statistical analysis as a structured Markdown report."""
    meta = report["meta"]
    bon_k = meta["bon_k"]
    baseline = meta["baseline"]
    arms: list[str] = meta["arms"]
    candidate_arms: list[str] = meta["candidate_arms"]
    decks: list[str] = meta["decks"]
    has_ess: bool = meta["has_ess_diagnostics"]

    lines: list[str] = [
        "# Apex Reference Paired CRN Benchmark Report",
        "",
        f"- **Result dir**: `{meta['result_dir']}`",
        f"- **Arms**: `{', '.join(arms)}` (baseline: `{baseline}`)",
        f"- **Decks ({len(decks)})**: `{', '.join(decks)}` | **Total paired games**: `{meta['total_paired_games']}`",
        f"- **Statistics**: `BoN({bon_k})` exact U-statistic, linear quantiles (P50/P90/P95/P99), "
        f"paired bootstrap `B={meta['bootstrap_iters']}` (`seed={meta['bootstrap_seed']}`)",
        f"- **Zero-Restart Check (`turn < {meta['early_end_turn_threshold']}`)**: "
        + ("**PASS** (0 early-end games across all arms & decks)" if meta["all_zero_restart_ok"]
           else "**VIOLATION DETECTED** (see Validation & Zero-Restart Audit below)"),
        "",
    ]

    if not meta["all_zero_restart_ok"]:
        lines.extend([
            "> **WARNING**: One or more arms have `early_end_count > 0` (`turn < 77`), violating zero-restart parity!",
            "",
        ])

    # Cross-arm aggregate overview
    lines.extend([
        "## 1. Cross-Arm Aggregate Overview (All Paired Games)",
        "",
        f"| Arm | Games | Early End | Mean Score | P50 | P90 | P95 | P99 | UCVaR10 | BoN({bon_k}) | PT Mean | ms/game | Rollouts/game |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    for arm in arms:
        t = report["arm_totals"][arm]
        q = t["quantiles"]
        early_str = (
            f"{t['early_end_count']} (OK)"
            if t["zero_restart_ok"]
            else f"**{t['early_end_count']} (VIOLATION)**"
        )
        lines.append(
            f"| `{arm}` | {t['games']} | {early_str} | {t['mean_score']:.1f} | "
            f"{q['p50']:.1f} | {q['p90']:.1f} | {q['p95']:.1f} | {q['p99']:.1f} | "
            f"{t['ucvar10']:.1f} | {_fmt_opt_float(t['bon'], 1)} | {t['mean_pt']:.1f} | "
            f"{_fmt_opt_float(t['mean_ms'], 1)} | {_fmt_opt_float(t['rollouts_per_game'], 1)} |"
        )
    lines.append("")

    # Per-arm paired CRN tables (Primary Tail + BoN, then Secondary)
    for idx, arm in enumerate(candidate_arms, start=1):
        comp_group = report["comparisons"][arm]
        per_deck = comp_group["per_deck"]
        agg = comp_group["aggregate"]
        agg_centered = comp_group["aggregate_centered"]
        macro = comp_group["macro_avg_diffs"]

        lines.extend([
            f"## 2.{idx} Paired CRN Primary Tail & BoN({bon_k}): `{arm}` vs `{baseline}`",
            "",
            f"| Deck | N | BoN({bon_k}) Δ [95% Boot CI] | UCVaR10 Δ [95% Boot CI] | P90 Δ [95% Boot CI] | P95 Δ [95% Boot CI] | P99 Δ [95% Boot CI] |",
            "|---|---:|---:|---:|---:|---:|---:|",
        ])

        def _primary_row(label: str, c: dict[str, Any]) -> str:
            b = c["bon"]
            u = c["ucvar10"]
            q = c["quantiles"]
            return (
                f"| {label} | {c['n']} | "
                f"{_fmt_diff_ci(b['diff'], b['ci95_bootstrap'])} | "
                f"{_fmt_diff_ci(u['diff'], u['ci95_bootstrap'])} | "
                f"{_fmt_diff_ci(q['p90']['diff'], q['p90']['ci95_bootstrap'])} | "
                f"{_fmt_diff_ci(q['p95']['diff'], q['p95']['ci95_bootstrap'])} | "
                f"{_fmt_diff_ci(q['p99']['diff'], q['p99']['ci95_bootstrap'])} |"
            )

        for deck in decks:
            lines.append(_primary_row(f"`{deck}`", per_deck[deck]))
        lines.append(_primary_row("**Aggregate (Pooled)**", agg))
        lines.append(_primary_row("**Aggregate (Centered)**", agg_centered))
        lines.append(
            f"| *Macro Avg ({len(decks)}-Deck Mean Δ)* | - | "
            f"{_fmt_diff_ci(macro['bon'], None)} | "
            f"{_fmt_diff_ci(macro['ucvar10'], None)} | "
            f"{_fmt_diff_ci(macro['p90'], None)} | "
            f"{_fmt_diff_ci(macro['p95'], None)} | "
            f"{_fmt_diff_ci(macro['p99'], None)} |"
        )
        lines.append("")

        # Secondary metrics table
        ess_col_hdr = " ESS (med / p10 / min) |" if has_ess else ""
        ess_col_sep = "---:|" if has_ess else ""
        lines.extend([
            f"### Secondary Metrics: `{arm}` vs `{baseline}`",
            "",
            f"| Deck | N | Mean Δ [95% t-CI] (t) | P50 Δ [95% Boot CI] | PT Mean Δ | W/L/T | ms/game (vs Base) | Rollouts/game | Early End |{ess_col_hdr}",
            f"|---|---:|---:|---:|---:|---:|---:|---:|---:|{ess_col_sep}",
        ])

        def _secondary_row(label: str, c: dict[str, Any]) -> str:
            m = c["mean"]
            p50 = c["quantiles"]["p50"]
            pt = c["pt"]
            ro = c["rollouts_per_game"]
            ee = c["early_end"]
            ee_str = (
                f"{ee['base']}/{ee['arm']}"
                if ee["zero_restart_ok"]
                else f"**{ee['base']}/{ee['arm']}!**"
            )
            ro_str = _fmt_opt_float(ro["arm"], 1)
            if ro["arm"] is not None and ro["ratio"] is not None:
                ro_str = f"{ro['arm']:.1f} ({(ro['ratio'] - 1.0) * 100.0:+.1f}%)"
            ess_cell = f" {_fmt_ess_compact(c['ess'])} |" if has_ess else ""
            return (
                f"| {label} | {c['n']} | "
                f"{m['diff']:+.1f} [{m['ci95_t'][0]:+.1f}, {m['ci95_t'][1]:+.1f}] (t={m['t_stat']:.2f}) | "
                f"{_fmt_diff_ci(p50['diff'], p50['ci95_bootstrap'])} | "
                f"{pt['diff']:+.1f} | "
                f"{m['wins']}/{m['losses']}/{m['ties']} | "
                f"{_fmt_ms_with_ratio(c['mean_ms'])} | "
                f"{ro_str} | {ee_str} |{ess_cell}"
            )

        for deck in decks:
            lines.append(_secondary_row(f"`{deck}`", per_deck[deck]))
        lines.append(_secondary_row("**Aggregate (Pooled)**", agg))
        lines.append("")

    # Blind shadow decks directional check
    present_shadow: list[str] = meta["shadow_decks"]
    lines.extend([
        "## 3. Blind Shadow Deck Directional Check",
        "",
    ])
    if not present_shadow:
        lines.append("_No configured shadow decks present in `--decks`._")
        lines.append("")
    else:
        lines.append(f"Shadow decks checked: `{', '.join(present_shadow)}`")
        lines.append("")
        shadow_hdr_decks = " | ".join(f"`{d}`" for d in present_shadow)
        shadow_sep_decks = " | ".join("---:" for _ in present_shadow)
        for arm in candidate_arms:
            sc = report["comparisons"][arm]["shadow_check"]
            lines.extend([
                f"### `{arm}` vs `{baseline}` — Verdict: **{sc['verdict']}**",
                "",
                f"| Metric | {shadow_hdr_decks} | Pooled Shadow Δ [95% CI] | Centered Shadow Δ [95% CI] | Signs Agree (+) | Sig Regression? |",
                f"|---| {shadow_sep_decks} |---:|---:|---:|---:|",
            ])
            metric_labels = (
                ("bon", f"BoN({bon_k})"),
                ("ucvar10", "UCVaR10"),
                ("p90", "P90"),
                ("p95", "P95"),
                ("p99", "P99"),
                ("mean", "Mean"),
                ("p50", "P50"),
            )
            for key, label in metric_labels:
                me = sc["metrics"][key]
                deck_cells = []
                for d in present_shadow:
                    dv = me["deck_diffs"][d]
                    sign = me["deck_signs"][d]
                    reg = " (!)" if me["deck_sig_regression"][d] else ""
                    deck_cells.append("N/A" if dv is None else f"{dv:+.1f} ({sign}){reg}")
                pooled_str = _fmt_diff_ci(me["pooled_diff"], me["pooled_ci95"])
                centered_str = _fmt_diff_ci(me["centered_diff"], me["centered_ci95"])
                agree_str = "YES" if me["all_positive"] else "NO"
                reg_str = "**YES**" if me["any_sig_regression"] else "no"
                lines.append(
                    f"| {label} | {' | '.join(deck_cells)} | {pooled_str} | {centered_str} | {agree_str} | {reg_str} |"
                )
            lines.append("")

    # Validation & Zero-Restart Audit
    lines.extend([
        "## 4. Validation & Zero-Restart Audit",
        "",
        "| Deck | Arm | Games | Seeds | Early End (`turn<77`) | Zero-Restart | ms/game | Rollouts/game | ESS (med/p10/min) |",
        "|---|---|---:|---|---:|---|---:|---:|---|",
    ])
    for deck in decks:
        da = report["audit"][deck]
        seed_span = f"`{da['seed_min']}..{da['seed_max']}`"
        for arm in arms:
            aa = da["arms"][arm]
            zr = "PASS" if aa["zero_restart_ok"] else "**FAIL**"
            lines.append(
                f"| `{deck}` | `{arm}` | {aa['games']} | {seed_span} | "
                f"{aa['early_end_count']} | {zr} | "
                f"{_fmt_opt_float(aa['mean_ms'], 1)} | "
                f"{_fmt_opt_float(aa['rollouts_per_game'], 1)} | "
                f"{_fmt_ess_compact(aa['ess'])} |"
            )
    lines.append("")

    return "\n".join(lines)


def _parse_csv_list(raw: str, flag_name: str) -> list[str]:
    items = [item.strip() for item in raw.split(",") if item.strip()]
    if not items:
        raise ValueError(f"{flag_name} must not be empty")
    if len(set(items)) != len(items):
        raise ValueError(f"{flag_name} contains duplicate entries: {items}")
    return items


def build_parser() -> argparse.ArgumentParser:
    """Build CLI argument parser."""
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--dir",
        dest="result_dir",
        type=Path,
        default=None,
        help="Directory containing `<arm>_<deck>.txt` (and optional `.err.txt`) files",
    )
    parser.add_argument(
        "--arms",
        default=DEFAULT_ARMS,
        help=f"Comma-separated arm names (default: {DEFAULT_ARMS})",
    )
    parser.add_argument(
        "--decks",
        default=DEFAULT_DECKS,
        help=f"Comma-separated deck names (default: {DEFAULT_DECKS})",
    )
    parser.add_argument(
        "--baseline",
        default="baseline",
        help="Baseline arm name (must be included in --arms; default: baseline)",
    )
    parser.add_argument(
        "--shadow-decks",
        default=DEFAULT_SHADOW_DECKS,
        help=f"Comma-separated blind shadow deck names for directional check (default: {DEFAULT_SHADOW_DECKS})",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="Output Markdown report path",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional output JSON report path",
    )
    parser.add_argument(
        "--bon-k",
        type=int,
        default=20,
        help="K parameter for unbiased Best-of-K U-statistic BoN(K) (default: 20)",
    )
    parser.add_argument(
        "--bootstrap",
        type=int,
        default=4000,
        help="Paired bootstrap replicates for quantile & BoN CIs (default: 4000)",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=42,
        help="Bootstrap RNG seed (default: 42)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in unittest verification suite and exit",
    )
    return parser


class _SelfTestSuite(unittest.TestCase):
    """Built-in self-tests for BoN(K), quantiles, validation, parsing, and E2E CLI."""

    def test_bon_exact_against_bruteforce_combinations(self) -> None:
        datasets = [
            [10.0, 20.0, 35.0, 40.0, 55.0, 90.0],
            [85000.0, 82000.0, 91000.0, 87500.0, 83200.0, 89100.0],
            # Ties present
            [100.0, 100.0, 200.0, 200.0, 200.0, 350.0],
            # All equal
            [42.0, 42.0, 42.0, 42.0, 42.0, 42.0],
        ]
        for data in datasets:
            n = len(data)
            for k in (1, 2, 3, 4, 5, n):
                combos = list(itertools.combinations(data, k))
                brute = math.fsum(max(c) for c in combos) / len(combos)
                got = bon_u_stat(data, k)
                self.assertAlmostEqual(
                    got,
                    brute,
                    places=10,
                    msg=f"BoN mismatch for n={n}, k={k}, data={data}",
                )
            # k=1 equals mean; k=n equals max
            self.assertAlmostEqual(bon_u_stat(data, 1), statistics.mean(data), places=10)
            self.assertAlmostEqual(bon_u_stat(data, n), max(data), places=10)

    def test_bon_large_n_stability_no_overflow(self) -> None:
        n, k = 5000, 20
        weights = bon_weights(n, k)
        self.assertEqual(len(weights), n - k + 1)
        self.assertTrue(all(math.isfinite(w) and 0.0 <= w <= 1.0 for w in weights))
        self.assertAlmostEqual(math.fsum(weights), 1.0, places=12)
        # Constant array -> exact constant
        const_val = 88000.0
        self.assertAlmostEqual(bon_u_stat([const_val] * n, k), const_val, places=8)
        # Cross-check ratio recurrence against lgamma log-space formula on n=200, k=20
        n_chk, k_chk = 200, 20
        w_rec = bon_weights(n_chk, k_chk)
        log_denom = math.lgamma(n_chk + 1) - math.lgamma(k_chk + 1) - math.lgamma(n_chk - k_chk + 1)
        for idx, w in enumerate(w_rec):
            i = k_chk + idx
            log_num = math.lgamma(i) - math.lgamma(k_chk) - math.lgamma(i - k_chk + 1)
            self.assertAlmostEqual(w, math.exp(log_num - log_denom), places=12)
        # Monotonicity in k: BoN(1) <= BoN(5) <= BoN(20) <= max
        seq = [float(i) for i in range(1, 201)]
        b1 = bon_u_stat(seq, 1)
        b5 = bon_u_stat(seq, 5)
        b20 = bon_u_stat(seq, 20)
        self.assertLess(b1, b5)
        self.assertLess(b5, b20)
        self.assertLess(b20, 200.0)

    def test_linear_quantile_interpolation(self) -> None:
        seq = [float(i) for i in range(101)]  # 0..100
        self.assertAlmostEqual(quantile(seq, 0.0), 0.0, places=12)
        self.assertAlmostEqual(quantile(seq, 0.50), 50.0, places=12)
        self.assertAlmostEqual(quantile(seq, 0.90), 90.0, places=12)
        self.assertAlmostEqual(quantile(seq, 0.95), 95.0, places=12)
        self.assertAlmostEqual(quantile(seq, 0.99), 99.0, places=12)
        self.assertAlmostEqual(quantile(seq, 1.0), 100.0, places=12)

        # Fractional index interpolation matching numpy.quantile(method='linear')
        small = [10.0, 20.0, 30.0, 40.0]
        self.assertAlmostEqual(quantile(small, 0.50), 25.0, places=12)
        self.assertAlmostEqual(quantile(small, 0.90), 37.0, places=12)
        self.assertAlmostEqual(quantile(small, 0.95), 38.5, places=12)
        self.assertAlmostEqual(quantile([123.0], 0.95), 123.0, places=12)

    @staticmethod
    def _make_bench_output(
        seeds: Sequence[int],
        score_fn: Any,
        pt_fn: Any,
        turn_fn: Any,
        mean_ms: float = 1234.5678,
        rollouts_per_game: float | None = 54321.0,
        include_fusion: bool = False,
        header_games_override: int | None = None,
    ) -> str:
        n = len(seeds) if header_games_override is None else header_games_override
        seed0 = seeds[0] if seeds else 0
        lines = [
            f"# search_n=8192 games={n} seed={seed0} uma=105902 qie=xiaoqie shield=2 root=C:\\repo\\umaai-matsuri",
            "seed,score,pt,turn,elapsed_us",
        ]
        scores = []
        pts = []
        for idx, s in enumerate(seeds):
            sc = int(score_fn(idx, s))
            pt = int(pt_fn(idx, s))
            turn = int(turn_fn(idx, s))
            scores.append(sc)
            pts.append(pt)
            lines.append(f"{s},{sc},{pt},{turn},{int(mean_ms * 1000)}")
        score_mean = statistics.mean(scores) if scores else 0.0
        pt_mean = statistics.mean(pts) if pts else 0.0
        lines.append(
            f"# mean_ms={mean_ms:.4f} total_s={mean_ms * len(seeds) / 1000.0:.4f} "
            f"score_mean={score_mean:.1f} pt_mean={pt_mean:.1f}"
        )
        if rollouts_per_game is not None:
            if include_fusion:
                lines.append(
                    f"# rollouts_per_game={rollouts_per_game:.1f} train=40000.0(45.0c) "
                    "advice=9000.0(8.0c) fusion=3000.0(2.0c) event=2321.0(4.0c)"
                )
                lines.append("# fusion_picks T23: A+B:15 | C+D:5")
            else:
                lines.append(
                    f"# rollouts_per_game={rollouts_per_game:.1f} train=42000.0(45.0c) "
                    "advice=10000.0(8.0c) event=2321.0(4.0c)"
                )
        return "\n".join(lines) + "\n"

    def test_seed_mismatch_duplicate_and_truncated_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            # 1. Seed mismatch across arms
            (d / "baseline_default.txt").write_text(
                self._make_bench_output([100, 101, 102], lambda i, s: 80000 + i * 100, lambda i, s: 12000, lambda i, s: 77),
                encoding="utf-8",
            )
            (d / "apex_default.txt").write_text(
                self._make_bench_output([100, 101, 999], lambda i, s: 80500 + i * 100, lambda i, s: 12100, lambda i, s: 77),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "Seed mismatch"):
                analyze_experiment(
                    result_dir=d,
                    arms=["baseline", "apex"],
                    decks=["default"],
                    baseline="baseline",
                    bon_k=2,
                    bootstrap_iters=100,
                )

            # 2. Duplicate seed inside one file
            dup_txt = d / "dup_default.txt"
            dup_txt.write_text(
                "# search_n=128 games=2 seed=100 uma=105902 qie=xiaoqie shield=2 root=.\n"
                "seed,score,pt,turn,elapsed_us\n"
                "100,80000,12000,77,100000\n"
                "100,80100,12050,77,100000\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "duplicate seed"):
                parse_bench_game_file(dup_txt, arm="dup", deck="default")

            # 3. Truncated run (header games=5, only 3 rows)
            trunc_txt = d / "trunc_default.txt"
            trunc_txt.write_text(
                self._make_bench_output(
                    [100, 101, 102],
                    lambda i, s: 80000,
                    lambda i, s: 12000,
                    lambda i, s: 77,
                    header_games_override=5,
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "header declares games=5"):
                parse_bench_game_file(trunc_txt, arm="trunc", deck="default")

    def test_end_to_end_bench_game_parsing_cli_and_shadow_check(self) -> None:
        decks = ["default", "stamina_build", "wisdom_build", "stamina_shadow", "wisdom_shadow"]
        arms = ["baseline", "p0", "apex"]
        seeds = list(range(61444, 61469))  # 25 seeds per deck (>= bon_k=10)

        with tempfile.TemporaryDirectory() as tmp:
            res_dir = Path(tmp) / "results"
            res_dir.mkdir()
            for d_idx, deck in enumerate(decks):
                for arm in arms:
                    bonus = 0 if arm == "baseline" else (120 if arm == "p0" else 420)
                    tail_boost = 0 if arm == "baseline" else (40 if arm == "p0" else 220)
                    # Introduce one early-end in p0 on wisdom_build to test violation flagging
                    def _turn_fn(i: int, _s: int, _arm: str = arm, _deck: str = deck) -> int:
                        if _arm == "p0" and _deck == "wisdom_build" and i == 3:
                            return 64
                        return 77

                    txt = self._make_bench_output(
                        seeds=seeds,
                        score_fn=lambda i, s, b=bonus, tb=tail_boost, di=d_idx: (
                            82000 + di * 300 + i * 250 + b + (tb if i >= 20 else 0)
                        ),
                        pt_fn=lambda i, s, b=bonus: 11500 + i * 10 + (b // 4),
                        turn_fn=_turn_fn,
                        mean_ms=1000.0 if arm == "baseline" else (1020.0 if arm == "p0" else 1085.0),
                        rollouts_per_game=60000.0 if arm != "apex" else 61200.0,
                        include_fusion=(deck == "default"),
                    )
                    out_file = res_dir / f"{arm}_{deck}.txt"
                    # Test UTF-16 BOM compatibility (PowerShell 5.1 `>` redirection) on one file
                    if arm == "apex" and deck == "default":
                        out_file.write_bytes(txt.encode("utf-16"))
                    else:
                        out_file.write_text(txt, encoding="utf-8")

                    if arm == "apex":
                        err_lines = [
                            f"apex[turn={t} ESS={0.60 + (t % 5) * 0.08:.2f} lam=0.12]"
                            for t in range(10, 20)
                        ]
                        (res_dir / f"{arm}_{deck}.err.txt").write_text(
                            "\n".join(err_lines) + "\n", encoding="utf-8"
                        )

            md_path = Path(tmp) / "out" / "report.md"
            json_path = Path(tmp) / "out" / "report.json"

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = main([
                    "--dir", str(res_dir),
                    "--arms", ",".join(arms),
                    "--decks", ",".join(decks),
                    "--baseline", "baseline",
                    "--out", str(md_path),
                    "--json-out", str(json_path),
                    "--bon-k", "10",
                    "--bootstrap", "400",
                    "--seed", "42",
                ])
            self.assertEqual(rc, 0)
            self.assertIn("Wrote Markdown report", buf.getvalue())
            self.assertTrue(md_path.exists())
            self.assertTrue(json_path.exists())

            report = json.loads(json_path.read_text(encoding="utf-8"))
            md_text = md_path.read_text(encoding="utf-8")

            self.assertEqual(report["meta"]["total_paired_games"], 5 * len(seeds))
            self.assertFalse(report["meta"]["all_zero_restart_ok"])
            self.assertTrue(report["meta"]["has_ess_diagnostics"])

            # Verify p0 early-end violation was caught, while apex & baseline are clean
            self.assertEqual(report["arm_totals"]["baseline"]["early_end_count"], 0)
            self.assertEqual(report["arm_totals"]["p0"]["early_end_count"], 1)
            self.assertEqual(report["arm_totals"]["apex"]["early_end_count"], 0)

            # Verify apex aggregate & shadow directional check
            apex_agg = report["comparisons"]["apex"]["aggregate"]
            self.assertGreater(apex_agg["bon"]["diff"], 400.0)
            self.assertGreater(apex_agg["quantiles"]["p95"]["diff"], 400.0)
            self.assertAlmostEqual(apex_agg["mean_ms"]["arm"], 1085.0, places=3)
            self.assertAlmostEqual(apex_agg["rollouts_per_game"]["arm"], 61200.0, places=3)
            self.assertIsNotNone(apex_agg["ess"])
            self.assertEqual(apex_agg["ess"]["count"], 50)
            self.assertAlmostEqual(apex_agg["ess"]["min"], 0.60, places=6)
            self.assertAlmostEqual(apex_agg["ess"]["median"], 0.76, places=6)

            apex_shadow = report["comparisons"]["apex"]["shadow_check"]
            self.assertEqual(apex_shadow["verdict"], "ALL_POSITIVE")
            self.assertTrue(apex_shadow["all_primary_positive"])
            self.assertFalse(apex_shadow["any_primary_sig_regression"])

            # Verify Markdown contains key sections and flags
            self.assertIn("VIOLATION DETECTED", md_text)
            self.assertIn("BoN(10)", md_text)
            self.assertIn("UCVaR10", md_text)
            self.assertIn("Aggregate (Centered)", md_text)
            self.assertIn("Blind Shadow Deck Directional Check", md_text)
            self.assertIn("ALL_POSITIVE", md_text)
            self.assertIn("ESS (med / p10 / min)", md_text)

    def test_ucvar_and_centered_aggregate_shift_invariance(self) -> None:
        # Exact continuous empirical UCVaR10: n=10 -> max; n=25 -> (x24+x23+0.5*x22)/2.5
        vals10 = [float(i) for i in range(1, 11)]
        self.assertAlmostEqual(ucvar_sorted(vals10, 0.10), 10.0, places=9)
        self.assertAlmostEqual(ucvar_sorted(vals10, 1.0), 5.5, places=9)
        vals25 = [float(i) for i in range(1, 26)]
        self.assertAlmostEqual(ucvar_sorted(vals25, 0.10), (25.0 + 24.0 + 0.5 * 23.0) / 2.5, places=9)

        # Deck baseline offset invariance for aggregate_centered
        seeds = list(range(100, 120))
        with tempfile.TemporaryDirectory() as tmp:
            d1 = Path(tmp) / "unshifted"
            d2 = Path(tmp) / "shifted"
            d1.mkdir()
            d2.mkdir()
            for deck, shift in (("default", 0), ("stamina_build", 4000)):
                for out_dir, extra_shift in ((d1, 0), (d2, shift)):
                    (out_dir / f"base_{deck}.txt").write_text(
                        self._make_bench_output(
                            seeds,
                            lambda i, _s, sh=extra_shift: 80000 + sh + i * 100,
                            lambda i, _s: 10000,
                            lambda i, _s: 77,
                        ),
                        encoding="utf-8",
                    )
                    (out_dir / f"arm_{deck}.txt").write_text(
                        self._make_bench_output(
                            seeds,
                            lambda i, _s, sh=extra_shift, dk=deck: (
                                80000 + sh + i * 100 + (300 if dk == "default" else -100)
                            ),
                            lambda i, _s: 10000,
                            lambda i, _s: 77,
                        ),
                        encoding="utf-8",
                    )
            r1 = analyze_experiment(d1, ["base", "arm"], ["default", "stamina_build"], "base", bon_k=10, bootstrap_iters=200)
            r2 = analyze_experiment(d2, ["base", "arm"], ["default", "stamina_build"], "base", bon_k=10, bootstrap_iters=200)
            c1 = r1["comparisons"]["arm"]["aggregate_centered"]
            c2 = r2["comparisons"]["arm"]["aggregate_centered"]
            self.assertAlmostEqual(c1["bon"]["diff"], c2["bon"]["diff"], places=6)
            self.assertAlmostEqual(c1["ucvar10"]["diff"], c2["ucvar10"]["diff"], places=6)
            self.assertAlmostEqual(c1["mean"]["diff"], c2["mean"]["diff"], places=6)


def run_self_test() -> int:
    """Run built-in unittest suite and return process exit code."""
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(_SelfTestSuite)
    runner = unittest.TextTestRunner(verbosity=2)
    res = runner.run(suite)
    return 0 if res.wasSuccessful() else 1


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint."""
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    if args.result_dir is None:
        parser.error("--dir is required unless --self-test is specified")
    if args.out is None:
        parser.error("--out is required unless --self-test is specified")

    try:
        arms = _parse_csv_list(args.arms, "--arms")
        decks = _parse_csv_list(args.decks, "--decks")
        shadow_decks = (
            _parse_csv_list(args.shadow_decks, "--shadow-decks")
            if args.shadow_decks.strip()
            else []
        )
        report = analyze_experiment(
            result_dir=args.result_dir,
            arms=arms,
            decks=decks,
            baseline=args.baseline.strip(),
            bon_k=args.bon_k,
            bootstrap_iters=args.bootstrap,
            bootstrap_seed=args.seed,
            shadow_decks=shadow_decks,
        )
    except (FileNotFoundError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    md_text = format_markdown(report)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(md_text, encoding="utf-8")

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )

    print(
        f"Wrote Markdown report to {args.out}"
        + (f" and JSON report to {args.json_out}" if args.json_out else "")
        + f" (paired games={report['meta']['total_paired_games']}, "
        + f"zero_restart_ok={report['meta']['all_zero_restart_ok']})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
