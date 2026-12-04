# D-ARC 阶段 1：1-ply 分布排序器与零滞后门控

> 本文档记录 Wave 3 修净版 **D-ARC 阶段 1**（Distribution-Aware Risk Control）的数学定义、零滞后 `LuckTracker` 同步机制、作用面、可观测性与 1-ply 能力边界。
> 核心实现见 [`crates/matsuri-core/src/darc.rs`](../crates/matsuri-core/src/darc.rs)（纯计算深模块）、[`crates/matsuri-core/src/search.rs`](../crates/matsuri-core/src/search.rs) 与 [`crates/matsuri-ai/src/session.rs`](../crates/matsuri-ai/src/session.rs)；配置入口为 [`data/matsuri_config.toml`](../data/matsuri_config.toml) 的 `[search.darc]` 段。

---

## 1. 定位与默认开关

- **生产默认关闭（不会在对局中自动开启）**：`[search.darc] enabled = false` 是功能总开关，关闭时 100% 走引擎原生 UCB 快路径，零额外开销，`SearchSummary.darc` 恒为 `None`。仅当用户在配置或工作目录覆盖层显式设置 `enabled = true` 后，对局中才会按实时运气 $Z_{\text{luck}}(t)$ 与安全门控动态调节 $\lambda(s_t)$。
- **阶段 1 默认关闭的原因与 Wave 4A 推荐配置**：
  1. **配对 SH 已落地（Wave 4A）**：在 `scheme = "ucb"` 下开启 D-ARC 仍须回退均匀 CRN 采样（`use_ucb = false`），在 `search_n = 8192` 下算力约为 UCB 的 **3.5–4 倍**；Wave 4A 落地引擎级 `SearchScheme::Sh` 与 `PairedQuantileSh` 后，推荐开启 D-ARC 时同步设置 **`scheme = "sh"` + `search_n = 4096`**——100 对 CRN 验证（`73300..73399`）相对 `D-ARC + Uniform(4096)` 均分 **`+128.6`**（`59W/38L/3T`，P50 `+114.5` / P90 `+412.7` / P95 `+233.8` / P99 `+620.9`，`main`/`shadow` 双正向）且整局加速 **`1.099×`**（相对生产 `Uniform 8192` 预计 `> 2.2×`）；
  2. **1-ply 收益定位**：阶段 1 仅在根节点做 1-ply 分布重排，核心目标是先打牢「零漂移、零早盘噪声、跨构筑不崩盘」地基，真正显著拉开 P90/P95/P99 天花板需等后续分位数网络与多步截断随机树（Wave 4B–4D）落地后再评估默认开启；
  3. **零回归风险**：保持默认关闭（`scheme = "ucb"`, `search_n = 8192`, `[search.darc] enabled = false`）可确保现有玩家与历史回归基线逐位不变，需要体验或冲榜时在覆盖层写入 `[search] scheme = "sh"`, `search_n = 4096` 与 `[search.darc] enabled = true` 即可启用。
- **开启期约束**：`enabled = true` 时，构造期锁定主搜索器 `radical_factor_max = 0.0`、`record_ordered_rollouts = true` 并预建默认无偏复评器 `unbiased_eval_n = 256.min(search_n)`（外部显式调用 `.with_unbiased_eval_n(n)` 时按调用方覆盖）；其中 `scheme = "ucb"` 强制 `use_ucb = false`（均匀 CRN + `coarse_advice` 同步记录），`scheme = "sh"` 则通过 `PairedQuantileSh`（首轮冻结 $(\lambda, \delta, \text{Gate})$）直接驱动引擎级 CRN 配对 SH，不再强制均匀采样。
- **跨仓边界**：D-ARC 数学与门控逻辑全部留在剧本仓；`umaai_next/` 仅提供无剧本语义的通用 `SearchScheme::Sh` 与排名回调钩子（默认 `Ucb` 逐位不变）。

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
   软罚随 $\lambda / \lambda_{\max}$ 连续趋零（无阶跃悬崖），且**绝不硬过滤**任何候选（低中位数但右尾极优的候选仍可在付罚后胜出）。
5. **平局决断**：按 `objective` 降序；`total_cmp` 严格相等时优先保留 `index == engine_pick`，其次取较小下标 `index`。

### 2.3 安全门控 `Gate`

`Gate { early_turn, obligation_pending, checkpoint_tight, ill }` 任一字段为 `true` 时 `!gate.is_safe()`，强制压零 $\lambda$：

| 字段 | 判定来源 | 说明 |
|---|---|---|
| `early_turn` | `game.turn() < min_turn`（默认 `12`） | 早盘保护回合未过，与 `[p90].guard_turn` 对齐，屏蔽早盘极小方差噪声 |
| `obligation_pending` | `game.is_obligation_pending(2)`（`DARC_OBLIGATION_SLACK = 2`） | `free_race_progress()` 满足 `left <= need + 2`，自选比赛义务区间临近保护 |
| `checkpoint_tight` | `game.is_checkpoint_tight(6)`（`DARC_GATE_HORIZON = 6`） | 未来 6 回合内有尚未达标的発表会 / 本番检查点 |
| `ill` | `!game.uma().flags.ill.is_empty()` | 马娘存在任意异常状态 |

### 2.4 默认超参（`[search.darc]`）

| 参数 | 默认值 | 校验约束 | 含义 |
|---|---:|---|---|
| `enabled` | `false` | — | 总开关 |
| `alpha` | `0.15` | $(0, 1]$ | $\operatorname{UCVaR}_\alpha$ 右尾分位带宽 |
| `lambda_max` | `0.35` | $[0, 1]$ | 风险预算上限 $\lambda_{\max}$ |
| `k` | `2.5` | $> 0$ | Logistic 斜率 |
| `z0` | `0.75` | 有限 | Logistic 中心阈值 |
| `z_cut` | `0.20` | 有限 | 硬死区运气 Z 下界（$z \le z_{\text{cut}} \Rightarrow \lambda = 0$） |
| `lambda_eps` | `0.02` | $[0, 1)$ | 硬死区预算下界（$\lambda_{\text{raw}} < \lambda_\varepsilon \Rightarrow \lambda = 0$） |
| `delta_ratio` | `0.15` | $\ge 0$ | 相对中位数容差系数 $c_\delta$ |
| `delta_floor` | `150.0` | $\ge 0$ | 无 $\sigma_{\text{rem}}(t)$ 时的保底容差 $\delta_{\text{floor}}$ |
| `mu` | `6.0` | $\ge 0$ | 连续中位数护栏软罚系数 |
| `min_turn` | `12` | `0..=77` | 早盘保护回合数（$t < \text{min\_turn} \Rightarrow \lambda = 0$，与 `[p90].guard_turn` 同口径） |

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
| `Advice`（单段精搜，候选 $\le 8$） | **生效** | 与两段 Stage 2 复用同一排序与提交逻辑 |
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
