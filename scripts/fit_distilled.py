#!/usr/bin/env python3
"""从 `bench distill` 导出的多卡组无量纲特征 CSV 拟合 `version = 2` `distilled.toml`。

优化目标：决策级温度缩放 Softmax KL 散度（严格凸、精确 80×80 Newton 求解）+ 按局 K 折交叉验证选 L2 正则，
并同步输出组内去均值岭回归（Ridge）作为对照基线。

用法：
    python scripts/fit_distilled.py logs/distill/*.csv --out data/distilled.toml --json logs/distill/fit_summary.json
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import csv
import json
import math
from pathlib import Path
import sys
import numpy as np

N_GROUPS = 15
N_STATE = 4
N_BOARD = 10
N_GROUP_PARAMS = N_GROUPS * N_STATE  # 60
N_BOARD_PARAMS = 2 * N_BOARD         # 20
N_PARAMS = N_GROUP_PARAMS + N_BOARD_PARAMS  # 80


def load_distill_csvs(paths: list[Path]) -> list[dict]:
    """读取 1+ 份 `bench distill` CSV，按 `(file_idx, seed, decision_id)` 聚合成决策列表。"""
    grouped: dict[tuple[int, int, int], list[dict]] = defaultdict(list)
    for file_idx, path in enumerate(paths):
        with path.open(encoding="utf-8-sig", newline="") as fh:
            reader = csv.DictReader(fh)
            for row in reader:
                key = (file_idx, int(row["seed"]), int(row["decision_id"]))
                grouped[key].append(row)

    decisions: list[dict] = []
    for (file_idx, seed, dec_id), rows in sorted(grouped.items()):
        if len(rows) < 2:
            continue
        k = len(rows)
        X = np.zeros((k, N_PARAMS), dtype=np.float64)
        base = np.zeros(k, dtype=np.float64)
        search = np.zeros(k, dtype=np.float64)
        deck_tag = rows[0]["deck_tag"]
        turn = int(rows[0]["turn"])
        valid = True
        for i, r in enumerate(rows):
            grp = int(r["action_group"])
            if not (0 <= grp < N_GROUPS):
                valid = False
                break
            b_val = float(r["hand_base_score"])
            s_val = float(r["search_score"])
            if not (math.isfinite(b_val) and math.isfinite(s_val)):
                valid = False
                break
            base[i] = b_val
            search[i] = s_val
            s_vec = [float(r[f"s{j}"]) for j in range(N_STATE)]
            b_vec = [float(r[f"b{j}"]) for j in range(N_BOARD)]
            if not all(math.isfinite(v) for v in s_vec + b_vec):
                valid = False
                break
            X[i, grp * N_STATE : (grp + 1) * N_STATE] = s_vec
            time_feat = s_vec[1]
            X[i, N_GROUP_PARAMS : N_GROUP_PARAMS + N_BOARD] = b_vec
            X[i, N_GROUP_PARAMS + N_BOARD : N_PARAMS] = [time_feat * v for v in b_vec]
        if not valid:
            continue
        decisions.append({
            "game_key": f"{file_idx}:{deck_tag}:{seed}",
            "deck_tag": deck_tag,
            "seed": seed,
            "turn": turn,
            "decision_id": dec_id,
            "X": X,
            "base": base,
            "search": search,
        })
    if not decisions:
        raise ValueError("未读取到任何有效决策样本（需要 >= 2 候选的决策点）")
    return decisions


def _softmax(logits: np.ndarray) -> np.ndarray:
    shifted = logits - np.max(logits)
    exps = np.exp(shifted)
    return exps / np.sum(exps)


def _stakes_weight(search: np.ndarray) -> float:
    """按候选最优与次优搜索分差对决策加权（聚焦高价值分歧点，抑制噪声平局）。"""
    s_sorted = np.sort(search)
    gap = float(s_sorted[-1] - s_sorted[-2])
    return min(3.0, max(0.2, gap / 100.0))


def fit_softmax_kl(
    decisions: list[dict],
    tau: float = 200.0,
    l2: float = 1e-3,
    max_iter: int = 40,
    tol: float = 1e-8,
) -> np.ndarray:
    """RMS 列标准化 + 自适应基线缩放 `c` 的决策级加权交叉熵精确 Newton 求解。

    无量纲特征的列量级差异显著（如 `delta_stat/headroom` RMS ~0.06，而 `pt/100` RMS ~0.7），
    先按列 RMS 标准化再施加 L2 正则可避免小量级特征被过度惩罚；求解后反缩放回原特征空间，
    并按 `w / c` 折回 `MatsuriTrainer::ordinary_score` 的 `base + X @ w` 口径。
    """
    all_X = np.vstack([d["X"] for d in decisions])
    col_rms = np.sqrt(np.mean(all_X * all_X, axis=0))
    active = col_rms > 1e-6
    col_scale = np.where(active, col_rms, 1.0)

    p_dim = N_PARAMS + 1
    theta = np.zeros(p_dim, dtype=np.float64)
    theta[0] = 1.0
    inv_n = 1.0 / len(decisions)
    inv_tau = 1.0 / max(tau, 1.0)

    Zs: list[np.ndarray] = []
    bests: list[int] = []
    wts: list[float] = []
    for d in decisions:
        k = len(d["base"])
        Z = np.empty((k, p_dim), dtype=np.float64)
        Z[:, 0] = d["base"] * inv_tau
        Z[:, 1:] = d["X"] / col_scale[None, :]
        Zs.append(Z)
        bests.append(int(np.argmax(d["search"])))
        wts.append(_stakes_weight(d["search"]))

    reg = np.full(p_dim, l2, dtype=np.float64)
    reg[0] = 1e-6

    def eval_obj(th: np.ndarray, need_hess: bool) -> tuple[float, np.ndarray, np.ndarray | None]:
        loss = 0.0
        grad = np.zeros(p_dim, dtype=np.float64)
        hess = np.zeros((p_dim, p_dim), dtype=np.float64) if need_hess else None
        for Z, best_i, wt in zip(Zs, bests, wts):
            q = _softmax(Z @ th)
            loss += wt * (-float(np.log(max(float(q[best_i]), 1e-300))))
            if need_hess:
                diff = q.copy()
                diff[best_i] -= 1.0
                grad += wt * (Z.T @ diff)
                qZ = Z * q[:, None]
                mx = np.sum(qZ, axis=0)
                assert hess is not None
                hess += wt * (Z.T @ qZ - np.outer(mx, mx))
        loss = loss * inv_n + 0.5 * float(np.sum(reg * th * th))
        if need_hess:
            grad = grad * inv_n + reg * th
            assert hess is not None
            hess = hess * inv_n + np.diag(reg)
        return loss, grad, hess

    for _ in range(max_iter):
        loss, grad, hess = eval_obj(theta, need_hess=True)
        assert hess is not None
        if float(np.linalg.norm(grad)) < tol:
            break
        try:
            step = -np.linalg.solve(hess, grad)
        except np.linalg.LinAlgError:
            step = -np.linalg.lstsq(hess + 1e-6 * np.eye(p_dim), grad, rcond=None)[0]
        slope = float(np.dot(grad, step))
        if slope >= 0.0:
            step = -grad
            slope = float(np.dot(grad, step))
        alpha = 1.0
        while alpha > 1e-8:
            th_next = theta + alpha * step
            loss_next, _, _ = eval_obj(th_next, need_hess=False)
            if loss_next <= loss + 1e-4 * alpha * slope:
                theta = th_next
                break
            alpha *= 0.5
        else:
            break
        if float(np.linalg.norm(alpha * step)) < tol:
            break

    c_eff = max(float(theta[0]) * inv_tau, 1e-6)
    w = (theta[1:] / col_scale) / c_eff
    return np.where(active, w, 0.0)


def fit_ridge_demeaned(decisions: list[dict], l2: float = 1e-2) -> np.ndarray:
    """对照基线：组内去均值岭回归，拟合 `(search - base) ~ X @ w`。"""
    XtX = l2 * np.eye(N_PARAMS, dtype=np.float64)
    Xty = np.zeros(N_PARAMS, dtype=np.float64)
    total_rows = 0
    for d in decisions:
        X = d["X"]
        y = d["search"] - d["base"]
        Xc = X - np.mean(X, axis=0, keepdims=True)
        yc = y - np.mean(y)
        XtX += Xc.T @ Xc
        Xty += Xc.T @ yc
        total_rows += len(y)
    # 按行缩放正则以保持量纲一致
    if total_rows > 0:
        XtX = (XtX - l2 * np.eye(N_PARAMS)) / total_rows + l2 * np.eye(N_PARAMS)
        Xty = Xty / total_rows
    return np.linalg.solve(XtX, Xty)


def evaluate_weights(decisions: list[dict], w: np.ndarray, tau: float = 200.0) -> dict:
    """评估权重在给定决策集合上的 Top-1 搜索一致率、平均搜索遗憾与平均 KL 损失。"""
    if not decisions:
        return {"decisions": 0, "top1_match": 0.0, "mean_regret": 0.0, "mean_kl": 0.0}
    matches = 0
    regret_sum = 0.0
    kl_sum = 0.0
    inv_tau = 1.0 / tau
    for d in decisions:
        pred = d["base"] + d["X"] @ w
        best_pred_idx = int(np.argmax(pred))
        best_search = float(np.max(d["search"]))
        best_search_idx = int(np.argmax(d["search"]))
        if best_pred_idx == best_search_idx:
            matches += 1
        regret_sum += best_search - float(d["search"][best_pred_idx])
        p = _softmax(d["search"] * inv_tau)
        q = _softmax(pred * inv_tau)
        kl_sum += float(np.sum(p * (np.log(np.maximum(p, 1e-300)) - np.log(np.maximum(q, 1e-300)))))
    n = len(decisions)
    return {
        "decisions": n,
        "top1_match": matches / n,
        "mean_regret": regret_sum / n,
        "mean_kl": kl_sum / n,
    }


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


def fit_and_validate(
    decisions: list[dict],
    tau: float = 200.0,
    k_folds: int = 5,
    l2_grid: list[float] | None = None,
) -> tuple[np.ndarray, dict]:
    """按局 K 折 CV 选择最优 L2，再在全量样本上拟合最终 `v2` 权重并返回验证摘要。"""
    if l2_grid is None:
        l2_grid = [3e-4, 1e-3, 3e-3, 1e-2, 3e-2, 1e-1]

    folds = make_game_folds(decisions, k_folds)
    zero_w = np.zeros(N_PARAMS, dtype=np.float64)
    base_metrics = evaluate_weights(decisions, zero_w, tau=tau)

    cv_results: list[dict] = []
    if len(folds) >= 2:
        for l2 in l2_grid:
            oof_matches = 0
            oof_regret = 0.0
            oof_kl = 0.0
            oof_n = 0
            for fold_idx, val_indices in enumerate(folds):
                val_set = set(val_indices)
                train_dec = [d for i, d in enumerate(decisions) if i not in val_set]
                val_dec = [decisions[i] for i in val_indices]
                w_fold = fit_softmax_kl(train_dec, tau=tau, l2=l2)
                m = evaluate_weights(val_dec, w_fold, tau=tau)
                oof_matches += int(round(m["top1_match"] * m["decisions"]))
                oof_regret += m["mean_regret"] * m["decisions"]
                oof_kl += m["mean_kl"] * m["decisions"]
                oof_n += m["decisions"]
            cv_results.append({
                "l2": l2,
                "oof_top1_match": oof_matches / oof_n,
                "oof_mean_regret": oof_regret / oof_n,
                "oof_mean_kl": oof_kl / oof_n,
            })
        base_kl = base_metrics["mean_kl"]
        kl_ok = [r for r in cv_results if r["oof_mean_kl"] <= base_kl]
        if kl_ok:
            best_cv = min(kl_ok, key=lambda r: (-r["oof_top1_match"], r["oof_mean_regret"]))
        else:
            best_cv = min(cv_results, key=lambda r: (r["oof_mean_kl"], r["oof_mean_regret"]))
        best_l2 = float(best_cv["l2"])
    else:
        best_l2 = 1e-4
        best_cv = None

    final_w = fit_softmax_kl(decisions, tau=tau, l2=best_l2)
    ridge_w = fit_ridge_demeaned(decisions, l2=max(best_l2, 1e-3))

    train_v2 = evaluate_weights(decisions, final_w, tau=tau)
    train_ridge = evaluate_weights(decisions, ridge_w, tau=tau)

    by_deck: dict[str, list[dict]] = defaultdict(list)
    for d in decisions:
        by_deck[d["deck_tag"]].append(d)
    per_deck = {
        tag: {
            "base": evaluate_weights(ds, zero_w, tau=tau),
            "v2": evaluate_weights(ds, final_w, tau=tau),
            "ridge": evaluate_weights(ds, ridge_w, tau=tau),
        }
        for tag, ds in sorted(by_deck.items())
    }

    summary = {
        "total_decisions": len(decisions),
        "total_games": len({d["game_key"] for d in decisions}),
        "tau": tau,
        "k_folds": len(folds),
        "best_l2": best_l2,
        "best_cv": best_cv,
        "cv_grid": cv_results,
        "base": base_metrics,
        "v2_train": train_v2,
        "ridge_train": train_ridge,
        "per_deck": per_deck,
        "weight_l2_norm": float(np.linalg.norm(final_w)),
        "weight_max_abs": float(np.max(np.abs(final_w))),
    }
    return final_w, summary


def format_v2_toml(w: np.ndarray, summary: dict) -> str:
    """将 80 维权重向量格式化为 `version = 2` `distilled.toml`。"""
    groups = w[:N_GROUP_PARAMS].reshape((N_GROUPS, N_STATE))
    board = w[N_GROUP_PARAMS:].reshape((2, N_BOARD))
    cv_note = ""
    if summary.get("best_cv"):
        cv = summary["best_cv"]
        cv_note = (
            f"OOF top1={cv['oof_top1_match'] * 100:.2f}% "
            f"(base {summary['base']['top1_match'] * 100:.2f}%), "
            f"OOF regret={cv['oof_mean_regret']:.2f} "
            f"(base {summary['base']['mean_regret']:.2f})"
        )
    lines = [
        "# 搜索蒸馏权重 v2（无量纲尺度不变特征；由 scripts/fit_distilled.py 拟合）",
        f"# games={summary['total_games']}, decisions={summary['total_decisions']}, "
        f"tau={summary['tau']}, best_l2={summary['best_l2']:g}",
    ]
    if cv_note:
        lines.append(f"# {cv_note}")
    lines += [
        "# groups 15×4 = [1.0, turn/77, vital/max_vital, checkpoint_gap]",
        "# board  2×10 = [const, turn/77] × [5×stat/headroom, pt/100, vital/max_vital, fail, shining, act_slot_gap]",
        "version = 2",
        "groups = [",
    ]
    for row in groups:
        vals = ", ".join(f"{float(v):.8f}" for v in row)
        lines.append(f"  [{vals}],")
    lines.append("]")
    lines.append("board = [")
    for row in board:
        vals = ", ".join(f"{float(v):.8f}" for v in row)
        lines.append(f"  [{vals}],")
    lines.append("]")
    return "\n".join(lines) + "\n"


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("inputs", nargs="+", type=Path, help="输入 `bench distill` CSV 文件（1 个或多个）")
    p.add_argument("--out", type=Path, required=True, help="输出 `version = 2` TOML 路径")
    p.add_argument("--json", type=Path, default=None, help="可选：输出拟合与验证摘要 JSON 路径")
    p.add_argument("--tau", type=float, default=200.0, help="Softmax 温度（默认 200.0）")
    p.add_argument("--folds", type=int, default=5, help="按局 K 折 CV 折数（默认 5）")
    return p


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    try:
        decisions = load_distill_csvs(args.inputs)
        w, summary = fit_and_validate(decisions, tau=args.tau, k_folds=args.folds)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    if not np.all(np.isfinite(w)):
        sys.exit("ERROR: 拟合权重包含非有限值")

    toml_text = format_v2_toml(w, summary)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(toml_text, encoding="utf-8")

    if args.json is not None:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

    cv = summary.get("best_cv")
    print(
        f"Fitted v2 distilled policy: games={summary['total_games']}, "
        f"decisions={summary['total_decisions']}, best_l2={summary['best_l2']:g}"
    )
    print(
        f"  Base   : top1={summary['base']['top1_match'] * 100:.2f}%, "
        f"regret={summary['base']['mean_regret']:.2f}"
    )
    if cv is not None:
        print(
            f"  V2 OOF : top1={cv['oof_top1_match'] * 100:.2f}%, "
            f"regret={cv['oof_mean_regret']:.2f}"
        )
    print(
        f"  V2 Full: top1={summary['v2_train']['top1_match'] * 100:.2f}%, "
        f"regret={summary['v2_train']['mean_regret']:.2f} "
        f"(Ridge top1={summary['ridge_train']['top1_match'] * 100:.2f}%, "
        f"regret={summary['ridge_train']['mean_regret']:.2f})"
    )


if __name__ == "__main__":
    main()
