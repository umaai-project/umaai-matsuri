#!/usr/bin/env python3
"""Unit tests for `scripts/train_peak_rollout.py`."""

from __future__ import annotations

import itertools
from pathlib import Path
import struct
import sys
import tempfile
import unittest

import numpy as np

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from fit_distilled import CAND_DIM, N_GROUPS, STATE_DIM, predict_residuals_raw  # noqa: E402
from train_peak_rollout import (  # noqa: E402
    CAND_DTYPE,
    DEC_DTYPE,
    GAME_DTYPE,
    HEADER_FMT,
    RLSAMP_MAGIC,
    RLSAMP_VERSION,
    exact_bon_k,
    export_params_to_fused,
    load_rlsamp,
    load_v3_toml,
    pack_rl_batch,
    pkpo_max_k_loo_advantages,
    ppo_kl_loss_and_grads,
    unfuse_standardization,
)


def brute_force_pkpo_loo(scores: list[float], k: int) -> np.ndarray:
    """穷举所有 C(M, K) 子集计算精确 max@K 留一优势（验证 O(M) 算法）。"""
    m = len(scores)
    in_vals = [[] for _ in range(m)]
    out_vals = [[] for _ in range(m)]
    for subset in itertools.combinations(range(m), k):
        mx = max(scores[idx] for idx in subset)
        sub_set = set(subset)
        for i in range(m):
            if i in sub_set:
                in_vals[i].append(mx)
            else:
                out_vals[i].append(mx)
    return np.array(
        [k * (np.mean(in_vals[i]) - np.mean(out_vals[i])) for i in range(m)],
        dtype=np.float64,
    )


class TestPeakRollout(unittest.TestCase):
    def test_pkpo_max_k_loo_matches_brute_force(self) -> None:
        scores = [81200.0, 85400.0, 83100.0, 88900.0, 84000.0, 86200.0, 79500.0, 87100.0, 84000.0, 85400.0]
        for k in (1, 2, 3, 5, 8):
            got = pkpo_max_k_loo_advantages(scores, k)
            expected = brute_force_pkpo_loo(scores, k)
            np.testing.assert_allclose(got, expected, atol=1e-9, rtol=1e-11)
            self.assertAlmostEqual(float(np.sum(got)), 0.0, places=7)
            # 并列分数必须获得完全相同优势
            self.assertAlmostEqual(got[1], got[9], places=12)
            self.assertAlmostEqual(got[4], got[8], places=12)

        # K=1 退化为 R_i - mean(R_{-i})
        adv1 = pkpo_max_k_loo_advantages(scores, 1)
        arr = np.asarray(scores)
        for i in range(len(scores)):
            loo_mean = (np.sum(arr) - arr[i]) / (len(scores) - 1)
            self.assertAlmostEqual(adv1[i], arr[i] - loo_mean, places=10)

        # exact_bon_k 验证
        for k in (1, 2, 4):
            bf_bon = np.mean([max(scores[i] for i in sub) for sub in itertools.combinations(range(len(scores)), k)])
            self.assertAlmostEqual(exact_bon_k(arr, k), float(bf_bon), places=8)

    def test_unfuse_and_refuse_roundtrip_exact(self) -> None:
        repo_root = SCRIPT_DIR.parent
        distilled_path = repo_root / "data" / "distilled_darc.toml"
        fused_orig = load_v3_toml(distilled_path)

        rng = np.random.default_rng(123)
        states = rng.normal(0.5, 2.0, size=(64, STATE_DIM))
        cands = rng.normal(-0.3, 1.5, size=(64, CAND_DIM))
        groups = rng.integers(0, N_GROUPS, size=(64,))
        stats = (
            np.mean(states, axis=0),
            np.maximum(np.std(states, axis=0), 1e-3),
            np.mean(cands, axis=0),
            np.maximum(np.std(cands, axis=0), 1e-3),
        )
        out_scale = 200.0
        params = unfuse_standardization(fused_orig, stats, out_scale=out_scale)
        fused_back = export_params_to_fused(params, stats, out_scale=out_scale)

        packed = {"states": states, "cands": cands, "groups": groups}
        pred_orig = predict_residuals_raw(packed, fused_orig)
        pred_back = predict_residuals_raw(packed, fused_back)
        max_diff = float(np.max(np.abs(pred_orig - pred_back)))
        self.assertLess(max_diff, 1e-6)

    def test_ppo_kl_analytical_grads_match_finite_diff(self) -> None:
        rng = np.random.default_rng(2026)
        hidden = 6
        n_dec = 12
        counts = rng.integers(2, 6, size=n_dec)
        total_rows = int(np.sum(counts))
        starts = np.zeros(n_dec, dtype=np.int64)
        starts[1:] = np.cumsum(counts[:-1])
        dec_ids = np.repeat(np.arange(n_dec, dtype=np.int64), counts)
        chosen_local = np.array([int(rng.integers(0, c)) for c in counts], dtype=np.int64)
        chosen_row = starts + chosen_local

        S = rng.normal(0.0, 1.0, size=(total_rows, STATE_DIM))
        C = rng.normal(0.0, 1.0, size=(total_rows, CAND_DIM))
        G = rng.integers(0, N_GROUPS, size=total_rows)
        hb = rng.normal(0.0, 150.0, size=total_rows)
        beh_logp = rng.uniform(-2.5, -0.2, size=n_dec)
        adv = rng.normal(0.0, 1.0, size=n_dec)
        dec_w = np.full(n_dec, 1.0 / n_dec, dtype=np.float64)

        # 构造参考 log_q_ref
        ref_logits = rng.normal(0.0, 1.0, size=total_rows)
        max_r = np.maximum.reduceat(ref_logits, starts)
        ex_r = np.exp(ref_logits - max_r[dec_ids])
        log_q_ref = (ref_logits - max_r[dec_ids]) - np.log(np.add.reduceat(ex_r, starts))[dec_ids]

        batch = {
            "n_dec": n_dec,
            "total_rows": total_rows,
            "S": S,
            "C": C,
            "G": G,
            "hand_base": hb,
            "starts": starts,
            "counts": counts,
            "dec_ids": dec_ids,
            "chosen_row": chosen_row,
            "beh_logp": beh_logp,
            "adv": adv,
            "dec_weights": dec_w,
            "log_q_ref": log_q_ref,
            "ref_scores": hb,
        }
        ref_params = {
            "w_state": rng.normal(0.0, 0.2, size=(hidden, STATE_DIM)),
            "w_cand": rng.normal(0.0, 0.2, size=(hidden, CAND_DIM)),
            "group_bias": rng.normal(0.0, 0.1, size=(N_GROUPS, hidden)),
            "b1": rng.normal(0.0, 0.1, size=(hidden,)),
            "w2": rng.normal(0.0, 0.2, size=(hidden,)),
            "b2": np.array(0.05, dtype=np.float64),
        }
        params = {
            k: np.array(v + rng.normal(0.0, 0.05, size=v.shape), dtype=np.float64)
            for k, v in ref_params.items()
        }

        kwargs = dict(temp=200.0, out_scale=200.0, clip_eps=0.5, beta_kl=0.07, l2_anchor=0.01)
        _, grads, _ = ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)

        eps = 1e-6
        for key in ("w_state", "w_cand", "group_bias", "b1", "w2", "b2"):
            arr = params[key]
            flat = arr.ravel()
            g_flat = grads[key].ravel()
            # 检查前 12 个元素（b2 为 1 个元素）
            for idx in range(min(len(flat), 12)):
                orig = flat[idx]
                flat[idx] = orig + eps
                loss_p, _, _ = ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)
                flat[idx] = orig - eps
                loss_m, _, _ = ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)
                flat[idx] = orig
                num_g = (loss_p - loss_m) / (2.0 * eps)
                self.assertAlmostEqual(
                    g_flat[idx],
                    num_g,
                    delta=max(1e-5, 1e-4 * abs(num_g)),
                    msg=f"梯度不匹配 {key}[{idx}]: analytic={g_flat[idx]}, numeric={num_g}",
                )

    def test_rlsamp_binary_roundtrip_and_corruption(self) -> None:
        games = np.zeros(2, dtype=GAME_DTYPE)
        games["seed"] = [100, 101]
        games["score"] = [84000, 87500]
        games["pt"] = [9500, 9900]
        games["turn"] = [77, 77]
        games["career_failed"] = [0, 0]

        decs = np.zeros(2, dtype=DEC_DTYPE)
        decs["game_idx"] = [0, 1]
        decs["row_start"] = [0, 2]
        decs["n_cands"] = [2, 3]
        decs["chosen_local"] = [1, 0]
        decs["beh_logp"] = [-0.693, -1.098]
        decs["state"] = np.ones((2, STATE_DIM), dtype=np.float32)

        cands = np.zeros(5, dtype=CAND_DTYPE)
        cands["group"] = [0, 11, 1, 2, 11]
        cands["hand_base"] = [100.0, 80.0, 120.0, 90.0, 70.0]
        cands["cand"] = np.full((5, CAND_DIM), 0.25, dtype=np.float32)

        header = struct.pack(
            HEADER_FMT,
            RLSAMP_MAGIC,
            RLSAMP_VERSION,
            STATE_DIM,
            CAND_DIM,
            200.0,
            len(games),
            len(decs),
            len(cands),
        )
        payload = header + games.tobytes() + decs.tobytes() + cands.tobytes()

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "sample.rlsamp"
            p.write_bytes(payload)
            loaded = load_rlsamp(p)
            self.assertAlmostEqual(loaded["temp"], 200.0, places=5)
            np.testing.assert_array_equal(loaded["games"]["score"], [84000, 87500])
            np.testing.assert_array_equal(loaded["decs"]["chosen_local"], [1, 0])
            np.testing.assert_array_equal(loaded["cands"]["group"], [0, 11, 1, 2, 11])

            # 验证 pack_rl_batch 端到端正常
            ref_fused = load_v3_toml(SCRIPT_DIR.parent / "data" / "distilled_darc.toml")
            batch, stats, metrics = pack_rl_batch([("default", loaded)], k_val=1, ref_fused=ref_fused, temp=200.0)
            self.assertEqual(batch["n_dec"], 2)
            self.assertEqual(batch["total_rows"], 5)
            self.assertEqual(metrics["default"]["early_end"], 0)
            self.assertEqual(len(stats), 4)

            # 截断文件必须报错
            bad_trunc = Path(td) / "trunc.rlsamp"
            bad_trunc.write_bytes(payload[:-4])
            with self.assertRaises(ValueError):
                load_rlsamp(bad_trunc)

            # 错误魔数必须报错
            bad_magic = Path(td) / "bad_magic.rlsamp"
            bad_magic.write_bytes(b"BADMAGIC" + payload[8:])
            with self.assertRaises(ValueError):
                load_rlsamp(bad_magic)


if __name__ == "__main__":
    unittest.main()
