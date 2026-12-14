# 会话交接

> 更新：2026-12-14。只留接续入口、未完成项与坑；剧本功能待办见 [todo.md](todo.md)，deslop 架构债见 [收敛方案](../../review/deslop_architecture_plan_2026-12-14.md)。

## 当前状态

剧本 HEAD `0d9d2df`（origin/main 前 1 个提交：SH 风险排序借用 + `StrategyRng::for_turn`），引擎子模块指向 `a4ed30d`（origin/main 前 2 个提交：模板在线闭环 + RiskConfig 反序列化 + 文档修正）。两仓工作树干净、未推送。新会话先在两仓各跑 `git status --short` 与 `git log --oneline -3`。

上一轮已收口、不在本文重复：启动器 33 字段接线、`luck` 迁入 `umasim`、`flat_search` 按策略拆 sh/ucb、模板在线闭环（`ScenarioGame::from_frame` / `scenario_ai::decide_frame` / `scenario-cli online`）、引擎旧文档修正（Session / umaai-tools / crate 数 / ADR 指针）。历史见两仓 `docs/changelog.md`。

## 未完成

### U1｜启动器 Windows 烟测

配置接线已提交，Windows 安装 / 重启 / 清理与两套配置（matsuri + 虚构档）未实跑，流程见 [发布说明](release.md)。单测与配置接线通过不等于烟测完成。

### U2｜deslop 架构债

剧本剩 3 条（2 module-cycle：五模块环、`game` 内部环；1 tangle：`MatsuriGame ↔ MatsuriTrainer ↔ Model ↔ Action` 固有环，拍板暂不动）；

### U3｜剧本功能未决

以 [todo.md](todo.md) 为准：PR#7 饱和标定、真机灵感效率、T65 迁移、report 主图 T(n)、运气常驻写入、搜索失败重试、发布同步。

## 坑

`danger-full-access` 会话里可直接跑；`workspace-write` 下才需要提权。stdout/stderr 重定向到 `temp/` 再解析。
- **Cargo 与 deslop 共用 `target/` 锁**：同一 target 上顺序执行，不并发。
- **沙箱拒绝 PowerShell 捕获子进程输出**：改用文件重定向（`1> file 2> file`），不要 `| Out-String`。
- **ACL 拒绝写 `target/test-tmp`**：仅在该环境下跳过 `test_overlay_file_convention`、`test_manifest_version_gate`，正常环境照跑。

## 接续验证

- 从剧本仓根运行，先设 `CARGO_TARGET_DIR` 为工作区 `temp/matsuri_target`；引擎与模板分别用 `temp/umaai_next_target`、`temp/umai_template_target`。以下固定根命令按 1 / 8 线程各跑，T32 另跑一遍 `--no-darc`：

```powershell
$env:RAYON_NUM_THREADS = '1'
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 32 --surface train --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 32 --surface train --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc --luck-z 2.5
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 2 --surface advice --search-n 64 --repeat 2 --seed 61444 --search-seed 61444 --darc
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 0 --through-turn 20 --surface event --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc
```

- 新旧对拍先保留旧版可执行件再改接线：比 `decision`、`main_rollouts`、`ordered`、`samples`、`next_rng`，排除 `cost`。
- 整局：剧本仓 `cargo run --offline --locked --release -p matsuri-tools --bin bench -- baseline`；引擎仓 `cargo test --offline --locked --release -p umaai-tests --test baseline`。完整回归按各 workspace 规则跑 fmt、Clippy 与 Release 测试。
