#!/usr/bin/env python3
"""纯 NumPy PKPO (max@K LOO) + CeSoR + PPO-Clip + 反向 KL 锚定闭环训练脚本。

针对 `DistilledPolicy` v4（`H=32`，1,985 参数纯栈 MLP 残差头）：
1. 从指定初始权重（如 `data/distilled_darc.toml` 或 ExIt 权重）无损反融标准化后热启（第 0 步残差逐位一致）；
2. 每轮在 3 套主训练卡组（`default` / `stamina_build` / `wisdom_build`，严禁影子卡组）上
   调用 `target/release/bench.exe rl-sample` 并行采样紧凑 `.rlsamp` 轨迹；
3. 按卡组独立计算精确无偏连续 `max@K` 留一优势（`lgamma` O(M) 前缀/后缀和），
   执行 CeSoR 退火 + PPO-Clip + 反向 KL 锚定 + 参考权重 L2 更新；
4. 导出 `version = 4` TOML（复用 `fit_distilled.py` 的标准化融合与格式化逻辑）。

用法示例：
    python scripts/train_peak_rollout.py --target-k 16 --out-dir benchmark/_local/p1_peak_rollout/k16
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import struct
import subprocess
import sys
import time
import tomllib
from typing import Sequence

import numpy as np

# 复用 scripts/fit_distilled.py 的结构常量、标准化融合与 TOML 格式化
SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from fit_distilled import (  # noqa: E402
    CAND_DIM,
    N_GROUPS,
    RESIDUAL_CLAMP,
    STATE_DIM,
    VERSION,
    _segmented_softmax,
    format_v3_toml,
    fuse_standardization,
    predict_residuals_raw,
)

RLSAMP_MAGIC = b"MRLSAMP1"
RLSAMP_VERSION = 1
HEADER_FMT = "<8sIIIfQQQ"
HEADER_SIZE = struct.calcsize(HEADER_FMT)
assert HEADER_SIZE == 48

GAME_DTYPE = np.dtype(
    [
        ("seed", "<u8"),
        ("score", "<i4"),
        ("pt", "<i4"),
        ("turn", "<i4"),
        ("career_failed", "<u4"),
    ]
)
DEC_DTYPE = np.dtype(
    [
        ("game_idx", "<u4"),
        ("row_start", "<u4"),
        ("n_cands", "<u2"),
        ("chosen_local", "<u2"),
        ("beh_logp", "<f4"),
        ("state", "<f4", (STATE_DIM,)),
    ]
)
CAND_DTYPE = np.dtype(
    [
        ("group", "<u4"),
        ("hand_base", "<f4"),
        ("cand", "<f4", (CAND_DIM,)),
    ]
)

# 仅允许 3 套主训练卡组；严禁影子卡组进入训练循环
TRAIN_DECKS: dict[str, str] = {
    "default": "303174,303114,303244,303224,303204,303234",
    "stamina_build": "303114,303004,303244,303224,303194,303234",
    "wisdom_build": "303114,303244,303224,303194,303204,303234",
}

DEFAULT_K_SCHEDULES: dict[int, list[int]] = {
    1: [1] * 12,
    8: [1, 1, 2, 2, 4, 4, 6, 6, 8, 8, 8, 8],
    16: [1, 1, 2, 4, 6, 8, 10, 12, 14, 16, 16, 16],
}


def load_v3_toml(path: Path) -> dict:
    """加载 `version = 3` 的 `distilled.toml` 原始（已融合标准化）权重。"""
    raw = tomllib.loads(path.read_text(encoding="utf-8-sig"))
    ver = int(raw["version"])
    if ver != VERSION:
        raise ValueError(f"不支持的权重版本 version={ver}（期望 {VERSION}）")
    hidden = int(raw["hidden"])
    w_state = np.asarray(raw["w_state"], dtype=np.float64)
    w_cand = np.asarray(raw["w_cand"], dtype=np.float64)
    group_bias = np.asarray(raw["group_bias"], dtype=np.float64)
    b1 = np.asarray(raw["b1"], dtype=np.float64)
    w2 = np.asarray(raw["w2"], dtype=np.float64)
    b2 = float(raw["b2"])
    if w_state.shape != (hidden, STATE_DIM):
        raise ValueError(f"w_state 形状非法: {w_state.shape}")
    if w_cand.shape != (hidden, CAND_DIM):
        raise ValueError(f"w_cand 形状非法: {w_cand.shape}")
    if group_bias.shape != (N_GROUPS, hidden):
        raise ValueError(f"group_bias 形状非法: {group_bias.shape}")
    if b1.shape != (hidden,) or w2.shape != (hidden,):
        raise ValueError(f"b1/w2 形状非法: {b1.shape} / {w2.shape}")
    return {
        "hidden": hidden,
        "w_state": w_state,
        "w_cand": w_cand,
        "group_bias": group_bias,
        "b1": b1,
        "w2": w2,
        "b2": b2,
    }


def unfuse_standardization(
    fused: dict,
    stats: tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray],
    out_scale: float,
) -> dict:
    """将已融合标准化的 v3 权重无损反融回标准化输入与 `out_scale` 缩放输出空间。"""
    s_mean, s_std, c_mean, c_std = stats
    w_state_std = fused["w_state"] * s_std[None, :]
    w_cand_std = fused["w_cand"] * c_std[None, :]
    b1_std = fused["b1"] + fused["w_state"] @ s_mean + fused["w_cand"] @ c_mean
    return {
        "w_state": w_state_std.astype(np.float64).copy(),
        "w_cand": w_cand_std.astype(np.float64).copy(),
        "group_bias": fused["group_bias"].astype(np.float64).copy(),
        "b1": b1_std.astype(np.float64).copy(),
        "w2": (fused["w2"] / out_scale).astype(np.float64).copy(),
        "b2": np.array(float(fused["b2"]) / out_scale, dtype=np.float64),
    }


def export_params_to_fused(
    params: dict,
    stats: tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray],
    out_scale: float,
) -> dict:
    """将标准化训练参数还原 `out_scale` 并融回特征标准化，得到 Rust 推理同源权重。"""
    scaled = {
        "w_state": params["w_state"],
        "w_cand": params["w_cand"],
        "group_bias": params["group_bias"],
        "b1": params["b1"],
        "w2": params["w2"] * out_scale,
        "b2": float(params["b2"]) * out_scale,
    }
    return fuse_standardization(scaled, stats)


def load_rlsamp(path: Path) -> dict:
    """零拷贝读取 `bench rl-sample` 导出的 `.rlsamp` v1 二进制文件。"""
    buf = path.read_bytes()
    if len(buf) < HEADER_SIZE:
        raise ValueError(f".rlsamp 文件过短（{len(buf)} < {HEADER_SIZE}）: {path}")
    magic, version, state_dim, cand_dim, temp_f32, n_games, n_decs, n_rows = struct.unpack_from(
        HEADER_FMT, buf, 0
    )
    if magic != RLSAMP_MAGIC:
        raise ValueError(f".rlsamp 魔数不匹配: {magic!r}")
    if version != RLSAMP_VERSION:
        raise ValueError(f".rlsamp 版本不匹配: {version}")
    if state_dim != STATE_DIM or cand_dim != CAND_DIM:
        raise ValueError(f".rlsamp 特征维度不匹配: ({state_dim}, {cand_dim})")

    expected = (
        HEADER_SIZE
        + n_games * GAME_DTYPE.itemsize
        + n_decs * DEC_DTYPE.itemsize
        + n_rows * CAND_DTYPE.itemsize
    )
    if len(buf) != expected:
        raise ValueError(f".rlsamp 字节数不匹配: 实得 {len(buf)}, 期望 {expected}")

    off = HEADER_SIZE
    games = np.frombuffer(buf, dtype=GAME_DTYPE, count=n_games, offset=off).copy()
    off += n_games * GAME_DTYPE.itemsize
    decs = np.frombuffer(buf, dtype=DEC_DTYPE, count=n_decs, offset=off).copy()
    off += n_decs * DEC_DTYPE.itemsize
    cands = np.frombuffer(buf, dtype=CAND_DTYPE, count=n_rows, offset=off).copy()

    return {
        "temp": float(temp_f32),
        "games": games,
        "decs": decs,
        "cands": cands,
    }


def _log_binom(n: int, k: int) -> float:
    if k < 0 or k > n:
        return -math.inf
    return math.lgamma(n + 1) - math.lgamma(k + 1) - math.lgamma(n - k + 1)


def exact_bon_k(scores: np.ndarray, k: int) -> float:
    """精确无偏 U-statistic 估计 `E[max(R_1, ..., R_k)]`。"""
    arr = np.sort(np.asarray(scores, dtype=np.float64))
    m = len(arr)
    if m == 0:
        return 0.0
    k_eff = max(1, min(int(k), m))
    if k_eff == 1:
        return float(np.mean(arr))
    log_denom = _log_binom(m, k_eff)
    total = 0.0
    for j in range(k_eff - 1, m):
        w = math.exp(_log_binom(j, k_eff - 1) - log_denom)
        total += w * float(arr[j])
    return total


def pkpo_max_k_loo_advantages(scores: Sequence[float] | np.ndarray, k: int) -> np.ndarray:
    """计算精确无偏连续 `max@K` 留一优势（O(M) 前缀/后缀和，严格零和、并列置换不变）。

    对于升序排列的 M 局终局分 R_(0) <= ... <= R_(M-1)：
        A_(i)^(K) = K * (E[max(S) | i in S] - E[max(S) | i not in S])
    其中 S 为规模 K 的均匀随机子集（1 <= K <= M - 1）。
    当 K = 1 时精确退化为 R_i - mean(R_{-i})。
    """
    arr = np.asarray(scores, dtype=np.float64)
    m = len(arr)
    if m < 2:
        return np.zeros(m, dtype=np.float64)
    k_eff = max(1, min(int(k), m - 1))

    order = np.argsort(arr, kind="mergesort")
    r_sorted = arr[order]

    if k_eff == 1:
        total = float(np.sum(r_sorted))
        e_in = r_sorted
        e_out = (total - r_sorted) / float(m - 1)
        adv_sorted = e_in - e_out
    else:
        log_denom_in = _log_binom(m - 1, k_eff - 1)
        log_denom_out = _log_binom(m - 1, k_eff)

        # 1) e_in[i] = P(i is max | i in S) * R_(i) + sum_{j=max(i+1, K-1)}^{M-1} P(j is max | i in S) * R_(j)
        w_self = np.zeros(m, dtype=np.float64)
        w_gt_in = np.zeros(m, dtype=np.float64)
        for j in range(k_eff - 1, m):
            w_self[j] = math.exp(_log_binom(j, k_eff - 1) - log_denom_in)
            w_gt_in[j] = math.exp(_log_binom(j - 1, k_eff - 2) - log_denom_in)

        term_gt_in = w_gt_in * r_sorted
        suffix_in = np.zeros(m + 1, dtype=np.float64)
        suffix_in[:m] = np.cumsum(term_gt_in[::-1])[::-1]
        e_in = w_self * r_sorted + suffix_in[1:]

        # 2) e_out[i] = sum_{j=K-1}^{i-1} C(j, K-1)/C(M-1, K) * R_(j)
        #             + sum_{j=max(i+1, K)}^{M-1} C(j-1, K-1)/C(M-1, K) * R_(j)
        w_lt_out = np.zeros(m, dtype=np.float64)
        w_gt_out = np.zeros(m, dtype=np.float64)
        for j in range(k_eff - 1, m):
            w_lt_out[j] = math.exp(_log_binom(j, k_eff - 1) - log_denom_out)
        for j in range(k_eff, m):
            w_gt_out[j] = math.exp(_log_binom(j - 1, k_eff - 1) - log_denom_out)

        prefix_out = np.zeros(m + 1, dtype=np.float64)
        prefix_out[1:] = np.cumsum(w_lt_out * r_sorted)
        suffix_out = np.zeros(m + 1, dtype=np.float64)
        suffix_out[:m] = np.cumsum((w_gt_out * r_sorted)[::-1])[::-1]
        e_out = prefix_out[:m] + suffix_out[1:]

        adv_sorted = float(k_eff) * (e_in - e_out)

    # 并列分数取均值，确保完全置换不变
    i = 0
    while i < m:
        j = i + 1
        while j < m and r_sorted[j] == r_sorted[i]:
            j += 1
        if j - i > 1:
            adv_sorted[i:j] = float(np.mean(adv_sorted[i:j]))
        i = j

    adv = np.empty(m, dtype=np.float64)
    adv[order] = adv_sorted
    return adv


def _segmented_log_softmax(
    logits: np.ndarray, starts: np.ndarray, dec_ids: np.ndarray
) -> tuple[np.ndarray, np.ndarray]:
    max_per_dec = np.maximum.reduceat(logits, starts)
    shifted = logits - max_per_dec[dec_ids]
    exps = np.exp(shifted)
    sum_per_dec = np.add.reduceat(exps, starts)
    log_z = np.log(sum_per_dec)
    log_q = shifted - log_z[dec_ids]
    q = exps / sum_per_dec[dec_ids]
    return log_q, q


def pack_rl_batch(
    deck_samples: list[tuple[str, dict]],
    k_val: int,
    ref_fused: dict,
    temp: float,
    stats: tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray] | None = None,
) -> tuple[dict, tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray], dict]:
    """合并多卡组 `.rlsamp` 批次、计算卡组内标准化 PKPO 优势与参考策略 `log_q_ref`。"""
    n_decks = len(deck_samples)
    if n_decks == 0:
        raise ValueError("空采样批次")

    states_parts: list[np.ndarray] = []
    cands_parts: list[np.ndarray] = []
    groups_parts: list[np.ndarray] = []
    hb_parts: list[np.ndarray] = []
    starts_parts: list[np.ndarray] = []
    counts_parts: list[np.ndarray] = []
    chosen_row_parts: list[np.ndarray] = []
    beh_logp_parts: list[np.ndarray] = []
    adv_parts: list[np.ndarray] = []
    dec_weight_parts: list[np.ndarray] = []

    deck_metrics: dict[str, dict] = {}
    row_offset = 0

    for deck_name, samp in deck_samples:
        games = samp["games"]
        decs = samp["decs"]
        cands = samp["cands"]
        n_decs = len(decs)
        n_rows = len(cands)
        if n_decs == 0 or n_rows == 0:
            raise ValueError(f"卡组 {deck_name} 未采样到有效普通决策")

        scores = games["score"].astype(np.float64)
        early_end = int(np.sum(games["career_failed"] != 0))
        raw_adv = pkpo_max_k_loo_advantages(scores, k_val)
        adv_std = float(np.std(raw_adv))
        norm_adv = raw_adv / (adv_std + 1e-8)

        counts = decs["n_cands"].astype(np.int64)
        local_starts = decs["row_start"].astype(np.int64)
        starts = local_starts + row_offset
        chosen_row = starts + decs["chosen_local"].astype(np.int64)
        dec_game_idx = decs["game_idx"].astype(np.int64)

        # 将每条决策的 state[12] 展开到候选行
        dec_states = decs["state"].astype(np.float64)
        row_states = np.repeat(dec_states, counts, axis=0)

        states_parts.append(row_states)
        cands_parts.append(cands["cand"].astype(np.float64))
        groups_parts.append(cands["group"].astype(np.int64))
        hb_parts.append(cands["hand_base"].astype(np.float64))
        starts_parts.append(starts)
        counts_parts.append(counts)
        chosen_row_parts.append(chosen_row)
        beh_logp_parts.append(decs["beh_logp"].astype(np.float64))
        adv_parts.append(norm_adv[dec_game_idx])
        dec_weight_parts.append(np.full(n_decs, 1.0 / (n_decks * n_decs), dtype=np.float64))

        deck_metrics[deck_name] = {
            "games": int(len(games)),
            "decisions": int(n_decs),
            "early_end": early_end,
            "mean": float(np.mean(scores)),
            "p50": float(np.percentile(scores, 50)),
            "p90": float(np.percentile(scores, 90)),
            "p95": float(np.percentile(scores, 95)),
            "bon_k": exact_bon_k(scores, k_val),
            "bon_20": exact_bon_k(scores, 20),
            "pt_mean": float(np.mean(games["pt"].astype(np.float64))),
        }
        row_offset += n_rows

    states_raw = np.concatenate(states_parts, axis=0)
    cands_raw = np.concatenate(cands_parts, axis=0)
    groups = np.concatenate(groups_parts, axis=0)
    hand_base = np.concatenate(hb_parts, axis=0)
    starts = np.concatenate(starts_parts, axis=0)
    counts = np.concatenate(counts_parts, axis=0)
    n_dec = len(starts)
    dec_ids = np.repeat(np.arange(n_dec, dtype=np.int64), counts)
    chosen_row = np.concatenate(chosen_row_parts, axis=0)
    beh_logp = np.concatenate(beh_logp_parts, axis=0)
    adv = np.concatenate(adv_parts, axis=0)
    dec_weights = np.concatenate(dec_weight_parts, axis=0)

    if stats is None:
        s_mean = np.mean(states_raw, axis=0)
        s_std = np.std(states_raw, axis=0)
        s_std = np.where(s_std > 1e-5, s_std, 1.0)
        c_mean = np.mean(cands_raw, axis=0)
        c_std = np.std(cands_raw, axis=0)
        c_std = np.where(c_std > 1e-5, c_std, 1.0)
        stats = (s_mean, s_std, c_mean, c_std)

    s_mean, s_std, c_mean, c_std = stats
    S = (states_raw - s_mean[None, :]) / s_std[None, :]
    C = (cands_raw - c_mean[None, :]) / c_std[None, :]

    # 预计算参考策略（data/distilled_darc.toml）的 log_q_ref 与 argmax
    ref_res = predict_residuals_raw(
        {"states": states_raw, "cands": cands_raw, "groups": groups}, ref_fused
    )
    ref_logits = (hand_base + ref_res) / temp
    log_q_ref, _ = _segmented_log_softmax(ref_logits, starts, dec_ids)

    batch = {
        "n_dec": n_dec,
        "total_rows": len(groups),
        "S": S,
        "C": C,
        "G": groups,
        "hand_base": hand_base,
        "starts": starts,
        "counts": counts,
        "dec_ids": dec_ids,
        "chosen_row": chosen_row,
        "beh_logp": beh_logp,
        "adv": adv,
        "dec_weights": dec_weights,
        "log_q_ref": log_q_ref,
        "ref_scores": hand_base + ref_res,
    }
    return batch, stats, deck_metrics


def ppo_kl_loss_and_grads(
    params: dict,
    ref_params: dict,
    batch: dict,
    temp: float,
    out_scale: float,
    clip_eps: float,
    beta_kl: float,
    l2_anchor: float,
) -> tuple[float, dict, dict]:
    """计算 PPO-Clip + 反向 KL 锚定 + 参考权重 L2 的精确损失与解析梯度。"""
    S = batch["S"]
    C = batch["C"]
    G = batch["G"]
    hb = batch["hand_base"]
    starts = batch["starts"]
    dec_ids = batch["dec_ids"]
    chosen_row = batch["chosen_row"]
    beh_logp = batch["beh_logp"]
    adv = batch["adv"]
    dec_w = batch["dec_weights"]
    log_q_ref = batch["log_q_ref"]

    pre = (
        params["b1"][None, :]
        + S @ params["w_state"].T
        + C @ params["w_cand"].T
        + params["group_bias"][G]
    )
    mask = pre > 0.0
    h = np.where(mask, pre, 0.0)
    raw_res = h @ params["w2"] + float(params["b2"])
    res_unclipped = raw_res * out_scale
    in_range = (res_unclipped > -RESIDUAL_CLAMP) & (res_unclipped < RESIDUAL_CLAMP)
    res = np.clip(res_unclipped, -RESIDUAL_CLAMP, RESIDUAL_CLAMP)

    logits = (hb + res) / temp
    log_q, q = _segmented_log_softmax(logits, starts, dec_ids)

    # 1) PPO-Clip 损失与梯度
    log_ratio = np.clip(log_q[chosen_row] - beh_logp, -20.0, 20.0)
    ratio = np.exp(log_ratio)
    ratio_clipped = np.clip(ratio, 1.0 - clip_eps, 1.0 + clip_eps)
    surr1 = ratio * adv
    surr2 = ratio_clipped * adv
    ppo_loss = float(-np.sum(dec_w * np.minimum(surr1, surr2)))

    # min(surr1, surr2) 对 ratio 有非零梯度的严格条件
    active = np.where(adv >= 0.0, ratio <= (1.0 + clip_eps), ratio >= (1.0 - clip_eps))
    clip_frac = float(np.mean(~active))
    w_ppo_dec = np.where(active, -dec_w * ratio * adv, 0.0)

    # dL_ppo / d(logits) = w_ppo_dec[d] * (1[row == chosen_row] - q)
    d_logit_ppo = -w_ppo_dec[dec_ids] * q
    d_logit_ppo[chosen_row] += w_ppo_dec

    # 2) 反向 KL(q || q_ref) 损失与精确解析梯度
    log_diff = log_q - log_q_ref
    kl_per_dec = np.add.reduceat(q * log_diff, starts)
    mean_kl = float(np.sum(dec_w * kl_per_dec))
    kl_loss = beta_kl * mean_kl
    d_logit_kl = (beta_kl * dec_w[dec_ids]) * q * (log_diff - kl_per_dec[dec_ids])

    d_logit = d_logit_ppo + d_logit_kl
    d_raw = np.where(in_range, d_logit * (out_scale / temp), 0.0)

    # 3) 反向传播 + 参考权重 L2 锚定
    l2_loss = 0.0
    for k in params:
        diff = params[k] - ref_params[k]
        l2_loss += 0.5 * l2_anchor * float(np.sum(diff * diff))

    g_w2 = h.T @ d_raw + l2_anchor * (params["w2"] - ref_params["w2"])
    g_b2 = np.array(
        float(np.sum(d_raw)) + l2_anchor * float(params["b2"] - ref_params["b2"]),
        dtype=np.float64,
    )
    d_h = d_raw[:, None] * params["w2"][None, :]
    d_pre = np.where(mask, d_h, 0.0)

    g_w_state = d_pre.T @ S + l2_anchor * (params["w_state"] - ref_params["w_state"])
    g_w_cand = d_pre.T @ C + l2_anchor * (params["w_cand"] - ref_params["w_cand"])
    g_b1 = np.sum(d_pre, axis=0) + l2_anchor * (params["b1"] - ref_params["b1"])
    g_gb = np.zeros_like(params["group_bias"])
    np.add.at(g_gb, G, d_pre)
    g_gb += l2_anchor * (params["group_bias"] - ref_params["group_bias"])

    grads = {
        "w_state": g_w_state,
        "w_cand": g_w_cand,
        "group_bias": g_gb,
        "b1": g_b1,
        "w2": g_w2,
        "b2": g_b2,
    }
    total_loss = ppo_loss + kl_loss + l2_loss

    # 观测当前确定性 argmax 与参考策略一致率
    cur_scores = hb + res
    ref_scores = batch["ref_scores"]
    n_dec = batch["n_dec"]
    counts = batch["counts"]
    agree = 0
    for i in range(n_dec):
        st = int(starts[i])
        ed = st + int(counts[i])
        if int(np.argmax(cur_scores[st:ed])) == int(np.argmax(ref_scores[st:ed])):
            agree += 1
    info = {
        "total_loss": total_loss,
        "ppo_loss": ppo_loss,
        "kl_loss": kl_loss,
        "mean_kl": mean_kl,
        "clip_frac": clip_frac,
        "top1_agree_ref": agree / max(n_dec, 1),
        "res_abs_p99": float(np.percentile(np.abs(res), 99)),
        "res_max_abs": float(np.max(np.abs(res))),
    }
    return total_loss, grads, info


def clip_grad_norm(grads: dict, max_norm: float) -> float:
    sq = sum(float(np.sum(v * v)) for v in grads.values())
    norm = math.sqrt(sq)
    if max_norm > 0.0 and norm > max_norm:
        scale = max_norm / (norm + 1e-12)
        for k in grads:
            grads[k] = grads[k] * scale
    return norm


def run_rust_sampler(
    bench_exe: Path,
    repo_root: Path,
    cards: str,
    games: int,
    seed: int,
    temp: float,
    policy_path: Path,
    out_path: Path,
    threads: int | None,
    advice_head_path: Path | None = None,
) -> str:
    cmd = [
        str(bench_exe),
        "rl-sample",
        "--games",
        str(games),
        "--seed",
        str(seed),
        "--temp",
        f"{temp:.6g}",
        "--cards",
        cards,
        "--policy",
        str(policy_path),
        "--out",
        str(out_path),
    ]
    if advice_head_path is not None:
        cmd += ["--advice-head", str(advice_head_path)]
    if threads is not None and threads > 0:
        cmd += ["--threads", str(threads)]
    proc = subprocess.run(
        cmd,
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"bench rl-sample 失败 (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"STDERR:\n{proc.stderr[:2000]}"
        )
    return proc.stdout.strip()


def format_peak_toml(fused: dict, meta: dict) -> str:
    """复用 `fit_distilled.format_v3_toml` 格式，在文件头写入 PKPO/CeSoR 训练摘要。"""
    dummy_summary = {
        "total_games": meta["total_games"],
        "total_decisions": meta["total_decisions"],
        "best_tau": meta["temp"],
        "best_l2": meta["l2_anchor"],
        "final_epochs": meta["iter"],
        "best_cv": None,
    }
    body = format_v3_toml(fused, dummy_summary)
    header = (
        f"# P1 冲顶 Rollout 权重 v{VERSION}（PKPO max@K LOO + CeSoR；由 scripts/train_peak_rollout.py 训练）\n"
        f"# target_k={meta['target_k']}, iter={meta['iter']}/{meta['iters']}, "
        f"temp={meta['temp']:g}, beta_kl={meta['beta_kl']:g}, clip_eps={meta['clip_eps']:g}, "
        f"kl={meta['mean_kl']:.4f}, agree_ref={meta['top1_agree_ref']*100:.2f}%\n"
    )
    # 替换 fit_distilled 默认第 1 行注释
    lines = body.splitlines()
    return header + "\n".join(lines[1:]) + "\n"


def resolve_k_schedule(target_k: int, iters: int, custom: str | None) -> list[int]:
    if custom:
        vals = [int(x.strip()) for x in custom.split(",") if x.strip()]
        if len(vals) != iters:
            raise ValueError(f"--k-schedule 长度 ({len(vals)}) 必须等于 --iters ({iters})")
        if any(v < 1 for v in vals):
            raise ValueError("--k-schedule 元素必须 >= 1")
        return vals
    if target_k in DEFAULT_K_SCHEDULES and iters == len(DEFAULT_K_SCHEDULES[target_k]):
        return list(DEFAULT_K_SCHEDULES[target_k])
    if target_k <= 1 or iters <= 1:
        return [max(1, target_k)] * iters
    # 通用 CeSoR 线性退火：前 2 轮热启 K=1，中间平滑拉升至 target_k，末 3 轮稳定在 target_k
    sched: list[int] = []
    warmup = min(2, max(0, iters - 2))
    hold = min(3, max(1, iters // 4))
    ramp = max(1, iters - warmup - hold)
    for t in range(iters):
        if t < warmup:
            sched.append(1)
        elif t >= warmup + ramp:
            sched.append(target_k)
        else:
            frac = (t - warmup + 1) / ramp
            sched.append(max(1, int(round(1 + (target_k - 1) * frac))))
    return sched


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--target-k", type=int, default=8, help="目标 max@K（如 1 / 8 / 16）")
    p.add_argument("--iters", type=int, default=12, help="闭环采样-更新总轮数（默认 12）")
    p.add_argument("--k-schedule", type=str, default=None, help="可选逗号分隔 CeSoR K 退火表")
    p.add_argument("--games", type=int, default=1024, help="每轮每训练卡组采样局数（默认 1024）")
    p.add_argument("--seed", type=int, default=40_000_000, help="训练起始种子块（默认 40,000,000）")
    p.add_argument("--temp", type=float, default=200.0, help="Softmax 探索温度（默认 200.0）")
    p.add_argument("--ppo-epochs", type=int, default=4, help="每轮 PPO 迭代步数（默认 4）")
    p.add_argument("--clip-eps", type=float, default=0.2, help="PPO 裁剪系数（默认 0.2）")
    p.add_argument("--beta-kl", type=float, default=0.05, help="反向 KL 锚定权重（默认 0.05）")
    p.add_argument("--l2-anchor", type=float, default=1e-4, help="参考权重 L2 正则（默认 1e-4）")
    p.add_argument("--lr", type=float, default=3e-3, help="Adam 初始学习率（默认 3e-3）")
    p.add_argument("--max-grad-norm", type=float, default=1.0, help="全局梯度范数裁剪（默认 1.0）")
    p.add_argument(
        "--decks",
        type=str,
        default="default,stamina_build,wisdom_build",
        help="训练卡组（逗号分隔，仅允许主卡组，禁止 shadow）",
    )
    p.add_argument("--init-policy", type=Path, default=Path("data/distilled_darc.toml"), help="热启与 KL 锚定权重路径")
    p.add_argument("--advice-head", type=Path, default=None, help="可选：采样时挂载的教诲头权重路径（透传给 bench rl-sample）")
    p.add_argument("--bench-exe", type=Path, default=Path("target/release/bench.exe"), help="Release bench 可执行文件")
    p.add_argument("--threads", type=int, default=0, help="Rust 采样线程数（0=自动）")
    p.add_argument("--keep-samples", action="store_true", help="保留中间 .rlsamp 二进制（默认每轮覆盖节省空间）")
    p.add_argument("--out-dir", type=Path, required=True, help="输出目录（保存 iter_*.toml / final.toml / history.json）")
    return p


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    repo_root = Path.cwd().resolve()
    bench_exe = args.bench_exe if args.bench_exe.is_absolute() else (repo_root / args.bench_exe)
    init_policy_path = args.init_policy if args.init_policy.is_absolute() else (repo_root / args.init_policy)
    advice_head_path = (
        None
        if args.advice_head is None
        else (args.advice_head if args.advice_head.is_absolute() else (repo_root / args.advice_head))
    )
    out_dir = args.out_dir if args.out_dir.is_absolute() else (repo_root / args.out_dir)

    if not bench_exe.exists():
        sys.exit(f"ERROR: 找不到 bench 可执行文件: {bench_exe}（请先 cargo build --release --offline -p matsuri-tools --bin bench）")
    if not init_policy_path.exists():
        sys.exit(f"ERROR: 找不到初始蒸馏权重: {init_policy_path}")
    if advice_head_path is not None and not advice_head_path.exists():
        sys.exit(f"ERROR: 找不到教诲头权重: {advice_head_path}")

    deck_names = [d.strip() for d in args.decks.split(",") if d.strip()]
    if not deck_names:
        sys.exit("ERROR: --decks 不能为空")
    for name in deck_names:
        if "shadow" in name.lower():
            sys.exit(f"ERROR: 严禁将盲测影子卡组 {name!r} 加入训练集！")
        if name not in TRAIN_DECKS:
            sys.exit(f"ERROR: 未知训练卡组 {name!r}（可选: {', '.join(TRAIN_DECKS)}）")

    k_schedule = resolve_k_schedule(args.target_k, args.iters, args.k_schedule)
    out_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir = out_dir / "_samples"
    tmp_dir.mkdir(parents=True, exist_ok=True)

    ref_fused = load_v3_toml(init_policy_path)
    out_scale = float(args.temp)
    current_policy_path = init_policy_path

    stats: tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray] | None = None
    params: dict | None = None
    ref_params: dict | None = None
    m_state: dict[str, np.ndarray] = {}
    v_state: dict[str, np.ndarray] = {}
    adam_step = 0
    beta1, beta2, adam_eps = 0.9, 0.999, 1e-8
    total_steps = args.iters * args.ppo_epochs

    history: list[dict] = []
    t0_all = time.time()
    print(
        f"Start PKPO+CeSoR training: target_k={args.target_k}, iters={args.iters}, "
        f"games/deck={args.games}, decks={deck_names}, temp={args.temp:g}, "
        f"beta_kl={args.beta_kl:g}, lr={args.lr:g}",
        flush=True,
    )
    print(f"  k_schedule = {k_schedule}", flush=True)

    for it in range(1, args.iters + 1):
        t0_it = time.time()
        k_val = k_schedule[it - 1]
        deck_samples: list[tuple[str, dict]] = []
        for d_idx, deck_name in enumerate(deck_names):
            iter_seed = args.seed + (it - 1) * 100_000 + d_idx * 10_000
            samp_name = f"iter{it:02d}_{deck_name}.rlsamp" if args.keep_samples else f"cur_{deck_name}.rlsamp"
            samp_path = tmp_dir / samp_name
            run_rust_sampler(
                bench_exe=bench_exe,
                repo_root=repo_root,
                cards=TRAIN_DECKS[deck_name],
                games=args.games,
                seed=iter_seed,
                temp=args.temp,
                policy_path=current_policy_path,
                out_path=samp_path,
                threads=args.threads if args.threads > 0 else None,
                advice_head_path=advice_head_path,
            )
            deck_samples.append((deck_name, load_rlsamp(samp_path)))
            if not args.keep_samples and samp_path.exists():
                samp_path.unlink()

        t_samp = time.time() - t0_it
        batch, stats, deck_metrics = pack_rl_batch(
            deck_samples, k_val=k_val, ref_fused=ref_fused, temp=args.temp, stats=stats
        )

        if params is None:
            ref_params = unfuse_standardization(ref_fused, stats, out_scale=out_scale)
            params = {k: v.copy() for k, v in ref_params.items()}
            m_state = {k: np.zeros_like(v) for k, v in params.items()}
            v_state = {k: np.zeros_like(v) for k, v in params.items()}

        assert ref_params is not None
        last_info: dict = {}
        last_gnorm = 0.0
        for _ in range(args.ppo_epochs):
            adam_step += 1
            _, grads, last_info = ppo_kl_loss_and_grads(
                params=params,
                ref_params=ref_params,
                batch=batch,
                temp=args.temp,
                out_scale=out_scale,
                clip_eps=args.clip_eps,
                beta_kl=args.beta_kl,
                l2_anchor=args.l2_anchor,
            )
            last_gnorm = clip_grad_norm(grads, args.max_grad_norm)
            step_lr = args.lr * (0.2 + 0.8 * 0.5 * (1.0 + math.cos(math.pi * adam_step / total_steps)))
            bc1 = 1.0 - beta1**adam_step
            bc2 = 1.0 - beta2**adam_step
            for k in params:
                m_state[k] = beta1 * m_state[k] + (1.0 - beta1) * grads[k]
                v_state[k] = beta2 * v_state[k] + (1.0 - beta2) * (grads[k] * grads[k])
                params[k] -= step_lr * (m_state[k] / bc1) / (np.sqrt(v_state[k] / bc2) + adam_eps)

        fused_now = export_params_to_fused(params, stats, out_scale=out_scale)
        for key in ("w_state", "w_cand", "group_bias", "b1", "w2"):
            if not np.all(np.isfinite(fused_now[key])):
                sys.exit(f"ERROR: iter {it} 权重 {key} 出现 NaN/Inf")
        if not math.isfinite(fused_now["b2"]):
            sys.exit(f"ERROR: iter {it} b2 出现 NaN/Inf")

        meta = {
            "target_k": args.target_k,
            "k_now": k_val,
            "iter": it,
            "iters": args.iters,
            "total_games": args.games * len(deck_names),
            "total_decisions": batch["n_dec"],
            "temp": args.temp,
            "beta_kl": args.beta_kl,
            "clip_eps": args.clip_eps,
            "l2_anchor": args.l2_anchor,
            "mean_kl": last_info["mean_kl"],
            "top1_agree_ref": last_info["top1_agree_ref"],
        }
        iter_toml = out_dir / f"iter_{it:02d}.toml"
        iter_toml.write_text(format_peak_toml(fused_now, meta), encoding="utf-8", newline="\n")
        current_policy_path = iter_toml

        macro_mean = float(np.mean([m["mean"] for m in deck_metrics.values()]))
        macro_p90 = float(np.mean([m["p90"] for m in deck_metrics.values()]))
        macro_p95 = float(np.mean([m["p95"] for m in deck_metrics.values()]))
        macro_bon20 = float(np.mean([m["bon_20"] for m in deck_metrics.values()]))
        total_early = sum(m["early_end"] for m in deck_metrics.values())
        elapsed_it = time.time() - t0_it

        row = {
            "iter": it,
            "k": k_val,
            "sample_s": round(t_samp, 2),
            "total_s": round(elapsed_it, 2),
            "macro_mean": round(macro_mean, 1),
            "macro_p90": round(macro_p90, 1),
            "macro_p95": round(macro_p95, 1),
            "macro_bon20": round(macro_bon20, 1),
            "early_end": total_early,
            "grad_norm": round(last_gnorm, 4),
            **{k: round(float(v), 6) for k, v in last_info.items()},
            "per_deck": deck_metrics,
        }
        history.append(row)
        print(
            f"[iter {it:02d}/{args.iters:02d} K={k_val:2d}] "
            f"mean={macro_mean:7.1f} p90={macro_p90:7.1f} p95={macro_p95:7.1f} BoN20={macro_bon20:7.1f} "
            f"early={total_early} | kl={last_info['mean_kl']:.4f} agree={last_info['top1_agree_ref']*100:5.1f}% "
            f"clip={last_info['clip_frac']*100:4.1f}% res99={last_info['res_abs_p99']:5.1f} "
            f"({t_samp:.1f}s/{elapsed_it:.1f}s)",
            flush=True,
        )

    # 写出最终权重 final.toml 与训练日志 history.json
    final_toml = out_dir / "final.toml"
    final_toml.write_text(current_policy_path.read_text(encoding="utf-8"), encoding="utf-8", newline="\n")
    (out_dir / "history.json").write_text(
        json.dumps(
            {
                "config": {
                    "target_k": args.target_k,
                    "iters": args.iters,
                    "k_schedule": k_schedule,
                    "games_per_deck": args.games,
                    "seed": args.seed,
                    "temp": args.temp,
                    "ppo_epochs": args.ppo_epochs,
                    "clip_eps": args.clip_eps,
                    "beta_kl": args.beta_kl,
                    "l2_anchor": args.l2_anchor,
                    "lr": args.lr,
                    "decks": deck_names,
                    "init_policy": str(init_policy_path),
                    "advice_head": str(advice_head_path) if advice_head_path is not None else None,
                },
                "elapsed_s": round(time.time() - t0_all, 2),
                "history": history,
            },
            ensure_ascii=False,
            indent=2,
        ),
        encoding="utf-8",
        newline="\n",
    )
    if not args.keep_samples and tmp_dir.exists():
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    print(f"DONE in {time.time() - t0_all:.1f}s -> {final_toml}", flush=True)


if __name__ == "__main__":
    main()
