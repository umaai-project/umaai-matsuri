# D-ARC 阶段 1：1-ply 分布排序器与零滞后门控

> 本文档记录 Wave 3 修净版 **D-ARC 阶段 1**（Distribution-Aware Risk Control）的数学定义、零滞后 `LuckTracker` 同步机制、作用面、可观测性与 1-ply 能力边界。
> 排序与 λ 调度在引擎 [`umaai_next/crates/umasim/src/search/objective/risk.rs`](../umaai_next/crates/umasim/src/search/objective/risk.rs)（纯计算深模块）；剧本侧只留配置与诊断 [`crates/matsuri-core/src/risk_config.rs`](../crates/matsuri-core/src/risk_config.rs)、调度 [`crates/matsuri-core/src/search/trainer.rs`](../crates/matsuri-core/src/search/trainer.rs) 与在线接入 [`crates/matsuri-ai/src/session.rs`](../crates/matsuri-ai/src/session.rs)；配置入口为 [`data/matsuri_config.toml`](../data/matsuri_config.toml) 的 `[search.darc]` 段。

---

## 1. 定位与默认开关

- **默认关闭的备选方案（2026-12-22 起生产默认已切为 `Race + APEX`）**：仓内当前默认配置为 `[search] scheme = "race"`、`search_n = 8192`、`[search.apex] enabled = true`、`[search.darc] enabled = false`。如需启用 D-ARC，须在覆盖层或 CLI 关闭 APEX 并设 `[search.darc] enabled = true`（自动载入 `data/{distilled,advice_head}_darc.toml`）；关闭时 `SearchSummary.darc` 恒为 `None`。
- **三种搜索方案与 D-ARC 的配合方式**：
  1. **`scheme = "race"` + `darc.enabled = true`（备选路径，需关闭 APEX）**：自适应 CRN 配对 Racing 在首轮（64 局）后冻结 $(\lambda, z_{\text{luck}}, \sigma_{\text{rem}}, \text{Gate})$；$\lambda > 0$ 时每轮在同 $n$ 存活集上保护 D-ARC 首选及目标分不劣于均值头名的右尾候选免于均值 Z 检验误杀，终局仅在等样本数存活集 `alive` 上执行 `darc::pick`。（历史对照：2026-12-05 Wave 5 曾作默认，100 局 `N=8192` 非蒸馏 CRN 配对相对 `UCB(8192)` Mean `-53.7 ± 141.4`、P50 `+57.0` / P90 `+63.2` / P95 `+469.6` / P99 `+711.7`，节省 30.8% rollout、提速 1.18×。）
  2. **`scheme = "sh"` + `darc.enabled = true`（对照路径）**：通过 `PairedQuantileSh`（首轮冻结上下文 + 每轮按 `darc::rank` 排序）驱动引擎级 CRN 配对 SH（需编译对照臂），与 `Race + D-ARC` 按 `scheme` 互斥分发；
  3. **`scheme = "ucb"` + `darc.enabled = true`（对照兼容路径）**：为避免不等样本数下的尾部 $\operatorname{UCVaR}_\alpha$ 偏差，强制 `use_ucb = false` 回退均匀 CRN 采样（`cand × search_n`）。
- **开启期约束**：`enabled = true` 时，构造期锁定主搜索器 `radical_factor_max = 0.0`、`record_ordered_rollouts = true` 并预建默认无偏复评器 `unbiased_eval_n = 256.min(search_n)`（外部显式调用 `.with_unbiased_eval_n(n)` 时按调用方覆盖）。
- **跨仓边界**：D-ARC 排序与 λ 调度本体位于引擎 `umaai_next/crates/umasim/src/search/objective/risk.rs`；剧本仓保留配置、门控与诊断接口；生产默认方案为 `Race`（`UCB`/`SH` 为对照臂）。

---

## 2. 阶段 1 数学定义

### 2.1 硬死区风险预算 $\lambda(s_t)$

给定实时运气标准化值 $z = Z_{\text{luck}}(t)$ 与安全门控 `Gate`，生效风险预算 `effective_lambda` 为：

- 若 `!gate.is_safe()`、`lambda_max <= 0.0`、$z$ 为 `None` / 非有限、或 $z \le z_{\text{cut}}$，严格返回 $\lambda = 0.0$。
- 否则按 Logistic 调度计算原始预算：
  $$\lambda_{\text{raw}} = \frac{\lambda_{\max}}{1 + \exp\bigl(-k(z - z_0)\bigr)}$$
  若 $\lambda_{\text{raw}} < \lambda_\varepsilon$，严格截断为 $\lambda = 0.0$；否则 $\lambda = \lambda_{\text{raw}}$。
- **$\lambda = 0$ 快路径**：不计算任何罚项（`penalty = 0.0`、`objective = mean`、`ucvar = mean`），直接将 `engine_pick` 置首位、其余按算术均值降序（平局取较小下标），严格保证普通/逆风回合与纯均值排序逐位等价。

### 2.2 目标函数、连续软罚与 CRN 配对差分护栏

当 $\lambda > 0$ 时，对每个候选 $a$ 的有序 rollout 样本 $Z_a = \{Z_a^{(i)}\}$（`&[Vec<Option<f64>>]`，仅取有限 `Some(v)`）：

1. **右尾条件期望 $\operatorname{UCVaR}_\alpha(Z_a)$**：将有效样本降序排序，按单样本质量 $1/n$ 累加至带宽 $\alpha$，边界样本按剩余质量 $\alpha - m/n$ 线性加权（$\alpha \ge 1.0$ 时严格退化为算术均值 $\overline{Z}_a$）。
2. **逐候选 CRN 配对差分中位数损失**：以引擎纯均值首选 $a^\star = \text{engine\_pick}$ 为基准，在逐候选配对交集 $\mathcal{I}_a = \{i : Z_{a^\star}^{(i)}, Z_a^{(i)} \text{ 均有限}\}$ 上构造差分 $d_a^{(i)} = Z_{a^\star}^{(i)} - Z_a^{(i)}$，线性插值计算中位数 $Q_{0.5}$，取
   $$\text{median\_loss}_a = \max\!\bigl(0,\; Q_{0.5}(\{d_a^{(i)}\}_{i \in \mathcal{I}_a})\bigr)$$
   （$a = a^\star$ 或 $\mathcal{I}_a = \varnothing$ 时 $\text{median\_loss}_a = 0$）。
3. **相对容差 $\delta(t)$**：当剩余不确定度 $\sigma_{\text{rem}}(t)$ 为有限正数时取 $\delta(t) = c_\delta \cdot \sigma_{\text{rem}}(t)$，否则回落绝对保底容差 $\delta_{\text{floor}}$。
4. **连续缩放软罚与综合目标分**：
   $$J_a = (1 - \lambda)\overline{Z}_a + \lambda \operatorname{UCVaR}_\alpha(Z_a) - \mu \cdot \frac{\lambda}{\lambda_{\max}} \cdot \max\!\bigl(0,\; \text{median\_loss}_a - \delta(t)\bigr)$$
   软罚随 $\lambda / \lambda_{\max}$ 连续趋零（无阶跃悬崖），且**绝不硬过滤**任何候选（低中位数但右尾极优的候选仍可在付罚后胜出）。当 $\mu = 0$（生产默认）时直接走零罚快路径，跳过 `paired_median_loss` 分配与排序（`median_loss = 0.0, penalty = 0.0`）。
5. **平局决断**：按 `objective` 降序；`total_cmp` 严格相等时优先保留 `index == engine_pick`，其次取较小下标 `index`。

### 2.3 安全门控 `Gate`

`Gate { early_turn, obligation_pending, scenario_blocked, ill }` 任一字段为 `true` 时 `!gate.is_safe()`，强制压零 $\lambda$：

| 字段 | 判定来源 | 说明 |
|---|---|---|
| `early_turn` | `game.turn() < min_turn`（默认 `12`） | 早盘保护回合未过，与 `[p90].guard_turn` 对齐，屏蔽早盘极小方差噪声 |
| `obligation_pending` | `game.is_obligation_pending(2)`（`DARC_OBLIGATION_SLACK = 2`） | `free_race_progress()` 满足 `left <= need + 2`，自选比赛义务区间临近保护 |
| `scenario_blocked` | `game.is_checkpoint_tight(6)`（`DARC_GATE_HORIZON = 6`） | 未来 6 回合内有尚未达标的発表会 / 本番检查点 |
| `ill` | `!game.uma().flags.ill.is_empty()` | 马娘存在任意异常状态 |

### 2.4 默认超参（`[search.darc]`）

| 参数 | 默认值 | 校验约束 | 含义 |
|---|---:|---|---|
| `enabled` | `false` | — | 总开关（默认关闭；生产默认已切为 `Race + APEX`，需关闭 APEX 后按需开启） |
| `alpha` | `0.15` | $(0, 1]$ | $\operatorname{UCVaR}_\alpha$ 右尾分位带宽 |
| `lambda_max` | `0.35` | $[0, 1]$ | 风险预算上限 $\lambda_{\max}$ |
| `k` | `2.5` | $> 0$ | Logistic 斜率 |
| `z0` | `0.75` | 有限 | Logistic 中心阈值 |
| `z_cut` | `0.20` | 有限 | 硬死区运气 Z 下界（$z \le z_{\text{cut}} \Rightarrow \lambda = 0$） |
| `lambda_eps` | `0.02` | $[0, 1)$ | 硬死区预算下界（$\lambda_{\text{raw}} < \lambda_\varepsilon \Rightarrow \lambda = 0$） |
| `delta_ratio` | `0.15` | $\ge 0$ | 相对中位数容差系数 $c_\delta$ |
| `delta_floor` | `150.0` | $\ge 0$ | 无 $\sigma_{\text{rem}}(t)$ 时的保底容差 $\delta_{\text{floor}}$ |
| `mu` | `0.0` | $\ge 0$ | 连续中位数护栏软罚系数（默认 `0.0` 走零罚快路径；保留 `mu`/`delta_ratio`/`delta_floor` 供覆盖层按需启用） |
| `min_turn` | `12` | `0..=77` | 早盘保护回合数（$t < \text{min\_turn} \Rightarrow \lambda = 0$，与 `[p90].guard_turn` 同口径） |

> **默认 `mu = 0.0` 实测依据（`N = 512 × 100` 局同种子 CRN，`scheme = "race" + darc`）**：
> - 带蒸馏档（历史 `distilled.toml`，现已分置为 `distilled_darc.toml`）：`mu = 0.0` 相对 `mu = 6.0` Mean `-0.4 ± 2.2`（`t = -0.19`，1W/98T/1L），P10/P95/P99 差均为 `0.0`，P50 `+25.0`；`mu = 1.0` 亦统计持平（Mean `-1.7 ± 1.7`，`t = -1.00`）。
> - 非蒸馏档（`--no-distilled`）：`mu = 0.0` 与 `mu = 1.0` 100/100 局完全一致，相对 `mu = 6.0` Mean `-1.1 ± 1.1`（`t = -1.00`，0W/99T/1L），P10/P50/P90/P95/P99 差全为 `0.0`。
> - 现有死区参数下中位数软罚几乎不改变决策；默认设 `mu = 0.0` 零分位回归且触发零罚快路径，同时保留 `mu` / `delta_ratio` / `delta_floor` 字段兼容覆盖层按需启用。

---

## 3. 零滞后 `LuckTracker` 同步与作用面

### 3.1 同回合零滞后试算

在 `FlatSearch` 完成后、调用 `darc::rank` 之前，使用本回合手写基准 `hand_official_score` 与 `rollout_stdev` 试算实时 $(Z_{\text{luck}}(t), \sigma_{\text{rem}}(t))$，避免慢一拍滞后：

- **在线模式（`OnlineSession` → `ExternalLuck`）**：
  - `Route::Train` / `Route::Advice` 调用 `select_action` 前注入外部运气上下文，返回后立即 `set_external_luck(None)` 防串帧；权威 `self.luck_tracker` 仍仅由随后的 `step_luck_p90` 唯一推进。
  - 首见 `(turn, surface)` 注入 `ExternalLuck::Preview(preview)`（对权威 `LuckTracker` 做只读克隆；若回退回合则克隆上 `reset()`，否则若存在 `pending_decision` 则按 `actual_action` 解析玩家实际动作并在克隆上 `record_actual`）。
  - 同 `(turn, surface)` 真机重复帧注入 `ExternalLuck::Resolved { z_luck, sigma_rem }` 固定快照，保证重复复算严格幂等。
- **离线模式（`MatsuriSearchTrainer` 内部 `OfflineLuckState`）**：
  - `Mutex<OfflineLuckState>` 用 `config.p90.clone()` 初始化；检测到 `turn == 0` 或 `turn < last_turn` 自动 `reset()`。
  - 决策完成并跑完 `eval_action_unbiased` 后，向 `offline_luck` 提交一次 `observe_decision` + `record_actual(unbiased_actual_official_score)`。

### 3.2 决策面作用范围

| 决策面 | D-ARC 行为 | 说明 |
|---|---|---|
| `Train` | **生效** | `FlatSearch` 后试算实时 $(z, \sigma_{\text{rem}})$ 并 `darc::rank`，离线提交一次 `offline_luck` |
| `Advice`（两段 SH 粗筛 + 精搜） | **生效** | Stage 1 粗筛仅用只读克隆试算并按 D-ARC `objective` 排序扩容（不推进 tracker）；Stage 2 精搜用 `hand_official_score`（未晋级时回落 Stage 1 缓存）试算、`darc::rank` 并仅在此时提交一次 `offline_luck` |
| `Advice`（`Race` / `Sh` Top-32 直入） | **生效** | 启发式 Top-32 直接进入 `Race`（右尾保护 + 同 $n$ 存活集 `darc::pick`）或 `PairedQuantileSh`；`Ucb` 候选 $\le 8$ 走单段精搜 |
| `Event` | **不生效** | 保持纯均值排序（`SearchSummary.darc == None`），不消费 `external_luck`；但在离线自博弈且 `darc.enabled == true` 时仍向 `offline_luck` 提交 `DecisionSurface::Event`，防止事件搜索技能收益泄漏为后续回合 `z_luck` 的正向漂移 |

---

## 4. 可观测性与诊断工具

- **`SearchSummary.darc: Option<DarcTrace>`**：关闭时恒 `None`；开启时记录 `lambda`、`z_luck`、`sigma_rem`、`delta`、`gate`、`engine_pick`、`flipped`、`chosen_ucvar`、`chosen_objective`、`chosen_penalty`。`candidates[].score` 保持算术均值，不污染基准线与面板口径。
- **在线面板解释**：`Route::Train` 且 `summary.darc.is_some_and(|t| t.flipped)` 时，`TrainExplanation.reason` 输出 `搜索（D-ARC λ=..., 风险预算切换）`。
- **`bench luck --per-turn`**：`T,...` 逐回合表头与数据行尾部追加 `darc_lambda,darc_gate_safe,darc_flipped`（关闭时填 `0.0000,1,0`）。
- **[`scripts/merge_luck.py`](../scripts/merge_luck.py)**：向后兼容解析上述可选尾列（旧 CSV 无损解析）；存在时在 JSON 报告中输出 `darc_summary`（`turns_count`、`mean_lambda`、`max_lambda`、`early_t3_t15_mean_lambda`、`early_t3_t15_max_lambda`、`gate_closed_rate`、`flip_rate`、`deadzone_z_cut`、`deadzone_flips`、`deadzone_zero_deviation_ok`、`lambda_by_turn`），并在 Markdown 报告追加 `## D-ARC Diagnostics` 段。

---

## 5. 1-ply 能力天花板说明

阶段 1 的 D-ARC 是**根节点 1-ply 分布排序器**：它仅在当前回合根节点的候选动作间，基于固定 rollout 策略生成的终局分布重排目标函数；rollout 内部仍沿用默认启发式策略（非风险偏好型 rollout）。因此：

- 阶段 1 能捕获的右尾增益受限于**单步根节点动作差异的 1-ply 天花板**，核心目标是在确保普通/逆风局零偏离、跨构筑无大幅中位数回退的前提下，于顺风局给出正向或非劣的右尾（P90 / P95 / P99）倾斜。
- 若需跨多回合协同博弈高上限路线（在 rollout 或多步搜索内部引入风险感知），属于阶段 1 之后的后续工作，不在本文档范围内。
