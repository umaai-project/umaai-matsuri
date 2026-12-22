#!/usr/bin/env python3
"""从 `bench advice-diag --export-train` 导出的 JSONL 拟合轻量教诲宏观排序头 (`36 -> 32 -> 1` ReLU MLP)。

训练目标：120 排列上的温度缩放 Softmax 交叉熵（ListNet KL），按 `seed` 做 5 折交叉验证选 L2 正则；
导出权重 `data/advice_head_{darc,apex}.toml`（`version = 2`，1,217 参数，`w2/b2` 乘以温度 `tau` 回到评分点量纲）。

用法：
    python scripts/fit_macro_advice.py logs/advice_train/*/train_data.jsonl --out data/advice_head_darc.toml
    python scripts/fit_macro_advice.py logs/advice_apex/*/train_data.jsonl --target-key q_ce --out logs/advice_apex/head.toml
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import json
from pathlib import Path
import numpy as np

VERSION = 2
FEAT_DIM = 36
HIDDEN_DIM = 32


def load_windows(paths: list[Path], target_key: str = "q_mean") -> list[dict]:
    items = []
    for p in paths:
        with p.open(encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                rec = json.loads(line)
                feats = np.asarray(rec["feats"], dtype=np.float64)  # (5, 5, 36)
                if feats.shape != (5, 5, FEAT_DIM):
                    raise ValueError(f"教诲特征形状非法: {feats.shape}（期望 (5, 5, {FEAT_DIM})）")
                perms = np.asarray(rec["perms"], dtype=np.int64)    # (K, 5)
                if target_key not in rec:
                    raise ValueError(f"输入 JSONL 缺少目标字段 {target_key!r}")
                q = np.asarray(rec[target_key], dtype=np.float64)   # (K,)
                r801 = np.asarray(rec["respects_801"], dtype=bool)
                # T47/T59 生产路径在 801 锁定 24 候选内竞争，仅在有效竞争集内拟合排序
                if int(rec["window"]) >= 4 and r801.any():
                    perms = perms[r801]
                    q = q[r801]
                items.append({
                    "seed": int(rec["seed"]),
                    "deck_tag": str(rec["deck_tag"]),
                    "window": int(rec["window"]),
                    "turn": int(rec["turn"]),
                    "feats": feats,
                    "perms": perms,
                    "q": q,
                })
    return items


def softmax(x: np.ndarray) -> np.ndarray:
    z = x - np.max(x)
    e = np.exp(z)
    return e / np.sum(e)


def eval_dataset(items: list[dict], w1: np.ndarray, b1: np.ndarray, w2: np.ndarray, b2: float) -> dict:
    by_w: dict[int, list[tuple[float, float, float]]] = defaultdict(list)
    all_r1, all_r32, all_hit32 = [], [], []
    act_idx = np.arange(5)
    for it in items:
        F = it["feats"].reshape(25, FEAT_DIM)
        H = np.maximum(0.0, F @ w1.T + b1)
        S = (H @ w2 + b2).reshape(5, 5)
        P = it["perms"]
        pred = S[act_idx[None, :], P].sum(axis=1)
        q = it["q"]
        best_q = float(np.max(q))
        order = np.argsort(-pred)
        r1 = max(0.0, best_q - float(q[order[0]]))
        k32 = min(32, len(order))
        r32 = max(0.0, best_q - float(np.max(q[order[:k32]])))
        best_idx = int(np.argmax(q))
        hit32 = 1.0 if best_idx in order[:k32] else 0.0
        by_w[it["window"]].append((r1, r32, hit32))
        all_r1.append(r1)
        all_r32.append(r32)
        all_hit32.append(hit32)
    return {
        "r1": float(np.mean(all_r1)),
        "r32": float(np.mean(all_r32)),
        "hit32": float(np.mean(all_hit32)),
        "by_w": {
            w: (float(np.mean([x[0] for x in vs])), float(np.mean([x[1] for x in vs])), float(np.mean([x[2] for x in vs])))
            for w, vs in sorted(by_w.items())
        },
    }


def train_mlp(
    items: list[dict],
    l2: float,
    hidden: int = HIDDEN_DIM,
    tau: float = 150.0,
    epochs: int = 350,
    lr: float = 0.015,
    seed: int = 42,
) -> tuple[np.ndarray, np.ndarray, np.ndarray, float]:
    rng = np.random.default_rng(seed)
    w1 = rng.normal(0.0, np.sqrt(2.0 / FEAT_DIM), size=(hidden, FEAT_DIM))
    b1 = np.zeros(hidden, dtype=np.float64)
    w2 = rng.normal(0.0, np.sqrt(1.0 / hidden), size=(hidden,))
    b2 = 0.0

    targets = []
    for it in items:
        q = it["q"]
        p = softmax(q / tau)
        spread = float(np.max(q) - np.median(q))
        wt = float(np.clip(spread / 200.0, 0.3, 3.0))
        targets.append((it["feats"].reshape(25, FEAT_DIM), it["perms"], p, wt))

    params = [w1, b1, w2]
    m = [np.zeros_like(x) for x in params]
    v = [np.zeros_like(x) for x in params]
    beta1, beta2, eps = 0.9, 0.999, 1e-8
    act_offsets = (np.arange(5) * 5)[None, :]

    for ep in range(1, epochs + 1):
        gw1 = np.zeros_like(w1)
        gb1 = np.zeros_like(b1)
        gw2 = np.zeros_like(w2)
        tot_w = 0.0
        for F, P, p_tgt, wt in targets:
            Z = F @ w1.T + b1
            H = np.maximum(0.0, Z)
            s_flat = H @ w2
            flat_idx = act_offsets + P
            logits = s_flat[flat_idx].sum(axis=1)
            prob = softmax(logits)
            d_logits = (prob - p_tgt) * wt

            d_s = np.zeros(25, dtype=np.float64)
            np.add.at(d_s, flat_idx, d_logits[:, None])

            gw2 += d_s @ H
            d_H = np.outer(d_s, w2)
            d_Z = d_H * (Z > 0.0)
            gw1 += d_Z.T @ F
            gb1 += d_Z.sum(axis=0)
            tot_w += wt

        inv = 1.0 / max(tot_w, 1e-9)
        grads = [gw1 * inv + l2 * w1, gb1 * inv, gw2 * inv + l2 * w2]
        step_lr = lr * 0.5 * (1.0 + np.cos(np.pi * (ep - 1) / epochs))
        for i in range(3):
            m[i] = beta1 * m[i] + (1.0 - beta1) * grads[i]
            v[i] = beta2 * v[i] + (1.0 - beta2) * (grads[i] ** 2)
            m_hat = m[i] / (1.0 - beta1 ** ep)
            v_hat = v[i] / (1.0 - beta2 ** ep)
            params[i] -= step_lr * m_hat / (np.sqrt(v_hat) + eps)

    return w1, b1, w2, b2


def format_toml(w1: np.ndarray, b1: np.ndarray, w2: np.ndarray, b2: float, meta: str) -> str:
    hidden, feat_dim = w1.shape
    n_params = hidden * (feat_dim + 2) + 1
    lines = [
        f"# 轻量教诲宏观排序头 v{VERSION}（{feat_dim} -> {hidden} -> 1 ReLU MLP，{n_params} 参数；由 scripts/fit_macro_advice.py 拟合）",
        f"# {meta}",
        f"version = {VERSION}",
        f"hidden = {hidden}",
        "w1 = [",
    ]
    for row in w1:
        vals = ", ".join(f"{float(v):.6f}" for v in row)
        lines.append(f"  [{vals}],")
    lines.append("]")
    lines.append("b1 = [" + ", ".join(f"{float(v):.6f}" for v in b1) + "]")
    lines.append("w2 = [" + ", ".join(f"{float(v):.6f}" for v in w2) + "]")
    lines.append(f"b2 = {float(b2):.6f}")
    return "\n".join(lines) + "\n"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("inputs", nargs="+", type=Path)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--hidden", type=int, default=HIDDEN_DIM)
    ap.add_argument("--target-key", choices=("q_mean", "q_ce"), default="q_mean")
    ap.add_argument("--tau", type=float, default=150.0)
    ap.add_argument("--epochs", type=int, default=350)
    ap.add_argument("--folds", type=int, default=5)
    args = ap.parse_args()

    items = load_windows(args.inputs, target_key=args.target_key)
    seeds = sorted({it["seed"] for it in items})
    print(f"Loaded {len(items)} windows from {len(seeds)} games (target={args.target_key}, H={args.hidden})")

    l2_grid = [1e-4, 3e-4, 1e-3, 3e-3, 1e-2]
    best_l2 = l2_grid[0]
    best_r1 = float("inf")
    best_cv_info = None

    for l2 in l2_grid:
        oof_r1, oof_r32 = [], []
        by_w_r1: dict[int, list[float]] = defaultdict(list)
        for fold in range(args.folds):
            val_seeds = {s for idx, s in enumerate(seeds) if idx % args.folds == fold}
            tr = [it for it in items if it["seed"] not in val_seeds]
            va = [it for it in items if it["seed"] in val_seeds]
            w1, b1, w2, b2 = train_mlp(
                tr, l2=l2, hidden=args.hidden, tau=args.tau, epochs=args.epochs, seed=42 + fold
            )
            ev = eval_dataset(va, w1, b1, w2, b2)
            oof_r1.append(ev["r1"])
            oof_r32.append(ev["r32"])
            for w, (r1_w, _, _) in ev["by_w"].items():
                by_w_r1[w].append(r1_w)
        mr1 = float(np.mean(oof_r1))
        mr32 = float(np.mean(oof_r32))
        w_str = " ".join(f"W{w}:{np.mean(vs):.0f}" for w, vs in sorted(by_w_r1.items()))
        print(f"  l2={l2:g} -> OOF Top1_regret={mr1:.1f}, Top32_regret={mr32:.1f} | {w_str}")
        if mr1 < best_r1:
            best_r1 = mr1
            best_l2 = l2
            best_cv_info = (mr1, mr32, w_str)

    w1, b1, w2, b2 = train_mlp(items, l2=best_l2, hidden=args.hidden, tau=args.tau, epochs=args.epochs, seed=42)
    ev_tr = eval_dataset(items, w1, b1, w2, b2)
    w2_scaled = w2 * args.tau
    b2_scaled = b2 * args.tau
    meta = (
        f"windows={len(items)}, games={len(seeds)}, target={args.target_key}, hidden={args.hidden}, "
        f"tau={args.tau:g}, best_l2={best_l2:g}, oof_r1={best_cv_info[0]:.1f}, oof_r32={best_cv_info[1]:.1f}"
    )
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(format_toml(w1, b1, w2_scaled, b2_scaled, meta), encoding="utf-8")
    print(f"Saved {args.out} ({meta}; train_r1={ev_tr['r1']:.1f}, train_r32={ev_tr['r32']:.1f})")


if __name__ == "__main__":
    main()
