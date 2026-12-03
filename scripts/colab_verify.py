#!/usr/bin/env python3
"""无 Google Drive 的 Colab CLI TPU VM 通用配对验证脚本（仅用 TPU 宿主机 CPU 与 Colab 本地盘）。

工作流：
1. 可选创建会话（`colab new --tpu v5e1|v6e1`）或复用（`--reuse-session`）。
2. 若存在本地 diff / `--patch` 补丁，通过 `colab upload` 上传至 Colab `/content/`。
3. 通过 `colab exec --timeout 0 --file ...` 在远端拉取仓库到 `--base-sha`、应用补丁、
   编译 release `bench`、运行 `search_check.py`（或 `bench luck`），逐局刷新到 Colab 本地盘。
4. 运行结束后通过 `colab download` 自动取回 `games.csv` 与 `summary.json`（或 `luck.csv`）
   到本地 `--out-dir`。全程不调用 `colab drivemount`，不触碰云盘。

用法示例：
    python scripts/colab_verify.py --dry-run \\
        --base-sha HEAD --seed 30001000 --pairs 200 --search-n 8192 --minutes 30 \\
        --check speed=benchmark/decks/speed_build.csv, \\
        --current-args "--no-distilled" --out-dir logs/verify/smoke
"""

from __future__ import annotations

import argparse
import csv
from datetime import datetime, timezone
import json
from pathlib import Path
import shlex
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_REPO_URL = "https://github.com/umaai-project/umaai-matsuri.git"
DEFAULT_CHECK = "speed=benchmark/decks/speed_build.csv,"


def load_luck_deck_cards(decks_dir: Path | None = None) -> dict[str, str]:
    """从 `benchmark/decks/` 动态读取卡组 6 卡预设（避免在脚本内硬编码卡组 ID）。"""
    d = decks_dir if decks_dir is not None else (ROOT / "benchmark" / "decks")
    presets: dict[str, str] = {"default": "", "speed_build": ""}
    # 按优先级依次读取 panel.csv / measured.csv / 具名 <deck>.csv（后者覆盖前者，保留实测最新卡组）
    candidates = [d / "panel.csv", d / "measured.csv"] + sorted(
        p for p in d.glob("*.csv") if p.name not in ("panel.csv", "measured.csv")
    )
    for csv_path in candidates:
        if not csv_path.exists():
            continue
        with csv_path.open(encoding="utf-8-sig", newline="") as fh:
            lines = [ln for ln in fh if ln.strip() and not ln.lstrip().startswith("#")]
        if not lines:
            continue
        reader = csv.DictReader(lines)
        for row in reader:
            name = (row.get("name") or "").strip()
            pick = (row.get("pick") or "").strip()
            if not name or pick == "shadow":
                continue
            slots = [
                (row.get(col) or "").strip()
                for col in ("slot0", "slot1", "slot2", "slot3", "slot4", "friend")
            ]
            if all(slots):
                if name in ("default_21101", "speed_build"):
                    continue
                presets[name] = ",".join(slots)
    return presets


LUCK_DECK_CARDS: dict[str, str] = load_luck_deck_cards()


def parse_luck_decks(raw: str) -> list[str]:
    """解析 `--luck-decks` 逗号列表并校验卡组预设名。"""
    decks = [d.strip() for d in raw.split(",") if d.strip()]
    for deck in decks:
        if deck not in LUCK_DECK_CARDS:
            valid = ", ".join(sorted(LUCK_DECK_CARDS))
            raise ValueError(f"未知的 --luck-decks 预设：{deck}（可选：{valid}）")
    return decks


def current_head_sha(cwd: Path = ROOT) -> str:
    """获取本地仓库当前 HEAD commit SHA。"""
    res = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=True,
    )
    return res.stdout.strip()


def generate_diff_patch(base_sha: str, out_path: Path, cwd: Path = ROOT) -> Path | None:
    """生成相对 `base_sha` 的工作树补丁（保留原始 LF 字节，避免 Windows CRLF 破坏 Linux `git apply`）；无差异则返回 None。"""
    res = subprocess.run(
        ["git", "diff", base_sha],
        cwd=cwd,
        capture_output=True,
        check=True,
    )
    if not res.stdout.strip():
        return None
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(res.stdout)
    return out_path


def run_colab(cmd: list[str], dry_run: bool = False) -> None:
    """打印并执行一条 `colab` CLI 命令。"""
    printable = " ".join(cmd)
    print(f"\n$ {printable}", flush=True)
    if dry_run:
        return
    subprocess.run(cmd, check=True)


def build_remote_python(
    args: argparse.Namespace,
    base_sha: str,
    remote_out: str,
    remote_patch: str | None,
) -> str:
    """生成在 Colab VM 上执行的 Python 脚本（纯本地盘，零云盘挂载）。"""
    checks = args.check if args.check else [DEFAULT_CHECK]
    current_ai_toml = (
        args.current_ai_config.resolve(strict=True).read_text(encoding="utf-8")
        if args.current_ai_config is not None
        else ""
    )
    candidate_ai_toml = (
        args.candidate_ai_config.resolve(strict=True).read_text(encoding="utf-8")
        if args.candidate_ai_config is not None
        else ""
    )
    cfg = {
        "repo_url": args.repo_url,
        "base_sha": base_sha,
        "remote_patch": remote_patch or "",
        "remote_out": remote_out,
        "mode": args.mode,
        "pairs": args.pairs,
        "search_n": args.search_n,
        "seed": args.seed,
        "minutes": args.minutes,
        "workers": args.workers,
        "rayon": args.rayon,
        "current_config": args.current_config or "",
        "checks": checks,
        "current_args": args.current_args or "",
        "candidate_args": args.candidate_args or "",
        "current_ai_config_toml": current_ai_toml,
        "candidate_ai_config_toml": candidate_ai_toml,
        "umas": args.umas or "",
        "luck_args": shlex.split(args.luck_args) if args.luck_args else [],
        "luck_decks": parse_luck_decks(args.luck_decks) if getattr(args, "luck_decks", "") else [],
        "luck_deck_cards": LUCK_DECK_CARDS,
    }
    cfg_json = json.dumps(cfg, ensure_ascii=False)
    return f"""
import json, os, shutil, subprocess
from pathlib import Path

CFG = json.loads({cfg_json!r})
REPO_DIR = Path("/content/umaai-matsuri")
OUT_DIR = Path(CFG["remote_out"])
OUT_DIR.mkdir(parents=True, exist_ok=True)

ENV = os.environ.copy()
ENV["PATH"] = f"{{Path.home() / '.cargo' / 'bin'}}:" + ENV.get("PATH", "")


def sh(cmd, cwd=None):
    print(f"[remote] $ {{' '.join(cmd)}}", flush=True)
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        env=ENV,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    assert proc.stdout is not None
    for line in proc.stdout:
        print(line, end="", flush=True)
    rc = proc.wait()
    if rc != 0:
        raise subprocess.CalledProcessError(rc, cmd)


# 1. 克隆或同步仓库到 base_sha（保留 target/ 缓存，清理旧未跟踪文件）
if not (REPO_DIR / ".git").exists():
    sh(["git", "clone", "--recurse-submodules", CFG["repo_url"], str(REPO_DIR)])
sh(["git", "fetch", "--all", "--prune"], cwd=REPO_DIR)
sh(["git", "checkout", "--force", CFG["base_sha"]], cwd=REPO_DIR)
sh(["git", "reset", "--hard", CFG["base_sha"]], cwd=REPO_DIR)
sh(["git", "clean", "-fd"], cwd=REPO_DIR)
sh(["git", "submodule", "update", "--init", "--recursive"], cwd=REPO_DIR)

# 2. 若上传了补丁，应用到工作树
if CFG["remote_patch"]:
    patch_file = Path(CFG["remote_patch"])
    if not patch_file.exists():
        raise FileNotFoundError(f"远端补丁不存在：{{patch_file}}")
    if patch_file.stat().st_size > 0:
        sh(["git", "apply", "--whitespace=nowarn", str(patch_file)], cwd=REPO_DIR)

# 3. 确保 Rust 工具链就绪并编译 release bench
if shutil.which("cargo", path=ENV["PATH"]) is None:
    sh(["bash", "-lc", "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal"])
sh(["cargo", "build", "--locked", "--release", "-p", "matsuri-tools", "--bin", "bench"], cwd=REPO_DIR)

# 4. 确定并发数（默认吃满 TPU 宿主机 CPU 核数）
ncpu = os.cpu_count() or 4
workers = CFG["workers"] if CFG["workers"] > 0 else ncpu
print(f"[remote] CPU cores={{ncpu}}, workers={{workers}}, rayon={{CFG['rayon']}}, mode={{CFG['mode']}}", flush=True)

# 5. 按模式运行验证并落盘至 Colab 本地盘 OUT_DIR
if CFG["mode"] == "game":
    if subprocess.run(["python3", "-c", "import numpy"], env=ENV).returncode != 0:
        sh(["python3", "-m", "pip", "install", "-q", "numpy"])
    cmd = [
        "python3", "scripts/search_check.py",
        "--out", str(OUT_DIR),
        "--pairs", str(CFG["pairs"]),
        "--workers", str(workers),
        "--rayon", str(CFG["rayon"]),
        "--search-n", str(CFG["search_n"]),
        "--seed", str(CFG["seed"]),
        "--max-minutes", str(CFG["minutes"]),
    ]
    if CFG["current_config"]:
        cmd += ["--current-config", CFG["current_config"]]
    for spec in CFG["checks"]:
        cmd += ["--check", spec]
    if CFG["current_args"]:
        cmd.append(f"--current-args={{CFG['current_args']}}")
    if CFG["candidate_args"]:
        cmd.append(f"--candidate-args={{CFG['candidate_args']}}")
    if CFG["current_ai_config_toml"]:
        cur_ai_path = OUT_DIR / "current_ai_config.toml"
        cur_ai_path.write_text(CFG["current_ai_config_toml"], encoding="utf-8")
        cmd += ["--current-ai-config", str(cur_ai_path)]
    if CFG["candidate_ai_config_toml"]:
        cand_ai_path = OUT_DIR / "candidate_ai_config.toml"
        cand_ai_path.write_text(CFG["candidate_ai_config_toml"], encoding="utf-8")
        cmd += ["--candidate-ai-config", str(cand_ai_path)]
    if CFG["umas"]:
        cmd += ["--umas", CFG["umas"]]
    sh(cmd, cwd=REPO_DIR)
    print(f"[remote] Finished game verification; artifacts in {{OUT_DIR}}", flush=True)
elif CFG["mode"] == "luck":
    luck_rayon = CFG["rayon"] if CFG["rayon"] > 0 else ncpu
    luck_env = dict(ENV, RAYON_NUM_THREADS=str(luck_rayon))
    luck_decks = CFG["luck_decks"]
    if luck_decks:
        per_deck_secs = max(60, int(CFG["minutes"] * 60.0 / len(luck_decks)))
        for deck in luck_decks:
            cards = CFG["luck_deck_cards"].get(deck, "")
            luck_out = OUT_DIR / f"luck_{{deck}}.csv"
            cmd = [
                str(REPO_DIR / "target" / "release" / "bench"),
                "luck",
                "--games", str(CFG["pairs"]),
                "--seed", str(CFG["seed"]),
                "--search-n", str(CFG["search_n"]),
                "--per-turn",
                "--time-limit-secs", str(per_deck_secs),
                "--out", str(luck_out),
                *CFG["luck_args"],
            ]
            if cards:
                cmd += ["--cards", cards]
            print(f"[remote] deck={{deck}} rayon={{luck_rayon}} limit={{per_deck_secs}}s $ {{' '.join(cmd)}}", flush=True)
            proc = subprocess.Popen(
                cmd,
                cwd=REPO_DIR,
                env=luck_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            assert proc.stdout is not None
            for line in proc.stdout:
                print(line, end="", flush=True)
            rc = proc.wait()
            if rc != 0:
                raise subprocess.CalledProcessError(rc, cmd)
            print(f"[remote] Finished luck deck={{deck}}; saved {{luck_out}}", flush=True)
    else:
        cmd = [
            str(REPO_DIR / "target" / "release" / "bench"),
            "luck",
            "--games", str(CFG["pairs"]),
            "--seed", str(CFG["seed"]),
            "--search-n", str(CFG["search_n"]),
            *CFG["luck_args"],
        ]
        print(f"[remote] $ {{' '.join(cmd)}}", flush=True)
        luck_out = OUT_DIR / "luck.csv"
        with luck_out.open("w", encoding="utf-8") as fh:
            proc = subprocess.Popen(
                cmd,
                cwd=REPO_DIR,
                env=luck_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            assert proc.stdout is not None
            for line in proc.stdout:
                print(line, end="", flush=True)
                fh.write(line)
                fh.flush()
            rc = proc.wait()
            if rc != 0:
                raise subprocess.CalledProcessError(rc, cmd)
        print(f"[remote] Finished luck verification; saved {{luck_out}}", flush=True)
else:
    raise ValueError(f"Unsupported mode: {{CFG['mode']}}")
""".lstrip()


def plan_colab_commands(
    args: argparse.Namespace,
    remote_script_path: Path,
    out_dir: Path,
    remote_out: str,
    local_patch: Path | None,
    remote_patch: str | None,
) -> tuple[list[list[str]], list[list[str]]]:
    """规划要执行的 `colab` 命令列表，返回 `(main_cmds, finally_cmds)`。"""
    cmds: list[list[str]] = []
    if not args.reuse_session:
        cmds.append(["colab", "new", "--session", args.session, "--tpu", args.tpu])
    if local_patch is not None and remote_patch is not None:
        cmds.append(["colab", "upload", "--session", args.session, str(local_patch), remote_patch])
    cmds.append([
        "colab", "exec",
        "--session", args.session,
        "--timeout", "0",
        "--file", str(remote_script_path),
    ])
    if args.mode == "game":
        cmds.append([
            "colab", "download",
            "--session", args.session,
            f"{remote_out}/games.csv",
            str(out_dir / "games.csv"),
        ])
        cmds.append([
            "colab", "download",
            "--session", args.session,
            f"{remote_out}/summary.json",
            str(out_dir / "summary.json"),
        ])
    elif args.mode == "luck":
        luck_decks = parse_luck_decks(args.luck_decks) if getattr(args, "luck_decks", "") else []
        if luck_decks:
            for deck in luck_decks:
                cmds.append([
                    "colab", "download",
                    "--session", args.session,
                    f"{remote_out}/luck_{deck}.csv",
                    str(out_dir / f"luck_{deck}.csv"),
                ])
        else:
            cmds.append([
                "colab", "download",
                "--session", args.session,
                f"{remote_out}/luck.csv",
                str(out_dir / "luck.csv"),
            ])

    finally_cmds: list[list[str]] = []
    if args.stop:
        finally_cmds.append(["colab", "stop", "--session", args.session])
    return cmds, finally_cmds


def build_parser() -> argparse.ArgumentParser:
    """构建命令行参数解析器。"""
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--session", "-s", default="matsuri-verify-tpu", help="Colab 会话名（默认 matsuri-verify-tpu）")
    p.add_argument("--tpu", default="v5e1", choices=["v5e1", "v6e1"], help="TPU 型号（默认 v5e1，仅使用宿主机 CPU）")
    p.add_argument("--reuse-session", action="store_true", help="复用已有 Colab 会话，不重新执行 colab new")
    p.add_argument("--stop", action="store_true", help="运行完成后自动关闭 Colab 会话释放算力")
    p.add_argument("--repo-url", default=DEFAULT_REPO_URL, help="远端克隆仓库地址")
    p.add_argument("--base-sha", default="", help="远端检出的基线 commit SHA（默认取本地 HEAD）")
    p.add_argument("--patch", type=Path, default=None, help="要上传应用的补丁文件路径（留空则自动生成 git diff <base-sha>）")
    p.add_argument("--mode", default="game", choices=["game", "luck"], help="运行模式：game（配对验证）或 luck（bench luck）")
    p.add_argument("--seed", type=int, default=30_000_000, help="起始随机种子（默认 30000000）")
    p.add_argument("--pairs", type=int, default=200, help="配对局数上限（luck 模式下为 --games）")
    p.add_argument("--search-n", type=int, default=8192, help="搜索档模拟次数（默认 8192）")
    p.add_argument("--minutes", type=float, default=30.0, help="软截断最大运行时长（分钟，默认 30）")
    p.add_argument("--workers", type=int, default=0, help="并发 worker 数（0 表示自动按宿主机 CPU 核数拉满）")
    p.add_argument("--rayon", type=int, default=1, help="单局 rayon 线程数（默认 1）")
    p.add_argument("--current-config", default="", help="Control 臂完整 matsuri_config.toml（仓内相对路径）")
    p.add_argument("--check", action="append", default=None, help="透传给 search_check.py 的 --check 项（可多次）")
    p.add_argument("--current-args", default="", help="透传给 search_check.py 的 --current-args")
    p.add_argument("--candidate-args", default="", help="透传给 search_check.py 的 --candidate-args")
    p.add_argument("--current-ai-config", type=Path, default=None, help="Control 臂 ai_config.toml 覆盖片段（内容嵌入远端脚本，无需云盘）")
    p.add_argument("--candidate-ai-config", type=Path, default=None, help="Treatment 臂 ai_config.toml 覆盖片段（内容嵌入远端脚本，无需云盘）")
    p.add_argument("--umas", default="", help="透传给 search_check.py 的 --umas（留空走默认）")
    p.add_argument("--luck-args", default="", help="luck 模式下透传给 bench luck 的额外参数（如 '--per-turn --uma 105902'）")
    p.add_argument(
        "--luck-decks",
        default="",
        help="luck 模式下按逗号列表轮跑多卡组（如 'default,wisdom_build,guts_build'），均分 --minutes 并按卡组下载 luck_<deck>.csv",
    )
    p.add_argument("--out-dir", type=Path, default=None, help="本地产物下载目录（默认 logs/verify/<run_id>）")
    p.add_argument("--dry-run", action="store_true", help="仅生成远端脚本并打印将要执行的 colab 命令，不实际运行")
    return p


_PASSTHROUGH_FLAGS = frozenset({"--current-args", "--candidate-args", "--luck-args"})


def normalize_argv(argv: list[str]) -> list[str]:
    """将 `--current-args "--no-distilled"` 规范为 `--current-args=--no-distilled`，避免 argparse 误判前导 `-`。"""
    out: list[str] = []
    i = 0
    while i < len(argv):
        tok = argv[i]
        if tok in _PASSTHROUGH_FLAGS and i + 1 < len(argv):
            out.append(f"{tok}={argv[i + 1]}")
            i += 2
        else:
            out.append(tok)
            i += 1
    return out


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """解析命令行参数（兼容以 `-` 开头的透传参数值）。"""
    raw = sys.argv[1:] if argv is None else list(argv)
    return build_parser().parse_args(normalize_argv(raw))


def main(argv: list[str] | None = None) -> None:
    """命令行入口。"""
    args = parse_args(argv)
    base_sha = args.base_sha or current_head_sha()
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%S")
    run_id = f"{stamp}_{base_sha[:8]}"
    out_dir = (args.out_dir if args.out_dir is not None else ROOT / "logs" / "verify" / run_id).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    local_patch: Path | None = None
    if args.patch is not None:
        patch_path = args.patch.resolve()
        if not patch_path.exists():
            sys.exit(f"找不到补丁文件：{patch_path}")
        if patch_path.stat().st_size > 0:
            local_patch = patch_path
    else:
        local_patch = generate_diff_patch(base_sha, out_dir / "local.patch")

    remote_patch = f"/content/matsuri_patch_{run_id}.patch" if local_patch is not None else None
    remote_out = f"/content/verify_runs/{run_id}/out"
    remote_script_path = out_dir / f"colab_remote_{args.session}.py"
    remote_script = build_remote_python(args, base_sha, remote_out, remote_patch)
    remote_script_path.write_text(remote_script, encoding="utf-8")

    print(f"Base SHA:   {base_sha}")
    print(f"Local out:  {out_dir}")
    print(f"Remote out: {remote_out}")
    print(f"Patch:      {local_patch if local_patch else '(none / clean working tree)'}")

    main_cmds, finally_cmds = plan_colab_commands(
        args=args,
        remote_script_path=remote_script_path,
        out_dir=out_dir,
        remote_out=remote_out,
        local_patch=local_patch,
        remote_patch=remote_patch,
    )
    try:
        for cmd in main_cmds:
            run_colab(cmd, dry_run=args.dry_run)
    finally:
        for cmd in finally_cmds:
            run_colab(cmd, dry_run=args.dry_run)


if __name__ == "__main__":
    main()
