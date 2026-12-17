# 会话交接

> 更新：2026-12-17。只留接续入口、未完成项与坑；剧本功能待办见 [todo.md](todo.md)，deslop 架构债口径见 [ADR-0011](adr/已采纳/0011-已采纳-模块环与字段泄漏收敛方案.md)。

## 当前状态

剧本最新提交见 `git log --oneline -3`（上一功能提交为 `7a14776`，`feat(search): 实现 RACE+SAU 阶段 A`），引擎子模块指向 `717e333`（引擎数据/协议/契约层 module-cycle 收敛，ADR-0008/0009）。`umaai_next` 工作树干净；`umaai-matsuri` 本轮正式对照文档与报告已提交并保留在 `benchmark/_local/race_sau_formal/`，未推送。新会话先在两仓各跑 `git status --short` 与 `git log --oneline -3`。

上一轮已收口、不在本文重复：deslop 模块环收敛（五模块环修复、`game` 内部 10 模块环拍板不拆；引擎 4 条 module-cycle 清零；剩余 `game` 内部环与固有 tangle 为 ADR-0011 已知项）、启动器 33 字段接线、`luck` 迁入 `umasim`、`flat_search` 按策略拆 sh/ucb、模板在线闭环（`ScenarioGame::from_frame` / `scenario_ai::decide_frame` / `scenario-cli online`）、引擎旧文档修正（Session / umaai-tools / crate 数 / ADR 指针）。历史见两仓 `docs/changelog.md`。

## 未完成

### U1｜启动器 Windows 烟测

配置接线已提交，Windows 安装 / 重启 / 清理与两套配置（matsuri + 虚构档）未实跑，流程见 [发布说明](release.md)。单测与配置接线通过不等于烟测完成。

### U3｜剧本功能未决

以 [todo.md](todo.md) 为准：PR#7 饱和标定、真机灵感效率、T65 迁移、report 主图 T(n)、运气常驻写入、搜索失败重试、发布同步。

### U4｜RACE+SAU 阶段 A：N=1024 对照未过判据；调参 20 局试点趋势未改善

2026-12-17：N=1024 的 5 卡组 × 500 局基线（§6.5）与同种子 SAU 臂对照（§6.6）均已完成。基线 τ 见 `benchmark/_local/race_sau_n1024/tau.json`，对照结果在 `analysis_sau_vs_baseline_n1024.json`，报告见 [N=1024 同种子对照报告](../benchmark/_local/race_sau_n1024/RACE+SAU_N1024同种子对照报告.md)。主指标过线 250→261（10.00%→10.44%，+0.44pp，95% CI −0.91~+1.79pp，跨零）；单档仅 stamina_shadow +4.80pp [+1.54, +8.06] 显著，两盲测档方向相反（stamina_shadow 正、wisdom_shadow −1.00pp）；2500 对局配对均值 +61.3（95% CI +3.9~+118.7），单档 CI 全跨零；决策 rollout 等权 +7.4%，SAU 臂墙钟 4938→4084 ms/局；两臂各 2500 局均 77 回合、零重开。按 §6.2 主指标与盲测两条判据均未过，不进入 `B` / `T_sm` / `eps` 扫描；默认层保持 `[search.sau] enabled=false`、`[p90] mode="conservative"`。8192 正式主对照（历史：5 卡组 × 100 局，过线 50→68，+3.6pp，95% CI +0.4~+6.8pp，仅 wisdom_build 显著）的独立种子复核仍未做；若继续 SAU，先由用户拍板是否回 8192 做独立种子复核或调整设计。产物脚本在仓外工作区 `temp/run_race_sau_n1024_sau.ps1`、`temp/race_sau_stage_a.py`；8192 口径见 `race_sau.md` §6.3–§6.4 与 [阶段 A 正式对照报告](../benchmark/_local/race_sau_formal/RACE+SAU阶段A正式对照与调参建议.md)。

2026-12-17 17:45–17:49 按用户要求（“调高参数后 先跑20局看一下趋势”）做了 `B=400`、`T_sm=150`、`eps=0.05`、`c_q=0` 的三非盲测档 × 20 局试点（种子 30000100..30000119，同种子 baseline/旧 SAU 对照）：合计 60 局过线 baseline 6、旧 SAU 8、新 SAU 5；新 SAU 均值 86183.0 对 baseline 86287.9（配对差 −104.9，描述性 95% CI −412.2~+209.8），P90 88100.0 对 88024.9、旧 SAU 88528.6，P95/P99 低于旧 SAU；样本过小不能判定，但趋势未改善，不支持把该点扩到 300–500 局。报告见 [调参试点报告](../benchmark/_local/race_sau_n1024/tune_b400_t150_eps005/README.md)，配置与原始输出同目录，复现脚本 `temp/run_race_sau_tune20.ps1`、`temp/sau_tune20_analyze.py`。

下一步：由用户拍板换温和参数再试点、回 8192 做独立种子复核或收尾；默认层保持 `[search.sau] enabled=false`、`[p90] mode="conservative"`。

## 坑

`danger-full-access` 会话里可直接跑；`workspace-write` 下才需要提权。stdout/stderr 重定向到 `temp/` 再解析。
- **Cargo 与 deslop 共用 `target/` 锁**：同一 target 上顺序执行，不并发。
- **沙箱拒绝 PowerShell 捕获子进程输出**：改用文件重定向（`1> file 2> file`），不要 `| Out-String`。
- **bench.exe 经 pwsh 管道/重定向会报 dotnet 命名管道拒绝**：直接 `& bench.exe ... *> file` 报 `Access to the path '\\.\pipe\LOCAL\dotnet_*' is denied` 且输出为空；改用 `Start-Process -FilePath ... -ArgumentList @(...) -RedirectStandardOutput out -RedirectStandardError err -NoNewWindow -Wait`，样例见 `temp/run_race_sau_n1024_baseline.ps1`。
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
