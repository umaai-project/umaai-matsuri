# 会话交接

> 更新：2026-12-10（第二轮：性能测量与 deslop 收口）。本文记录引擎 review 的接续入口、未决工作和验收口径。剧本功能待办见 [todo.md](todo.md)。

## 当前状态与接续入口

剧本 HEAD 为 `1e79d64`，引擎 HEAD 与子模块指针均为 `9616942`。两仓都有未提交改动（第二轮改动了 `bench.rs`、`risk_config.rs`、`matsuri-core/src/search.rs` 与引擎 `flat_search.rs`、`flat_search/race.rs`、`objective/risk.rs`、`search/mod.rs`）；引擎的 Race 实现仍未被跟踪。新会话先在两仓各跑 `git status --short` 和 `git diff --stat`；若 HEAD 或文件状态已变，以工作树为准，不覆盖上一轮改动。

| 当前工作 | 从哪里读 |
|---|---|
| 启动器接线 | [剧本 `CONFIG`](../crates/matsuri-launcher/src/main.rs#L56) / [引擎 `LauncherConfig`](../umaai_next/crates/umaai-launcher/src/config.rs#L107-L166) 为入口；逐字段消费点见下节。 |
| 模板补最小可运行接线 | [`scenario-ai`](../umaai_next/templates/umaai-scenario/crates/scenario-ai/src/lib.rs#L1-L8) 仍是骨架；接线可参照剧本 [`OnlineSession::handle_frame`](../crates/matsuri-ai/src/session.rs#L264-L284)。 |
| 修指引里的旧描述 | [搜索默认配置](../umaai_next/crates/umasim/src/search/config.rs#L111-L114)、[引擎契约](../umaai_next/docs/scenario/contracts.md#L14)、[术语表](../umaai_next/GLOSSARY.md#L13-L14)、[引擎架构](../umaai_next/ARCHITECTURE.md#L3-L11)、[剧本架构](ARCHITECTURE.md#L8-L9)、[启动器模块清单](ARCHITECTURE.md#L66)、[模板工具注释](../umaai_next/templates/umaai-scenario/crates/scenario-tools/src/lib.rs#L3-L6)。 |

## 性能：测量口径已就位（2026-12-10 第二轮）

- `bench allocs` 已改为全程开窗并按「状态 fork / 根动作 / `finish_root_stage` / 后续模拟」四段回报 us、分配次数与字节；`--max-per-stage` 仍只统计后续模拟段，旧门禁语义不变。T32 实测：fork 3.6 μs / 11 次、root 14.1 μs / 10 次、finish 0.1 μs / 0 次、模拟 132.4 μs / 522 次。`bench stages` 同步增加 finish 列。注意 `finish_root_stage` 对 Train 根是空实现，补调用只为对齐引擎 `simulate_common_extract` 的顺序。
- `bench root --production` 新增 `--luck-z <z> [--luck-sigma-rem <s>]`：每轮构造训练员后注入 `ExternalLuck::Resolved`，默认不注入、行为不变。T32 训练根 z = 2.5 得 λ = 0.3456，同参数两轮 decision / ordered / next_rng 逐位一致。注入档 `is_external = true`，离线 luck 不再推进，只能与注入档自己比，不能与默认基线混比。
- `rank_risk` 改为借用存活候选的样本行（不再整行克隆），`risk::rank` 放宽为 `R: AsRef<[Option<f64>]>`，λ = 0 时只求均值、不收集有限样本副本。`ucvar_alpha` 的部分选择未做：`bench flat` 对 `bench root`（1 线程、T32、2048 / 128 样本）中位数 111.8 μs 对 111.5 μs，归约与分桶开销在噪声内，暂无证据支持再改。
- 验收：umasim 105 测试全绿；matsuri-core 全绿；引擎 `baseline` 通过；剧本四行基线 delta 0.0。

## 复用边界：启动器与模板

### P1｜启动器接完已声明的配置

| 接手位置 | 当前缺口与动作 |
|---|---|
| [剧本 `CONFIG`](../crates/matsuri-launcher/src/main.rs#L56) / [引擎 `LauncherConfig`](../umaai_next/crates/umaai-launcher/src/config.rs#L107-L166) | 从现有配置开始，先追字段到实际消费端。`program` 只有 `work_root` / `updated_env` 在启动清理生效；`run` / `validate` / `local_path` / `restart_self` / `verify_signature` / `cleanup_after_install` 仍读模块常量。`app`、`layout`、`frames`、`checks`、`channels`、`schema_manifest` 在引擎 crate 内零消费。 |
| 数据频道 `DataChannel` / `data_schema` | `DataChannel` 是 id / 显示名 / 落地目录 / 守卫的唯一真源，但它是写死的枚举；`config.channels` 无人读。菜单与自检另抄一份顺序。改法：`&'static ChannelSpec` 取代枚举，落地目录取 `ChannelDest`，守卫按 `ChannelGuard` 泛化。 |
| [桌面页眉](../umaai_next/crates/umaai-launcher/src/app.rs#L536)、[在线命令](../umaai_next/crates/umaai-launcher/src/app.rs#L650)、[插件与帧探测](../umaai_next/crates/umaai-launcher/src/app.rs#L421) / [帧名判定](../umaai_next/crates/umaai-launcher/src/app.rs#L769) | 标题硬编码且版本取 `CARGO_PKG_VERSION`（与窗口标题版本不一致）；`online` 子命令、`--root`、插件三层目录、`FRESH_SECS` 均硬编码。帧名属于共同协议：不要加启动器单侧开关，收敛为单一判定并与[引擎帧通道](../umaai_next/crates/umaai/src/protocol/channel.rs#L99-L115)对拍。 |

验收用两套配置：现有骏大祭配置保持行为，第二套用不同频道、文件表、exe 路径和证书配置验证消费链。先扩充[现有程序更新测试](../umaai_next/crates/umaai-launcher/src/program.rs#L505)的清单与文件校验，再跑 Windows 安装、重启和清理烟测。流程见[发布说明](release.md)；本轮未跑该烟测。

### P2｜模板补最小可运行接线

- [`scenario-ai`](../umaai_next/templates/umaai-scenario/crates/scenario-ai/src/lib.rs#L1-L8) 现为骨架。补「宿主自喂帧 → 剧本还原 → 引擎输出信封」样例，用模板自有数据，接线可参照剧本 [`OnlineSession::handle_frame`](../crates/matsuri-ai/src/session.rs#L264-L284)。不用恢复通用 Session；阶段机、候选编排、风险信号、真机还原和宿主落盘继续留剧本。静态数据是硬前置：`BaseStatus::to_base_game` 走 `Data::get()`，模板 `data/` 需先补齐六张表。
- 裁剪档：接上依赖后把模板 `[workspace.dependencies]` 的 `umaai` / `umasim` 改 `default-features = false`，用 `cargo tree -e normal` 核对无 `rayon` / `notify`。Web / Android 暂无目标与 CI，本轮不承诺。

## 其他工程改进

- **P3｜修当前指引里的旧描述。** [搜索默认配置](../umaai_next/crates/umasim/src/search/config.rs#L111-L114) 注释仍写「代码构造默认仍走 UCB」；[引擎契约](../umaai_next/docs/scenario/contracts.md#L14) 和[术语表](../umaai_next/GLOSSARY.md#L13-L14) 仍提已删除的 Session；[引擎架构](../umaai_next/ARCHITECTURE.md#L3-L11) 写 6 crate 且拓扑缺 launcher；[剧本架构](ARCHITECTURE.md#L8-L9) 写启动器「仅依赖 umaai-update」；[启动器模块清单](ARCHITECTURE.md#L66) 写「四频道数据/程序更新」；[模板工具注释](../umaai_next/templates/umaai-scenario/crates/scenario-tools/src/lib.rs#L3-L6) 应指向 [`umaai_core::stats`](../umaai_next/crates/umaai-core/src/stats.rs#L159-L189)。各文档只写当前职责，历史留 changelog。
- **deslop 两条已修，但复跑受限。** `RacePrimed` / `RaceRun` 不再持有 `&FlatSearch`，批次归约与探针写出抽成 `RolloutRuntime`；`DarcConfig::set_enabled` 改为值语义 `with_override`。沙箱会拒绝 deslop-please 的 .NET 命名管道，**必须在无沙箱环境复跑**确认引擎 49→48、剧本 15→14，且不出现新的 tangle / field-leak。
- **对照臂已透传。** `matsuri-tools` 的 `audit-arms` 直接透传 `umasim/audit-arms`；`MatsuriSearchTrainer::new` 用 `umasim::search::audit_arms_supported()` 在构造期拒绝未编入的 UCB / SH（`Ucb + use_ucb = false` 的均匀分配仍放行）。默认构建 `--scheme sh` 与 `--scheme ucb --no-darc` 在第一个 root 前报错；`--scheme ucb` 与 D-ARC 同开会打印「按均匀分配执行」提示。

## 接续验证

- 从剧本仓根运行，先设 `CARGO_TARGET_DIR` 为工作区 `temp/matsuri_target`。以下是已用过的固定根复现命令；每个入口按 1 / 8 线程各跑，T32 另跑一遍 `--no-darc`：

```powershell
$env:RAYON_NUM_THREADS = '1'
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 32 --surface train --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 32 --surface train --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc --luck-z 2.5
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 2 --surface advice --search-n 64 --repeat 2 --seed 61444 --search-seed 61444 --darc
cargo run --offline --locked --release -p matsuri-tools --bin bench -- root --production --scheme race --turn 0 --through-turn 20 --surface event --search-n 128 --repeat 2 --seed 61444 --search-seed 61444 --darc
```

- 新旧对拍先保留旧版可执行件，再改接线。比 `decision`、`main_rollouts`、`ordered`、`samples` 和 `next_rng`，排除 `cost` 行；性能另做同机 A/B。Windows 沙箱若拒绝 PowerShell 捕获子进程输出，改用直接文件重定向。
- 整局：剧本仓跑 `cargo run --offline --locked --release -p matsuri-tools --bin bench -- baseline`；引擎仓跑 `cargo test --offline --locked --release -p umaai-tests --test baseline`。完整回归按各 workspace 规则跑 fmt、Clippy 与 Release 测试。引擎和模板分别用工作区 `temp/umaai_next_target`、`temp/umai_template_target`；同一 target 上 Cargo 和 deslop 串行。
- 本机 ACL 拒绝写 `target/test-tmp` 时才跳过 `test_overlay_file_convention`、`test_manifest_version_gate`；正常环境照跑。引擎运行 `deslop-please`，剧本运行 `deslop-please --allow .deslop-please.allow`；沙箱内 deslop 因 .NET 管道被拒跑不了，需在无沙箱环境复跑。
