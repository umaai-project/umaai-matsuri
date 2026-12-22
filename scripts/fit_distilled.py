#!/usr/bin/env python3
"""从 `bench distill` 导出的多卡组 v4 JSONL 拟合纯栈动作残差头（`version = 4` `distilled.toml`）。

模型结构（方案 A，与 `crates/matsuri-core/src/heads/distilled_head.rs` 逐位同源）：
- 输入：`State (24)` + `Cand (21)` + `group_bias[15][H]`
- 隐层：`h = ReLU(b1 + W_state @ state + W_cand @ cand + group_bias[g])`
- 输出：`res = clip(w2 @ h + b2, ±1500)`，`final_score = hand_base + res`

训练目标：
- 决策级温度缩放 ListNet 软标签交叉熵（目标 `p = softmax((Q - max Q)/tau)`，预测 `q = softmax((hand_base + res)/tau)`）
- 按局分组 K 折交叉验证（零同局泄漏）扫描 `(hidden, tau, l2)`
- 单卡组 OOF KL 护栏：要求全部卡组的 OOF KL 均不劣化于纯手写基线，以 OOF Mean Regret 为主选参指标
- 同步跑 v4 线性对照消融，明确拆分「扩特征」与「非线性 MLP」各自贡献
- 导出时将特征标准化参数精确融合进首层权重（`w_state / w_cand / b1`），在线零除法、零堆分配

用法：
    python scripts/fit_distilled.py logs/distill_v4/*.jsonl --out data/distilled_darc.toml --json logs/distill_v4/fit_summary.json
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import sys
import numpy as np

VERSION = 4
STATE_DIM = 24
CAND_DIM = 21
N_GROUPS = 15
RESIDUAL_CLAMP = 1500.0


def load_distill_jsonl(paths: list[Path], target_key: str = "search_score") -> list[dict]:
    """读取 1+ 份 `bench distill` 导出的 v4 JSONL（可选 `search_score` 或 `mean_score`）。"""
    decisions: list[dict] = []
    for file_idx, path in enumerate(paths):
        with path.open(encoding="utf-8-sig") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                rec = json.loads(line)
                cands = rec.get("candidates", [])
                if len(cands) < 2:
                    continue
                state = np.asarray(rec["state"], dtype=np.float64)
                if state.shape != (STATE_DIM,) or not np.all(np.isfinite(state)):
                    continue
                k = len(cands)
                groups = np.empty(k, dtype=np.int64)
                hand_base = np.empty(k, dtype=np.float64)
                search = np.empty(k, dtype=np.float64)
                cand_mat = np.empty((k, CAND_DIM), dtype=np.float64)
                valid = True
                for i, c in enumerate(cands):
                    g = int(c["group"])
                    hb = float(c["hand_base"])
                    if target_key not in c:
                        raise ValueError(f"输入 JSONL 候选缺少目标字段 {target_key!r}")
                    sc = float(c[target_key])
                    cf = np.asarray(c["cand"], dtype=np.float64)
                    if (
                        not (0 <= g < N_GROUPS)
                        or not (math.isfinite(hb) and math.isfinite(sc))
                        or cf.shape != (CAND_DIM,)
                        or not np.all(np.isfinite(cf))
                    ):
                        valid = False
                        break
                    groups[i] = g
                    hand_base[i] = hb
                    search[i] = sc
                    cand_mat[i] = cf
                if not valid:
                    continue
                deck_tag = str(rec["deck_tag"])
                seed = int(rec["seed"])
                decisions.append({
                    "game_key": f"{file_idx}:{deck_tag}:{seed}",
                    "deck_tag": deck_tag,
                    "seed": seed,
                    "turn": int(rec["turn"]),
                    "decision_id": int(rec["decision_id"]),
                    "state": state,
                    "groups": groups,
                    "hand_base": hand_base,
                    "search": search,
                    "cand": cand_mat,
                })
    if not decisions:
        raise ValueError("未读取到任何有效 v3 决策样本（需要 >= 2 候选的决策点）")
    return decisions


def make_game_folds(decisions: list[dict], k_folds: int) -> list[list[int]]:
    """按局分组划分 K 折（确定性排序，零同局泄漏）。"""
    by_game: dict[str, list[int]] = defaultdict(list)
    for idx, d in enumerate(decisions):
        by_game[d["game_key"]].append(idx)
    game_keys = sorted(by_game.keys())
    actual_k = max(1, min(k_folds, len(game_keys)))
    folds: list[list[int]] = [[] for _ in range(actual_k)]
    for i, gk in enumerate(game_keys):
        folds[i % actual_k].extend(by_game[gk])
    return folds


def _pack_dataset(decisions: list[dict], tau: float) -> dict:
    """将决策列表打包为平坦连续数组，实现全向量化前向/反向传播。"""
    n_dec = len(decisions)
    counts = np.array([len(d["groups"]) for d in decisions], dtype=np.int64)
    total_rows = int(np.sum(counts))
    starts = np.zeros(n_dec, dtype=np.int64)
    if n_dec > 1:
        starts[1:] = np.cumsum(counts[:-1])
    dec_ids = np.repeat(np.arange(n_dec, dtype=np.int64), counts)

    states = np.empty((total_rows, STATE_DIM), dtype=np.float64)
    cands = np.empty((total_rows, CAND_DIM), dtype=np.float64)
    groups = np.empty(total_rows, dtype=np.int64)
    hand_base = np.empty(total_rows, dtype=np.float64)
    search = np.empty(total_rows, dtype=np.float64)
    target_p = np.empty(total_rows, dtype=np.float64)
    best_search = np.empty(n_dec, dtype=np.float64)
    best_idx = np.empty(n_dec, dtype=np.int64)
    stakes = np.empty(n_dec, dtype=np.float64)

    inv_tau = 1.0 / max(tau, 1.0)
    pos = 0
    for i, d in enumerate(decisions):
        k = int(counts[i])
        end = pos + k
        states[pos:end] = d["state"][None, :]
        cands[pos:end] = d["cand"]
        groups[pos:end] = d["groups"]
        hand_base[pos:end] = d["hand_base"]
        sc = d["search"]
        search[pos:end] = sc
        s_max = float(np.max(sc))
        best_search[i] = s_max
        best_idx[i] = int(np.argmax(sc))
        s_sorted = np.sort(sc)
        gap = float(s_sorted[-1] - s_sorted[-2])
        stakes[i] = min(3.0, max(0.2, gap / 100.0))
        ex = np.exp((sc - s_max) * inv_tau)
        target_p[pos:end] = ex / float(np.sum(ex))
        pos = end

    # 归一化 stakes 均值 = 1，使 L2 超参跨规模稳定
    stakes_norm = stakes / float(np.mean(stakes))
    row_stakes = np.repeat(stakes_norm, counts)

    return {
        "n_dec": n_dec,
        "total_rows": total_rows,
        "starts": starts,
        "counts": counts,
        "dec_ids": dec_ids,
        "states": states,
        "cands": cands,
        "groups": groups,
        "hand_base": hand_base,
        "search": search,
        "target_p": target_p,
        "best_search": best_search,
        "best_idx": best_idx,
        "row_stakes": row_stakes,
        "deck_tags": [d["deck_tag"] for d in decisions],
    }


def _segmented_softmax(logits: np.ndarray, starts: np.ndarray, dec_ids: np.ndarray) -> np.ndarray:
    max_per_dec = np.maximum.reduceat(logits, starts)
    shifted = logits - max_per_dec[dec_ids]
    exps = np.exp(shifted)
    sum_per_dec = np.add.reduceat(exps, starts)
    return exps / sum_per_dec[dec_ids]


def compute_norm_stats(packed: dict) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray]:
    s_mean = np.mean(packed["states"], axis=0)
    s_std = np.std(packed["states"], axis=0)
    s_std = np.where(s_std > 1e-5, s_std, 1.0)
    c_mean = np.mean(packed["cands"], axis=0)
    c_std = np.std(packed["cands"], axis=0)
    c_std = np.where(c_std > 1e-5, c_std, 1.0)
    return s_mean, s_std, c_mean, c_std


def fuse_standardization(params: dict, stats: tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray]) -> dict:
    """将特征 z-score 标准化精确融回首层权重（在线推理零除法）。"""
    s_mean, s_std, c_mean, c_std = stats
    w_state = params["w_state"] / s_std[None, :]
    w_cand = params["w_cand"] / c_std[None, :]
    b1 = (
        params["b1"]
        - w_state @ s_mean
        - w_cand @ c_mean
    )
    return {
        "hidden": int(params["b1"].shape[0]),
        "w_state": w_state.astype(np.float64),
        "w_cand": w_cand.astype(np.float64),
        "group_bias": params["group_bias"].astype(np.float64),
        "b1": b1.astype(np.float64),
        "w2": params["w2"].astype(np.float64),
        "b2": float(params["b2"]),
    }


def predict_residuals_raw(packed: dict, fused: dict) -> np.ndarray:
    """与 Rust `DistilledPolicy::precompute_state + eval_candidate` 逐位同口径的前向推理。"""
    pre = (
        fused["b1"][None, :]
        + packed["states"] @ fused["w_state"].T
        + packed["cands"] @ fused["w_cand"].T
        + fused["group_bias"][packed["groups"]]
    )
    h = np.maximum(0.0, pre)
    res = h @ fused["w2"] + fused["b2"]
    return np.clip(res, -RESIDUAL_CLAMP, RESIDUAL_CLAMP)


def evaluate_residuals(packed: dict, residuals: np.ndarray, eval_tau: float = 200.0) -> dict:
    """在固定口径 `eval_tau` 下计算总体与逐卡组的 Top-1、Mean Regret 与 KL 散度。"""
    n_dec = packed["n_dec"]
    starts = packed["starts"]
    counts = packed["counts"]
    dec_ids = packed["dec_ids"]
    pred = packed["hand_base"] + residuals
    inv_tau = 1.0 / eval_tau
    p = _segmented_softmax(packed["search"] * inv_tau, starts, dec_ids)
    q = _segmented_softmax(pred * inv_tau, starts, dec_ids)
    kl_rows = p * (np.log(np.maximum(p, 1e-300)) - np.log(np.maximum(q, 1e-300)))
    kl_per_dec = np.add.reduceat(kl_rows, starts)

    matches = np.zeros(n_dec, dtype=np.float64)
    regrets = np.zeros(n_dec, dtype=np.float64)
    for i in range(n_dec):
        st = int(starts[i])
        ed = st + int(counts[i])
        pick = int(np.argmax(pred[st:ed]))
        if pick == int(packed["best_idx"][i]):
            matches[i] = 1.0
        regrets[i] = max(0.0, float(packed["best_search"][i]) - float(packed["search"][st + pick]))

    by_deck: dict[str, list[int]] = defaultdict(list)
    for i, tag in enumerate(packed["deck_tags"]):
        by_deck[tag].append(i)
    per_deck = {}
    for tag, idxs in sorted(by_deck.items()):
        arr = np.asarray(idxs, dtype=np.int64)
        per_deck[tag] = {
            "decisions": len(idxs),
            "top1_match": float(np.mean(matches[arr])),
            "mean_regret": float(np.mean(regrets[arr])),
            "mean_kl": float(np.mean(kl_per_dec[arr])),
        }

    return {
        "decisions": n_dec,
        "top1_match": float(np.mean(matches)),
        "mean_regret": float(np.mean(regrets)),
        "mean_kl": float(np.mean(kl_per_dec)),
        "res_abs_p95": float(np.percentile(np.abs(residuals), 95)),
        "res_abs_p99": float(np.percentile(np.abs(residuals), 99)),
        "res_max_abs": float(np.max(np.abs(residuals))),
        "per_deck": per_deck,
    }


def train_mlp(
    train_packed: dict,
    val_packed: dict | None,
    hidden: int,
    tau: float,
    l2: float,
    epochs: int = 240,
    lr: float = 0.015,
    res_l2: float = 1e-3,
    seed: int = 42,
    eval_tau: float = 200.0,
) -> tuple[dict, int]:
    """纯 NumPy 向量化 Adam 训练 v3 MLP（含早停与标准化融合导出）。"""
    stats = compute_norm_stats(train_packed)
    s_mean, s_std, c_mean, c_std = stats
    S_tr = (train_packed["states"] - s_mean[None, :]) / s_std[None, :]
    C_tr = (train_packed["cands"] - c_mean[None, :]) / c_std[None, :]
    G_tr = train_packed["groups"]
    hb_tr = train_packed["hand_base"]
    p_tr = train_packed["target_p"]
    w_tr = train_packed["row_stakes"]
    starts_tr = train_packed["starts"]
    dec_ids_tr = train_packed["dec_ids"]
    inv_n_dec = 1.0 / max(train_packed["n_dec"], 1)
    inv_tau = 1.0 / max(tau, 1.0)

    rng = np.random.default_rng(seed)
    scale1 = math.sqrt(2.0 / (STATE_DIM + CAND_DIM + 4))
    params = {
        "w_state": rng.normal(0.0, scale1, size=(hidden, STATE_DIM)),
        "w_cand": rng.normal(0.0, scale1, size=(hidden, CAND_DIM)),
        "group_bias": rng.normal(0.0, 0.1, size=(N_GROUPS, hidden)),
        "b1": np.zeros(hidden, dtype=np.float64),
        # 输出层零初始化：epoch 0 严格等价纯手写，避免初始随机噪声破坏梯度方向
        "w2": np.zeros(hidden, dtype=np.float64),
        "b2": np.array(0.0, dtype=np.float64),
    }
    m_state = {k: np.zeros_like(v) for k, v in params.items()}
    v_state = {k: np.zeros_like(v) for k, v in params.items()}
    beta1, beta2, eps = 0.9, 0.999, 1e-8

    best_score = float("inf")
    best_fused = fuse_standardization(params, stats)
    best_epoch = 0

    for ep in range(1, epochs + 1):
        pre = (
            params["b1"][None, :]
            + S_tr @ params["w_state"].T
            + C_tr @ params["w_cand"].T
            + params["group_bias"][G_tr]
        )
        mask = pre > 0.0
        h = np.where(mask, pre, 0.0)
        raw_res = h @ params["w2"] + float(params["b2"])
        # 输出按 tau 尺度训练，使权重与 lr 跨温度一致
        res = raw_res * tau
        logits = (hb_tr + res) * inv_tau
        q = _segmented_softmax(logits, starts_tr, dec_ids_tr)

        # dL / d(raw_res) = w_tr * (q - p) / n_dec + res_l2 * raw_res / total_rows
        d_raw = w_tr * (q - p_tr) * inv_n_dec + (res_l2 / max(train_packed["total_rows"], 1)) * raw_res

        g_w2 = h.T @ d_raw + l2 * params["w2"]
        g_b2 = np.array(float(np.sum(d_raw)), dtype=np.float64)
        d_h = d_raw[:, None] * params["w2"][None, :]
        d_pre = np.where(mask, d_h, 0.0)

        g_w_state = d_pre.T @ S_tr + l2 * params["w_state"]
        g_w_cand = d_pre.T @ C_tr + l2 * params["w_cand"]
        g_b1 = np.sum(d_pre, axis=0)
        g_gb = np.zeros_like(params["group_bias"])
        np.add.at(g_gb, G_tr, d_pre)
        g_gb += l2 * params["group_bias"]

        grads = {
            "w_state": g_w_state,
            "w_cand": g_w_cand,
            "group_bias": g_gb,
            "b1": g_b1,
            "w2": g_w2,
            "b2": g_b2,
        }

        # 余弦退火学习率
        step_lr = lr * (0.15 + 0.85 * 0.5 * (1.0 + math.cos(math.pi * ep / epochs)))
        bc1 = 1.0 - beta1**ep
        bc2 = 1.0 - beta2**ep
        for k in params:
            m_state[k] = beta1 * m_state[k] + (1.0 - beta1) * grads[k]
            v_state[k] = beta2 * v_state[k] + (1.0 - beta2) * (grads[k] * grads[k])
            m_hat = m_state[k] / bc1
            v_hat = v_state[k] / bc2
            params[k] -= step_lr * m_hat / (np.sqrt(v_hat) + eps)

        if val_packed is not None and (ep % 15 == 0 or ep == epochs):
            # 将输出层缩放 tau 融回 w2/b2
            scaled = dict(params)
            scaled["w2"] = params["w2"] * tau
            scaled["b2"] = float(params["b2"]) * tau
            fused = fuse_standardization(scaled, stats)
            val_res = predict_residuals_raw(val_packed, fused)
            m = evaluate_residuals(val_packed, val_res, eval_tau=eval_tau)
            # 综合验证指标：以 regret 为主，KL 作轻微稳态项
            score = m["mean_regret"] + 20.0 * m["mean_kl"]
            if score < best_score:
                best_score = score
                best_fused = fused
                best_epoch = ep

    if val_packed is None:
        scaled = dict(params)
        scaled["w2"] = params["w2"] * tau
        scaled["b2"] = float(params["b2"]) * tau
        best_fused = fuse_standardization(scaled, stats)
        best_epoch = epochs

    return best_fused, best_epoch


def train_v3_linear(
    train_packed: dict,
    tau: float = 200.0,
    l2: float = 1e-3,
    epochs: int = 240,
    lr: float = 0.03,
) -> dict:
    """v3 特征纯线性残差对照基线（拆分「扩特征」与「非线性 MLP」收益）。"""
    stats = compute_norm_stats(train_packed)
    s_mean, s_std, c_mean, c_std = stats
    S_tr = (train_packed["states"] - s_mean[None, :]) / s_std[None, :]
    C_tr = (train_packed["cands"] - c_mean[None, :]) / c_std[None, :]
    G_tr = train_packed["groups"]
    hb_tr = train_packed["hand_base"]
    p_tr = train_packed["target_p"]
    w_tr = train_packed["row_stakes"]
    starts_tr = train_packed["starts"]
    dec_ids_tr = train_packed["dec_ids"]
    inv_n_dec = 1.0 / max(train_packed["n_dec"], 1)
    inv_tau = 1.0 / max(tau, 1.0)

    # 线性特征：group_bias[15] + group_state[15, 12] + w_cand[13] + w_cand_time[13]
    gb = np.zeros(N_GROUPS, dtype=np.float64)
    gs = np.zeros((N_GROUPS, STATE_DIM), dtype=np.float64)
    wc = np.zeros(CAND_DIM, dtype=np.float64)
    wct = np.zeros(CAND_DIM, dtype=np.float64)
    t_feat = S_tr[:, 0:1]

    params = {"gb": gb, "gs": gs, "wc": wc, "wct": wct}
    m_st = {k: np.zeros_like(v) for k, v in params.items()}
    v_st = {k: np.zeros_like(v) for k, v in params.items()}
    beta1, beta2, eps = 0.9, 0.999, 1e-8

    for ep in range(1, epochs + 1):
        raw = (
            params["gb"][G_tr]
            + np.sum(params["gs"][G_tr] * S_tr, axis=1)
            + C_tr @ params["wc"]
            + (C_tr * t_feat) @ params["wct"]
        )
        logits = (hb_tr + raw * tau) * inv_tau
        q = _segmented_softmax(logits, starts_tr, dec_ids_tr)
        d_raw = w_tr * (q - p_tr) * inv_n_dec

        g_gb = np.zeros_like(params["gb"])
        np.add.at(g_gb, G_tr, d_raw)
        g_gb += l2 * params["gb"]

        g_gs = np.zeros_like(params["gs"])
        np.add.at(g_gs, G_tr, d_raw[:, None] * S_tr)
        g_gs += l2 * params["gs"]

        g_wc = C_tr.T @ d_raw + l2 * params["wc"]
        g_wct = (C_tr * t_feat).T @ d_raw + l2 * params["wct"]
        grads = {"gb": g_gb, "gs": g_gs, "wc": g_wc, "wct": g_wct}

        step_lr = lr * (0.15 + 0.85 * 0.5 * (1.0 + math.cos(math.pi * ep / epochs)))
        bc1 = 1.0 - beta1**ep
        bc2 = 1.0 - beta2**ep
        for k in params:
            m_st[k] = beta1 * m_st[k] + (1.0 - beta1) * grads[k]
            v_st[k] = beta2 * v_st[k] + (1.0 - beta2) * (grads[k] * grads[k])
            params[k] -= step_lr * (m_st[k] / bc1) / (np.sqrt(v_st[k] / bc2) + eps)

    return {"params": params, "stats": stats, "tau": tau}


def predict_v3_linear(packed: dict, model: dict) -> np.ndarray:
    s_mean, s_std, c_mean, c_std = model["stats"]
    S = (packed["states"] - s_mean[None, :]) / s_std[None, :]
    C = (packed["cands"] - c_mean[None, :]) / c_std[None, :]
    G = packed["groups"]
    p = model["params"]
    raw = (
        p["gb"][G]
        + np.sum(p["gs"][G] * S, axis=1)
        + C @ p["wc"]
        + (C * S[:, 0:1]) @ p["wct"]
    )
    return np.clip(raw * model["tau"], -RESIDUAL_CLAMP, RESIDUAL_CLAMP)


def fit_and_validate(
    decisions: list[dict],
    k_folds: int = 5,
    hiddens: list[int] | None = None,
    taus: list[float] | None = None,
    l2s: list[float] | None = None,
    epochs: int = 240,
    eval_tau: float = 200.0,
) -> tuple[dict, dict]:
    """按局 K 折 CV 消融 v3 线性与 v3 MLP 网格，选出最优模型并在全量数据拟合导出。"""
    if hiddens is None:
        hiddens = [32]
    if taus is None:
        taus = [150.0, 200.0, 300.0]
    if l2s is None:
        l2s = [3e-4, 1e-3, 3e-3, 1e-2]

    folds = make_game_folds(decisions, k_folds)
    full_packed_eval = _pack_dataset(decisions, tau=eval_tau)
    base_metrics = evaluate_residuals(
        full_packed_eval, np.zeros(full_packed_eval["total_rows"], dtype=np.float64), eval_tau=eval_tau
    )
    base_deck_kl = {tag: m["mean_kl"] for tag, m in base_metrics["per_deck"].items()}

    # 1) v3 线性对照消融（5-fold OOF）
    lin_oof = np.zeros(full_packed_eval["total_rows"], dtype=np.float64)
    if len(folds) >= 2:
        for val_indices in folds:
            val_set = set(val_indices)
            tr_dec = [d for i, d in enumerate(decisions) if i not in val_set]
            va_dec = [decisions[i] for i in val_indices]
            lin_m = train_v3_linear(_pack_dataset(tr_dec, tau=eval_tau), tau=eval_tau, l2=1e-3, epochs=epochs)
            va_pack = _pack_dataset(va_dec, tau=eval_tau)
            va_res = predict_v3_linear(va_pack, lin_m)
            # 写回对应的全量行位置
            va_pos = 0
            for idx in val_indices:
                st = int(full_packed_eval["starts"][idx])
                cnt = int(full_packed_eval["counts"][idx])
                lin_oof[st : st + cnt] = va_res[va_pos : va_pos + cnt]
                va_pos += cnt
        linear_metrics = evaluate_residuals(full_packed_eval, lin_oof, eval_tau=eval_tau)
    else:
        lin_m = train_v3_linear(full_packed_eval, tau=eval_tau, l2=1e-3, epochs=epochs)
        linear_metrics = evaluate_residuals(full_packed_eval, predict_v3_linear(full_packed_eval, lin_m), eval_tau=eval_tau)

    # 2) v3 MLP 5-fold CV 网格搜索
    cv_results: list[dict] = []
    if len(folds) >= 2:
        # 预打包每个 tau 的折切分，加速网格扫描
        fold_packs_by_tau: dict[float, list[tuple[dict, dict, list[int]]]] = {}
        for tau in taus:
            f_list = []
            for val_indices in folds:
                val_set = set(val_indices)
                tr_dec = [d for i, d in enumerate(decisions) if i not in val_set]
                va_dec = [decisions[i] for i in val_indices]
                f_list.append((_pack_dataset(tr_dec, tau=tau), _pack_dataset(va_dec, tau=eval_tau), val_indices))
            fold_packs_by_tau[tau] = f_list

        for hidden in hiddens:
            for tau in taus:
                for l2 in l2s:
                    oof_res = np.zeros(full_packed_eval["total_rows"], dtype=np.float64)
                    best_epochs: list[int] = []
                    for fold_i, (tr_p, va_p, val_indices) in enumerate(fold_packs_by_tau[tau]):
                        fused, bep = train_mlp(
                            tr_p,
                            va_p,
                            hidden=hidden,
                            tau=tau,
                            l2=l2,
                            epochs=epochs,
                            seed=42 + fold_i * 17,
                            eval_tau=eval_tau,
                        )
                        best_epochs.append(bep)
                        va_res = predict_residuals_raw(va_p, fused)
                        va_pos = 0
                        for idx in val_indices:
                            st = int(full_packed_eval["starts"][idx])
                            cnt = int(full_packed_eval["counts"][idx])
                            oof_res[st : st + cnt] = va_res[va_pos : va_pos + cnt]
                            va_pos += cnt
                    m = evaluate_residuals(full_packed_eval, oof_res, eval_tau=eval_tau)
                    worst_deck_kl_delta = max(
                        m["per_deck"][tag]["mean_kl"] - base_deck_kl[tag]
                        for tag in base_deck_kl
                    )
                    all_decks_kl_ok = worst_deck_kl_delta <= 0.0
                    cv_results.append({
                        "hidden": hidden,
                        "tau": tau,
                        "l2": l2,
                        "avg_best_epoch": int(round(float(np.mean(best_epochs)))),
                        "oof_top1_match": m["top1_match"],
                        "oof_mean_regret": m["mean_regret"],
                        "oof_mean_kl": m["mean_kl"],
                        "all_decks_kl_ok": all_decks_kl_ok,
                        "worst_deck_kl_delta": worst_deck_kl_delta,
                        "res_abs_p99": m["res_abs_p99"],
                        "per_deck": m["per_deck"],
                    })

        kl_ok = [r for r in cv_results if r["all_decks_kl_ok"]]
        if kl_ok:
            best_cv = min(kl_ok, key=lambda r: (r["oof_mean_regret"], -r["oof_top1_match"]))
        else:
            best_cv = min(cv_results, key=lambda r: (r["worst_deck_kl_delta"], r["oof_mean_regret"]))
        best_hidden = int(best_cv["hidden"])
        best_tau = float(best_cv["tau"])
        best_l2 = float(best_cv["l2"])
        final_epochs = max(60, int(best_cv["avg_best_epoch"]))
    else:
        best_cv = None
        best_hidden = int(hiddens[0])
        best_tau = float(taus[0])
        best_l2 = float(l2s[0])
        final_epochs = epochs

    full_packed_best = _pack_dataset(decisions, tau=best_tau)
    final_fused, _ = train_mlp(
        full_packed_best,
        None,
        hidden=best_hidden,
        tau=best_tau,
        l2=best_l2,
        epochs=final_epochs,
        seed=42,
        eval_tau=eval_tau,
    )
    train_res = predict_residuals_raw(full_packed_eval, final_fused)
    train_metrics = evaluate_residuals(full_packed_eval, train_res, eval_tau=eval_tau)

    all_weights = np.concatenate([
        final_fused["w_state"].ravel(),
        final_fused["w_cand"].ravel(),
        final_fused["group_bias"].ravel(),
        final_fused["b1"].ravel(),
        final_fused["w2"].ravel(),
        np.array([final_fused["b2"]]),
    ])
    summary = {
        "version": VERSION,
        "total_decisions": len(decisions),
        "total_games": len({d["game_key"] for d in decisions}),
        "k_folds": len(folds),
        "best_hidden": best_hidden,
        "best_tau": best_tau,
        "best_l2": best_l2,
        "final_epochs": final_epochs,
        "best_cv": best_cv,
        "cv_grid": cv_results,
        "base": base_metrics,
        "v3_linear_oof": linear_metrics,
        "v3_mlp_train": train_metrics,
        "weight_l2_norm": float(np.linalg.norm(all_weights)),
        "weight_max_abs": float(np.max(np.abs(all_weights))),
    }
    return final_fused, summary


def format_v3_toml(fused: dict, summary: dict) -> str:
    """将融合标准化后的 v3 MLP 权重格式化为 `version = 3` `distilled.toml`。"""
    h = int(fused["hidden"])
    cv_note = ""
    if summary.get("best_cv"):
        cv = summary["best_cv"]
        cv_note = (
            f"OOF top1={cv['oof_top1_match'] * 100:.2f}% "
            f"(base {summary['base']['top1_match'] * 100:.2f}%), "
            f"OOF regret={cv['oof_mean_regret']:.2f} "
            f"(base {summary['base']['mean_regret']:.2f}), "
            f"OOF kl={cv['oof_mean_kl']:.4f}"
        )

    def fmt_mat(mat: np.ndarray) -> list[str]:
        rows = []
        for row in mat:
            vals = ", ".join(f"{float(v):.6f}" for v in row)
            rows.append(f"  [{vals}],")
        return rows

    lines = [
        f"# 搜索蒸馏权重 v{VERSION}（纯栈 MLP 动作残差头；由 scripts/fit_distilled.py 拟合）",
        f"# games={summary['total_games']}, decisions={summary['total_decisions']}, "
        f"hidden={h}, tau={summary['best_tau']:g}, l2={summary['best_l2']:g}, epochs={summary['final_epochs']}",
    ]
    if cv_note:
        lines.append(f"# {cv_note}")
    lines += [
        f"# state({STATE_DIM}) + cand({CAND_DIM}) + group_bias({N_GROUPS}x{h}) -> ReLU({h}) -> clamp(±{RESIDUAL_CLAMP:g})",
        f"version = {VERSION}",
        f"hidden = {h}",
        "w_state = [",
        *fmt_mat(fused["w_state"]),
        "]",
        "w_cand = [",
        *fmt_mat(fused["w_cand"]),
        "]",
        "group_bias = [",
        *fmt_mat(fused["group_bias"]),
        "]",
        "b1 = [" + ", ".join(f"{float(v):.6f}" for v in fused["b1"]) + "]",
        "w2 = [" + ", ".join(f"{float(v):.6f}" for v in fused["w2"]) + "]",
        f"b2 = {float(fused['b2']):.6f}",
    ]
    return "\n".join(lines) + "\n"


def _parse_float_list(raw: str) -> list[float]:
    return [float(x.strip()) for x in raw.split(",") if x.strip()]


def _parse_int_list(raw: str) -> list[int]:
    return [int(x.strip()) for x in raw.split(",") if x.strip()]


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("inputs", nargs="+", type=Path, help="输入 `bench distill` JSONL 文件（1 个或多个）")
    p.add_argument("--out", type=Path, required=True, help=f"输出 `version = {VERSION}` TOML 路径")
    p.add_argument(
        "--target-key",
        choices=("search_score", "mean_score"),
        default="search_score",
        help="目标评分字段（默认 search_score；APEX 采样下可选 mean_score 免费拟合 D-ARC 均值头）",
    )
    p.add_argument("--json", type=Path, default=None, help="可选：输出拟合与消融摘要 JSON 路径")
    p.add_argument("--folds", type=int, default=5, help="按局 K 折 CV 折数（默认 5）")
    p.add_argument("--hiddens", type=str, default="32", help="隐藏层宽度网格（逗号分隔，如 24,32）")
    p.add_argument("--taus", type=str, default="150,200,300", help="温度网格（逗号分隔）")
    p.add_argument("--l2s", type=str, default="0.0003,0.001,0.003,0.01", help="L2 衰减网格（逗号分隔）")
    p.add_argument("--epochs", type=int, default=240, help="训练轮数（默认 240）")
    return p


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    try:
        decisions = load_distill_jsonl(args.inputs, target_key=args.target_key)
        fused, summary = fit_and_validate(
            decisions,
            k_folds=args.folds,
            hiddens=_parse_int_list(args.hiddens),
            taus=_parse_float_list(args.taus),
            l2s=_parse_float_list(args.l2s),
            epochs=args.epochs,
        )
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    if not (
        np.all(np.isfinite(fused["w_state"]))
        and np.all(np.isfinite(fused["w_cand"]))
        and np.all(np.isfinite(fused["group_bias"]))
        and np.all(np.isfinite(fused["b1"]))
        and np.all(np.isfinite(fused["w2"]))
        and math.isfinite(fused["b2"])
    ):
        sys.exit("ERROR: 拟合权重包含非有限值")

    toml_text = format_v3_toml(fused, summary)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(toml_text, encoding="utf-8")

    if args.json is not None:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

    cv = summary.get("best_cv")
    lin = summary["v3_linear_oof"]
    print(
        f"Fitted v{VERSION} distilled MLP: games={summary['total_games']}, decisions={summary['total_decisions']}, "
        f"H={summary['best_hidden']}, tau={summary['best_tau']:g}, l2={summary['best_l2']:g}, ep={summary['final_epochs']}"
    )
    print(
        f"  Base       : top1={summary['base']['top1_match'] * 100:.2f}%, "
        f"regret={summary['base']['mean_regret']:.2f}, kl={summary['base']['mean_kl']:.4f}"
    )
    print(
        f"  V{VERSION} Lin OOF : top1={lin['top1_match'] * 100:.2f}%, "
        f"regret={lin['mean_regret']:.2f}, kl={lin['mean_kl']:.4f}"
    )
    if cv is not None:
        print(
            f"  V{VERSION} MLP OOF : top1={cv['oof_top1_match'] * 100:.2f}%, "
            f"regret={cv['oof_mean_regret']:.2f}, kl={cv['oof_mean_kl']:.4f}, "
            f"all_decks_kl_ok={cv['all_decks_kl_ok']}"
        )
    tr = summary["v3_mlp_train"]
    print(
        f"  V{VERSION} MLP Full: top1={tr['top1_match'] * 100:.2f}%, regret={tr['mean_regret']:.2f}, "
        f"res_p99={tr['res_abs_p99']:.1f}, max={tr['res_max_abs']:.1f}"
    )


if __name__ == "__main__":
    main()
