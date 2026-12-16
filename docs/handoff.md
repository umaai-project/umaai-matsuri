# 会话交接

> 更新：2026-12-16。只留接续入口、未完成项与坑；剧本功能待办见 [todo.md](todo.md)，deslop 架构债口径见 [ADR-0011](adr/已采纳/0011-已采纳-模块环与字段泄漏收敛方案.md)。

## 当前状态

剧本最新提交见 `git log --oneline -3`（上一功能提交为 `7a14776`，`feat(search): 实现 RACE+SAU 阶段 A`），引擎子模块指向 `717e333`（引擎数据/协议/契约层 module-cycle 收敛，ADR-0008/0009）。`umaai_next` 工作树干净；`umaai-matsuri` 本轮正式对照文档与报告已提交并保留在 `benchmark/_local/race_sau_formal/`，未推送。新会话先在两仓各跑 `git status --short` 与 `git log --oneline -3`。

上一轮已收口、不在本文重复：deslop 模块环收敛（五模块环修复、`game` 内部 10 模块环拍板不拆；引擎 4 条 module-cycle 清零；剩余 `game` 内部环与固有 tangle 为 ADR-0011 已知项）、启动器 33 字段接线、`luck` 迁入 `umasim`、`flat_search` 按策略拆 sh/ucb、模板在线闭环（`ScenarioGame::from_frame` / `scenario_ai::decide_frame` / `scenario-cli online`）、引擎旧文档修正（Session / umaai-tools / crate 数 / ADR 指针）。历史见两仓 `docs/changelog.md`。

## 未完成

### U1｜启动器 Windows 烟测

配置接线已提交，Windows 安装 / 重启 / 清理与两套配置（matsuri + 虚构档）未实跑，流程见 [发布说明](release.md)。单测与配置接线通过不等于烟测完成。

### U3｜剧本功能未决

以 [todo.md](todo.md) 为准：PR#7 饱和标定、真机灵感效率、T65 迁移、report 主图 T(n)、运气常驻写入、搜索失败重试、发布同步。

### U4｜RACE+SAU 阶段 A 正式主对照完成，独立种子复核待跑

2026-12-16：阶段 A 已落地，默认层 `[search.sau] enabled = false`、`[p90] mode = "conservative"`。代码入口：`crates/matsuri-core/src/search/sau.rs`（平滑 U 与单测）、`search/trainer.rs`（`with_sau_score` / `sau_diag_suffix` / 教诲粗筛 `coarse_filter_advice_full` 阴影 Top-48）、`config.rs`（`SauConfig` 与校验）、`matsuri-cli/src/online.rs`（官方分展示口径）。方案与结果见 [race_sau.md](race_sau.md)（§6.3 冒烟、§6.4 正式对照），决策见 [ADR-0012](adr/已采纳/0012-已采纳-RACE+SAU最终搜索范式.md)。完整发现与调参建议见 [阶段 A 正式对照报告](../benchmark/_local/race_sau_formal/RACE+SAU阶段A正式对照与调参建议.md)。

正式主对照：5 卡组 × 100 局，`N = 8192`、`B = 200`、`c_q = 0`、`T_sm = 250`，同种子 CRN，τ 用 100 局基线重标。500 对局过线 50→68（10.0%→13.6%），配对差 +3.6pp（se 1.6pp，95% CI +0.4~+6.8pp）；单卡组仅 wisdom_build 显著（+9.0pp），stamina_build −1.0pp，default +1.0pp，stamina_shadow +6.0pp、wisdom_shadow +3.0pp（CI 均跨零）；均值 5 档全升（配对均值合计 +127.3，[+6.9,+247.7]）；rollout +7.5%~+14.2%，墙钟 +7.4%~+15.7%，500 局无重开。结论：聚合主指标 CI 不跨零、两个影子档同向，但幅度小、单卡组不稳；独立种子复核与参数扫描未做，默认层不切换。数据归档 `benchmark/_local/race_sau_formal/`（`analysis_formal.json`、`tau.json`）。

下一步：先用新分配的独立种子块复核当前参数（需在 benchmark/README 登记，不能复用 `30000000..30000099`）；再扫描 `B` / `T_sm` / `eps`（非盲测档粗扫、盲测档 100 局确认）；满足 race_sau §6.2 判据后再拍板默认层开关。原始调研报告已存 [docs/reports/](reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx)。

## 坑

`danger-full-access` 会话里可直接跑；`workspace-write` 下才需要提权。stdout/stderr 重定向到 `temp/` 再解析。
- **Cargo 与 deslop 共用 `target/` 锁**：同一 target 上顺序执行，不并发。
- **沙箱拒绝 PowerShell 捕获子进程输出**：改用文件重定向（`1> file 2> file`），不要 `| Out-String`。
- **ACL 拒绝写 `target/test-tmp`**：仅在该环境下跳过 `test_overlay_file_convention`、`test_manifest_version_gate`，正常环境照跑。
- **cargo test 子进程写系统 TEMP 报 os error 5**（如 `matsuri-cli` 的 `ai_trace` 写入用例）：跑全量测试时把 `TEMP`/`TMP` 指到工作区 `temp` 即可通过，非代码问题。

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
