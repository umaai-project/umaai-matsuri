# 活跃待办清单（Todo）

> 本文件收拢跨阶段拆解下来的**真实未完成事项**（已落地与已收口项不留存）。
> 数值占位与待真机核对项见 [`stubs.md`](stubs.md)；Wave 4（4A–4D）分期执行路线与里程碑见 [`wave4_plan.md`](wave4_plan.md)（4A 已完成，4B–4D 暂缓）；Search SH 专项设计见 [`search_sh.md`](search_sh.md)。

---

## 1. 调参、卡组与基线收尾

- [ ] **默认档换耐卡后重扫参数**（原 `deck_param_scan.md` §10.5）：11-11 默认卡组 1 耐位 `30300 → 30324` 换卡后，尚未重扫 `[decks.default]` 参数。
- [ ] **`guts_build`（20111）建档**（原 `deck_param_scan.md` §9.5）：当前回落 `default`；待后续放开 `comp` 构成搜索时一并处理。
- [ ] **GA 适应度与 `wisdom_build` 优化**（原 `deck_param_scan.md` §10.3）：新马娘（`112901` / `114101` / `106301`）进 GA 适应度；改善 `wisdom_build` 主卡组搜索档增益偏小问题。
- [ ] **S9 固定种子基线测试**（原 `scenario_dev_plan.md`）：补齐 `crates/matsuri-sim/tests/baseline.rs`；确认搜索档基线局数（10 局 vs 100 局）口径。

## 2. 剧本估值、随机流与引擎接缝

- [ ] **RACE+SAU 阶段 A 后续口径待定**（[ADR-0012](adr/已采纳/0012-已采纳-RACE+SAU最终搜索范式.md)、[race_sau.md](race_sau.md) §6.5–§6.8、[N=1024 同种子对照报告](../benchmark/_local/race_sau_n1024/RACE+SAU_N1024同种子对照报告.md)）：阶段 A 已实现，`[search.sau]` 默认关闭。8192×100 局正式主对照（500 对局过线 50→68，+3.6pp，95% CI +0.4~+6.8pp，单卡组不稳、独立种子复核未做）；N=1024 另立口径的 5 卡组 × 500 局基线与同种子 SAU 对照已完成：过线 250→261（+0.44pp，95% CI −0.91~+1.79pp，跨零），仅 stamina_shadow 显著（+4.80pp），盲测两档方向相反（wisdom_shadow −1.00pp）；2500 对局配对均值 +61.3（95% CI +3.9~+118.7），单档 CI 全跨零；决策 rollout 等权 +7.4%，SAU 臂墙钟 4938→4084 ms/局；两臂零重开。主指标与盲测两条判据均未过，不进入 `B` / `T_sm` / `eps` 正式扫描；默认层保持 `[search.sau] enabled=false`、`[p90] mode="conservative"`。 2026-12-17 另做 `B=400`、`T_sm=150`、`eps=0.05` 非盲测三档 × 20 局试点（§6.8）：60 局过线 baseline 6、旧 SAU 8、新 SAU 5；新 SAU 均值 86183.0 对 baseline 86287.9（配对差 −104.9，CI 跨零），P90 88100.0 对 88024.9，趋势未改善，不足以扩样本。剩余：用户拍板下一步（换温和参数再试点、回 8192 做独立种子复核或收尾）。

- [ ] **搜索蒸馏收尾**：搜索档教师带蒸馏后的 10 局配对验收（vs `--no-distilled`）与训练 / 评估种子块隔离复核（拟合脚本 `scripts/fit_distilled.py` 与单测已入库）。

- [ ] **教诲估值窗口级 horizon**：`value/model.rs` 改用 9–12 回合窗口级 horizon 与合宿感知 `slot_value`，先做全 120 vs Top-16 召回率/遗漏收益对照。
- [ ] **`advice.route` 先验与终局边际重扫**：下调过强先验并评估 `pt_favor_rate` 退火，重录基线。
- [ ] **锁位 CRN 余项**：只剩「有稽古 vs 无稽古」的结构差异——友人补位与访客落位走不同规则；要继续闭合需改规则本身。
- [ ] **hint 产出偏差**：搜索档 H 420.4/412.4 vs 真机 393/363；`hint_efficiency` 0.84 可对齐 6341 卡组、6342 仍 +24，待更多真机局再定是否调整。
- [ ] **搜索失败与新鲜度门禁**：失败帧可重试；搜索结果绑定 generation/state_hash；rollout 失败结果标记 invalid/degraded，不直接正常排名。
- [ ] **训练/协议验算守门**：训练帧 lower/upper 必须为 7 项；验算同时比较收益和 failure_rate；`campRemain` / `assistSupportLeft` 区分 None 与 0。
- [ ] **`max_depth` 叶估与去假令牌**：需要截断叶估时在引擎侧接线；PendingDecision/step+choose 是否重构另行拍板。
- [ ] **凯斯奇迹 T65 迁移**：引擎具备马娘特殊事件记录后，移除 `game/stage.rs` 临时表。
- [ ] **自选比赛与引擎数据契约**：核对 `race_grades`、RaceMask、free-race 校验和通用事件状态位/RNG 轴。

## 3. 在线、插件与启动器

- [ ] **启动器边缘扩展（待议）**（原 `release_launcher.md`）：离线模拟菜单与进阶参数透传（`--explain` / `--deck-profile`）、图标与快捷方式、`matsuri-tools` 是否进 `bin/`。
deslop-please 剩 2 条（1 module-cycle：`game` 内部环，2026-12-15 拍板不拆（见 ADR-0011）；1 tangle：`MatsuriGame ↔ MatsuriTrainer ↔ Model ↔ Action` 固有环）；五模块环 2026-12-15 已修（`FlatSearchGame` impl → `search/game.rs`、`AdviceSlotEffect` → `advice_effect.rs`）；引擎仓 module-cycle 2026-12-15 已清零（data↔gamedata / manifest↔source / frontend↔runner / SupportCard 效果计算归位 / BaseAction 类型归位与去 ActionEnum 实现；引擎 deslop 7 → 3，剩 2 tangle + 1 shallow-module）。

## 4. 复盘工具链（原 `review_tool_plan_2026-11-13.md`）

- [ ] **report 分数轨迹改 T(n) 主图**：当前「分数轨迹」画 `facts.score`（当前属性分）；改为 T(n) 期望终局分主图，属性分只作参考并标注「不作判据」。
- [ ] **`report --narrative` 支持 markdown**：当前 markdown 被转义成单个 `<p>`；要么渲染，要么改纯文本输出。

- [ ] **在线常驻实测运气分写入**：zip 读取、三态文案、防覆盖门禁已完成（2026-11-19），待一局从 T0 常驻的在线搜索档确认 `ai-decision.json` 的 `luck` 逐回合写入。

> 已取消：跨局聚合、AI sidecar 记录层、引擎 E1–E3（理由见 `changelog.md` 2026-11-16）。
