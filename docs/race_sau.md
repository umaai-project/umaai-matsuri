# RACE+SAU 最终搜索方案

> 决策见 [ADR-0012](adr/已采纳/0012-已采纳-RACE+SAU最终搜索范式.md)；调研报告原件见 [reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx](reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx)。本文件给出路线评估、终端效用、口径、实现落点、验证与后续分期。**状态：阶段 A 已实现（默认层关闭）；5 卡组 16 局冒烟与 5 卡组 × 100 局同种子正式主对照完成（聚合过线配对差 +3.6pp，95% CI +0.4~+6.8pp，单卡组不稳，默认层不切换）；独立种子复核与 B/T_sm 扫描待跑**；生效公式与参数已同步到 [mechanism.md](mechanism.md)。

## 1. 目标与范围

最终状态为 **RACE + SAU**，同时满足三项目标：

- **稳产**：提高高频达标率 `P(R_T >= τ)`，τ 为整局固定的过线评分线，默认取 P90 口径。
- **追高**：过线后仍按分数继续追求更高终局分，不做过线即停的达标策略。
- **低重开**：撕卡重开只作为无药可救时的极低频熔断，不参与搜索目标，也不为早退去早盘豪赌。

RACE 指保留引擎原生 CRN 配对采样淘汰，不加影响函数或额外排序器。SAU（Satisfying-Plus-Upside）是用户 2026-12-15 补充的终端效用定义，调研报告原文中没有它。

## 2. 路线评估：报告模块在新目标下的处置

调研报告给出的 P0–P3 路线按「稳产 P90 + 追高 + 低重开」重新评估后的处置如下。表中的「降维」指只保留对新目标成立的部分，去掉为重尾或高频重启目标服务的机制。

| 原报告模块 | 处置 | 原因 | 落地阶段 |
|---|---|---|---|
| P0 修复 race.rs 与 advice_full_race 错配 | 保留，且实现降维 | 保留 D-ARC 才需要 IF-Paired 影响函数淘汰；改用标量效用 `U(R_T)` 后，直接对 `U(Z_i)` 跑现有 CRN 配对均值 Race 即可无偏生效。需要改的是教诲粗筛的排序键（见 2.1）。 | 阶段 A（首轮） |
| P1 重训纯栈 DistilledPolicy / AdviceHead | 保留核心架构，替换训练目标 | 弃用大 K PKPO（K = 20–100 会损伤 P90 稳定率）；改为直接以 `U(R_T)` 为终端奖励做 RL 微调（或将 PKPO 缩至小 K ∈ [3, 6] 做对照）。 | 阶段 B（SAU 搜索生效、有稳定对照数据后） |
| P1/P2 Risk-Seeking ERM（β > 0） | 降级为过线后局部塑形 | 全局高 β ERM 会为了 P99 拉低 P50/P90 达标率，与低重开目标冲突；仅适合在 `R_T >= τ` 区间用轻微凸函数或小 β 做追高塑形。 | 由 SAU 的 `c_q` 承担，不单独实现 ERM |
| P1/P2 Dinkelbach 联合控制-重启 | 大幅降级，仅保留极低阈值止损 | 真实借种/体力成本使有效 `c_restart` 远高于 12 回合；只应在真正无药可救时（例如 P90 达标概率低于 1%–2%，类似现有 balanced 档）触发早退，绝不能为了早退去早盘自杀式豪赌。 | 阶段 A：p90 档位改为 conservative |
| P2/P3 TIS 预算调度 / Soft-Quantile 浅层树 | 保留（长期储备） | 向教诲、合宿、分身等高杠杆回合倾斜 `search_n` 永远是正收益；在 `U(R_T)` 下浅层树无需静态 CVaR 递归，实现更干净。 | 阶段 C（长期储备） |

### 2.1 三项关键取舍

**IF-Paired 影响函数淘汰不进入最终状态。** 报告用它修复的是「均值检验淘汰右尾候选」的错配，前提是优化目标为 CVaR 这类对分布非线性的泛函。SAU 的目标是 `E[U_τ(R_T)]`，对单条 rollout 只施加标量映射，RACE 现有的 CRN 配对均值差与 Z 检验正是对这个期望的无偏比较。改动只剩两处：rollout 的 `score` 换成 `U_τ(official_score)`；教诲粗筛的排序键换成同一个 `U_τ`。

**D-ARC 不进入最终状态。** D-ARC 的 λ 调度是「顺风加风险」的 P99/BoN 启发式，作用对象是旧评分分布的右尾，与 `E[U_τ]` 不是同一个目标。开启 SAU 时 `[search.darc].enabled` 必须为 `false`，走无 D-ARC 的原生 Race 快路径；无偏重估（`unbiased_eval`）随 D-ARC 一并关闭。

**教诲粗筛不能直接关闭了事。** `advice_full_race = false` 的退路是 `prune`（`crates/matsuri-core/src/search/trainer.rs:825`，按手写分取 Top-32），它同样不是 `U_τ` 口径，在 SAU 下仍会误杀。正确做法是改 `coarse_filter_advice_full` 的排序键：把 `simulate_common` 换成 `simulate_common_extract` 并提取 `MatsuriTerminal::of` 的 `official_score`，按 `U_τ` 排序取 Top-24、保留 `hand_index` 保送，同时记录 Top-48 影子召回的审计日志。`n=16` 的粗筛噪声偏大，扩预算或扩 Top-K 放到召回审计确认不足之后再做。

## 3. 终端效用 `U_τ`

未平滑的原始形式：

```text
x = R_T − τ
U_τ(R_T) = ε · (R_T − R0) + 1{x >= 0} · [ B + x + c_q · x² ]
```

符号与字段：

| 符号 | 配置字段 | 含义 | 建议初值 |
|---|---|---|---|
| `R_T` | 无 | 终局官方评分（`MatsuriTerminal.official_score`，来自 `Uma::calc_score`），不是搜索侧的 `search_score` | — |
| `R0` | 无 | 整局固定参考分，只引入常数项，不改变同一根候选的相对排序 | 建议取 `τ`；实现可省略该常数 |
| `τ` | `target_score` | 整局固定的目标线（官方评分点） | 每卡组标定，必须显式 `> 0` |
| `B` | `pass_bonus` | 过线奖金（等价评分点），越大越偏向先锁线 | 建议 200 |
| `c_q` | `upside_c` | 过线后的凸追高系数（1/分） | 首轮 0，后续再扫 |
| `ε` | `eps` | 阈值以下的保底斜率，避免完全无视阈值下分数 | 0.05 |
| `T_sm` | `smooth_temperature` | 平滑温度（评分点） | 250 |

`B` 的量纲是评分点：过线率每提高 1%，期望效用增加约 `0.01·B`；过线后条件均值每提高 Δ 分，在过线概率 p 下期望效用增加 `p·Δ`。取 p ≈ 0.10 时，1% 过线率等价于过线后条件均值约 `0.1·B` 分，`B = 200` 即等价于约 20 分。`ε = 0.05` 表示阈值下每 1 分只值过线后 1 分的 5%。

平滑形式（实现与文档统一用这一条）：

```text
x = R_T − τ
g(x) = 1 / (1 + exp(−x / T_sm))
h(x) = T_sm · ln(1 + exp(x / T_sm))
U_τ(R_T) = ε · (R_T − R0) + g(x) · [ B + h(x) + c_q · h(x)² ]
```

`g` 是 sigmoid，`h` 是 softplus。`x` 远大于 0 时 `g ≈ 1`、`h ≈ x`，还原成 `ε(R_T − R0) + B + x + c_q x²`；`x` 远小于 0 时 `g ≈ 0`、`h ≈ 0`，只剩 `ε(R_T − R0)`。在 `x = 0` 处 `U_τ` 连续且单调（B ≥ 0 时导数约 `ε + 0.42`），因此平滑只改变 τ 附近的形状，不改变远离阈值处的候选排序。实现用数值稳定的 sigmoid/softplus，避免 `exp(x / T_sm)` 溢出。

**为什么 SAU 能直接接 1-Ply rollout。** 骏大祭只结算终局评分，中间奖励为零，历史积累已经完整编码在当前物理状态里。给定固定 τ，`U_τ(R_T)` 是终局分的确定的标量函数，最大化 `E[U_τ]` 在原始状态空间满足 Bellman 时间一致性，不需要把历史回报增广进状态，也不需要分布 Critic。τ 一旦随回合重新估计，就不再是固定终端效用，`E[U_τ]` 的最优策略会失去时间一致性，因此动态 P90 只能作为对照臂，不能进入 `U_τ`。

## 4. 口径与约束

1. **τ 固定且显式。** `[search.sau].target_score` 是该卡组固定的评分线，来源是该卡组基线分布（例如当前搜索档 N=8192 百局）的 P90 或用户指定的评级线，作为数据写进配置。`enabled = true` 时 `target_score` 必须 `> 0`，`0` 不再解释成「开局 P90 估计」。
2. **两个 `target_score` 不混用。** `[search.sau].target_score` 是搜索用的固定 τ；`[p90].target_score` 仍是运气追蹤的既有语义（`0.0` 表示相对 P90 模式）。两者独立配置。
3. **`R_T` 只用 `official_score`。** 搜索侧 `pt_favor_rate` 强制 `1.0`，`radical_factor_max` 强制 `0.0`；SAU 开启时不允许配置 `pt_favor_rate > 1`（启动校验直接拒绝）。`ai_config.toml` 当前 `radical_factor_max = 0.0`，实现仍要在剧本侧强制并在 SAU 模式下越过 D-ARC 的开关判断（`trainer.rs:42-51` 现在只在 `darc_enabled` 时强制）。
4. **所有搜索面同一效用。** Train / Advice / Fusion / Event 与教诲粗筛的排序都使用同一个 `U_τ`。`run_race_search`（Event、固定根评测）与 `run_action_search_with`（Train / Advice / Fusion）在同一个包装函数里覆写 `score`。
5. **SAU 只支持 `scheme = "race"` 且 `[search.darc].enabled = false`。** 启动校验不满足就报错，不静默忽略，避免两套目标混用。
6. **D-ARC 与熔断分开。** `[search.darc]` 关闭；`[p90]` 保留极低频熔断，采用 `mode = "conservative"`（固定 1% 概率阈值）、`confirm_turns = 2`、`guard_turn = 12`、`quit_on_hard_event = true`、`enabled = true`。`p90.enabled = false` 时硬事件仍按 `quit_on_hard_event` 生效。搜索不感知重启期权，不把重开写进 rollout 或效用。
7. **引擎零侵入。** 只改本剧本仓的配置、效用函数与 rollout 闭包，不改 `umaai_next`。若后续要把终端效用或早退信号通用化，再单独设计引擎钩子。
8. **育成失败不单设罚项。** `career_failed` 的终局仍按 `official_score` 进入 `U_τ`，失败局的评分损失由 `U_τ` 表达。

## 5. 实现落点

### 5.1 配置

`crates/matsuri-core/src/config.rs` 的 `SearchScopeConfig` 新增 `#[serde(default)] pub sau: SauConfig`，对应 `[search.sau]`：

| 字段 | 类型 | 默认 | 含义 |
|---|---|---|---|
| `enabled` | bool | `false` | SAU 开关；关闭时逐位沿用现有 RACE 路径 |
| `target_score` | f64 | `0.0` | 固定 τ，`enabled = true` 时校验 `> 0` |
| `pass_bonus` | f64 | `200.0` | `B` |
| `upside_c` | f64 | `0.0` | `c_q` |
| `eps` | f64 | `0.05` | `ε` |
| `smooth_temperature` | f64 | `250.0` | `T_sm` |

`SauConfig` 用 `#[serde(default, deny_unknown_fields)]`，并加入 `MatsuriConfig::validate`：`enabled` 时检查 `target_score > 0`、`pass_bonus >= 0`、`upside_c >= 0`、`eps >= 0`、`smooth_temperature > 0`、`scheme == Race`、`darc.enabled == false`、`pt_favor_rate` 未超过 1。默认层 `data/matsuri_config.toml` 增加 `[search.sau]` 且 `enabled = false`；D-ARC 默认仍开启。`[p90]` 默认层同步切到 `mode = "conservative"`（`enabled = true`、`target_score = 0.0` 不变）；该项与 SAU 开关独立，不随 `sau.enabled` 联动。

覆盖层按既有整段替换语义生效：[search] 段一旦在覆盖层出现，未写字段回到 `SearchScopeConfig::default()`，所以 SAU 的覆盖层需要写完整 `[search]` 相关配置或在默认层预置好全部字段，避免切档时把 `advice_full_race`、`search_n` 等重置成非预期值。

### 5.2 效用函数

纯函数模块落于 `crates/matsuri-core/src/search/sau.rs`：`SauConfig::utility(&self, official_score: f64) -> f64`，实现第 3 节的平滑公式，附单测覆盖：阈值两侧的极限退化、单调性、`c_q = 0` 与 `c_q > 0`、`official_score = 0`、超大/超小值的数值稳定。

### 5.3 闭包接入

- `run_action_search_with` 与 `run_race_search`（`crates/matsuri-core/src/search/trainer.rs`）的闭包统一调用 `simulate_common_extract(..., MatsuriTerminal::of)`，返回后在 `RolloutOutcome` 上把 `score` 覆写为 `U_τ(terminal.official_score)`。`MatsuriTerminal::of` 已经算好 `official_score`，不改引擎的终端记录结构。
- `MatsuriTrainer::new` 中 `search.radical_factor_max = 0.0` 的强制条件扩为 `darc_enabled || sau_enabled`；`scope.pt_favor_rate` 在 SAU 下取 `Some(1.0)`。
- `coarse_filter_advice_full` 改为 `simulate_common_extract`，按 `U_τ` 排序，常量 `ADVICE_RACE_COARSE_N = 16` 与 `ADVICE_RACE_COARSE_KEEP = 24` 暂不变，保留 `hand_index` 保送。审计时另记按 `U_τ` 排的 Top-48 集合，对照正式 Race 胜出候选是否落在其中。
- `SearchSummary` 的 `candidates[].score` 在 SAU 下变成效用尺度，`baseline` 同口径，并由 `score_is_utility = true` 标记；`expected_score` 与 `baseline_stdev` 保持官方评分口径。展示与记录层不直接读 `score`：`display_score` 在 SAU 下返回候选的 `official_score`，`display_score_baseline` 返回按样本数加权的官方评分均值（无权重样本时回落 `expected_score`），CLI 候选差值、颜色阈值、分辨率与线上记录 JSON 都走这两个入口；候选排序仍按效用 `score`。诊断日志额外打印 `sau[τ=… U=… R=…]`（中选效用均值与官方终局均分），`darc` trace 在 SAU 下为 `None`。

### 5.4 分期

**阶段 A（首轮实现与对照）**：`[search.sau]` 开关、效用函数与单测、闭包与粗筛接入、配置校验、`[p90]` 档位切换、5 卡组同种子对照。正式对照验收通过前不改默认层 `[search.sau]` 开关。

**阶段 B（策略层，验证后）**：以 `U_τ(R_T)` 为终端奖励微调 `DistilledPolicy` / `AdviceHead`（架构与推理延迟不变，产出独立权重文件），小 K ∈ [3, 6] 的 PKPO 仅作对照。`c_q > 0` 的凸追高在本阶段扫描。

**阶段 C（长期储备）**：高杠杆回合的 `search_n` 倾斜（TIS）；`U_τ` 下的浅层树（机会节点精确 ERM/超阈值回传、决策节点 Power-Mean 回传并合并等价 afterstate）。不排期。

**不进入实现**：IF-Paired 影响函数淘汰、大 K PKPO、全局 β-ERM、Dinkelbach 联合控制-重启、高频 p90 早退、Wave 4B/4C 按原设计。

## 6. 验证

### 6.1 冒烟

- `enabled = false` 时与现行 RACE 路径逐位一致：对拍 `score`、`chosen`、`ordered`、`samples`、`next_rng`，覆盖 T32 Train / T2 Advice / T0 Event 固定根。
- `enabled = true` 时在同样固定根跑小预算，确认 `score = U_τ(official_score)`、D-ARC 未生效（trace 为空、`radical_factor = 0`）、教诲粗筛按 `U_τ` 排序、日志里的 `R_T` / τ / `U_τ` 可复算。

### 6.2 正式对照

- 卡组：至少覆盖 `default` / `stamina` / `wisdom` / `wisdom_shadow` / `stamina_shadow` 五档（含零泄漏盲测档）。
- 预算与种子：同种子 CRN；先 16 局冒烟、正式 100 局/卡组；主对照 `N = 8192`；`c_q = 0`、`B = 200`、`T_sm = 250` 起跑，τ 每卡组固定。改 `advice_full_race` 结构或预算另立口径，不与主对照混算。
- 主指标：`P(R_T >= τ)` 的同种子配对差。辅指标：过线后条件均值 `E[R_T | R_T >= τ]`、P50/P90/P95/P99、均值、每局 rollout 数、墙钟，以及低重开约束下的重开率与「每 1 万消耗回合达标局数」。
- 判据：主指标配对差 95% CI 不跨零；盲测卡组同向；另留独立种子块复核。盲测卡组不参与参数选择。
- 参数扫描：先扫 `B`（建议以 200 为基准取 0.5× / 1× / 2× 粗网格）与 `T_sm`（200 / 250 / 300）；`c_q > 0` 留到阶段 B。

### 6.3 阶段 A 冒烟结果（2026-12-16）

条件：5 卡组 × 16 局（`seed 30000000..30000015`），`N = 8192`，`B = 200`、`c_q = 0`、`eps = 0.05`、`T_sm = 250`；SAU 臂 `[search.darc] enabled = false`、`[search.sau] enabled = true`，基线臂为现行 RACE + D-ARC；两臂同种子 CRN。τ 取 16 局基线评分分布的线性插值 P90，仅作冒烟标定。数据归档于 `benchmark/_local/race_sau_stage_a/`。

| 卡组 | τ | 过线局（/16）基线→SAU | 配对差（95% CI） | 过线后条件均值 | 均值 | 决策 rollout/局 | 墙钟 ms/局 |
|---|---|---|---|---|---|---|---|
| default | 88515.0 | 2→2 | 0.000 [−0.275, +0.275] | 88928.5→89033.0 | 86751.8→86810.9 | 1077406→1189662（+10.4%） | 12945→13953 |
| stamina_build | 88343.5 | 2→3 | +0.0625 [−0.173, +0.298] | 88713.0→89046.0 | 86460.0→87195.0 | 1061549→1199349（+13.0%） | 12890→13488 |
| stamina_shadow | 86353.0 | 2→4 | +0.125 [−0.057, +0.307] | 87070.0→86793.3 | 83810.8→84056.8 | 1115151→1140190（+2.2%） | 13519→13149 |
| wisdom_build | 88136.5 | 2→3 | +0.0625 [−0.173, +0.298] | 88648.5→88364.7 | 86725.4→86513.6 | 1260149→1358773（+7.8%） | 14510→15792 |
| wisdom_shadow | 87233.5 | 2→4 | +0.125 [−0.141, +0.391] | 87307.0→87904.5 | 85598.7→85620.7 | 1270291→1308913（+3.0%） | 14761→15054 |

| 卡组 | P50 基线→SAU | P90 基线→SAU | P95 基线→SAU | P99 基线→SAU |
|---|---|---|---|---|
| default | 86966.0→87004.5 | 88515.0→88373.0 | 88815.2→88797.5 | 89087.1→89362.7 |
| stamina_build | 86758.0→87378.5 | 88343.5→88595.5 | 88561.0→89108.5 | 88925.8→89779.3 |
| stamina_shadow | 83675.0→83885.5 | 86353.0→86777.0 | 86859.0→87130.8 | 87365.4→87223.8 |
| wisdom_build | 86783.0→86399.5 | 88136.5→88328.0 | 88522.2→88423.0 | 88825.2→88435.0 |
| wisdom_shadow | 86706.5→85912.5 | 87233.5→87447.0 | 87280.5→88000.0 | 87344.1→89176.0 |

- 主指标汇总：80 对局配对差 +7.5 个百分点（se 5.0pp，95% CI −2.4~+17.4pp），跨零；5 个卡组中 4 个过线局数 +1~+2，default 持平。
- 分布与代价：均值 4 升 1 降（+59/+735/+246/−211/+22），过线后条件均值 3 升 2 降（+105/+333/−277/−284/+598），P99 4 升 1 降；决策 rollout +2.2%~+13.0%，墙钟 −2.7%~+8.8%；5 卡组均无重开，回合数均 77。
- 结论：16 局冒烟只验证接入可用与量级合理，不足以判定方向。正式 100 局/卡组、100 局基线重标 τ、独立种子块复核与 B/T_sm 扫描尚未执行；默认层维持 `[search.sau] enabled = false` 与 `[p90] mode = "conservative"`。

### 6.4 阶段 A 正式主对照结果（2026-12-16）

条件：5 卡组 × 100 局（`seed 30000000..30000099`），`N = 8192`，`B = 200`、`c_q = 0`、`eps = 0.05`、`T_sm = 250`；SAU 臂 `[search.darc] enabled = false`、`[search.sau] enabled = true`，基线臂为现行 RACE + D-ARC；两臂同种子 CRN。τ 取各卡组 100 局基线评分分布的线性插值 P90。数据归档于 `benchmark/_local/race_sau_formal/`（`analysis_formal.json`、`tau.json`、`formal_baseline_*.txt`、`formal_sau_*.txt`）。

| 卡组 | τ | 过线局（/100）基线→SAU | 配对差（95% CI） | 过线后条件均值 | 均值 | 决策 rollout/局 | 墙钟 ms/局 |
|---|---|---|---|---|---|---|---|
| default | 88331.5 | 10→11 | +1.0pp [−5.6, +7.6] | 88916.6→88903.9 | 86751.2→86927.4 | 1069595→1221458（+14.2%） | 13013→13978（+7.4%） |
| stamina_build | 88527.5 | 10→9 | −1.0pp [−7.0, +5.0] | 89038.8→89285.9 | 86626.8→86887.3 | 1087582→1209524（+11.2%） | 12576→13896（+10.5%） |
| stamina_shadow | 86172.6 | 10→16 | +6.0pp [−0.8, +12.8] | 87260.8→86964.9 | 83990.4→84140.8 | 1088565→1222311（+12.3%） | 12382→14329（+15.7%） |
| wisdom_build | 87979.6 | 10→19 | +9.0pp [+0.5, +17.5] | 88982.0→88613.5 | 86407.3→86427.0 | 1243815→1381682（+11.1%） | 14531→16203（+11.5%） |
| wisdom_shadow | 87245.0 | 10→13 | +3.0pp [−4.7, +10.7] | 88085.0→87869.9 | 85396.3→85426.1 | 1239558→1333064（+7.5%） | 14365→15926（+10.9%） |

| 卡组 | P50 基线→SAU | P90 基线→SAU | P95 基线→SAU | P99 基线→SAU |
|---|---|---|---|---|
| default | 86914.0→86919.5 | 88331.5→88348.2 | 88702.1→88956.4 | 89171.5→89489.4 |
| stamina_build | 87072.0→87049.5 | 88527.5→88505.9 | 88791.1→88842.6 | 89505.4→90038.1 |
| stamina_shadow | 84044.5→84063.5 | 86172.6→86496.0 | 87040.8→87145.4 | 88187.0→87825.7 |
| wisdom_build | 86730.5→86618.0 | 87979.6→88345.0 | 88613.1→88814.4 | 90759.8→89472.7 |
| wisdom_shadow | 85658.0→85659.0 | 87245.0→87375.9 | 87455.5→87602.7 | 89454.4→89473.4 |

- 主指标汇总：500 对局过线 50→68（10.0%→13.6%），配对差 +3.6pp（se 1.6pp，95% CI +0.4~+6.8pp），不跨零。单卡组仅 wisdom_build 的 CI 不跨零（+9.0pp，[+0.5,+17.5]）；stamina_build −1.0pp，default +1.0pp、stamina_shadow +6.0pp、wisdom_shadow +3.0pp 的 CI 均跨零。两个 shadow 盲测档方向均为正。
- 分布与代价：均值 5 档全升（+176/+260/+150/+20/+30），配对均值合计 +127.3（95% CI +6.9~+247.7）；过线后条件均值 1 升 4 降（仅 `stamina_build` +247.1；按过线局加权聚合 88456.6→88219.4，−237.2）；决策 rollout +7.5%~+14.2%（平均 1145823→1273608，+11.2%），墙钟 +7.4%~+15.7%；500 局均无重开，回合数均 77。
- 结论：主指标聚合 CI 不跨零且盲测两档同向，但幅度小、单卡组不稳定（1 档反向、仅 1 档显著），独立种子块复核与参数扫描尚未做，默认层继续 `[search.sau] enabled = false`、`[p90] mode = "conservative"`；下一步做独立种子块复核与 `B` / `T_sm` / `eps` 粗扫（非盲测档扫描、盲测档 100 局确认）。完整发现与调参建议见 [阶段 A 正式对照报告](../benchmark/_local/race_sau_formal/RACE+SAU阶段A正式对照与调参建议.md)。

### 6.5 观察项

- 预期 `P(R_T >= τ)` 与过线后条件均值同向，P50/P99 与均值可能因目标改变而分化；不用 P99 单独否决 `P(R_T >= τ)`。
- `B` 过大时策略只看是否过线，追高不足；`c_q` 过大时过线后偏赌。两者都在对照中看 P95/P99 与过线后条件均值。
- 记录 D-ARC 关闭后的尾部变化，避免把「P99 下降」误读成实现回归。
- 阈值附近（`R_T` 在 τ ± `T_sm` 内）的效用平滑会改变个别候选排序，需检查是否引入非预期的风险偏好。
- 重开只应由硬事件或 `[p90]` 的 1% 阈值触发；对照中若重开率明显高于基线，先排查 `[p90]` 档位与 `target_score` 混用。

## 7. 未决项与默认建议

| 事项 | 默认建议 | 状态 |
|---|---|---|
| 各卡组 τ 数值 | 取该卡组基线分布 P90，写进配置 | 5 卡组已用 100 局基线重标（见 §6.4）；独立种子复核待跑 |
| `B` / `T_sm` 默认值 | `B = 200`、`T_sm = 250` | 保留初值；正式粗扫待跑（非盲测档扫描、盲测档确认） |
| p90 熔断档 | `mode = "conservative"`（1% 概率），`quit_on_hard_event = true` | 默认层已切 conservative；正式对照 500 局无重开 |
| τ 动态 P90 对照 | 只作对照臂，不进入 `U_τ` | 已定 |
| `c_q > 0` 的过线后凸追高 | 阶段 B 扫描 | 后续 |
| 双档 τ（P90 + 下一评级线） | 首轮不做 | 后续 |
| 策略微教育权重文件与训练脚本 | 阶段 B，架构不变 | 后续 |

## 8. 参考

- [ADR-0012](adr/已采纳/0012-已采纳-RACE+SAU最终搜索范式.md)
- [阶段 A 正式对照报告](../benchmark/_local/race_sau_formal/RACE+SAU阶段A正式对照与调参建议.md)
- [调研报告原件](reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx)（基准：matsuri `231228fd`、umaai_next `cb8eeacc`，截至 2026-12-14）
- [ADR-0008](adr/已采纳/0008-已采纳-FlatSearch搜索范式与无叶估基策.md)、[ADR-0004](adr/已采纳/0004-已采纳-引擎零侵入与跨仓边界.md)
- [darc.md](darc.md)、[todo.md](todo.md)、[changelog.md](changelog.md)
