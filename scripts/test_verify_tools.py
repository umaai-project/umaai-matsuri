#!/usr/bin/env python3
"""配对验证工具链单元测试（search_check.py / colab_verify.py / merge_verify.py）。

运行方式：
    python -m unittest scripts/test_verify_tools.py -v
"""

from __future__ import annotations

import csv
import io
import json
import math
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import tomllib
import unittest
from contextlib import redirect_stdout

SCRIPTS_DIR = Path(__file__).resolve().parent
ROOT = SCRIPTS_DIR.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import colab_verify  # noqa: E402
import fit_distilled  # noqa: E402
import ga_trainer as ga  # noqa: E402
import merge_luck  # noqa: E402
import merge_verify  # noqa: E402
import search_check  # noqa: E402


def _write_csv(path: Path, fieldnames: list[str], rows: list[dict]) -> None:
    with path.open("w", encoding="utf-8", newline="") as fh:
        writer = csv.DictWriter(fh, fieldnames=fieldnames)
        writer.writeheader()
        for row in rows:
            writer.writerow(row)


class TestMergeVerify(unittest.TestCase):
    """测试 merge_verify.py 的合并、过滤、冲突检测与统计口径。"""

    def test_disjoint_merge_and_exact_duplicate_dedup(self) -> None:
        fields = ["check", "arm", "seed", "uma", "deck", "sire", "score", "pt", "turn", "elapsed_us"]
        rows_local = [
            {"check": "speed", "arm": "current", "seed": 100, "uma": 105902, "deck": "main", "sire": "b18_root", "score": 30000, "pt": 1000, "turn": 72, "elapsed_us": 1000000},
            {"check": "speed", "arm": "new",     "seed": 100, "uma": 105902, "deck": "main", "sire": "b18_root", "score": 30200, "pt": 1010, "turn": 72, "elapsed_us": 1100000},
            {"check": "speed", "arm": "current", "seed": 101, "uma": 102102, "deck": "shadow", "sire": "b18_none", "score": 31000, "pt": 1020, "turn": 72, "elapsed_us": 1000000},
            {"check": "speed", "arm": "new",     "seed": 101, "uma": 102102, "deck": "shadow", "sire": "b18_none", "score": 31400, "pt": 1030, "turn": 72, "elapsed_us": 1050000},
        ]
        # colab 包含一个新种子 + 一条完全相同的重复行（应去重）
        rows_colab = [
            rows_local[0],
            {"check": "speed", "arm": "current", "seed": 200, "uma": 105902, "deck": "main", "sire": "b99_root", "score": 32000, "pt": 1040, "turn": 72, "elapsed_us": 900000},
            {"check": "speed", "arm": "new",     "seed": 200, "uma": 105902, "deck": "main", "sire": "b99_root", "score": 32600, "pt": 1060, "turn": 72, "elapsed_us": 950000},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p1, p2 = Path(tmp) / "local.csv", Path(tmp) / "colab.csv"
            _write_csv(p1, fields, rows_local)
            _write_csv(p2, fields, rows_colab)
            report, paired_rows = merge_verify.merge_and_analyze([p1, p2], bootstrap_iters=500, bootstrap_seed=7)

        self.assertEqual(report["meta"]["total_paired"], 3)
        self.assertEqual(report["meta"]["total_incomplete_dropped"], 0)
        self.assertEqual(report["meta"]["exact_duplicates_dropped"], 1)
        self.assertEqual(len(paired_rows), 6)

        speed = report["checks"]["speed"]
        self.assertEqual(speed["paired_count"], 3)
        self.assertAlmostEqual(speed["mean_diff"], 400.0)
        self.assertEqual(speed["wins"], 3)
        self.assertEqual(speed["losses"], 0)
        self.assertIn("main", speed["by_deck"])
        self.assertIn("shadow", speed["by_deck"])
        self.assertIn("105902", speed["by_uma"])
        self.assertIn("102102", speed["by_uma"])

    def test_incomplete_pair_filtering(self) -> None:
        fields = ["check", "role", "seed", "deck", "score"]
        rows = [
            {"check": "speed", "role": "control",   "seed": 1, "deck": "main", "score": 100},
            {"check": "speed", "role": "treatment", "seed": 1, "deck": "main", "score": 110},
            # seed 2 只有 control，应被过滤
            {"check": "speed", "role": "control",   "seed": 2, "deck": "main", "score": 200},
            # seed 3 只有 treatment，应被过滤
            {"check": "speed", "role": "treatment", "seed": 3, "deck": "main", "score": 300},
            {"check": "speed", "role": "control",   "seed": 4, "deck": "main", "score": 120},
            {"check": "speed", "role": "treatment", "seed": 4, "deck": "main", "score": 150},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "partial.csv"
            _write_csv(p, fields, rows)
            report, paired_rows = merge_verify.merge_and_analyze([p], bootstrap_iters=200, bootstrap_seed=1)

        self.assertEqual(report["meta"]["total_paired"], 2)
        self.assertEqual(report["meta"]["total_incomplete_dropped"], 2)
        self.assertEqual(len(paired_rows), 4)
        self.assertAlmostEqual(report["checks"]["speed"]["mean_diff"], 20.0)

    def test_duplicate_conflict_rejection(self) -> None:
        fields = ["check", "arm", "seed", "deck", "score"]
        rows1 = [{"check": "speed", "arm": "current", "seed": 42, "deck": "main", "score": 30000}]
        rows2 = [{"check": "speed", "arm": "current", "seed": 42, "deck": "main", "score": 30500}]
        with tempfile.TemporaryDirectory() as tmp:
            p1, p2 = Path(tmp) / "a.csv", Path(tmp) / "b.csv"
            _write_csv(p1, fields, rows1)
            _write_csv(p2, fields, rows2)
            with self.assertRaisesRegex(ValueError, "冲突重复行"):
                merge_verify.merge_and_analyze([p1, p2])

            proc = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "merge_verify.py"), str(p1), str(p2)],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)

    def test_quantiles_ci_and_stdev_math(self) -> None:
        # 构造 101 对已知数列：control = [0..100], treatment = [10, 12, 14, ..., 210]（2*i + 10）
        fields = ["check", "arm", "seed", "deck", "uma", "score"]
        rows = []
        for i in range(101):
            rows.append({"check": "math", "arm": "current", "seed": i, "deck": "main", "uma": "105902", "score": i})
            rows.append({"check": "math", "arm": "new",     "seed": i, "deck": "main", "uma": "105902", "score": 2 * i + 10})

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "math.csv"
            json_out = Path(tmp) / "out.json"
            md_out = Path(tmp) / "out.md"
            merged_csv = Path(tmp) / "merged.csv"
            _write_csv(p, fields, rows)

            buf = io.StringIO()
            with redirect_stdout(buf):
                merge_verify.main([
                    str(p),
                    "--json", str(json_out),
                    "--md", str(md_out),
                    "--merged-csv", str(merged_csv),
                    "--bootstrap", "1000",
                    "--seed", "123",
                ])

            report = json.loads(json_out.read_text(encoding="utf-8"))
            md_text = md_out.read_text(encoding="utf-8")
            self.assertTrue(merged_csv.exists())

        s = report["checks"]["math"]
        # control = 0..100 => mean=50, p50=50, p90=90, p95=95, p99=99
        # treatment = 10, 12..210 => mean=110, p50=110, p90=190, p95=200, p99=208
        # diffs = 10..110 => mean=60
        self.assertEqual(s["paired_count"], 101)
        self.assertAlmostEqual(s["mean_diff"], 60.0)
        self.assertAlmostEqual(s["quantiles"]["p50"]["diff"], 60.0)
        self.assertAlmostEqual(s["quantiles"]["p90"]["diff"], 100.0)
        self.assertAlmostEqual(s["quantiles"]["p95"]["diff"], 105.0)
        self.assertAlmostEqual(s["quantiles"]["p99"]["diff"], 109.0)

        expected_ctrl_sd = statistics.stdev(range(101))
        expected_treat_sd = statistics.stdev(2 * i + 10 for i in range(101))
        expected_diff_sd = statistics.stdev(i + 10 for i in range(101))
        expected_se = expected_diff_sd / math.sqrt(101)
        t_crit = merge_verify.t_critical_95(100)

        self.assertAlmostEqual(s["stdev"]["control"], expected_ctrl_sd, places=6)
        self.assertAlmostEqual(s["stdev"]["treatment"], expected_treat_sd, places=6)
        self.assertAlmostEqual(s["stdev"]["diff"], expected_treat_sd - expected_ctrl_sd, places=6)
        self.assertAlmostEqual(s["se"], expected_se, places=6)
        self.assertAlmostEqual(s["ci95_t"][0], 60.0 - t_crit * expected_se, places=6)
        self.assertAlmostEqual(s["ci95_t"][1], 60.0 + t_crit * expected_se, places=6)
        # Bootstrap CI 应严格包含均值且宽度合理
        self.assertLess(s["ci95_bootstrap"][0], 60.0)
        self.assertGreater(s["ci95_bootstrap"][1], 60.0)
        self.assertIn("P50 Δ", md_text)
        self.assertIn("P99 Δ", md_text)


class TestColabVerifyDryRun(unittest.TestCase):
    """测试 colab_verify.py --dry-run：零 Drive、正确 upload/exec/download/stop。"""

    def test_dry_run_with_patch_no_drive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            patch_file = tmp_dir / "change.patch"
            patch_file.write_text("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n", encoding="utf-8")
            out_dir = tmp_dir / "out"

            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "colab_verify.py"),
                    "--dry-run",
                    "--session", "test-sess",
                    "--tpu", "v6e1",
                    "--base-sha", "deadbeef1234",
                    "--patch", str(patch_file),
                    "--seed", "30001000",
                    "--pairs", "50",
                    "--search-n", "2048",
                    "--minutes", "30",
                    "--workers", "0",
                    "--rayon", "1",
                    "--current-config", "data/matsuri_config.toml",
                    "--check", "speed=benchmark/decks/speed_build.csv,",
                    "--current-args", "--no-distilled",
                    "--out-dir", str(out_dir),
                    "--stop",
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=True,
            )
            stdout = proc.stdout
            remote_script = (out_dir / "colab_remote_test-sess.py").read_text(encoding="utf-8")

        # 严格禁止任何 Google Drive 挂载或路径
        self.assertNotIn("drivemount", stdout)
        self.assertNotIn("/content/drive", stdout)
        self.assertNotIn("drivemount", remote_script)
        self.assertNotIn("/content/drive", remote_script)

        # 验证核心 colab 命令序列
        self.assertIn("colab new --session test-sess --tpu v6e1", stdout)
        self.assertIn("colab upload --session test-sess", stdout)
        self.assertIn("colab exec --session test-sess --timeout 0 --file", stdout)
        self.assertIn("colab download --session test-sess", stdout)
        self.assertIn("games.csv", stdout)
        self.assertIn("summary.json", stdout)
        self.assertIn("colab stop --session test-sess", stdout)

        # 验证远端脚本语法正确，且包含 git apply、cargo build --release bench、search_check.py
        compile(remote_script, "<remote_game>", "exec")
        self.assertIn('"git", "apply"', remote_script)
        self.assertIn("matsuri-tools", remote_script)
        self.assertIn("scripts/search_check.py", remote_script)
        self.assertIn("--no-distilled", remote_script)

    def test_reuse_session_and_luck_mode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            empty_patch = tmp_dir / "empty.patch"
            empty_patch.write_text("", encoding="utf-8")
            out_dir = tmp_dir / "luck_out"

            args = colab_verify.parse_args([
                "--dry-run",
                "--reuse-session",
                "--session", "luck-sess",
                "--base-sha", "abcdef12",
                "--patch", str(empty_patch),
                "--mode", "luck",
                "--pairs", "20",
                "--seed", "73200",
                "--search-n", "2048",
                "--luck-args", "--per-turn --uma 105902",
                "--out-dir", str(out_dir),
            ])
            buf = io.StringIO()
            with redirect_stdout(buf):
                colab_verify.main([
                    "--dry-run",
                    "--reuse-session",
                    "--session", "luck-sess",
                    "--base-sha", "abcdef12",
                    "--patch", str(empty_patch),
                    "--mode", "luck",
                    "--pairs", "20",
                    "--seed", "73200",
                    "--search-n", "2048",
                    "--luck-args", "--per-turn --uma 105902",
                    "--out-dir", str(out_dir),
                ])
            stdout = buf.getvalue()
            remote_script = (out_dir / "colab_remote_luck-sess.py").read_text(encoding="utf-8")

        compile(remote_script, "<remote_luck>", "exec")
        self.assertEqual(args.mode, "luck")
        self.assertNotIn("colab new", stdout)
        self.assertNotIn("colab upload", stdout)
        self.assertNotIn("colab stop", stdout)
        self.assertNotIn("drivemount", stdout)
        self.assertIn("luck.csv", stdout)
        self.assertIn('"luck"', remote_script)
        self.assertIn("--per-turn", remote_script)

    def test_dry_run_embeds_ai_config_overlays(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cur_ai = tmp_dir / "ai_3300.toml"
            cand_ai = tmp_dir / "ai_0.toml"
            cur_ai.write_text("[search]\nexpected_search_stdev = 3300.0\n", encoding="utf-8")
            cand_ai.write_text("[search]\nexpected_search_stdev = 0.0\n", encoding="utf-8")
            patch_file = tmp_dir / "p.patch"
            patch_file.write_text("diff --git a/x b/x\n", encoding="utf-8")
            out_dir = tmp_dir / "out"

            buf = io.StringIO()
            with redirect_stdout(buf):
                colab_verify.main([
                    "--dry-run",
                    "--session", "ai-sess",
                    "--base-sha", "eae2cc6",
                    "--patch", str(patch_file),
                    "--current-ai-config", str(cur_ai),
                    "--candidate-ai-config", str(cand_ai),
                    "--out-dir", str(out_dir),
                ])
            stdout = buf.getvalue()
            remote_script = (out_dir / "colab_remote_ai-sess.py").read_text(encoding="utf-8")

        compile(remote_script, "<remote_ai>", "exec")
        self.assertNotIn("drivemount", stdout)
        self.assertNotIn("drivemount", remote_script)
        self.assertIn("expected_search_stdev = 3300.0", remote_script)
        self.assertIn("expected_search_stdev = 0.0", remote_script)
        self.assertIn("--current-ai-config", remote_script)
        self.assertIn("--candidate-ai-config", remote_script)

    def test_generate_diff_patch_preserves_lf_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            git = lambda *args: subprocess.run(
                ["git", *args],
                cwd=repo,
                check=True,
                capture_output=True,
                text=True,
            )
            git("init")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            sample = repo / "sample.txt"
            sample.write_bytes(b"line1\nline2\n")
            git("add", "sample.txt")
            git("commit", "-m", "init")
            base_sha = git("rev-parse", "HEAD").stdout.strip()
            sample.write_bytes(b"line1\r\nline2_changed\r\n")
            out_patch = Path(tmp) / "local.patch"
            patch = colab_verify.generate_diff_patch(base_sha, out_patch, cwd=repo)
            self.assertIsNotNone(patch)
            assert patch is not None
            raw = patch.read_bytes()
            self.assertGreater(len(raw), 0)
            self.assertNotIn(b"\r\n", raw)

    def test_luck_multi_deck_dry_run_no_drive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            empty_patch = tmp_dir / "empty.patch"
            empty_patch.write_text("", encoding="utf-8")
            out_dir = tmp_dir / "luck_multi"

            buf = io.StringIO()
            with redirect_stdout(buf):
                colab_verify.main([
                    "--dry-run",
                    "--session", "luck-multi",
                    "--base-sha", "eae2cc6",
                    "--patch", str(empty_patch),
                    "--mode", "luck",
                    "--luck-decks", "default,wisdom_build,guts_build",
                    "--minutes", "30",
                    "--pairs", "40",
                    "--search-n", "2048",
                    "--rayon", "0",
                    "--out-dir", str(out_dir),
                    "--stop",
                ])
            stdout = buf.getvalue()
            remote_script = (out_dir / "colab_remote_luck-multi.py").read_text(encoding="utf-8")

        compile(remote_script, "<remote_luck_multi>", "exec")
        self.assertNotIn("drivemount", stdout)
        self.assertNotIn("/content/drive", stdout)
        self.assertNotIn("drivemount", remote_script)
        for deck in ("default", "wisdom_build", "guts_build"):
            self.assertIn(f"luck_{deck}.csv", stdout)
        self.assertIn("--time-limit-secs", remote_script)
        self.assertTrue(colab_verify.LUCK_DECK_CARDS["wisdom_build"])
        self.assertTrue(colab_verify.LUCK_DECK_CARDS["guts_build"])
        self.assertIn(colab_verify.LUCK_DECK_CARDS["wisdom_build"], remote_script)
        self.assertIn(colab_verify.LUCK_DECK_CARDS["guts_build"], remote_script)


class TestSearchCheck(unittest.TestCase):
    """测试 search_check.py 的参数解析、bench 命令构造与配对软截断调度。"""

    def test_arg_parsing_and_bench_arg_validation(self) -> None:
        args = search_check.parse_args([
            "--out", "logs/tmp",
            "--current-config", "data/matsuri_config.toml",
            "--check", "speed=benchmark/decks/speed_build.csv,",
            "--check", "stamina=benchmark/decks/stamina_build.csv,data/matsuri_config.toml",
            "--current-args", "--no-distilled --qie none",
            "--candidate-args", "--shield 0 --search-n 4096",
            "--max-minutes", "30",
        ])
        self.assertEqual(args.current_config, Path("data/matsuri_config.toml"))
        self.assertEqual(len(args.check), 2)
        self.assertEqual(search_check.parse_check_spec(args.check[0]), ("speed", "benchmark/decks/speed_build.csv", ""))
        self.assertEqual(
            search_check.parse_check_spec(args.check[1]),
            ("stamina", "benchmark/decks/stamina_build.csv", "data/matsuri_config.toml"),
        )

        cur_extra = search_check.parse_extra_bench_args(args.current_args)
        cand_extra = search_check.parse_extra_bench_args(args.candidate_args)
        self.assertEqual(cur_extra, ["--no-distilled", "--qie", "none"])
        self.assertEqual(cand_extra, ["--shield", "0", "--search-n", "4096"])

        # 无效标志（例如 bench.rs 中不存在的 --ai-config）必须报错
        with self.assertRaises(ValueError):
            search_check.parse_extra_bench_args("--ai-config foo.toml")

        # 验证 build_bench_cmd 覆盖同名参数（bench.rs 取首次出现）
        dummy_deck = ga.Deck("main", "300014,300024,300034,300044,300054,300064", [2, 1, 1, 0, 1])
        chk = search_check.Check("speed", {"main": dummy_deck}, "", [105902], candidate_mode="same")
        scene = search_check.Scene(105902, "main", "b18_root")
        cfg_path = ROOT / "data" / "matsuri_config.toml"

        cmd_cur = search_check.build_bench_cmd(
            exe=Path("bench"),
            cfg=cfg_path,
            check=chk,
            arm="current",
            seed=100,
            scene=scene,
            search_n=8192,
            current_config=cfg_path,
            current_args=cur_extra,
            candidate_args=cand_extra,
        )
        self.assertIn("--no-distilled", cmd_cur)
        self.assertEqual(cmd_cur[cmd_cur.index("--qie") + 1], "none")
        self.assertEqual(cmd_cur[cmd_cur.index("--search-n") + 1], "8192")

        cmd_new = search_check.build_bench_cmd(
            exe=Path("bench"),
            cfg=cfg_path,
            check=chk,
            arm="new",
            seed=100,
            scene=scene,
            search_n=8192,
            current_config=cfg_path,
            current_args=cur_extra,
            candidate_args=cand_extra,
        )
        # --search-n 应被原地覆盖为 4096 且只出现一次
        self.assertEqual(cmd_new.count("--search-n"), 1)
        self.assertEqual(cmd_new[cmd_new.index("--search-n") + 1], "4096")
        self.assertEqual(cmd_new[cmd_new.index("--shield") + 1], "0")

    def test_paired_interleaved_schedule_and_soft_cutoff(self) -> None:
        dummy_deck = ga.Deck("main", "300014,300024,300034,300044,300054,300064", [2, 1, 1, 0, 1])
        c1 = search_check.Check("speed", {"main": dummy_deck}, "p1", [105902], candidate_mode="same")
        c2 = search_check.Check("stamina", {"main": dummy_deck}, "p2", [102102], candidate_mode="same")

        # 模拟续跑：speed seed=100 的 current 已完成
        done = {("speed", "current", 100)}
        schedule = search_check.build_pair_schedule([c1, c2], start_seed=100, pairs=3, done=done)
        # 检查交错顺序：seed 100 (speed, stamina), seed 101 (speed, stamina), seed 102 (speed, stamina)
        self.assertEqual(
            [(p.check.name, p.seed, p.arms) for p in schedule],
            [
                ("speed", 100, ("new",)),
                ("stamina", 100, ("current", "new")),
                ("speed", 101, ("current", "new")),
                ("stamina", 101, ("current", "new")),
                ("speed", 102, ("current", "new")),
                ("stamina", 102, ("current", "new")),
            ],
        )

        # 使用 workers=1 与可控时钟验证软截断：
        # max_minutes = 1.0（60s）；每跑完 1 局时钟前进 40s：
        # - t=0s: 开启 pair 0 (speed, 100, (new,)) -> 完成时 t=40s (<60s)
        # - t=40s: 开启 pair 1 (stamina, 100, (current, new)) -> 跑 current 完成时 t=80s (>=60s)
        # - 虽已超时，但 pair 1 已开启，必须把 (stamina, 100, new) 跑完，之后不再开启 pair 2！
        now = [0.0]
        executed: list[tuple[str, str, int]] = []

        def fake_clock() -> float:
            return now[0]

        def fake_runner(chk: search_check.Check, arm: str, seed: int, scene: search_check.Scene) -> dict:
            now[0] += 40.0
            return {
                "check": chk.name,
                "arm": arm,
                "seed": seed,
                "uma": scene.uma,
                "deck": scene.deck,
                "sire": scene.sire,
                "score": 30000,
                "pt": 1000,
                "turn": 72,
                "elapsed_us": 1000,
            }

        def on_row(row: dict) -> None:
            executed.append((row["check"], row["arm"], row["seed"]))

        search_check.run_paired_schedule(
            pair_jobs=schedule,
            workers=1,
            max_minutes=1.0,
            runner=fake_runner,
            on_row=on_row,
            clock=fake_clock,
        )
        self.assertEqual(
            executed,
            [
                ("speed", "new", 100),
                ("stamina", "current", 100),
                ("stamina", "new", 100),
            ],
        )

    def test_per_arm_ai_config_overlay_and_cwd_isolation(self) -> None:
        import tomllib

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cur_ai = tmp_dir / "ai_3300.toml"
            cand_ai = tmp_dir / "ai_0.toml"
            # 即使 overlay 中带有 [sim] 段，也不应覆盖场景卡组/种马且不能产生重复表头
            cur_ai.write_text("[sim]\nruns = 1\n\n[search]\nexpected_search_stdev = 3300.0\n", encoding="utf-8")
            cand_ai.write_text("[search]\nexpected_search_stdev = 0.0\n", encoding="utf-8")
            out_dir = tmp_dir / "out"
            out_dir.mkdir()

            args = search_check.parse_args([
                "--out", str(out_dir),
                "--check", f"speed={ROOT / 'benchmark' / 'decks' / 'speed_build.csv'},",
                "--current-args", "--scheme race --darc",
                "--candidate-args", "--scheme ucb --no-darc",
                "--current-ai-config", str(cur_ai),
                "--candidate-ai-config", str(cand_ai),
            ])
            self.assertEqual(args.current_ai_config, cur_ai)
            self.assertEqual(args.candidate_ai_config, cand_ai)

            _, checks = search_check.prepare(args, out_dir, [105902])
            chk = checks[0]
            sire = next(iter(ga.SIRES))
            scene = search_check.Scene(105902, "main", sire)

            cur_cwd = search_check.arm_cwd(out_dir, chk.name, scene, "current", per_arm_ai=True)
            new_cwd = search_check.arm_cwd(out_dir, chk.name, scene, "new", per_arm_ai=True)
            self.assertNotEqual(cur_cwd, new_cwd)

            cur_parsed = tomllib.loads((cur_cwd / "ai_config.toml").read_text(encoding="utf-8"))
            new_parsed = tomllib.loads((new_cwd / "ai_config.toml").read_text(encoding="utf-8"))
            self.assertEqual(cur_parsed["search"]["expected_search_stdev"], 3300.0)
            self.assertEqual(new_parsed["search"]["expected_search_stdev"], 0.0)
            self.assertEqual(cur_parsed["sim"]["cards"], new_parsed["sim"]["cards"])
            self.assertEqual(cur_parsed["sim"]["blue_count"], new_parsed["sim"]["blue_count"])
            self.assertEqual(cur_parsed["sim"]["runs"], 1)


class TestMergeLuck(unittest.TestCase):
    """测试 merge_luck.py 的多文件合并、重复种子拒绝、零漂移门禁与 P90 校准。"""

    def _make_luck_csv(self, path: Path, seeds: list[int], drift_per_turn: float = 0.0) -> None:
        lines = [
            "# games=4 seed0=100 search_n=256 max_turn=77 uma=105902",
            "seed,first_turn,first_E,last_turn,last_E,delta,b,reg_slope,decisions,score,pt,pure_luck_total,skill_total,luck_z,p90_prob,quit_status",
            "# per-turn T,seed,turn,surface,expected,stdev,candidates,baseline,selected,hand,best,pure_luck_total,pure_luck_delta,skill_total,luck_z,p90_prob,sigma_rem,quit_status",
        ]
        for idx, seed in enumerate(seeds):
            sign = 1.0 if idx % 2 == 0 else -1.0
            final_score = 86000 + int(sign * 1000) + idx * 100
            final_luck = sign * 150.0 + drift_per_turn * 60.0
            q_status = "quit" if (sign < 0 and idx == 1) else "ok"
            p90 = 0.85 if sign > 0 else 0.01
            lines.append(
                f"{seed},0,84000.0,60,86000.0,+2000.0,33.333,30.000,4,{final_score},12000,{final_luck:+.1f},+400.0,+0.500,{p90:.4f},{q_status}"
            )
            for turn in (0, 20, 40, 60):
                luck_t = sign * (100.0 + turn * 2.0) + drift_per_turn * turn
                st = q_status if turn == 60 else "ok"
                lines.append(
                    f"T,{seed},{turn},train,84500.0,2000.0,6,84500.0,84600.0,84500.0,84600.0,{luck_t:+.1f},+10.0,+100.0,+0.100,{p90:.4f},1500.0,{st}"
                )
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    def test_merge_zero_drift_pass_and_p90_calibration(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            f1 = tmp_dir / "local.csv"
            f2 = tmp_dir / "colab.csv"
            self._make_luck_csv(f1, [100, 101, 102, 103], drift_per_turn=0.0)
            self._make_luck_csv(f2, [200, 201, 202, 203], drift_per_turn=0.0)
            report = merge_luck.merge_and_analyze_luck([f1, f2], deck="default")

        self.assertEqual(report["games_count"], 8)
        self.assertEqual(report["turns_analyzed"], 4)
        self.assertAlmostEqual(report["per_game_slope"], 0.0, places=6)
        self.assertAlmostEqual(report["final_luck_t"], 0.0, places=6)
        self.assertTrue(report["slope_ci_contains_zero"])
        self.assertAlmostEqual(report["max_abs_mean"], 0.0, places=6)
        self.assertEqual(report["verdict"], "PASS")
        self.assertIsNotNone(report["p90_calibration"])
        cal = report["p90_calibration"]
        self.assertEqual(cal["games"], 8)
        self.assertEqual(cal["false_quit_on_top10"], 0)
        self.assertIn("balanced", report["p90_replay"])
        self.assertIn("conservative", report["p90_replay"])
        self.assertIn("time_optimal", report["p90_replay"])
        self.assertIsNone(report["darc_summary"])
        md = merge_luck.format_markdown(report)
        self.assertIn("**PASS**", md)
        self.assertIn("Offline P90 Replay", md)
        self.assertNotIn("## D-ARC Diagnostics", md)

    def test_merge_luck_rejects_duplicate_seeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            f1 = tmp_dir / "a.csv"
            f2 = tmp_dir / "b.csv"
            self._make_luck_csv(f1, [100, 101])
            self._make_luck_csv(f2, [101, 102])
            with self.assertRaisesRegex(ValueError, "重复种子"):
                merge_luck.merge_and_analyze_luck([f1, f2], deck="default")

    def test_merge_luck_darc_columns_summary_and_markdown(self) -> None:
        lines = [
            "# games=2 seed0=100 search_n=256 max_turn=77 uma=105902",
            "seed,first_turn,first_E,last_turn,last_E,delta,b,reg_slope,decisions,score,pt,pure_luck_total,skill_total,luck_z,p90_prob,quit_status",
            "# per-turn T,seed,turn,surface,expected,stdev,candidates,baseline,selected,hand,best,pure_luck_total,pure_luck_delta,skill_total,luck_z,p90_prob,sigma_rem,quit_status,darc_lambda,darc_gate_safe,darc_flipped",
            "100,0,84000.0,40,86000.0,+2000.0,50.0,45.0,3,87000,12000,+100.0,+300.0,+1.200,0.9000,ok",
            # T5 (early T3-T15), deadzone (luck_z <= 0.20), lambda=0, safe=1, flipped=0
            "T,100,5,train,84200.0,2000.0,6,84200.0,84300.0,84200.0,84300.0,+20.0,+20.0,+50.0,+0.100,0.5000,1800.0,ok,0.0000,1,0",
            # T12 (early T3-T15), high z, lambda=0.10, safe=true, flipped=true
            "T,100,12,train,84500.0,2000.0,6,84500.0,84600.0,84500.0,84600.0,+80.0,+60.0,+100.0,+0.900,0.7500,1600.0,ok,0.1000,true,true",
            # T25 advice surface (should be included in overall darc_summary, excluded from lambda_by_turn)
            "T,100,25,advice,85000.0,1900.0,6,85000.0,85100.0,85000.0,85100.0,+100.0,+20.0,+150.0,+1.100,0.8500,1400.0,ok,0.2000,1,1",
            "101,0,84000.0,40,84500.0,+500.0,12.5,10.0,2,84500,11500,-100.0,+200.0,-0.500,0.1000,ok",
            # T12 gate closed (safe=0), lambda=0, flipped=false
            "T,101,12,train,84100.0,2000.0,6,84100.0,84200.0,84100.0,84200.0,-50.0,-50.0,+40.0,+0.800,0.4000,1600.0,ok,0.0000,0,false",
            # T40 train, high z, lambda=0.30, safe=1, flipped=0
            "T,101,40,train,84300.0,1800.0,6,84300.0,84400.0,84300.0,84400.0,-100.0,-50.0,+80.0,+1.500,0.6000,1200.0,ok,0.3000,1,0",
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "darc_luck.csv"
            p.write_text("\n".join(lines) + "\n", encoding="utf-8")
            report = merge_luck.merge_and_analyze_luck([p], deck="default")

        darc = report["darc_summary"]
        self.assertIsNotNone(darc)
        self.assertEqual(darc["turns_count"], 5)
        self.assertAlmostEqual(darc["mean_lambda"], (0.0 + 0.1 + 0.2 + 0.0 + 0.3) / 5, places=6)
        self.assertAlmostEqual(darc["max_lambda"], 0.3, places=6)
        # Early T3-T15: T5 (0.0), T12 seed 100 (0.1), T12 seed 101 (0.0)
        self.assertAlmostEqual(darc["early_t3_t15_mean_lambda"], 0.1 / 3, places=6)
        self.assertAlmostEqual(darc["early_t3_t15_max_lambda"], 0.1, places=6)
        self.assertAlmostEqual(darc["gate_closed_rate"], 1 / 5, places=6)
        self.assertAlmostEqual(darc["flip_rate"], 2 / 5, places=6)
        self.assertAlmostEqual(darc["deadzone_z_cut"], 0.20, places=6)
        self.assertEqual(darc["deadzone_flips"], 0)
        self.assertTrue(darc["deadzone_zero_deviation_ok"])

        # lambda_by_turn 仅统计 train 回合（T5, T12, T40；不含 T25 advice）
        self.assertEqual(sorted(darc["lambda_by_turn"].keys()), ["12", "40", "5"])
        t12 = darc["lambda_by_turn"]["12"]
        self.assertEqual(t12["n"], 2)
        self.assertAlmostEqual(t12["mean_lambda"], 0.05, places=6)
        self.assertAlmostEqual(t12["flip_rate"], 0.5, places=6)
        self.assertAlmostEqual(t12["gate_closed_rate"], 0.5, places=6)

        md = merge_luck.format_markdown(report)
        self.assertIn("## D-ARC Diagnostics", md)
        self.assertIn("Deadzone (`luck_z <= 0.20`) Flips: `0` (**PASS**)", md)

    def test_merge_luck_darc_deadzone_flip_fails_check(self) -> None:
        lines = [
            "# games=2 seed0=100 search_n=256 max_turn=77 uma=105902",
            "seed,first_turn,first_E,last_turn,last_E,delta,b,reg_slope,decisions,score,pt,pure_luck_total,skill_total,luck_z,p90_prob,quit_status",
            "# per-turn T,seed,turn,surface,expected,stdev,candidates,baseline,selected,hand,best,pure_luck_total,pure_luck_delta,skill_total,luck_z,p90_prob,sigma_rem,quit_status,darc_lambda,darc_gate_safe,darc_flipped",
            "100,0,84000.0,20,85000.0,+1000.0,50.0,50.0,1,85000,12000,+50.0,+100.0,+0.100,0.5000,ok",
            "T,100,10,train,84500.0,2000.0,6,84500.0,84600.0,84500.0,84600.0,+50.0,+50.0,+100.0,+0.150,0.5000,1600.0,ok,0.0500,1,1",
            "101,0,84000.0,20,83000.0,-1000.0,-50.0,-50.0,1,83000,11500,-50.0,+100.0,-0.100,0.3000,ok",
            "T,101,10,train,83500.0,2000.0,6,83500.0,83600.0,83500.0,83600.0,-50.0,-50.0,+100.0,-0.200,0.3000,1600.0,ok,0.0000,1,0",
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "darc_fail.csv"
            p.write_text("\n".join(lines) + "\n", encoding="utf-8")
            report = merge_luck.merge_and_analyze_luck([p], deck="default")

        darc = report["darc_summary"]
        self.assertIsNotNone(darc)
        self.assertEqual(darc["deadzone_flips"], 1)
        self.assertFalse(darc["deadzone_zero_deviation_ok"])
        md = merge_luck.format_markdown(report)
        self.assertIn("Deadzone (`luck_z <= 0.20`) Flips: `1` (**FAIL**)", md)


class TestFitDistilled(unittest.TestCase):
    """测试 fit_distilled.py 端到端拟合合成 v4 JSONL 并生成合法 version = 4 TOML。"""

    def test_end_to_end_synthetic_jsonl_to_valid_v3_toml(self) -> None:
        records: list[dict] = []
        dec_id = 1
        # 构造 9 局 × 4 回合 × 3 候选，其中搜索分对非线性交互（vital_ratio × group=5 与 act_slot_gap）有显著残差
        for seed in range(1000, 1009):
            for turn in (10, 25, 45, 60):
                t_norm = turn / 77.0
                vital = 0.25 if turn % 2 == 0 else 0.80
                state = [t_norm, vital, 1.0, 0.0, 0.5, 0.4, 0.5, 0.2, 1.0, 0.0, 0.8, 0.33] + [
                    0.0
                ] * (fit_distilled.STATE_DIM - 12)
                cands = []
                for cand_idx, grp in enumerate((0, 5, 11)):
                    gap = 0.6 if grp == 5 else 0.0
                    c_vec = [0.0] * fit_distilled.CAND_DIM
                    if grp == 0:
                        c_vec[0] = 0.25
                        c_vec[6] = -0.20
                    elif grp == 5:
                        c_vec[0] = 0.20
                        c_vec[6] = -0.22
                        c_vec[9] = 0.66
                        c_vec[10] = gap
                    else:
                        c_vec[6] = 0.48
                    c_vec[11] = -0.3 * cand_idx
                    c_vec[12] = -0.2 * cand_idx
                    base_score = 500.0 + 30.0 * cand_idx
                    true_res = 260.0 * gap * vital - 120.0 * (1.0 if grp == 11 and vital > 0.5 else 0.0)
                    cands.append({
                        "group": grp,
                        "hand_base": base_score,
                        "search_score": 85000.0 + base_score + true_res,
                        "cand": c_vec,
                    })
                records.append({
                    "decision_id": dec_id,
                    "seed": seed,
                    "turn": turn,
                    "deck_tag": "default" if seed % 2 == 0 else "wisdom_build",
                    "state": state,
                    "candidates": cands,
                })
                dec_id += 1

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            jsonl_path = tmp_dir / "distill.jsonl"
            out_toml = tmp_dir / "distilled_v3.toml"
            out_json = tmp_dir / "fit_summary.json"
            jsonl_path.write_text(
                "\n".join(json.dumps(r) for r in records) + "\n",
                encoding="utf-8",
            )

            buf = io.StringIO()
            with redirect_stdout(buf):
                fit_distilled.main([
                    str(jsonl_path),
                    "--out", str(out_toml),
                    "--json", str(out_json),
                    "--folds", "3",
                    "--hiddens", "8",
                    "--taus", "200",
                    "--l2s", "0.001,0.01",
                    "--epochs", "60",
                ])

            parsed_toml = tomllib.loads(out_toml.read_text(encoding="utf-8"))
            summary = json.loads(out_json.read_text(encoding="utf-8"))

        self.assertEqual(parsed_toml["version"], fit_distilled.VERSION)
        self.assertEqual(parsed_toml["hidden"], 8)
        self.assertEqual(len(parsed_toml["w_state"]), 8)
        self.assertTrue(all(len(row) == fit_distilled.STATE_DIM for row in parsed_toml["w_state"]))
        self.assertEqual(len(parsed_toml["w_cand"]), 8)
        self.assertTrue(all(len(row) == fit_distilled.CAND_DIM for row in parsed_toml["w_cand"]))
        self.assertEqual(len(parsed_toml["group_bias"]), 15)
        self.assertTrue(all(len(row) == 8 for row in parsed_toml["group_bias"]))
        self.assertEqual(len(parsed_toml["b1"]), 8)
        self.assertEqual(len(parsed_toml["w2"]), 8)
        self.assertEqual(summary["total_games"], 9)
        self.assertEqual(summary["total_decisions"], 36)
        self.assertLess(summary["best_cv"]["oof_mean_regret"], summary["base"]["mean_regret"])
        self.assertGreater(summary["best_cv"]["oof_top1_match"], summary["base"]["top1_match"])


if __name__ == "__main__":
    unittest.main()
