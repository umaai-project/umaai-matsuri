# 测试一览（骏大祭 / matsuri）

> **前期验证以对话核对为主**：机制以 [`mechanism.md`](mechanism.md) 与 [`stubs.md`](stubs.md) 为准，不用测试代替机制确认。
> **环境与基准约定**：测试路径统一经 `matsuri_core::testing` 取仓根；**测试基准马娘 = 105902（目白多伯）**，106301 / 106302 仅作「铁心」专项验证（不作普适基线）。
> **CI 门禁**：`cargo fmt`（仓内 6 crate `--check`）、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --release` 与 `deslop-please --allow .deslop-please.allow`（当前 `continue-on-error: true`；详见 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)）。
> **Python 工具链单测**：`python -m unittest scripts/test_verify_tools.py scripts/test_peak_rollout.py scripts/test_peak_advice.py` 与 `python scripts/analyze_apex_ref.py --self-test`（覆盖验证合并、蒸馏拟合、P1-a/P1-b 冲顶训练与统计分析工具，离线可跑）。

## 1. 分 crate 测试布局

| crate | 测试位置 | 定位与职责 |
|---|---|---|
| `matsuri-core` | 内联单测（含 `search/tests.rs` / `search/tests_extra.rs`、`value/model.rs`）+ `tests/{data,mechanics,diag,search,restore}.rs` | L1 单元、L2 仓内资产/配置、全流程机制集成、诊断静默、搜索与还原层守门 |
| `matsuri-sim` | `src/baseline.rs` 内联单测 | 基线 JSON 自检与合并标准误 × 相对容差判定（复跑入口在 `bench baseline`） |
| `matsuri-cli` | 内联单测 + `tests/{manual,explain,search}_smoke.rs` | 面板呈现纯函数 + 手动/解释/搜索三档冒烟 |
| `matsuri-ai` | 内联单测 | 帧解析（`charaEffects` / `storyId`）、按帧卡组选档、路由边界、回放顺序；原 `tests/{replay,advice_boundary,w2,layers,diag_advice_shift,diag_npc_roster}.rs` 只读仓外真机散帧，2026-11-16 删除 |
| `matsuri-tools` | `src/stat.rs` 内联单测 + `src/bin/*`（`bench` / `review` / `rhythm` 等）+ `tests/distilled_policy.rs` | 复盘统计口径（配对差 / 分位 / 命中判定）+ 性能与基线测量工具（用法见 [`perf_profiling.md`](perf_profiling.md)）；`distilled_policy` 锁同目录 `distilled_{darc,apex}.toml` 按搜索方案自动载入与文件加载同分、零权重退化手写、参数互斥 |
| `matsuri-launcher` | `src/{update,startup,main,program}.rs` 内联单测 | 四频道白名单守卫、启动自检汇总、菜单编号、`program` 解压与 `.old` 回滚 |

## 2. 核心守门职责（索引到文件）

具体用例以源码为准，以下只列各测试文件的守门契约与边界：

- **单元测试（内联）**：
  - `core/src/{data,config,deck_config}.rs`：18 个顶层资产键校验、覆盖层边界（只认 `[pre]` / `[search]`；蒸馏与教诲权重按搜索方案走同目录 `*_darc.toml` / `*_apex.toml`，权重须全部有限）、`[decks.*]` 深合并与 `variant` 显式约束。
  - `core/src/game/{roster,stage,advice,distribute,train,event,settle,mod,view,diag}.rs`：担当五步分配、5 阶段链、合宿顺延、空窗期（68–71）/ URA（72–77）、教诲 120 排列与 801 约束、融合窗口落地（预设逐位一致 / 重复落地幂等 / 实机抢先融合时顶替 base）、社交人头唯一性与吾妻补稽古位、双层训练公式、S6 事件链与变胖、発表会/本番/育成终了、`MatsuriView` 只读幂等、预览零克隆不串味。
  - `core/src/{search,trainer,value,game/traits}.rs`：单决策流随机字、自选比赛期限只搜比赛、`pt_favor_rate` 搜索分、手写守门链、溢出与末段稽古估值。
  - `cli/src/{panel,manual,online}.rs`：CJK 宽度、五维 >1200 显示压缩、图例配色、运气行期望/σ/档次渲染与按帧卡组选档行。
  - `tools/src/stat.rs`：命中判定三态与边界（`abs(delta) <= ci95`）、配对差跳过缺样本并按 `变动臂 − 对照臂` 计、不足两对不下结论、分位线性插值。
  - `tools/src/review/{eval,whatif}.rs`：**多决策面选帧**——同回合多帧 = 事件/训练/教诲三个面，`eval` 单点多面必须 `--seq`、`--all` 逐训练/教诲面各一点（**事件面 2026-11-17 起停用**）；`whatif` 教诲帧优先（special + ps=51）、事件面不支持、单候选回合直接拒绝。两者均无单测，靠真机局包手验；出行动作按 `group=390`、出行回合按命令回合与 `eval` 对齐。
  - `launcher/src/{update,startup,main,program}.rs`：频道白名单（`ai_data` 三表 / `ura_data` `.br` / `ura_plugins` `Plugins/*.zip`）、无状态自检汇总、Authenticode 白名单与失败逆序回滚。
- **L2 数据层（`core/tests/data.rs`）**：直接加载仓内 `data/` 资产与配置，在 `mdb` 重导出或配置异常时于早期拦截。
- **机制集成（`core/tests/mechanics.rs`）**：覆盖 78 回合全流程、赛程/合宿/URA 动作集分叉、比赛加成乘算与狄杜斯铁心、继承/小切/切者/心情盾、自选比赛义务区间与奖励、追加稽古端到端与手写确定性。
- **还原层（`core/tests/restore.rs`）**：帧 → 局面 round-trip，守卫 T0/T1 重建、`charaId = 0` 容错、越界项丢弃、`charaEffects` 142 病种映射、本地 `storyId` 事件优先覆盖、帧越过自选比赛区间末未达标仍正常推进。
- **诊断 / 搜索 / 冒烟**：
  - `core/tests/diag.rs`：`DiagGuard::suppress()` 静默不改变同种子终局。
  - `core/tests/search.rs`：小预算（`search_n=1`）全流程可复现、全关搜索退化手写档、`fork_for_rollout` 跳过 `event_log`、128 种子搜索根动作与常规训练随机流对齐。
  - `cli/tests/{manual,explain,search}_smoke.rs`：验证非 TTY 面板关键块、候选打分表（≥80 处）与 `[搜索]` 摘要输出；`cardtest` 同参数两次 diff 为空。

### 本地高收益 `bench` 门禁（不进 CI，发版或核心改动后手动跑）

- **快速综合门禁**：`./target/release/bench gate`（默认 64 局手写 CRN 蒸馏正向收益 + 32 局切状态单调性 `qiezhe > xiaoqie > none` + 默认 `Race + D-ARC` 固定根确定性与零 rollout 失败）
- **热路径堆分配红线**：`./target/release/bench allocs --turn 32 --max-per-stage 5.0`
- **D-ARC 死区零偏离与零漂移门禁**：`./target/release/bench luck --games 20 --search-n 256 --assert-darc-deadzone --gate`
- **教诲热链微基准**：`./target/release/bench micro --turn 32`（含 `advice_select_x*`）

## 3. 基线与复跑

- 基线 JSON 位于 [`benchmark/baselines/`](../benchmark/baselines/README.md)（`input` 自持、`expect` 逐项容差、`meta` 不含路径），由 `matsuri-sim::baseline` 做合并标准误与相对容差判定。
- 复跑命令：`cargo run --release --bin bench -- baseline [--name a-normal] [--trainer hand|search|both] [--games N] [--sigma 3.0] [--rel 0.01]`（漂移时非零退出）。
- 数值占位或默认配置变更后须按 [`benchmark/baselines/README.md`](../benchmark/baselines/README.md) 手工重录，并在 [`changelog.md`](changelog.md) 记录影响面。

## 4. 基线快照与档间差

### 4.1 基线快照（2026-12-10 重录）

2026-12-10 重录：涵盖 2026-12-05–07 累积改动（`Race + D-ARC`、T69 连续事件、友人出行估值）以及本次启发式修复（H3/H4/H7b）、769 参教诲宏观排序头（`data/advice_head.toml`）、`[search].advice_full_race = true` 默认启用与 1,009 参 v3 纯栈 MLP 动作残差头（`data/distilled.toml`）。默认卡组不变，1 耐位 `30324`、默认 `pt_favor_rate = 1.931954`：

| 档 | 训练员 | 局数 | 均分 | σ | PT（含 Hint） | 实际 PT（不含 Hint） | 位移 vs 上游补录（2026-12-10） |
|---|---|---:|---:|---:|---:|---:|---|
| `a-normal` | 手写 | 100 | 84402.5 | 2236.8 | 12621.9 | 9783.5 | +953.7 / +230.3 |
| `a-normal` | 搜索 N=8192 | 10 | 86567.8 | 1454.4 | 12954.4 | 10120.5 | +432.4 / +91.7 |
| `b-ideal` | 手写 | 100 | 88429.5 | 1738.6 | 13162.6 | 10381.4 | +505.5 / +326.0 |
| `b-ideal` | 搜索 N=8192 | 10 | 89775.0 | 1160.0 | 13666.4 | 10835.2 | +393.2 / +233.4 |

> 「实际 PT」= `Uma.skill_pt`（终局面板「技能点」），不含 Hint 折算；「PT（含 Hint）」= `total_pt` = `floor(skill_pt + total_hints × 6.5)`，用于评分换算。

### 4.2 MCTS − 手写 的差值（非配对口径）

| 档 | 手写 | 搜索 | 差 | 合并标准误 | 相对 | PT 差 | 实际 PT 差 | 分数 σ |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `a-normal` | 84402.5 | 86567.8 | **+2165.3** | 511.4 | +2.57% | +332.5 | +337.0 | 2237 → 1454 |
| `b-ideal` | 88429.5 | 89775.0 | **+1345.5** | 405.9 | +1.52% | +503.8 | +453.8 | 1739 → 1160 |

- **历史配对参照**：2026-11-08 旧配置（`pt_favor_rate = 1.7271`）曾测得同种子配对差 `+5899.1 ±1126.6`。
- **`pt_favor_rate` 性质**：2026-11-08 扫测（1.0–3.0，N=2048 × 10 局）确认总分对 `favor` 不敏感（极差在 1 SE 噪声内），提高 `favor` 本质是**用面板分换 PT**（1.0 → 3.0 时 PT +590、非 PT 分 −801），当前默认由 GA 定为 `1.931954`。

> 历史决策、机制核对与基线变更流水统一记录于 [`docs/changelog.md`](changelog.md)。
