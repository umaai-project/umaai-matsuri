#!/usr/bin/env python3
"""Unit tests for `scripts/train_peak_advice.py`."""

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

from fit_macro_advice import FEAT_DIM, HIDDEN_DIM  # noqa: E402
from train_peak_advice import (  # noqa: E402
    GAME_DTYPE,
    HEADER_FMT,
    N_SLOTS,
    RLADV_MAGIC,
    RLADV_VERSION,
    WIN_DTYPE,
    advice_ppo_kl_loss_and_grads,
    export_to_raw,
    format_peak_advice_toml,
    load_advice_toml,
    load_rladv,
    pack_advice_batch,
    predict_perm_scores_raw,
    scale_to_internal,
    validate_decks,
)


class TestPeakAdvice(unittest.TestCase):
    def test_advice_toml_roundtrip_and_zero_step_exact(self) -> None:
        repo_root = SCRIPT_DIR.parent
        head_path = repo_root / "data" / "advice_head_darc.toml"
        raw_orig = load_advice_toml(head_path)

        rng = np.random.default_rng(101)
        n_win = 4
        feats_flat = rng.normal(0.3, 0.5, size=(n_win * 25, FEAT_DIM))
        perms_120 = np.asarray(list(itertools.permutations(range(N_SLOTS))), dtype=np.int64)
        win_ids = np.repeat(np.arange(n_win, dtype=np.int64), len(perms_120))
        perms_all = np.tile(perms_120, (n_win, 1))
        act_offsets = (np.arange(N_SLOTS, dtype=np.int64) * N_SLOTS)[None, :]
        flat_slot_idx = win_ids[:, None] * 25 + act_offsets + perms_all

        out_scale = 120.0
        internal = scale_to_internal(raw_orig, out_scale=out_scale)
        raw_back = export_to_raw(internal, out_scale=out_scale)

        pred_orig = predict_perm_scores_raw(feats_flat, flat_slot_idx, raw_orig)
        pred_back = predict_perm_scores_raw(feats_flat, flat_slot_idx, raw_back)
        # b2 为常数项，只影响全局常数偏移 5*b2；data/advice_head_darc.toml 中 b2=0，应逐位一致
        self.assertLess(float(np.max(np.abs(pred_orig - pred_back))), 1e-9)

        with tempfile.TemporaryDirectory() as td:
            out_p = Path(td) / "exported.toml"
            out_p.write_text(
                format_peak_advice_toml(
                    raw_back,
                    {
                        "target_k": 16,
                        "iter": 1,
                        "iters": 12,
                        "temp": 120.0,
                        "beta_kl": 0.005,
                        "clip_eps": 0.2,
                        "mean_kl": 0.01,
                        "top1_agree_ref": 0.95,
                    },
                ),
                encoding="utf-8",
            )
            reloaded = load_advice_toml(out_p)
            pred_reload = predict_perm_scores_raw(feats_flat, flat_slot_idx, reloaded)
            self.assertLess(float(np.max(np.abs(pred_orig - pred_reload))), 1e-3)

    def test_advice_ppo_kl_analytical_grads_match_finite_diff(self) -> None:
        rng = np.random.default_rng(2027)
        perms_120 = np.asarray(list(itertools.permutations(range(N_SLOTS))), dtype=np.int64)
        perms_24 = perms_120[perms_120[:, 0] == 4]  # 模拟 801 锁定在 act=0 的 24 排列
        self.assertEqual(len(perms_24), 24)

        # 混合 3 个 120 排列窗口 + 2 个 24 排列窗口
        perm_blocks = [perms_120, perms_120, perms_120, perms_24, perms_24]
        n_win = len(perm_blocks)
        counts = np.array([len(b) for b in perm_blocks], dtype=np.int64)
        starts = np.zeros(n_win, dtype=np.int64)
        starts[1:] = np.cumsum(counts[:-1])
        perms_all = np.concatenate(perm_blocks, axis=0)
        win_ids = np.repeat(np.arange(n_win, dtype=np.int64), counts)
        act_offsets = (np.arange(N_SLOTS, dtype=np.int64) * N_SLOTS)[None, :]
        flat_slot_idx = win_ids[:, None] * 25 + act_offsets + perms_all

        chosen_local = np.array([int(rng.integers(0, c)) for c in counts], dtype=np.int64)
        chosen_row = starts + chosen_local
        f_flat = rng.normal(0.0, 0.8, size=(n_win * 25, FEAT_DIM))
        beh_logp = rng.uniform(-4.0, -1.0, size=n_win)
        adv = rng.normal(0.0, 1.0, size=n_win)
        win_w = np.full(n_win, 1.0 / n_win, dtype=np.float64)

        ref_logits = rng.normal(0.0, 0.7, size=len(perms_all))
        max_r = np.maximum.reduceat(ref_logits, starts)
        ex_r = np.exp(ref_logits - max_r[win_ids])
        log_q_ref = (ref_logits - max_r[win_ids]) - np.log(np.add.reduceat(ex_r, starts))[win_ids]

        batch = {
            "n_win": n_win,
            "total_perms": len(perms_all),
            "n_slots_total": n_win * 25,
            "F_flat": f_flat,
            "flat_slot_idx": flat_slot_idx,
            "starts": starts,
            "counts": counts,
            "win_ids": win_ids,
            "chosen_row": chosen_row,
            "beh_logp": beh_logp,
            "adv": adv,
            "win_weights": win_w,
            "log_q_ref": log_q_ref,
            "ref_scores": ref_logits * 120.0,
        }

        ref_params = {
            "w1": rng.normal(0.0, 0.2, size=(HIDDEN_DIM, FEAT_DIM)),
            "b1": rng.normal(0.0, 0.1, size=(HIDDEN_DIM,)),
            "w2": rng.normal(0.0, 0.3, size=(HIDDEN_DIM,)),
        }
        params = {
            k: np.array(v + rng.normal(0.0, 0.04, size=v.shape), dtype=np.float64)
            for k, v in ref_params.items()
        }

        kwargs = dict(temp=100.0, out_scale=120.0, clip_eps=0.5, beta_kl=0.05, l2_anchor=0.01)
        _, grads, _ = advice_ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)

        eps = 1e-6
        for key in ("w1", "b1", "w2"):
            arr = params[key]
            flat = arr.ravel()
            g_flat = grads[key].ravel()
            # 抽检 15 个分布均匀的参数元素
            indices = np.linspace(0, len(flat) - 1, min(len(flat), 15), dtype=int)
            for idx in indices:
                orig = flat[idx]
                flat[idx] = orig + eps
                loss_p, _, _ = advice_ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)
                flat[idx] = orig - eps
                loss_m, _, _ = advice_ppo_kl_loss_and_grads(params, ref_params, batch, **kwargs)
                flat[idx] = orig
                num_g = (loss_p - loss_m) / (2.0 * eps)
                self.assertAlmostEqual(
                    g_flat[idx],
                    num_g,
                    delta=max(1e-5, 1e-4 * abs(num_g)),
                    msg=f"梯度不匹配 {key}[{idx}]: analytic={g_flat[idx]}, numeric={num_g}",
                )

    def test_rladv_binary_roundtrip_and_corruption(self) -> None:
        games = np.zeros(2, dtype=GAME_DTYPE)
        games["seed"] = [200, 201]
        games["score"] = [84200, 88100]
        games["pt"] = [9600, 10100]
        games["turn"] = [77, 77]
        games["career_failed"] = [0, 0]

        perms_w0 = np.array([[0, 1, 2, 3, 4], [1, 0, 2, 3, 4], [2, 1, 0, 3, 4]], dtype=np.uint8)
        perms_w4 = np.array([[4, 0, 1, 2, 3], [4, 1, 0, 2, 3]], dtype=np.uint8)
        perms_all = np.concatenate([perms_w0, perms_w4], axis=0)

        wins = np.zeros(2, dtype=WIN_DTYPE)
        wins["game_idx"] = [0, 1]
        wins["perm_start"] = [0, 3]
        wins["n_perms"] = [3, 2]
        wins["chosen_local"] = [2, 1]
        wins["turn"] = [2, 47]
        wins["beh_logp"] = [-1.1, -0.7]
        wins["feats"] = np.full((2, N_SLOTS, N_SLOTS, FEAT_DIM), 0.2, dtype=np.float32)

        header = struct.pack(
            HEADER_FMT,
            RLADV_MAGIC,
            RLADV_VERSION,
            FEAT_DIM,
            N_SLOTS,
            150.0,
            len(games),
            len(wins),
            len(perms_all),
        )
        payload = header + games.tobytes() + wins.tobytes() + perms_all.tobytes()

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "sample.rladv"
            p.write_bytes(payload)
            loaded = load_rladv(p)
            self.assertAlmostEqual(loaded["temp"], 150.0, places=5)
            np.testing.assert_array_equal(loaded["games"]["score"], [84200, 88100])
            np.testing.assert_array_equal(loaded["windows"]["turn"], [2, 47])
            np.testing.assert_array_equal(loaded["perms"], perms_all)

            ref_raw = load_advice_toml(SCRIPT_DIR.parent / "data" / "advice_head_darc.toml")
            batch, metrics = pack_advice_batch([("default", loaded)], k_val=1, ref_raw=ref_raw, temp=150.0)
            self.assertEqual(batch["n_win"], 2)
            self.assertEqual(batch["total_perms"], 5)
            self.assertEqual(metrics["default"]["early_end"], 0)

            bad_trunc = Path(td) / "trunc.rladv"
            bad_trunc.write_bytes(payload[:-3])
            with self.assertRaises(ValueError):
                load_rladv(bad_trunc)

            bad_magic = Path(td) / "bad_magic.rladv"
            bad_magic.write_bytes(b"BADMAGIC" + payload[8:])
            with self.assertRaises(ValueError):
                load_rladv(bad_magic)

    def test_shadow_deck_rejected(self) -> None:
        self.assertEqual(validate_decks("default,stamina_build,wisdom_build"), ["default", "stamina_build", "wisdom_build"])
        with self.assertRaises(ValueError):
            validate_decks("default,stamina_shadow")
        with self.assertRaises(ValueError):
            validate_decks("wisdom_shadow")
        with self.assertRaises(ValueError):
            validate_decks("unknown_deck")


if __name__ == "__main__":
    unittest.main()
