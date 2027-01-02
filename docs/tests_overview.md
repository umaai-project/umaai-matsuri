# 测试一览（骏大祭 / matsuri）

> **前期验证以对话核对为主**：机制以 [`mechanism.md`](mechanism.md) 与 [`stubs.md`](stubs.md) 为准，不用测试代替机制确认。
> **环境与基准约定**：测试路径统一经 `matsuri_core::testing` 取仓根；**测试基准马娘 = 105902（目白多伯）**，106301 / 106302 仅作「铁心」专项验证（不作普适基线）。
> **CI 门禁**：`cargo fmt`（仓内 6 crate `--check`）、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --release` 与 `deslop-please --allow .deslop-please.allow`（当前 `continue-on-error: true`；详见 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)）。
> **Python 工具链单测**：`python -m unittest scripts/test_verify_tools.py scripts/test_peak_rollout.py scripts/test_peak_advice.py` 与 `python scripts/analyze_apex_ref.py --self-test`（覆盖验证合并、蒸馏拟合、P1-a/P1-b 冲顶训练与统计分析工具，离线可跑）。

## 1. 分 crate 测试布局

> **2026-12-24 单测清理**：workspace 用例 409 → 211 条（删 199 条；`single_candidate_skips_search` 的两行早退断言迁为 `core/src/search/trainer.rs` 内联 1 条）。49 条有失败记录的测试全部保留。逐条删减与理由留档于工作区 review/umaai-matsuri_单测减半规划_2026-12-24.md。

| crate | 测试位置 | 定位与职责 |
|---|---|---|
| `matsuri-core`（179） | 内联单测（含 `search/tests.rs` / `search/tests_extra.rs`、`value/tests.rs`、`search/trainer.rs` 单候选早退 1 条）+ `tests/{data,mechanics,diag,search,restore}.rs` | L1 单元、L2 仓内资产/配置、机制集成、诊断静默、搜索与还原层守门 |
| `matsuri-sim`（4） | `src/baseline.rs` 内联单测 | 判通过、判漂移、空样本拒绝、仓内基线 JSON 自检（合并标准误 × 相对容差） |
| `matsuri-cli`（6） | 内联 3 条（`online.rs` 运气行、`panel.rs` 显示压缩、`ai_trace.rs` trace 落盘）+ `tests/{manual,explain,search}_smoke.rs` 各 1 条 | 呈现代表 + 手动/解释/搜索三档冒烟；`src/main.rs` 无内联单测 |
| `matsuri-ai`（18） | 内联单测 | 帧解析（信封 / storyId / digest）、终局帧门禁、按帧卡组选档、路由边界、在线会话 luck/p90 与 last_train/friend 归属、动作归属与 regret 口径 |
| `matsuri-tools`（11） | `src/stat.rs`（4）+ `src/bin/bench/rl_advice_sample.rs`（1）+ `src/review/report.rs`（1）+ `tests/distilled_policy.rs`（5） | 统计口径、采样/打分对齐、ai luck schema 2/3 读取、蒸馏策略自动载入与互斥校验 |
| `matsuri-launcher`（0） | 无单测；`src/{program,startup,update}.rs` 为 106 字节薄桩 | 旧文档列出的频道白名单 / 启动自检 / 回滚内联单测已不在工作树；仅 `main.rs` 为入口 |

## 2. 核心守门职责（索引到文件）

具体用例以源码为准，以下只列各测试文件当前守住的契约与边界。

- **内联单测**：
  - `core/src/{data,config,deck_config}.rs`：顶层未知字段 / 训练表行宽 / 演目效果回归拒绝（data 3 条）；覆盖层字段级合并（pre/search、嵌套 `[search.apex]` 与 `[p90]`）、只允许五个全局段（`[decks.*]` 与未知顶层段拒绝）、覆盖层未知键拒绝、`pt_favor_rate` 覆盖与拒绝、D-ARC 权重同目录自动载入、搜索方案默认与覆盖（config 6 条）；`[decks.*]` 深合并继承与 `variant` 显式约束（deck_config 2 条）。
  - `core/src/game/{roster,stage,advice,distribute,train,event,settle,mod,view,traits,festa,restore}.rs`：担当 link 钉位；五阶段链、教诲窗口时机、合宿顺延（比赛 / 强制休息占用）与强制休息表（1093 T41、1115 T66，否定误记项）；教诲 120 排列与 apply、801 约束与候选去重、融合效果语义、参与人数聚合、融合窗口三条（预设一致 / 幂等 / 实机顶替）；社交人头唯一、吾妻补稽古位、排练位五类卡灵感、同板 burn CRN 对拍；预览不串味与预览=实结算、上层稽古 flat 与演目 Lv 效果、URA 训练、训练等级计数、不屈阈值、变胖零速、幸运体质挡训练失败病、灵感次数随羁绊现算、多次灵感逐次钳位；合宿随机事件抑制、友人解锁两选项与疲劳回复、追加稽古全效果、追加訓練清变胖；発表会大成功 / 本番 / 终了奖励分档、教诲窗口融合落地；合宿并列起算、适性过滤、発表会 buff 行选择、自选赛期限（未达标终止 / 达标结算）、满级攒槽与排练、事件去重；View 镜像与只读幂等；继承折扣容量与 `pt_favor` 搜索分；`classify_person` 编号空间兜底；协议 DTO 解析与判空。
  - `core/src/{search,trainer,value,skill_eval}.rs` 与 `search/`：`MatsuriTerminal::official_score` 与纯 `skill_pt`、SH 两段与淘汰手写候选的 LuckTracker 可解析、D-ARC 开关/零滞后/外部 luck、APEX `paired_se` 与官方尺度不变式、15 条曾失败 SH/SAU/D-ARC-coarse 回归；`apex.rs` 参考分平移不变；`sau.rs` 凸收益（曾失败）；`search/trainer.rs` 单候选早退。`trainer.rs`：零失败率放行低体休息、v3 特征安全且对齐 `score_actions`、友人出行 T72 截止线、rollout 蒸馏头 / 教诲头教师隔离。`value/tests.rs`：flags 价值符号、切者/小切状态转移估值、801 硬约束、边际饱和、溢出 tilt。`skill_eval.rs`：`pt_favor_rate` 不放大溢出斜率、先验去重 / 回退 / 在线终局解析。`heads/`：MLP 头 TOML roundtrip 与三阶段前向、蒸馏头 roundtrip/clamp/校验。
  - `ai/src/{actual_action,frame,online,session,output,final_score}.rs`：动作归属精确账本（Race / 友人出行 / 保健室 / 稽古 / 训练）与 post-constraint 槽位 / 融合 base id、玩家偏离 regret 口径（不二次扣减）；帧信封真机解析、storyId 无 story 容错、情景门禁、内容寻址摘要、拒其他剧本；commandId 官方映射与事件帧无数据跳过；按帧卡组选档、三面决策种子隔离、缺卡提示、luck/p90 回滚与强制回合桥接、权威 luck 注入 D-ARC、last_train 归属、friend `Away` 保持；摘要投影只平移期望分；终局帧门禁。
  - `cli/src/{online,panel,ai_trace}.rs`：运气行 P90 三态与中段渲染、五维 >1200 显示压缩、trace 落盘 schema 3 与 `regret_total`（曾失败）。
  - `sim/src/baseline.rs`（4）：判定通过 / 漂移 / 空样本拒绝 / 仓内基线 JSON 自检。
  - `tools/src/stat.rs`（4）：命中判定三态与边界、配对差跳过缺样本并按 `变动臂 − 对照臂` 计、不足两对不下结论、分位线性插值；`tools/src/review/{eval,whatif}.rs` 仍无单测，靠真机局包手验。
- **L2 数据层（`core/tests/data.rs`，17 条全留）**：直接加载仓内 `data/` 资产与配置，在 `mdb` 重导出或配置异常时早期拦截。
- **机制集成（`core/tests/mechanics.rs`，32 条）**：78 回合主路径、参考卡组人头与担当、编成门禁与警告、动作集分叉、目标赛 / 铁心 / 自选赛奖励、强制休息不比赛、训练失败零收益、休息 / 出行、稽古升级清槽、事件链（S5/S6）、继承 / 小切 / 切者 / 心情盾等；`camp_forced_rest_extends` 与 `keis_miracle_t41_forced_rest` 两条在 2026-12-24 清理中删除，分别由 `stage.rs` 的 `camp_rest_version_only_in_original_window`、`forced_rest_turns_registered` 内联用例接替。
- **还原层（`core/tests/restore.rs`，22 条全留）**：帧 → 局面 round-trip，守卫 T0/T1 重建、`charaId = 0` 容错、越界项丢弃、`charaEffects` 病种与切者/小切兜底映射、本地 `storyId` 事件优先覆盖、好友解锁态兜底、卡组/顺序/类型异常拒绝等。
- **诊断 / 搜索 / 冒烟**：
  - `core/tests/diag.rs`（1）：`DiagGuard::suppress()` 静默不改变同种子终局。
  - `core/tests/search.rs`（4）：小预算（`search_n=1`）全流程可复现、全关搜索退化手写、`fork_for_rollout` 跳过 `event_log`、128 种子根动作与常规训练随机流对齐；`single_candidate_skips_search` 于 2026-12-24 删除，早退断言迁入 `core/src/search/trainer.rs::tests::single_candidate_returns_only_action`。
  - `cli/tests/{manual,explain,search}_smoke.rs`（各 1）：非 TTY 面板关键块、候选打分表（≥80 处）与 `[搜索]` 摘要输出；手动/搜索冒烟曾失败回归。
  - `tools/tests/distilled_policy.rs`（5）：同目录 `distilled_{darc,apex}.toml` 按搜索方案自动载入与显式加载同分、零权重退化手写（曾失败）、参数互斥、外部配置回退仓内权重。

### 本地高收益 `bench` 门禁（不进 CI，发版或核心改动后手动跑）

- **快速综合门禁**：`./target/release/bench gate`（默认 64 局手写 CRN 蒸馏正向收益 + 32 局切状态单调性 `qiezhe > xiaoqie > none` + 默认 `Race + APEX` 固定根确定性与零 rollout 失败）
- **热路径堆分配红线**：`./target/release/bench allocs --turn 32 --max-per-stage 5.0`
- **零漂移与 D-ARC 死区门禁**：`./target/release/bench luck --games 20 --search-n 2048 --gate`（默认 APEX 零漂移校验）；`./target/release/bench luck --darc --games 20 --search-n 2048 --assert-darc-deadzone --gate`（D-ARC 零漂移与同口径 `trace.z_luck` 死区零偏离校验）
- **教诲热链微基准**：`./target/release/bench micro --turn 32`（含 `advice_select_x*`）

## 3. 基线与复跑

- 基线 JSON 位于 [`benchmark/baselines/`](../benchmark/baselines/README.md)（`input` 自持、`expect` 逐项容差、`meta` 不含路径），由 `matsuri-sim::baseline` 做合并标准误与相对容差判定。
- 复跑命令：`cargo run --release --bin bench -- baseline [--name a-normal] [--trainer hand|search|both] [--games N] [--sigma 3.0] [--rel 0.01]`（漂移时非零退出）。
- 数值占位或默认配置变更后须按 [`benchmark/baselines/README.md`](../benchmark/baselines/README.md) 手工重录，并在 [`changelog.md`](changelog.md) 记录影响面。

## 4. 基线快照与档间差

### 4.1 基线快照（2026-12-30 重录）

2026-12-30 重录：采用终局两段凹技能分口径（`[score.skill_eval]` + `data/cardSkillPool.json`）、搜索层 `pt_favor_rate = 1.0`、全链路 `pt_mean` 统一为纯 `uma.skill_pt`、默认搜索 **`Race + APEX`**（`[search.apex] enabled = true`），叠合动态干劲估值、动态非智训练失败预期惩罚、解除守门 ④/⑤、两轮 `N=2048` ExIt + PKPO（`K=6/K=8`）重训双模式四头及 12-23 起累积机制修正：

| 档 | 训练员 | 局数 | 均分 | σ | 纯技能 PT (`skill_pt`) | 位移 vs 2026-12-22 基线 |
|---|---|---:|---:|---:|---:|---|
| `a-normal` | 手写 | 100 | 84017.9 | 2449.0 | 9887.5 | -34.1 / PT +18.3 |
| `a-normal` | 搜索 N=8192 | 10 | 85618.2 | 1142.0 | 10013.0 | -10.9 / PT +11.9 |
| `b-ideal` | 手写 | 100 | 87757.4 | 1460.4 | 10382.2 | -209.7 / PT -34.9 |
| `b-ideal` | 搜索 N=8192 | 10 | 89151.8 | 1194.6 | 10804.6 | +107.0 / PT +27.8 |

> 自 2026-12-18 起 `pt_mean` 已统一为纯 `Uma.skill_pt`（终局面板「技能点」，不含 Hint 折算），不再使用旧 `total_pt` 线性换算口径。

### 4.2 MCTS − 手写 的差值（非配对口径）

| 档 | 手写 | 搜索 | 差 | 合并标准误 | 相对 | 纯 PT 差 | 分数 σ |
|---|---:|---:|---:|---:|---:|---:|---|
| `a-normal` | 84017.9 | 85618.2 | **+1600.3** | 436.3 | +1.90% | +125.5 | 2449 → 1142 |
| `b-ideal` | 87757.4 | 89151.8 | **+1394.4** | 405.0 | +1.59% | +422.4 | 1460 → 1195 |

- **历史配对参照**：2026-11-08 旧配置（`pt_favor_rate = 1.7271`）曾测得同种子配对差 `+5899.1 ±1126.6`。
- **`pt_favor_rate` 性质**：2026-11-08 扫测（1.0–3.0，N=2048 × 10 局）确认总分对 `favor` 不敏感（极差在 1 SE 噪声内），提高 `favor` 本质是**用面板分换 PT**（1.0 → 3.0 时 PT +590、非 PT 分 −801），当前默认由 GA 定为 `1.931954`。

> 历史决策、机制核对与基线变更流水统一记录于 [`docs/changelog.md`](changelog.md)。
