# ADR-0012: RACE+SAU 作为最终搜索范式（已取代）

- **状态**：已取代（被 [ADR-0013](../已采纳/0013-已采纳-RACE+APEX与v4v2双头ExIt+PKPO默认范式.md) 取代；阶段 A 代码保留、`[search.sau]` 默认关闭）
- **日期**：2026-12-15
- **关联**：`matsuri-core`（`search`）、`matsuri-sim`、[race_sau.md](../../race_sau.md)、[mechanism.md](../../mechanism.md)、[调研报告](../../reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx)

## 背景（Context）

2026-12-05 起默认搜索为 `RACE + D-ARC`，目标偏向 P99/P90 右尾。2026-12-15 深度调研报告评估了现有搜索的 P99/BoN、错选率、预算与算力，并给出 P0–P3 路线；用户同日补充 SAU（Satisfying-Plus-Upside）终端效用定义，选定 **RACE + SAU** 作为最终状态，优先借卡/TP 受限下的高频稳产，重开仅作极低频熔断。

## 决策（Decision）

1. **最终搜索形态**：采用 RACE 原生 CRN 配对采样淘汰 + SAU 机会约束阶跃-凸终端效用；目标为高频稳产 `P(R_T ≥ τ)`（τ 整局固定，默认 P90 口径）并在过线后追高。
2. **移出主线**：P0-1 IF-Paired 影响函数淘汰、大 K PKPO（K = 20–100）、全局 β-ERM、Dinkelbach 联合控制-重启、D-ARC 高风险重排与高频早退不作为最终状态的一部分。SAU 的标量效用下，RACE 现有 CRN 配对均值淘汰已无偏生效，只需把教诲粗筛的排序键换成 U_τ。后续保留：以 `U_τ` 为终端奖励微调 DistilledPolicy / AdviceHead（架构不变，小 K PKPO 仅作对照）；TIS 预算调度与 `U_τ` 下的浅层树作为长期储备。Wave4B/4C 按原设计不进入。
3. **口径**：`R_T` 用终端 `official_score`；搜索侧 `pt_favor_rate = 1.0`，`radical_factor_max = 0`；τ 整局固定，动态 P90 仅作对照；Train / Advice / Event 与任何候选预筛采用同一 U_τ。D-ARC 关闭，p90 熔断采用 conservative 档（1% 概率，默认层已切），保留硬事件。
4. **实现边界**：先在本剧本仓以默认关闭的 `[search.sau]` 开关接入，rollout 闭包把 `RolloutOutcome.score` 改为 `U_τ(official_score)`；不改 `umaai_next`。公式、实现落点与验收口径见 [race_sau.md](../../race_sau.md)。

## 影响（Consequences）

- 决策目标从 P99/BoN 转为 `P(R_T ≥ τ)` + 过线后条件均值；D-ARC 的右尾收益不再是默认目标。
- 需标定 `B` / `c_q` / `T_sm` 与 τ，并在 5 卡组同种子 CRN 上验证；阶段 A 已给出 16 局冒烟（[race_sau.md](../../race_sau.md) §6.3）与 5 卡组 × 100 局正式主对照（§6.4）：500 对局过线 50→68，配对差 +3.6pp（95% CI +0.4~+6.8pp），但仅 wisdom_build 单档显著、stamina_build −1.0pp，尚不足以切换默认层；独立种子复核与 `B`/`T_sm` 扫描待跑，默认层 `[search.sau]` 保持关闭，默认搜索路径不变（`[p90] mode = conservative`）。
- 不取代 [ADR-0008](0008-已采纳-FlatSearch搜索范式与无叶估基策.md) 的 FlatSearch 与 `radical_factor_max = 0` 约束：RACE 仍走 `FlatSearch`，SAU 只改终端效用与目标。
- 调研报告原件归档于 [docs/reports/](../../reports/umaai-matsuri_RACE+DARC_冲顶算法深度调研报告.docx)；SAU 定义来自用户 2026-12-15 补充，不在报告原文中，公式以 [race_sau.md](../../race_sau.md) 为准。
