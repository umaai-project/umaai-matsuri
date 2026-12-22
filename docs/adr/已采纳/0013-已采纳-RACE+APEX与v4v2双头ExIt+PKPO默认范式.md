# ADR-0013: RACE + APEX 与 v4/v2 双头 ExIt+PKPO 作为默认搜索范式

- **状态**：已采纳（生产默认已切换，2026-12-22 重录基线）
- **日期**：2026-12-22
- **关联**：`matsuri-core`（`search`、`heads`）、`matsuri-sim`、[mechanism.md](../../mechanism.md)、[darc.md](../../darc.md)、[race_sau.md](../../race_sau.md)、[changelog.md](../../changelog.md)
- **取代**：[ADR-0012](../已取代/0012-已取代-RACE+SAU最终搜索范式.md)

## 背景（Context）

2026-12-15 曾立项 `RACE + SAU`（ADR-0012）作为稳产候选，但阶段 A 在 `N=1024`（5 卡组 × 500 局）同种子对照中主指标 `+0.44pp` 95% CI 跨零、盲测两档方向相反，且后续 `B=400 / T_sm=150` 试点趋势未改善，未达切换条件。

与此同时，基于 **RACE + APEX**（指数效用确定性等价排序）与两轮 ExIt + 纯高 $K$ PKPO 训练的纯栈双头（`DistilledPolicy` v4 / `AdviceHead` v2）在 `N=0` / `N=1024` / `N=8192` 全预算 5 卡组同种子评估中实现 Pareto 占优，并已于 2026-12-22 完成基线重录与门禁验收。

## 决策（Decision）

1. **生产默认搜索范式**：采用 `[search] scheme = "race"`、`search_n = 8192`、`advice_full_race = true` 搭配 `[search.apex] enabled = true`（`temperature = 2500.0`，`ref_score` 缺省按 `pt_favor_rate` 线性推导），终局效用为：
   $$U(S) = \exp\!\bigl(\operatorname{clamp}((S - R_{\text{ref}}) / T,\; -50,\; 50)\bigr)$$
   并由确定性等价 $\text{CE} = R_{\text{ref}} + T \cdot \ln(\mathbb{E}[U])$ 驱动配对淘汰与终局排序。
2. **双头权重与自动加载**：默认载入 `data/distilled_apex.toml`（1,985 参 v4 动作残差头，`State 24 + Cand 21 + group_bias[15][32] → ReLU(32) → clamp(±1500)`）与 `data/advice_head_apex.toml`（1,217 参 v2 教诲宏观排序头，`G 7 + A 14 + E 15 → ReLU(32) → 1`），均由仅 3 主卡组两轮 APEX ExIt + 纯高 $K$ PKPO 产出（影子卡组零泄漏）。
3. **备选与实验路径保留（默认关闭）**：
   - **D-ARC**（`[search.darc] enabled = false`）：需关闭 APEX 后启用，自动载入 `data/{distilled,advice_head}_darc.toml`；
   - **SAU**（`[search.sau] enabled = false`）：实验保留，需 `scheme = "race"` 且关闭 APEX 与 D-ARC 后启用。
4. **统计口径与不变量**：`APEX && pt_favor_rate == 1.0` 时通过 `invert_score` 无损逆映射 `ordered_rollouts` 计算官方分 CRN `paired_se` 与 `review` 展示值；不可逆效用模式一律置 `None`。

## 影响（Consequences）

- 取代 ADR-0012「SAU 为最终状态、大 K PKPO 移出主线」的结论；`[p90] mode = "conservative"` 保持不变。
- 不取代 [ADR-0008](0008-已采纳-FlatSearch搜索范式与无叶估基策.md) 的 FlatSearch 底座与 `radical_factor_max = 0` 约束。
- 四行基线已于 2026-12-22 重录：`a-normal` 手写 `84052.0` / 搜索 `85629.1`；`b-ideal` 手写 `87967.1` / 搜索 `89044.8`（较 2026-12-18 全正位移）。
