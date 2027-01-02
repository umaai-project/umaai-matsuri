# Hint → 技能分折算公式（研究与落地记录）

> 状态：**2026-12-18 已落地：两段凹技能估值模型（`eval_skill_score` / `[score.skill_eval]`）全链路替换旧线性 `1.88 × total_pt` 公式**。
> 本文件记录现用公式、`skill_id` 口径修正、四局真机验证结论与 2026-11-23 历史归档。

## 1. 现用模型：两段凹技能估值（2026-12-18 落地）

### 1.1 公式与参数（`crates/matsuri-core/src/skill_eval.rs`、`[score.skill_eval]`）

给定终局纯真实技能点 $P = \max(\text{skill\_pt}, 0)$、终局技能池规模 $N = \max(N_{\text{end}}, 1)$、技能池原价合计 $B_{\text{sum}}$、累计灵感等级 $H$ 与切折扣 $q \in \{0.0, 0.04, 0.10\}$（切者 `0.10` 优先于小切 `0.04`，互斥）：

```text
h_bar  = clamp(H / N, 0, 5)
f0     = 1 / (1 - q)
f5     = 1 / (0.60 - q)
mult   = f0 + (f5 - f0) × (h_bar / 5)
C_max  = max(B_sum / mult, 0)
C_knee = knee_ratio × C_max
m1     = k_hi × mult
m2     = k_lo × mult
```

拆分为有效区间分 `eff` 与溢出区间分 `overflow`：

| 区间 | `eff`（有效技能分） | `overflow`（溢出残值） |
|---|---|---|
| $P \le C_{\text{knee}}$ | $P \cdot m_1$ | $0$ |
| $C_{\text{knee}} < P \le C_{\text{max}}$ | $C_{\text{knee}} \cdot m_1 + (P - C_{\text{knee}}) \cdot m_2$ | $0$ |
| $P > C_{\text{max}}$ | $C_{\text{knee}} \cdot m_1 + (C_{\text{max}} - C_{\text{knee}}) \cdot m_2$ | $(P - C_{\text{max}}) \cdot \text{tail\_slope}$ |

- **默认参数**（`data/matsuri_config.toml` `[score.skill_eval]`）：`k_hi = 1.56`、`k_lo = 0.95`、`knee_ratio = 0.78`、`tail_slope = 0.10`、`inherit_skill_count = 30.0`、`post_inherit_fixed_tail = 7.0`、`fallback_base_cost = 165.0`、`fallback_card_dedup_ratio = 0.85`。
- **官方终局分与搜索目标**：
  - `Game::score_parts` / `Game::calc_score`：`pt = round(eff + overflow)`，全链路工具统一改调 `game.calc_score()` / `game.score_parts()`，PT 观测统一记录纯真实技能点 `uma.skill_pt`（不再输出含 Hint 折算的 `total_pt`）。
  - `MatsuriGame::search_score(pt_favor_rate)`：`pt_score = round(eff × pt_favor_rate + overflow)`——**`pt_favor_rate` 仅放大有效区（$P \le C_{\text{max}}$），溢出段恒保持 `tail_slope` 不被放大**，且 `search_score(1.0) == game.calc_score()`。
  - 搜索层 `pt_favor_rate` 与手写档 `[decks.*.trainer].pt_favor_rate` 解耦，默认取 `1.0`（仅显式配置 `[search].pt_favor_rate` 时覆写，SAU 下强制 `1.0`）。

### 1.2 `skill_id` vs `group_id` 口径修正与静态技能池

- **对齐 `SendGameStatusPlugin::BuildSkillHints`**：真机协议 `baseGame.skillHints` 的键为 **`skill_id`**（不是 `group_id`）。插件构造时对每条技能执行 `AddWithSuperiors`：
  - `rarity < 2`（白技）：展开纳入同 `group_id` 下满足 `rarity < 2 && group_rate >= s.group_rate` 的全部上位白技（如 `○` 自动展开为 `○ + ◎`）；
  - `rarity >= 2`（金技）：仅保留自身，不展开白技；
  - 统一过滤 `group_rate <= 0` 的负技能与 `need_skill_point <= 0` 的零费技能。
- **静态资产 `data/cardSkillPool.json`**（由 `scripts/export_card_skill_pool.py` 从 `master.mdb` + `events.br` + `data/scenario_matsuri.json` 导出，`schemaVersion = 1`）：收录 `1,172` 条可购技能、`575` 张支援卡（`hintSkills` + 互斥分支上中位去重后的 `eventSkills`，避免双计互斥金技）、`281` 名马娘固有/觉醒池及剧本 `15` 固定 `5` 技。
- **离线先验 vs 在线快照（`resolve_terminal_pool`）**：
  - **离线**：`n_end = n_deck + inherit_skill_count`（`n_deck` 为马娘 + 剧本 + 编组支援卡去重池），`B_sum = n_end × avg_base_cost`；
  - **在线（帧带 `skillHints`）**：由实测已得 `skill_id` 集合与编成先验差集构建 `OnlineSkillSnapshot`（`observed_n` / `observed_base_cost_sum` / `observed_hints` / `missing_deck_n` / `missing_deck_base_cost_sum`），统一拆分「已观测技能 + 未出卡组技能 × 泊松回收率 $1 - e^{-0.045 \cdot (77 - T)}$ + 剩余未发生继承（`T < 30` 计 100%、`30 ≤ T < 54` 计 40%、`T ≥ 54` 归 0）」，消除 `T = 54` 撤销 `prior_end` 下界导致的一次性负跳并在 `T = 77` 严格收敛到实测池；旧插件无 `skillHints` 时优雅退化回离线先验。

### 1.3 四局真机验证汇总（`6341 / 6342 / 6344 / 6353`，均小切 `q = 0.04`）

| 局号 | 评估口径 | 技能池规模 / 原价 / H | 关键 PT 档模型值 vs `skillplan` 最优购买分（误差） |
|---|---|---|---|
| **6353** | 在线 T77 `skillHints` 快照 | `N=104, B_sum=16,910, H=415` | 6K: `15,308` vs `15,387` (`-0.51%`)；8K: `20,411` vs `19,651` (`+3.87%`)；10K: `23,583` vs `22,872` (`+3.11%`)；10,306: `24,058` vs `23,220` (`+3.61%`，对含进化 `23,884` 为 `+0.73%`) |
| **6353** | 离线先验（`n_deck=87`） | `N=117, B_sum=19,809, H=384` | 6K `-6.93%` / 8K `-2.83%` / 10K `+4.36%` / 10,306 `+5.11%`（对含进化 `+2.18%`）；卡组池命中 T77 实测 `74/88 (84.1%)` |
| **6344** | 离线先验（旧帧无 `skillHints`） | `N=117, B_sum=19,285, H=407` | 6K: `14,595` vs `15,324` (`-4.76%`)；8K: `19,460` vs `19,581` (`-0.62%`)；10K: `23,989` vs `23,392` (`+2.55%`)；10,115: `24,160` vs `23,629` (`+2.25%`，对含进化 `24,204` 为 `-0.18%`) |
| **6341** | 2026-11-23 真机基线对照 | 累计 PT `11,820`, H `393` | 实测购买技能分 `22,405`（单点折算 `1.896 分/PT`），已位于高 PT 凹区（旧线性公式对继续堆 PT 无边际递减） |
| **6342** | 2026-11-23 真机基线对照 | 累计 PT `12,153`, H `363` | 实测购买技能分 `22,805`（单点折算 `1.876 分/PT`），与 6341 共同体现高 PT 饱和特征 |

三套主卡组先验参考（`uma=105902`, `q=0.04, H=380`）：
- `default`：`n_deck = 100, avg_base_cost = 163.40`（`n_end = 130, B_sum = 21,242`），`6K/8K/10K/12K PT → 13,821 / 18,429 / 23,036 / 26,941`；
- `stamina_build`：`n_deck = 95, avg_base_cost = 162.42`（`n_end = 125, B_sum = 20,303`），`6K/8K/10K/12K PT → 13,984 / 18,646 / 23,307 / 26,692`；
- `wisdom_build`：`n_deck = 95, avg_base_cost = 163.05`（`n_end = 125, B_sum = 20,382`），`6K/8K/10K/12K PT → 13,984 / 18,646 / 23,307 / 26,730`。

## 2. 历史公式归档（2026-11-23，已被 2026-12-18 取代）

### 2.1 旧线性公式（已退役）

旧模拟口径（`total_pt` 中间量 → 评分）：

```
total_pt  = floor(skill_pt + 6.5 × total_hints)        // hint_pt_rate = 6.5
score_pt  = total_pt × 1.88 × 切者/小切因子            // pt_score_rate = 1.88
```

- `skill_score` 固定分：2026-11-23 由 **510 改为 0**（`umasim` `Uma::new`）。真机 skillplan 对账：去 510 后 6341/6342 误差 −25 / −276（0.03% / 0.35%），含 510 时 +535 / +786；6334 反推也是 +510。
- 展开后等价于 `score_pt = 1.88 × skill_pt + 12.22 × total_hints`（× 切因子）；因缺乏技能池容量封顶与边际递减，在 10K+ 高 PT 区间持续高估溢价，已于 2026-12-18 由 §1 两段凹模型取代。

### 2.2 早期候选公式（折扣脱钩，2026-11-23 已否）

原目标：`skill_pt` 直接折算成分、hint 用「平均打折比例」表达：

```
score_pt = skill_pt × base / ((1 − d(H)) × (1 − qie))
d(H)     = min(d_max, k × H / N)
```

2026-11-23 用 6341/6342 skillplan 最优方案反推：

| 量 | 文档假设 | 6341 实测 | 6342 实测 |
|---|---|---|---|
| 每点原价技能分 base | 1.34–1.46 | 1.917 | 1.868 |
| 平均折扣 d（Σcost/Σbase） | d_max 0.4 | 0.208 | 0.198 |

- `base` 偏差约 40%；`d` 受组内前置价（cost>base 行）污染，且仅凭总 H 不可预测；
- 线性 `1.88 × 切因子 × PT` 对最优方案已准，折扣脱钩不再作为候选。

## 3. 真机价格公式（确认）

```
cost = floor(baseCost × (100 − hint折扣% − 切折扣%) / 100)
hint L1–L5 折扣 = 10 / 20 / 30 / 35 / 40%
小切 −4%，切者 −10%
```

6341 单价行 58/58、6342 62/62 全部命中；`cost > baseCost` 的行是组内前置合计价，不参与单价校验。

## 4. 验证数据

### 4.1 真机 skillplan（小切、pt_favor_rate = 5.0）

| 局 | 五维分 | 累计 PT | 购买技能分 | 购买分/PT | 最优总分 |
|---|---|---|---|---|---|
| 6341 | 54214 | 11820 | 22405 | 1.896 | 77299 |
| 6342 | 55828 | 12153 | 22805 | 1.876 | 79313 |

初始已学技能基线两局均为 680。

### 4.2 模拟 vs 真机（真机卡组、seed 73200 起）

| 口径 | 6341 卡组 | 真机 6341 | 6342 卡组 | 真机 6342 |
|---|---|---|---|---|
| 手写档 pt=5.0（20 局） | H 420.4 / PT 11859 / score 79078 | 393 / 11820 / 77299 | H 404.5 / PT 11784 / score 77897 | 363 / 12153 / 79313 |
| 搜索档 N=2048（5 局） | H 420.4 / PT 12291 / score 82597 | 同上 | H 412.4 / PT 12268 / score 82144 | 同上 |

### 4.3 hint_efficiency 扫描（搜索档 N=2048）

| eff | 6341 卡组 H | 6342 卡组 H |
|---|---|---|
| 0.92 | 420.4（5 局） | 412.4（5 局） |
| 0.88 | 407.3 | 400.0 |
| 0.84 | 395.7 | 387.0 |

- 压 eff 对 H 有效：0.84 时 6341 卡组已对齐真机，6342 卡组仍高 24；
- PT / score 变化小；score 偏高主因是五维（搜索档速 / 智触顶），压 H 不解决。

### 4.4 其他

- 旧 6334：真实技能分 23308 = 1.88 × (剩余 skillPt + 6.5×H)，M0 额外 +510 即误差来源。

## 5. 后续

- 补一局无切 / 切者真机局，分离切因子；
- 更多搜索档同卡组对照，确认 H 偏差是训练员/动作构成差异还是 `hint_efficiency` 仍偏高；
- 510 → 0 落地后需重录基线（三套门禁）再定稿。
