# 会话交接

> 面向接续：只写当前状态、未决项与坑，细节引用 commit / changelog / 计划文档，不重复。
> 更新：2026-12-10

## 0. 一句话状态

引擎下沉 U0–U9 与运气收口已提交（`cd9b2ad` / `2ef7707`）；本轮新增：复查残项收口（`t_quantile`、文本载入入口）、模板 `train_level` 修正、启动器下沉到 `umaai-launcher`（结构完成，参数接线未完成）；工作树未提交。

## 1. 当前状态

| 项 | 值 |
|---|---|
| 剧本仓 `umaai-matsuri` | HEAD `9b77561`；工作树含 U8b 改动（未提交） |
| 引擎仓 `umaai_next`（submodule） | HEAD `8074bfd`；工作树含 U8b 改动（未提交） |
| 基线 | 引擎 15 份全绿；剧本四行 2026-12-10 复跑 delta 0.0 |
| 格式/静态检查 | 两仓 `fmt --check` / `clippy -D warnings` 绿 |
| deslop | 引擎 48 条、剧本 14 条（引擎 CI 的 deslop job 无 allow，本地必红；剧本 CI continue-on-error） |
| 构建 target | `temp/umaai_next_target` / `temp/matsuri_target` |

## 2. 已完成（本轮 U8b–U9，2026-12-10，已提交）

| 项 | 落点 | 说明 |
|---|---|---|
| 终局帧门禁参数化 | `umaai::protocol::parse_final_score(frame, expected_scenario_id)` | 剧本 `matsuri-ai/final_score.rs` 收敛为薄壳 |
| Racing 配对原语 | `umasim::search::{race_paired_diff, race_z_threshold}` | 同时删引擎内逐行重复的 `paired_diff_stats` |
| 卡组构成 | `umasim::game::support_card::deck_comp` | 剧本 `deck_config` 改为 re-export |
| 帧来源 | `umaai::protocol::channel::{FrameSource, ReplaySource, resolve_live_root}` | `resolve_live_root` 环境变量名参数化；剧本 `urafile.rs` 只留 env 常量与包装 |
| 决策种子 | `umaai_core::rng::decision_seed(master, turn, surface, detail)` | 剧本只保留 `route → (surface, detail)` |
| 索引候选搜索 | `umasim::search::search_indices(_with_terminal)(_and_ranker)`；剧本 `run_race_search_inner` 同步索引化 | 候选不再要求 `G::Action`；事件搜索删 dummy token 与 `EVENT_MAX_CHOICES = 10` |
| 10 字段 JSON 信封 | `umaai::protocol::output::{DecisionEnvelope, connected_payload, skipped_payload, decision_missing_payload, error_payload, final_payload}` | 剧本 `output.rs` 只填字段；回放 131 行 JSON 逐字节相同 |
| 对照臂降级（U8c） | `audit-arms` feature（默认关）；`search_ucb` / `search_sh` 与 SH 辅助门控；未编入时选中即报错 | `SearchConfig::default()` 切 Race；剧本 `new()` 显式映射 scheme；CI 加 audit 与默认构建两档 |

验证：引擎 `cargo test --workspace --release` 全绿（`--skip test_overlay_file_convention --skip test_manifest_version_gate` 两个环境性失败）；引擎基线 1 份判定绿；剧本 `bench baseline` 四行 delta 0.0。

### 提交后新增（2026-12-10 下午，未提交）

| 项 | 内容 | 状态 |
|---|---|---|
| `bench` 的 t 临界值 | 删自写 `t_crit_95` 查表（df=11 用错值），改调 `umaai_core::stats::t_quantile(0.975, df)`；单局退化为正态极限 | 完成 |
| 非路径宿主载入 | `DistilledPolicy::parse_json` / `parse_toml` 公开；`MatsuriData::load` 文档指向 `parse` | 完成 |
| 模板 `train_level` | 上限改按训练位等级行数夹取，`do_train` 去掉 `.clamp(1, 5)` | 完成（模板 workspace 测试绿） |
| 启动器下沉 | 新建 `umaai_next/crates/umaai-launcher`（`config`/`app`/`startup`/`update`/`program`，7 crate；零模拟依赖）；`matsuri-launcher` 缩为 ~100 行 `CONFIG` 薄壳 | 结构完成、更新源已接线 |

启动器接线剩余：`program.rs` 的频道名 / 包内文件表 / rel 路径 / 验签指纹 / 更新后环境变量仍读本地常量；`update.rs` 的频道 id/名称/guard/schema 门控仍硬编码；`startup.rs` 的禁用环境变量与超时仍硬编码；交互文案未进配置。当前行为与下沉前一致（常量值取自剧本）。

## 3. 未决 / 下一步

### 运气模块收口（2026-12-10 完成）

剧本 `crates/matsuri-core/src/luck.rs` 从 959 行收敛为 `pub use umaai_core::luck::*;`；`LuckTracker::new` 6 处改传 `total_turns = MAX_TURN`（77），`P90Config::validate` 同步带总回合，`normal_survival` 走 `stats::normal_cdf`。剧本四行基线 delta 0.0，`matsuri-core` 单元测试 214 项全绿。

### 附录 D 三条复查结论（2026-12-10 已跑）

| 复查项 | 命中 | 判定 |
|---|---|---|
| 直读文件系统 | 28 处 | 核心库真缺口 2 处：`MatsuriData::load`（计划 P7.5，非路径宿主不可载）、`DistilledWeights::load_file`（同类）；其余为引擎 `OverlayConfig` 内部读、复盘/测卡工具直读（宿主侧合理）与测试 |
| 自造统计原语 | 10 处 | 真缺口：`normal_survival`/`erfc_approx`（与运气双实现同源）、`t_crit_95`（引擎缺 `t_quantile`，计划 P2.5 未做）；其余为 `stats::median` 薄包装、cardtest 手写 `mean`/`stdev`、或命名误报（`mean_ordered`、`normal_outing_*`） |
| 手写整局循环 | 8 处 | 合理例外：`run_event_rollout`/`run_event_noop_rollout` 是「事件后继续」不是整局；bench 5 处与 whatif 1 处属工具半程/帧起点跑法 |

> U8b 剩余项已清零：JSON 信封已下沉（回放逐字节等价）；`AiTrace` 判定不下沉（宿主落盘 + 骏大祭专属 `params` / `luck`，属框架而非组件）；`search_choices` 以 `search_indices` 落地；U8c 的 `audit-arms` 已编入 CI 两档；U9 的 ADR-0007（[`umaai_next/docs/adr/已采纳/0007`](../umaai_next/docs/adr/已采纳/0007-已采纳-算法所有权下沉与对照臂保留.md)）已定稿。

### 剧本仓

`docs/todo.md` 现存项与本交接无依赖。

## 4. 坑

1. **仓内 git 写需 `danger-full-access`**；审批易超时，用单动作最短命令重试（`git add <单路径>` / 单行 `commit`），合并多步的提权命令容易失败。
2. **`Remove-Item` 删仓内文件、`rustfmt` 直写文件同样被 ACL 拒**（沙箱下 `os error 5`）：删除与格式化需提权；提权不可用时改为手工 `edit` 应用 rustfmt 的 diff。
3. **cargo 写 `Cargo.lock` 被 ACL 拒**：手工补/删 lock 条目后 `--locked` 可过。
4. **构建 target 必须用 `temp/*`**：`cargo` 在 submodule 内写 `target/` 会被拒（`cargo-build-lock` 拒绝访问），统一 `CARGO_TARGET_DIR=temp/umaai_next_target` / `temp/matsuri_target`。
5. **`cargo fmt --check` 的 diff 走 stdout**（带 ANSI 色）且经 PowerShell 管道/重定向会丢；要拿文件清单就直接读工具返回的 stdout 再剥色解析。
6. **环境性失败**（写 `target/test-tmp` 被拒，非回归）：`test_overlay_file_convention`、`data_load` 的 `test_manifest_version_gate`。跑全量测试时用 `-- --skip` 跳过。
7. **模板是独立 workspace**，改引擎波及模板时用独立 `CARGO_TARGET_DIR` 单独 `check` / `test`。
8. **引擎 deslop 存量 48 条**且 CI job 无 allow，不能当绿门禁看；新增条目仍要单独修。输出经 PowerShell 管道/重定向会丢，只有前台跑才能从工具返回里读汇总行；引擎仓没有 `.deslop-please.allow`，带 `--allow` 会直接报找不到文件。

## 5. 关键入口

| 用途 | 位置 |
|---|---|
| 计划全文（U0–U9 竖切） | `review/engine_port_plan_2026-12-09.md` |
| 引擎精简与零件化方案 | `review/engine_slimming_and_sinking_plan.md` |
| 基线判定与重录 | `umaai_next/crates/umaai-tests/src/baseline.rs` |
| 帧通道与帧来源 | `umaai_next/crates/umaai/src/protocol/channel.rs` |
| 决策流派生 | `umaai_next/crates/umaai-core/src/rng.rs` |
| 剧本 D-ARC 配置/诊断 | `crates/matsuri-core/src/risk_config.rs` |
| 引擎基线数据 | `umaai_next/crates/umaai-tests/baselines/` |
| ADR-0007 算法所有权与对照臂 | `umaai_next/docs/adr/已采纳/0007-已采纳-算法所有权下沉与对照臂保留.md` |

## 6. 阅读顺序

1. 本文件
2. [`changelog.md`](changelog.md) 2026-12-10 各行
3. `review/engine_port_plan_2026-12-09.md` §3.2（竖切序列）与 §P6–P8
