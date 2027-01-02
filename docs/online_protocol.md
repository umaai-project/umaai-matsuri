# 在线帧协议与还原契约（`matsuri` / `scenarioId = 15`）

> 本文档记录小黑板（`SendGameStatusPlugin`，仓内无 C# 源码）与 `matsuri-ai` 之间的跨进程外部协议边界与特殊约定。
> 无状态还原、同内容幂等与容错原则见 [`adr/已采纳/0006-已采纳-在线无状态帧还原与协议容错契约.md`](adr/已采纳/0006-已采纳-在线无状态帧还原与协议容错契约.md)。
> Rust 解析结构见 [`crates/matsuri-core/src/game/festa.rs`](../crates/matsuri-core/src/game/festa.rs)（`FestaState` / `FestaAct`）、[`crates/matsuri-ai/src/frame.rs`](../crates/matsuri-ai/src/frame.rs) 与 [`umaai_next/crates/umaai/src/protocol/base.rs`](../umaai_next/crates/umaai/src/protocol/base.rs)。

---

## 1. 顶层信封与插件写出时机

- **顶层结构**：`{ "festa": { ... }, "baseGame": { ... } }`，其中 `baseGame.scenarioId = 15`；`baseGame` 混用 camelCase 与 snake_case，反序列化须按原名映射且**不加 `deny_unknown_fields`**。
- **写出端点**：精确端点 `load` / `start` / `exec_command` 及 8 个正则端点（`attach_advice|check_event|check_point|continue|festa_live|gain_skills|race_entry|race_out`）。
- **静默跳过**：`change_short_cut` / `finish_claw_crane` 不写；`islegal == false`（仅插件侧门禁）、`festa == null` 或单选项/待选中间态不写。
- **同回合多帧**：同回合可能写出多帧（`_2` / `_3` 后缀）。

---

## 2. 跨端协议特殊约定与约束

| 项目 | 协议约定 / 约束 |
|---|---|
| **`ReviseOver1200` 折半** | **`baseGame.training`（`lower + upper`）为表示值（≥1200 及跨 1200 部分已折半）**；`baseGame.fiveStatus` / `fiveStatusLimit` **未折半** |
| **`baseGame.turn` / `raceHistory`** | `turn` 为 **0 基**（0–77）；`raceHistory` 为已比赛回合列表（**含自选赛、含输赢**） |
| **`isAfterTraining` 粘连** | 真机存在状态粘连，不可单独判阶段，亦不可用于教诲搜索根阶段 |
| **`festa.persons[].targetId`** | 不可用 `targetId - 1` 算卡位（开新局友人占 1，中途加载友人不进表）；T0/T1 会下发 `origin == "guest"` 且 `targetId < 1000`（`101–115`）的占位项 |
| **`trainLevelTotal == 0`** | `0` 表示本帧无有效训练等级（合宿 `command` 帧及 `load` / `event` / `special` 帧整组为 0）；跨帧经 `TrainLevelCarry` 沿用纯加成 `train_level_bonus` 并叠加新结算発表会大成功 `training_level_up` 增量，避免点击跨 4 档吃掉旧加成及 T23 / T47 教诲帧少算 `+1` 级 |
| **`charaEffects` 病种序** | `1–6` 按日文文本库分类 142 顺序（`1 熬夜 / 2 懒惰 / 3 皮肤 / 4 变胖 / 5 偏头痛 / 6 不擅长`），勿按 `Ill` 位序推 |
| **`properGround` / `properDistance`** | 马娘适性原值 `1–8 = G/F/E/D/C/B/A/S`（G 最低）；顺序 `[草, 泥]` 与 `[短, 英里, 中, 长]`。旧插件不给该字段 → 还原保持 `[sim].race_grades`，不按适性过滤；给了则每帧重算比赛表（继承可能提升适性） |
| **指令 ID 非顺序映射** | 训练指令为 `101 速 / 105 耐 / 102 力 / 103 根 / 106 智`；稽古 `5101–5105`、転成 `601–605` 均为顺序 |
| **跨端表滞后降级** | 插件卡表滞后时 `persons[i].charaId == 0`；事件表未收录时仅发 `storyId` 而不发 `story` |
| **`baseGame.skillHints`** | 键为 **`skill_id`**（非 `group_id`），值为实测灵感等级（`i32`）；与 `SendGameStatusPlugin::BuildSkillHints` 同口径（白技展开同 `group_id` 上位白技、金技仅留自身、过滤负/零费技）。反序列化时仅保留可解析为 `u32 > 0` 的正整数键；旧插件缺该字段或为空对象时优雅退化为 `None`（回落离线卡组先验），非空时经 `RestoreInput.skill_hints` 构造 `OnlineSkillSnapshot`（见 [hint_formula.md](hint_formula.md) §1.2） |
| **`baseGame.lastAction`** | 最近一次已执行的玩家动作摘要（`turn` / `endpoint` / `commandType` / `commandId`）；同回合 `exec_command` + `commandType == 1` 且命中训练/稽古位 `0–4` 时还原为 `RestoreInput.last_train`（供 `ExtraStatus::LastTrain` 结算），同时供 `actual_action` 优先精确回推玩家实际动作（`commandType == 1/7` 直接命中、`3` 限定休息/出行），旧插件缺字段或跨回合安全降级 |
| **真机静态常量** | `maxActLevel` 恒 10、`needGauge` 恒 5、`lockedTrainingId` 恒 `-1`；`assistSupportLeft`（状态 47）仅表示有无，剩余次数由事件/消耗口径推算 |

---

## 3. 还原、路由与选档边界

- **缺段门禁与单点容错**：缺 `festa` 段直接拒绝为非骏大祭帧；未知与零值严格区分；越界或无法映射项单点丢弃并记 `diag!`，不整帧失败（实现见 `crates/matsuri-core/src/game/restore.rs`）。
- **路由与阶段定档**（实现见 `crates/matsuri-ai/src/{online.rs,session.rs}`）：
  - `stale_snapshot` 仅拦截「`training` 预览非零且 `personDistribution` 全 `-1`」的矛盾快照。
  - `source == "special"` 仅当 `playing_state == 51` 且命中 `plan.advice_window` 时走 `Route::Advice(window)`，其余跳过；`source == "event"` 若本地事件表查不到 `storyId` 则直接跳过、**绝不回落训练**。
  - 入口阶段：有决策面（人头落位或预览非零）或 `!isAfterTraining` 落 `Train`，否则落 `AfterTrain`。
- **在线选档**：按帧内 `baseGame.cardId` 构成自动匹配 `data/matsuri_config.toml` 的 `[decks.*]`，构成变化时重建训练员。
- **决策流**：按 `(master, 回合, 决策面[, 事件 id / 教诲窗口])` 派生（`matsuri_ai::online::decision_seed`），同回合的事件 / 训练 / 教诲各用各的流；同帧重放逐位一致，`review eval` 复用同一入口。

---

## 4. `--verify-training` 与 G13 铁律

- **G13 铁律**：`baseGame.training` **仅用于 `--verify-training` 离线/在线验算**，严禁参与 `restore`、rollout 决策及在线实际动作反推（`actual_action.rs` 仅比对 `MatsuriGame` 账本/教诲槽差分）。
- **验算口径**：合宿期 `training` 仍带普通训练占位假值且跨 1200 轴已按 `ReviseOver1200` 折半，比对前须结合未折半的 `fiveStatus` 经 `restore_displayed_gain` 还原；事件/结算帧全 0 预览跳过比对。

---

## 5. 在线输出协议（`--json` `scenario_extra` 与 `ai-decision.json` schema 3）

- **JSON `scenario_extra`**（`crates/matsuri-ai/src/output.rs`）：保留 `expected_score` / `expected_stdev` / `expected_rank`，并在启用零漂移追踪时追加：
  - `pure_luck_total` / `pure_luck_delta`：累计与本步零漂移运气（官方评分口径）；
  - `skill_gain_total`：累计策略相对手写基线的 CRN 配对确定性等价操作净分（$\Delta\text{CE}_T$，合并官方均分差与右尾上限溢价；不可逆模式回落官方均分差）；
  - `regret_total`：以 AI 实际推荐项（`chosen`）为 0 偏离锚点的累计玩家偏离扣分（非负，官方评分口径）；
  - `luck_z`：已实现运气标准化 Z 值（审计保留）；
  - `luck_rank_pct`：含遗憾扣减的当前净局势排位百分位 $\Phi((L_{\text{pure}} - R_{\text{regret}}) / \sqrt{V_{\text{elapsed}}}) \in [0, 1]$（终端大于均值展示为 `前 X%`、小于均值展示为 `后 X%`）；
  - `p90_prob` / `p90_z`：P90 / 目标分可达概率与标准化差距（审计保留，绝对目标分模式仍据此判定）；
  - `quit_threshold`：本回合生效的早退红线（相对模式为排位红线 `0.0..=0.5`，绝对模式为达标率红线；保护期 / 关闭 / 相对中途介入为 `null`）；
  - `quit_status`：三态字符串（`"ok"` / `"warn"` / `"quit"`）。
- **`game{id}_ai-decision.json`（`schema: 3`）**（`crates/matsuri-cli/src/ai_trace.rs`）：`luck[]` 每项记录 `turn`、`total` / `delta`（与旧 schema 2 兼容）及 `pure_luck_total`、`pure_luck_delta`、`skill_gain_total`、`regret_total`（回落旧路径时为 `null`）、`p90_prob`、`luck_rank_pct`；`review report`（`crates/matsuri-tools/src/review/report.rs`）向下兼容读取 schema 2 与 schema 3。
