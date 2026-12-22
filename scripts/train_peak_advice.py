#!/usr/bin/env python3
"""纯 NumPy 教诲宏观排序头 PKPO (max@K LOO) + CeSoR + PPO-Clip + 反向 KL 锚定闭环训练脚本。

针对 `AdviceHead` v2（`36 -> 32 -> 1` ReLU MLP，1,217 参数，无残差项）：
1. 从 `data/advice_head_darc.toml` 或 ExIt 权重热启（保持 `version = 2, hidden = 32`，`b2 = 0` 固定）；
2. 每轮在 3 套主训练卡组（`default` / `stamina_build` / `wisdom_build`，严禁影子卡组）上
   调用 `target/release/bench.exe rl-advice-sample` 并行采样紧凑 `.rladv` v1 轨迹；
   普通动作基策默认叠加 `data/distilled_apex.toml`（可通过 `--distilled-policy` 指定）；
3. 按卡组独立计算精确无偏连续 `max@K` 留一优势，执行 CeSoR 退火 + PPO-Clip + 反向 KL 锚定更新；
4. 支持 `--calibrate-temp` 轻量温度标定模式（检查分窗口 Top-1 概率、Top-5 质量、归一化熵与 Rust/Python 对齐误差）。

用法示例：
    python scripts/train_peak_advice.py --calibrate-temp --out-dir benchmark/_local/p1_peak_advice/calib
    python scripts/train_peak_advice.py --target-k 32 --temp 100 --beta-kl 0.005 --out-dir benchmark/_local/p1_peak_advice/k32_kl005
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

import numpy as np

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from fit_macro_advice import FEAT_DIM, HIDDEN_DIM, VERSION as ADVICE_VERSION, format_toml  # noqa: E402
from train_peak_rollout import (  # noqa: E402
    TRAIN_DECKS,
    _segmented_log_softmax,
    clip_grad_norm,
    exact_bon_k,
    pkpo_max_k_loo_advantages,
    resolve_k_schedule,
)

RLADV_MAGIC = b"MRLADV01"
RLADV_VERSION = 1
N_SLOTS = 5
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
WIN_DTYPE = np.dtype(
    [
        ("game_idx", "<u4"),
        ("perm_start", "<u4"),
        ("n_perms", "<u2"),
        ("chosen_local", "<u2"),
        ("turn", "<i4"),
        ("beh_logp", "<f4"),
        ("feats", "<f4", (N_SLOTS, N_SLOTS, FEAT_DIM)),
    ]
)
assert WIN_DTYPE.itemsize == 20 + N_SLOTS * N_SLOTS * FEAT_DIM * 4


def load_advice_toml(path: Path) -> dict:
    """加载 `version = 2` 的 `advice_head.toml` 原始权重。"""
    raw = tomllib.loads(path.read_text(encoding="utf-8-sig"))
    ver = int(raw["version"])
    if ver != ADVICE_VERSION:
        raise ValueError(f"不支持的 advice_head version={ver}（仅支持 {ADVICE_VERSION}）")
    hidden = int(raw["hidden"])
    if hidden != HIDDEN_DIM:
        raise ValueError(f"不支持的 advice_head hidden={hidden}（仅支持 {HIDDEN_DIM}）")
    w1 = np.asarray(raw["w1"], dtype=np.float64)
    b1 = np.asarray(raw["b1"], dtype=np.float64)
    w2 = np.asarray(raw["w2"], dtype=np.float64)
    b2 = float(raw["b2"])
    if w1.shape != (hidden, FEAT_DIM):
        raise ValueError(f"w1 形状非法: {w1.shape}（期望 {(hidden, FEAT_DIM)}）")
    if b1.shape != (hidden,) or w2.shape != (hidden,):
        raise ValueError(f"b1/w2 形状非法: {b1.shape} / {w2.shape}")
    if not (np.all(np.isfinite(w1)) and np.all(np.isfinite(b1)) and np.all(np.isfinite(w2)) and math.isfinite(b2)):
        raise ValueError("advice_head 权重含非有限值")
    return {"w1": w1, "b1": b1, "w2": w2, "b2": b2}


def scale_to_internal(raw: dict, out_scale: float) -> dict:
    """将外部评分点量纲的 `w2` 按 `out_scale` 缩放到内部 `O(1)` 优化空间（`b2` 在排列 Softmax 下恒零梯度）。"""
    return {
        "w1": raw["w1"].astype(np.float64).copy(),
        "b1": raw["b1"].astype(np.float64).copy(),
        "w2": (raw["w2"] / out_scale).astype(np.float64).copy(),
    }


def export_to_raw(params: dict, out_scale: float) -> dict:
    """将内部参数还原至外部评分点量纲（`b2 = 0.0`）。"""
    return {
        "w1": params["w1"].astype(np.float64).copy(),
        "b1": params["b1"].astype(np.float64).copy(),
        "w2": (params["w2"] * out_scale).astype(np.float64).copy(),
        "b2": 0.0,
    }


def load_rladv(path: Path) -> dict:
    """零拷贝读取 `bench rl-advice-sample` 导出的 `.rladv` v1 二进制文件。"""
    buf = path.read_bytes()
    if len(buf) < HEADER_SIZE:
        raise ValueError(f".rladv 文件过短（{len(buf)} < {HEADER_SIZE}）: {path}")
    magic, version, feat_dim, n_slots, temp_f32, n_games, n_windows, n_perms = struct.unpack_from(
        HEADER_FMT, buf, 0
    )
    if magic != RLADV_MAGIC:
        raise ValueError(f".rladv 魔数不匹配: {magic!r}")
    if version != RLADV_VERSION:
        raise ValueError(f".rladv 版本不匹配: {version}")
    if feat_dim != FEAT_DIM or n_slots != N_SLOTS:
        raise ValueError(f".rladv 维度不匹配: feat_dim={feat_dim}, n_slots={n_slots}")

    expected = (
        HEADER_SIZE
        + n_games * GAME_DTYPE.itemsize
        + n_windows * WIN_DTYPE.itemsize
        + n_perms * N_SLOTS
    )
    if len(buf) != expected:
        raise ValueError(f".rladv 字节数不匹配: 实得 {len(buf)}, 期望 {expected}")

    off = HEADER_SIZE
    games = np.frombuffer(buf, dtype=GAME_DTYPE, count=n_games, offset=off).copy()
    off += n_games * GAME_DTYPE.itemsize
    windows = np.frombuffer(buf, dtype=WIN_DTYPE, count=n_windows, offset=off).copy()
    off += n_windows * WIN_DTYPE.itemsize
    perms = np.frombuffer(buf, dtype=np.uint8, count=n_perms * N_SLOTS, offset=off).reshape(n_perms, N_SLOTS).copy()

    return {
        "temp": float(temp_f32),
        "games": games,
        "windows": windows,
        "perms": perms,
    }


def predict_perm_scores_raw(feats_flat: np.ndarray, flat_slot_idx: np.ndarray, raw: dict) -> np.ndarray:
    """用外部量纲权重计算每条候选排列的未缩放打分（`sum_{act=0..4} S[act, perm[act]]`）。"""
    z = feats_flat @ raw["w1"].T + raw["b1"][None, :]
    h = np.maximum(0.0, z)
    s_flat = h @ raw["w2"] + float(raw.get("b2", 0.0))
    return s_flat[flat_slot_idx].sum(axis=1)


def pack_advice_batch(
    deck_samples: list[tuple[str, dict]],
    k_val: int,
    ref_raw: dict,
    temp: float,
) -> tuple[dict, dict]:
    """合并多卡组 `.rladv` 批次、计算卡组内标准化 PKPO 优势与参考策略 `log_q_ref`。"""
    n_decks = len(deck_samples)
    if n_decks == 0:
        raise ValueError("空采样批次")

    feats_parts: list[np.ndarray] = []
    perms_parts: list[np.ndarray] = []
    starts_parts: list[np.ndarray] = []
    counts_parts: list[np.ndarray] = []
    chosen_row_parts: list[np.ndarray] = []
    beh_logp_parts: list[np.ndarray] = []
    turns_parts: list[np.ndarray] = []
    adv_parts: list[np.ndarray] = []
    win_weight_parts: list[np.ndarray] = []

    deck_metrics: dict[str, dict] = {}
    perm_offset = 0

    for deck_name, samp in deck_samples:
        games = samp["games"]
        windows = samp["windows"]
        perms = samp["perms"]
        n_win = len(windows)
        n_perm = len(perms)
        if n_win == 0 or n_perm == 0:
            raise ValueError(f"卡组 {deck_name} 未采样到有效教诲窗口")

        scores = games["score"].astype(np.float64)
        early_end = int(np.sum(games["career_failed"] != 0))
        raw_adv = pkpo_max_k_loo_advantages(scores, k_val)
        adv_std = float(np.std(raw_adv))
        norm_adv = raw_adv / (adv_std + 1e-8)

        counts = windows["n_perms"].astype(np.int64)
        local_starts = windows["perm_start"].astype(np.int64)
        starts = local_starts + perm_offset
        chosen_row = starts + windows["chosen_local"].astype(np.int64)
        win_game_idx = windows["game_idx"].astype(np.int64)

        feats_parts.append(windows["feats"].astype(np.float64).reshape(n_win * N_SLOTS * N_SLOTS, FEAT_DIM))
        perms_parts.append(perms.astype(np.int64))
        starts_parts.append(starts)
        counts_parts.append(counts)
        chosen_row_parts.append(chosen_row)
        beh_logp_parts.append(windows["beh_logp"].astype(np.float64))
        turns_parts.append(windows["turn"].astype(np.int64))
        adv_parts.append(norm_adv[win_game_idx])
        win_weight_parts.append(np.full(n_win, 1.0 / (n_decks * n_win), dtype=np.float64))

        deck_metrics[deck_name] = {
            "games": int(len(games)),
            "windows": int(n_win),
            "early_end": early_end,
            "mean": float(np.mean(scores)),
            "p50": float(np.percentile(scores, 50)),
            "p90": float(np.percentile(scores, 90)),
            "p95": float(np.percentile(scores, 95)),
            "bon_k": exact_bon_k(scores, k_val),
            "bon_20": exact_bon_k(scores, 20),
            "pt_mean": float(np.mean(games["pt"].astype(np.float64))),
        }
        perm_offset += n_perm

    feats_flat = np.concatenate(feats_parts, axis=0)
    perms_all = np.concatenate(perms_parts, axis=0)
    starts = np.concatenate(starts_parts, axis=0)
    counts = np.concatenate(counts_parts, axis=0)
    n_win = len(starts)
    win_ids = np.repeat(np.arange(n_win, dtype=np.int64), counts)
    chosen_row = np.concatenate(chosen_row_parts, axis=0)
    beh_logp = np.concatenate(beh_logp_parts, axis=0)
    turns = np.concatenate(turns_parts, axis=0)
    adv = np.concatenate(adv_parts, axis=0)
    win_weights = np.concatenate(win_weight_parts, axis=0)

    # 预计算每条排列对应的 5 个展平槽位下标: win_id * 25 + act * 5 + source_slot
    act_offsets = (np.arange(N_SLOTS, dtype=np.int64) * N_SLOTS)[None, :]
    flat_slot_idx = win_ids[:, None] * (N_SLOTS * N_SLOTS) + act_offsets + perms_all

    # 预计算参考策略（data/advice_head_darc.toml）的 log_q_ref 与原始排列分
    ref_scores = predict_perm_scores_raw(feats_flat, flat_slot_idx, ref_raw)
    ref_logits = ref_scores / temp
    log_q_ref, _ = _segmented_log_softmax(ref_logits, starts, win_ids)

    batch = {
        "n_win": n_win,
        "total_perms": len(perms_all),
        "n_slots_total": n_win * N_SLOTS * N_SLOTS,
        "F_flat": feats_flat,
        "flat_slot_idx": flat_slot_idx,
        "starts": starts,
        "counts": counts,
        "win_ids": win_ids,
        "chosen_row": chosen_row,
        "beh_logp": beh_logp,
        "turns": turns,
        "adv": adv,
        "win_weights": win_weights,
        "log_q_ref": log_q_ref,
        "ref_scores": ref_scores,
    }
    return batch, deck_metrics


def advice_ppo_kl_loss_and_grads(
    params: dict,
    ref_params: dict,
    batch: dict,
    temp: float,
    out_scale: float,
    clip_eps: float,
    beta_kl: float,
    l2_anchor: float,
) -> tuple[float, dict, dict]:
    """计算教诲宏观头 PPO-Clip + 反向 KL 锚定 + 参考权重 L2 的精确损失与解析梯度。"""
    f_flat = batch["F_flat"]
    flat_slot_idx = batch["flat_slot_idx"]
    starts = batch["starts"]
    win_ids = batch["win_ids"]
    chosen_row = batch["chosen_row"]
    beh_logp = batch["beh_logp"]
    adv = batch["adv"]
    win_w = batch["win_weights"]
    log_q_ref = batch["log_q_ref"]
    n_slots_total = batch["n_slots_total"]

    scale_ratio = out_scale / temp

    z = f_flat @ params["w1"].T + params["b1"][None, :]
    mask = z > 0.0
    h = np.where(mask, z, 0.0)
    s_raw = h @ params["w2"]
    s_logit = s_raw * scale_ratio

    logits = s_logit[flat_slot_idx].sum(axis=1)
    log_q, q = _segmented_log_softmax(logits, starts, win_ids)

    # 1) PPO-Clip 损失与梯度
    log_ratio = np.clip(log_q[chosen_row] - beh_logp, -20.0, 20.0)
    ratio = np.exp(log_ratio)
    ratio_clipped = np.clip(ratio, 1.0 - clip_eps, 1.0 + clip_eps)
    surr1 = ratio * adv
    surr2 = ratio_clipped * adv
    ppo_loss = float(-np.sum(win_w * np.minimum(surr1, surr2)))

    active = np.where(adv >= 0.0, ratio <= (1.0 + clip_eps), ratio >= (1.0 - clip_eps))
    clip_frac = float(np.mean(~active))
    w_ppo_win = np.where(active, -win_w * ratio * adv, 0.0)

    d_logit_ppo = -w_ppo_win[win_ids] * q
    d_logit_ppo[chosen_row] += w_ppo_win

    # 2) 反向 KL(q || q_ref) 损失与精确解析梯度
    log_diff = log_q - log_q_ref
    kl_per_win = np.add.reduceat(q * log_diff, starts)
    mean_kl = float(np.sum(win_w * kl_per_win))
    kl_loss = beta_kl * mean_kl
    d_logit_kl = (beta_kl * win_w[win_ids]) * q * (log_diff - kl_per_win[win_ids])

    d_logit = d_logit_ppo + d_logit_kl

    # 3) 排列梯度 scatter-add 回 5×5 槽位（C 加速 bincount）
    d_s_logit = np.zeros(n_slots_total, dtype=np.float64)
    for a in range(N_SLOTS):
        d_s_logit += np.bincount(flat_slot_idx[:, a], weights=d_logit, minlength=n_slots_total)
    d_s_raw = d_s_logit * scale_ratio

    # 4) MLP 反向传播 + 参考权重 L2 锚定
    l2_loss = 0.0
    for k in ("w1", "b1", "w2"):
        diff = params[k] - ref_params[k]
        l2_loss += 0.5 * l2_anchor * float(np.sum(diff * diff))

    g_w2 = h.T @ d_s_raw + l2_anchor * (params["w2"] - ref_params["w2"])
    d_h = d_s_raw[:, None] * params["w2"][None, :]
    d_z = np.where(mask, d_h, 0.0)
    g_w1 = d_z.T @ f_flat + l2_anchor * (params["w1"] - ref_params["w1"])
    g_b1 = np.sum(d_z, axis=0) + l2_anchor * (params["b1"] - ref_params["b1"])

    grads = {"w1": g_w1, "b1": g_b1, "w2": g_w2}
    total_loss = ppo_loss + kl_loss + l2_loss

    # 观测当前确定性 argmax 与参考策略一致率 + 排列分数尺度
    cur_scores = logits * temp
    ref_scores = batch["ref_scores"]
    n_win = batch["n_win"]
    counts = batch["counts"]
    agree = 0
    for i in range(n_win):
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
        "top1_agree_ref": agree / max(n_win, 1),
        "slot_abs_p99": float(np.percentile(np.abs(s_raw * out_scale), 99)),
        "slot_max_abs": float(np.max(np.abs(s_raw * out_scale))),
    }
    return total_loss, grads, info


def run_rust_advice_sampler(
    bench_exe: Path,
    repo_root: Path,
    cards: str,
    games: int,
    seed: int,
    temp: float,
    advice_head_path: Path,
    distilled_policy_path: Path | None,
    out_path: Path,
    threads: int | None,
) -> str:
    cmd = [
        str(bench_exe),
        "rl-advice-sample",
        "--games",
        str(games),
        "--seed",
        str(seed),
        "--temp",
        f"{temp:.6g}",
        "--cards",
        cards,
        "--advice-head",
        str(advice_head_path),
        "--out",
        str(out_path),
    ]
    if distilled_policy_path is not None:
        cmd += ["--distilled-policy", str(distilled_policy_path)]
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
            f"bench rl-advice-sample 失败 (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"STDERR:\n{proc.stderr[:2000]}"
        )
    return proc.stdout.strip()


def calibrate_temperature(
    bench_exe: Path,
    repo_root: Path,
    deck_names: list[str],
    games: int,
    seed: int,
    sample_temp: float,
    init_head_path: Path,
    distilled_policy_path: Path | None,
    out_dir: Path,
    threads: int | None,
    temp_grid: list[float],
) -> dict:
    """标定教诲窗口探索温度：统计分窗口分差、Top-1 概率、Top-5 质量、归一化熵并校验 Rust/Python 一致性。"""
    out_dir.mkdir(parents=True, exist_ok=True)
    ref_raw = load_advice_toml(init_head_path)
    deck_samples: list[tuple[str, dict]] = []
    for d_idx, deck_name in enumerate(deck_names):
        samp_path = out_dir / f"calib_{deck_name}.rladv"
        out_line = run_rust_advice_sampler(
            bench_exe=bench_exe,
            repo_root=repo_root,
            cards=TRAIN_DECKS[deck_name],
            games=games,
            seed=seed + d_idx * 10_000,
            temp=sample_temp,
            advice_head_path=init_head_path,
            distilled_policy_path=distilled_policy_path,
            out_path=samp_path,
            threads=threads,
        )
        print(f"  [{deck_name}] {out_line}", flush=True)
        deck_samples.append((deck_name, load_rladv(samp_path)))
        if samp_path.exists():
            samp_path.unlink()

    batch, _ = pack_advice_batch(deck_samples, k_val=1, ref_raw=ref_raw, temp=sample_temp)
    # 校验 Rust 记录的 beh_logp 与 Python 复算 log_q_ref 一致
    py_beh_logp = batch["log_q_ref"][batch["chosen_row"]]
    max_logp_err = float(np.max(np.abs(py_beh_logp - batch["beh_logp"])))
    print(f"Rust-Python beh_logp max abs err = {max_logp_err:.3e} (n_win={batch['n_win']})", flush=True)

    scores = batch["ref_scores"]
    starts = batch["starts"]
    counts = batch["counts"]
    win_ids = batch["win_ids"]
    n_win = batch["n_win"]

    # 统计原始分差分布（按 W0–W3: 120 排列 vs W4–W5: 24 排列）
    spreads_120, gap12_120 = [], []
    spreads_24, gap12_24 = [], []
    for i in range(n_win):
        st = int(starts[i])
        c = int(counts[i])
        seg = np.sort(scores[st : st + c])[::-1]
        sp = float(seg[0] - np.median(seg))
        g12 = float(seg[0] - seg[1]) if c >= 2 else 0.0
        if c >= 100:
            spreads_120.append(sp)
            gap12_120.append(g12)
        else:
            spreads_24.append(sp)
            gap12_24.append(g12)

    print(
        f"Score spreads: 120-perm (n={len(spreads_120)}) max-med={np.mean(spreads_120):.1f}, "
        f"top1-top2={np.mean(gap12_120):.1f} | "
        f"24-perm (n={len(spreads_24)}) max-med={np.mean(spreads_24):.1f}, "
        f"top1-top2={np.mean(gap12_24):.1f}",
        flush=True,
    )
    print(
        "temp  | all_top1 all_top5 all_Hnorm | 120_top1 120_top5 120_Hnorm | 24_top1 24_top5 24_Hnorm",
        flush=True,
    )
    rows: list[dict] = []
    for t in temp_grid:
        log_q, q = _segmented_log_softmax(scores / t, starts, win_ids)
        top1_all, top5_all, hnorm_all = [], [], []
        top1_120, top5_120, hnorm_120 = [], [], []
        top1_24, top5_24, hnorm_24 = [], [], []
        for i in range(n_win):
            st = int(starts[i])
            c = int(counts[i])
            qi = q[st : st + c]
            lqi = log_q[st : st + c]
            q_desc = np.sort(qi)[::-1]
            t1 = float(q_desc[0])
            t5 = float(np.sum(q_desc[: min(5, c)]))
            ent = float(-np.sum(qi * lqi))
            hn = ent / math.log(max(c, 2))
            top1_all.append(t1)
            top5_all.append(t5)
            hnorm_all.append(hn)
            if c >= 100:
                top1_120.append(t1)
                top5_120.append(t5)
                hnorm_120.append(hn)
            else:
                top1_24.append(t1)
                top5_24.append(t5)
                hnorm_24.append(hn)
        rec = {
            "temp": t,
            "all_top1": float(np.mean(top1_all)),
            "all_top5": float(np.mean(top5_all)),
            "all_hnorm": float(np.mean(hnorm_all)),
            "p120_top1": float(np.mean(top1_120)) if top1_120 else 0.0,
            "p120_top5": float(np.mean(top5_120)) if top5_120 else 0.0,
            "p120_hnorm": float(np.mean(hnorm_120)) if hnorm_120 else 0.0,
            "p24_top1": float(np.mean(top1_24)) if top1_24 else 0.0,
            "p24_top5": float(np.mean(top5_24)) if top5_24 else 0.0,
            "p24_hnorm": float(np.mean(hnorm_24)) if hnorm_24 else 0.0,
        }
        rows.append(rec)
        print(
            f"{t:5.0f} | {rec['all_top1']:8.3f} {rec['all_top5']:8.3f} {rec['all_hnorm']:9.3f} | "
            f"{rec['p120_top1']:8.3f} {rec['p120_top5']:8.3f} {rec['p120_hnorm']:9.3f} | "
            f"{rec['p24_top1']:7.3f} {rec['p24_top5']:7.3f} {rec['p24_hnorm']:8.3f}",
            flush=True,
        )

    summary = {
        "max_logp_err": max_logp_err,
        "n_win": int(n_win),
        "spread_120_max_med": float(np.mean(spreads_120)) if spreads_120 else 0.0,
        "spread_120_top1_top2": float(np.mean(gap12_120)) if gap12_120 else 0.0,
        "spread_24_max_med": float(np.mean(spreads_24)) if spreads_24 else 0.0,
        "spread_24_top1_top2": float(np.mean(gap12_24)) if gap12_24 else 0.0,
        "grid": rows,
    }
    (out_dir / "temp_calibration.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    return summary


def format_peak_advice_toml(raw: dict, meta: dict) -> str:
    """复用 `fit_macro_advice.format_toml` 格式，在文件头写入 PKPO/CeSoR 训练摘要。"""
    meta_str = (
        f"PKPO max@K LOO + CeSoR (scripts/train_peak_advice.py) | "
        f"target_k={meta['target_k']}, iter={meta['iter']}/{meta['iters']}, "
        f"temp={meta['temp']:g}, beta_kl={meta['beta_kl']:g}, clip_eps={meta['clip_eps']:g}, "
        f"kl={meta['mean_kl']:.4f}, agree_ref={meta['top1_agree_ref'] * 100:.2f}%"
    )
    return format_toml(raw["w1"], raw["b1"], raw["w2"], raw["b2"], meta_str)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--calibrate-temp", action="store_true", help="仅执行温度标定诊断与 Rust-Python 一致性检查")
    p.add_argument(
        "--temp-grid",
        type=str,
        default="20,30,50,75,100,150,200,300,400",
        help="温度标定网格（逗号分隔）",
    )
    p.add_argument("--target-k", type=int, default=16, help="目标 max@K（如 1 / 8 / 16）")
    p.add_argument("--iters", type=int, default=12, help="闭环采样-更新总轮数（默认 12）")
    p.add_argument("--k-schedule", type=str, default=None, help="可选逗号分隔 CeSoR K 退火表")
    p.add_argument("--games", type=int, default=2048, help="每轮每训练卡组采样局数（默认 2048；标定模式默认建议 64）")
    p.add_argument("--seed", type=int, default=40_200_000, help="训练起始种子块（默认 40,200,000）")
    p.add_argument("--temp", type=float, default=150.0, help="教诲 Softmax 探索温度（默认 150.0）")
    p.add_argument("--ppo-epochs", type=int, default=4, help="每轮 PPO 迭代步数（默认 4）")
    p.add_argument("--clip-eps", type=float, default=0.2, help="PPO 裁剪系数（默认 0.2）")
    p.add_argument("--beta-kl", type=float, default=0.005, help="反向 KL 锚定权重（默认 0.005）")
    p.add_argument("--l2-anchor", type=float, default=1e-4, help="参考权重 L2 正则（默认 1e-4）")
    p.add_argument("--lr", type=float, default=3e-3, help="Adam 初始学习率（默认 3e-3）")
    p.add_argument("--max-grad-norm", type=float, default=1.0, help="全局梯度范数裁剪（默认 1.0）")
    p.add_argument(
        "--decks",
        type=str,
        default="default,stamina_build,wisdom_build",
        help="训练卡组（逗号分隔，仅允许主卡组，禁止 shadow）",
    )
    p.add_argument("--init-head", type=Path, default=Path("data/advice_head_darc.toml"), help="热启与 KL 锚定教诲头路径")
    p.add_argument(
        "--distilled-policy",
        type=Path,
        default=Path("data/distilled_apex.toml"),
        help="采样时固定的普通动作头路径（默认叠加 P1-a data/distilled_apex.toml；可改传 data/distilled_darc.toml）",
    )
    p.add_argument("--bench-exe", type=Path, default=Path("target/release/bench.exe"), help="Release bench 可执行文件")
    p.add_argument("--threads", type=int, default=0, help="Rust 采样线程数（0=自动）")
    p.add_argument("--keep-samples", action="store_true", help="保留中间 .rladv 二进制（默认每轮覆盖删除）")
    p.add_argument("--out-dir", type=Path, required=True, help="输出目录（保存 iter_*.toml / final.toml / history.json）")
    return p


def validate_decks(decks_csv: str) -> list[str]:
    deck_names = [d.strip() for d in decks_csv.split(",") if d.strip()]
    if not deck_names:
        raise ValueError("--decks 不能为空")
    for name in deck_names:
        if "shadow" in name.lower():
            raise ValueError(f"严禁将盲测影子卡组 {name!r} 加入训练集！")
        if name not in TRAIN_DECKS:
            raise ValueError(f"未知训练卡组 {name!r}（可选: {', '.join(TRAIN_DECKS)}）")
    return deck_names


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    repo_root = Path.cwd().resolve()
    bench_exe = args.bench_exe if args.bench_exe.is_absolute() else (repo_root / args.bench_exe)
    init_head_path = args.init_head if args.init_head.is_absolute() else (repo_root / args.init_head)
    distilled_path = (
        args.distilled_policy
        if args.distilled_policy.is_absolute()
        else (repo_root / args.distilled_policy)
    )
    out_dir = args.out_dir if args.out_dir.is_absolute() else (repo_root / args.out_dir)

    if not bench_exe.exists():
        sys.exit(f"ERROR: 找不到 bench 可执行文件: {bench_exe}（请先 cargo build --release --offline -p matsuri-tools --bin bench）")
    if not init_head_path.exists():
        sys.exit(f"ERROR: 找不到初始教诲头权重: {init_head_path}")
    if not distilled_path.exists():
        sys.exit(f"ERROR: 找不到普通动作基策权重: {distilled_path}")

    try:
        deck_names = validate_decks(args.decks)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    if args.calibrate_temp:
        grid = [float(x.strip()) for x in args.temp_grid.split(",") if x.strip()]
        calibrate_temperature(
            bench_exe=bench_exe,
            repo_root=repo_root,
            deck_names=deck_names,
            games=args.games,
            seed=args.seed,
            sample_temp=args.temp,
            init_head_path=init_head_path,
            distilled_policy_path=distilled_path,
            out_dir=out_dir,
            threads=args.threads if args.threads > 0 else None,
            temp_grid=grid,
        )
        return

    k_schedule = resolve_k_schedule(args.target_k, args.iters, args.k_schedule)
    out_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir = out_dir / "_samples"
    tmp_dir.mkdir(parents=True, exist_ok=True)

    ref_raw = load_advice_toml(init_head_path)
    out_scale = float(args.temp)
    ref_params = scale_to_internal(ref_raw, out_scale=out_scale)
    params = {k: v.copy() for k, v in ref_params.items()}
    m_state = {k: np.zeros_like(v) for k, v in params.items()}
    v_state = {k: np.zeros_like(v) for k, v in params.items()}
    current_head_path = init_head_path

    adam_step = 0
    beta1, beta2, adam_eps = 0.9, 0.999, 1e-8
    total_steps = args.iters * args.ppo_epochs

    history: list[dict] = []
    t0_all = time.time()
    print(
        f"Start P1-b AdviceHead PKPO+CeSoR training: target_k={args.target_k}, iters={args.iters}, "
        f"games/deck={args.games}, decks={deck_names}, temp={args.temp:g}, "
        f"beta_kl={args.beta_kl:g}, lr={args.lr:g}, distilled={distilled_path.name}",
        flush=True,
    )
    print(f"  k_schedule = {k_schedule}", flush=True)

    for it in range(1, args.iters + 1):
        t0_it = time.time()
        k_val = k_schedule[it - 1]
        deck_samples: list[tuple[str, dict]] = []
        for d_idx, deck_name in enumerate(deck_names):
            iter_seed = args.seed + (it - 1) * 100_000 + d_idx * 10_000
            samp_name = f"iter{it:02d}_{deck_name}.rladv" if args.keep_samples else f"cur_{deck_name}.rladv"
            samp_path = tmp_dir / samp_name
            run_rust_advice_sampler(
                bench_exe=bench_exe,
                repo_root=repo_root,
                cards=TRAIN_DECKS[deck_name],
                games=args.games,
                seed=iter_seed,
                temp=args.temp,
                advice_head_path=current_head_path,
                distilled_policy_path=distilled_path,
                out_path=samp_path,
                threads=args.threads if args.threads > 0 else None,
            )
            deck_samples.append((deck_name, load_rladv(samp_path)))
            if not args.keep_samples and samp_path.exists():
                samp_path.unlink()

        t_samp = time.time() - t0_it
        batch, deck_metrics = pack_advice_batch(
            deck_samples, k_val=k_val, ref_raw=ref_raw, temp=args.temp
        )

        last_info: dict = {}
        last_gnorm = 0.0
        for _ in range(args.ppo_epochs):
            adam_step += 1
            _, grads, last_info = advice_ppo_kl_loss_and_grads(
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
            for k in ("w1", "b1", "w2"):
                m_state[k] = beta1 * m_state[k] + (1.0 - beta1) * grads[k]
                v_state[k] = beta2 * v_state[k] + (1.0 - beta2) * (grads[k] * grads[k])
                params[k] -= step_lr * (m_state[k] / bc1) / (np.sqrt(v_state[k] / bc2) + adam_eps)

        raw_now = export_to_raw(params, out_scale=out_scale)
        for key in ("w1", "b1", "w2"):
            if not np.all(np.isfinite(raw_now[key])):
                raise RuntimeError(f"第 {it} 轮权重 {key} 出现非有限值")

        meta = {
            "target_k": args.target_k,
            "iter": it,
            "iters": args.iters,
            "temp": args.temp,
            "beta_kl": args.beta_kl,
            "clip_eps": args.clip_eps,
            "l2_anchor": args.l2_anchor,
            "mean_kl": last_info["mean_kl"],
            "top1_agree_ref": last_info["top1_agree_ref"],
        }
        iter_toml = out_dir / f"iter_{it:02d}.toml"
        iter_toml.write_text(format_peak_advice_toml(raw_now, meta), encoding="utf-8")
        current_head_path = iter_toml

        t_total = time.time() - t0_it
        mean_all = float(np.mean([m["mean"] for m in deck_metrics.values()]))
        bon20_all = float(np.mean([m["bon_20"] for m in deck_metrics.values()]))
        p95_all = float(np.mean([m["p95"] for m in deck_metrics.values()]))
        early_all = int(sum(m["early_end"] for m in deck_metrics.values()))

        rec = {
            "iter": it,
            "k": k_val,
            "t_sample_s": round(t_samp, 2),
            "t_iter_s": round(t_total, 2),
            "mean_all": round(mean_all, 2),
            "p95_all": round(p95_all, 2),
            "bon20_all": round(bon20_all, 2),
            "early_end_all": early_all,
            "grad_norm": round(last_gnorm, 4),
            "metrics": last_info,
            "decks": deck_metrics,
        }
        history.append(rec)
        print(
            f"[iter {it:02d}/{args.iters} K={k_val:2d}] "
            f"mean={mean_all:.1f} p95={p95_all:.1f} bon20={bon20_all:.1f} early={early_all} | "
            f"kl={last_info['mean_kl']:.4f} clip={last_info['clip_frac'] * 100:.1f}% "
            f"agree={last_info['top1_agree_ref'] * 100:.1f}% | "
            f"slot_p99={last_info['slot_abs_p99']:.1f} gnorm={last_gnorm:.3f} "
            f"({t_samp:.1f}s/{t_total:.1f}s)",
            flush=True,
        )

    final_toml = out_dir / "final.toml"
    final_toml.write_text(current_head_path.read_text(encoding="utf-8"), encoding="utf-8")
    (out_dir / "history.json").write_text(
        json.dumps(
            {
                "config": {
                    "target_k": args.target_k,
                    "iters": args.iters,
                    "k_schedule": k_schedule,
                    "games": args.games,
                    "seed": args.seed,
                    "temp": args.temp,
                    "ppo_epochs": args.ppo_epochs,
                    "clip_eps": args.clip_eps,
                    "beta_kl": args.beta_kl,
                    "l2_anchor": args.l2_anchor,
                    "lr": args.lr,
                    "decks": deck_names,
                    "init_head": str(init_head_path),
                    "distilled_policy": str(distilled_path),
                },
                "elapsed_s": round(time.time() - t0_all, 2),
                "history": history,
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"Done in {time.time() - t0_all:.1f}s -> {final_toml}", flush=True)


if __name__ == "__main__":
    main()
