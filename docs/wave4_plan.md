# 骏大祭（umaai-matsuri）Wave 4 执行路线

> **基线**：分支 `wave4_execution_plan`（`753b9d6`），已完成并验证 Wave 0–3（自适应 UCB、无偏 `official_score`、零漂移 TD 运气与 MMSE P90、`distilled-v2`、两段教诲 SH、D-ARC 阶段 1 与无云盘双端验证工具链）。
> **定位**：**离线冲榜科研优先**（优先打穿 P90/P95/P99 上限，严守默认开关向后兼容、零破坏旧基线），按 **4A → 4B → 4C → 4D** 分期推进，每子步独立验收后再提交。
> **当前状态**：**Wave 4A 已完成并验收收口**（300 对 CRN 验证已定稿；4B–4D 暂缓搁置）。

---

## 1. 已拍板设计决策（Q1–Q12）

| 编号 | 决策主题 | 已确认方案 |
|---|---|---|
| **Q1** | 交付颗粒度与仓内落盘 | 4A 按代码级蓝图实施，4B–4D 按完整契约、数据结构与验收门禁推进；本文为仓内单一事实源，并在 [`todo.md`](todo.md) / [`README.md`](README.md) 建索引 |
| **Q2** | 产品定位与性能约束 | 离线冲榜科研优先（允许高容量网络与多步深树），所有新能力默认关闭或保旧默认，零破坏既有基线 |
| **Q3** | 4A 引擎跨仓边界 | 遵循 [`ADR-0004`](adr/已采纳/0004-已采纳-引擎零侵入与跨仓边界.md)：仅通用 `SearchScheme::Sh` 与无剧本语义的排名回调进 `umaai_next/`（默认 `Ucb` 逐位不变）；`umaai_next` 独立分支验收后再由主仓推进 submodule |
| **Q4** | 4B 推理与训练栈 | 纯 Rust 零依赖手写 `f32` 前向推理（`crates/matsuri-core/src/critic.rs` + 自描述二进制权重 `data/quantile_critic.bin`）；PyTorch 训练脚本兼顾本地 CPU 数值对齐与 Colab GPU/TPU |
| **Q5** | 4C 落点、4D 减法与推进序 | 4C 截断随机树完全落在 `crates/matsuri-core/src/tree.rs`（引擎不塞分布树）；策略先验 $\pi_\phi(a \mid s, \lambda)$ 移出主线仅作条件扩展；顺序 **`4A → 4B（含全 120 教诲 1-ply 实战验真）→ 4C → 4D`** |
| **Q6** | 4A 配置与教诲路径收口 | 沿用 `[search].search_n`，新增 `scheme = "ucb" \| "sh"`（初期默认 `"ucb"` + `8192`，A/B 达标后切 `"sh"` + `4096` 并重录基线）；`sh` 下 `Train`/`Event`/`Advice` 统一走引擎 SH，教诲直传启发式 Top-32 进引擎 SH（`ucb` 保留两段兼容） |
| **Q7** | 4A `PairedQuantileSh` 联动 | SH 第 1 轮结束后用只读克隆 `LuckTracker` + 首轮 `hand_official_score`/`rollout_stdev` 计算并冻结本决策 $(\lambda, \delta, \text{Gate})$；$\lambda = 0$ 走完整均值 SH（含 `eliminate_z`/`final_z`）；$\lambda > 0$ 每轮按 `darc::rank` 排序并跳过纯均值 `final_z` |
| **Q8 / Q12** | 4B 网络结构与 `pt_favor_rate` 解耦 | **Slot 共享编码 + 3 层 Pre-LN SiLU ResNet**（~280K–350K 参数，单次 ~25–45 µs）；数据落盘与 $r$ 无关的 `(final_official_score, final_pt_score, r_beh)`，训练期按 batch 动态采样 $r$（`50% r_beh` / `25% r=1.0` / `25% Uniform[1.5, 5.5]`）+ FiLM 调制输出严格单调 32 分位 $Z_\theta(s, r)$ |
| **Q9** | 4B 轨迹采数与 OOD 覆盖 | `bench quantile-data` 多构筑矩阵采 2,000–5,000 局：**80% 主力策略 + 20% 探索（Top-3 随机动作与合法 `T23/T47` 转成）**，按局严格留出未见卡组/种马/转成作独立 OOD 验证集 |
| **Q10** | 4C 树算法与残局收口 | 显式 2–3 步 Chance-Node Expectimax + 分层确定性 CRN 采样 + 32 分位等权混合回传 + 残局直达精确终局分退化分布 + 可选末 $H$ 回合真实 rollout 校验开关；Afterstate 切点定在「`Stage::Begin` 结束、`Stage::Distribute` 开始前」 |
| **Q11** | 4D 离线闭环优先 | 先打通 `matsuri-core` 离线冲榜闭环（`T23` 20 种 / `T47` 含 `401+801` 约束至多 6 种合法转成枚举 + 全 120/24 教诲 Critic 评估 + 4C 树精修，默认关闭）；在线小黑板协议与面板展示后置 |

---

## 2. 依赖拓扑与模块边界

### 2.1 四期依赖拓扑

```mermaid
flowchart TD
    BASE["Wave 0-3 基线 (753b9d6)"]
    W4A1["4A.1 umaai_next: SearchScheme::Sh + ranker 钩子"]
    W4A2["4A.2 matsuri-core/tools: scheme 接线 + PairedQuantileSh + audit_search"]
    W4A3["4A.3 73300 双端 A/B 验收 + 切默认 Sh(4096) + 重录基线"]
    W4B1["4B.1 features.rs + bench quantile-data (80/20 探索)"]
    W4B2["4B.2 train_quantile_critic.py (Slot-ResNet + FiLM r) + critic.rs"]
    W4B3["4B.3 校准/对齐验收 + 全 120 教诲 Critic 初筛 1-ply 实战验真"]
    W4C["4C tree.rs: 2-3 步 Chance-Node 分布树 + 32 分位混合回传"]
    W4D["4D 动态 T23/T47 转成枚举 + 全 120 教诲联合评估 + 树精修"]
    OPT["条件扩展 (主线外): 风险条件策略先验 pi_phi"]

    BASE --> W4A1 --> W4A2 --> W4A3
    W4A3 --> W4B1 --> W4B2 --> W4B3
    W4B3 --> W4C --> W4D
    W4C -. "仅 D=3 吞吐遇瓶颈时触发" .-> OPT
```

### 2.2 目标模块分层与无环约束

```text
umaai_next/umasim::search  (通用搜索原语，零剧本/D-ARC 语义)
  ├─ config.rs      (+ SearchScheme::Ucb | Sh)
  ├─ result.rs      (+ SearchOutput::with_terminals_and_best)
  └─ flat_search.rs (+ search_with_terminal_and_ranker / search_with_ranker + ShRoundView + SearchProbe.sh_rounds)

matsuri-core  (单向无环、零外部神经网络依赖)
  ├─ game/          (+ advice.rs 合法 T23/T47 转成枚举与执行，不反向依赖 search/tree/critic)
  ├─ features.rs    (纯函数叶模块：MatsuriGame Afterstate -> AfterstateFeatures)
  ├─ critic.rs      (纯计算叶模块：QuantileCritic 权重加载 + f32 前向 + QuantileDist)
  ├─ risk_config.rs (D-ARC 配置与诊断 DTO；排序计算已下沉 umaai_next/umasim)
  ├─ luck.rs        (不变)
  ├─ tree.rs        (深模块：2-3 步 Chance-Node Expectimax + 分位混合回传)
  └─ search.rs      (统一外观：路由 FlatSearch(Ucb/Sh + PairedQuantileSh) 或 TreeSearch，维持 Trainer 窄契约)
```

- **模块边界硬守则**：`features.rs`、`critic.rs`、`darc.rs` 保持无状态/只读叶模块；`game/` 不引入对 `features`/`critic`/`tree`/`search` 的反向依赖；`tree.rs` 仅经 `game/` 公开只读方法与阶段推进原语驱动模拟，不暴露私有字段。
- **跨仓与 ADR 纪律**：遵循 [`ADR-0004`](adr/已采纳/0004-已采纳-引擎零侵入与跨仓边界.md)，`umaai_next/` 独立分支验收后推进主仓 submodule；4A 切默认 `Sh`、4B/4C 落地 `QuantileCritic` 与 `tree.rs` 时，按 [`agents/domain.md`](agents/domain.md) 新增演进 ADR 更新 [`ADR-0008`](adr/已采纳/0008-已采纳-FlatSearch搜索范式与无叶估基策.md)。

---

## 3. 分期路线与里程碑门禁

### Wave 4A — 引擎级 CRN 配对 SH 与 `PairedQuantileSh`（状态：已完成，2026-12-03 收口）

**目标**：终局仅在同 $n$ 存活候选间配对比较以消除 UCB 倒挂；用通用 `ranker` 打通 `PairedQuantileSh` 解除 D-ARC 均匀采样 3–4× 算力瓶颈；`sh` 下统一收口 `Train`/`Event`/`Advice`。

- **4A.1（`umaai_next/`）**：已合并入上游 `main`（PR #3，`ea5422e`）
  - `SearchConfig` 新增 `#[serde(default)] pub scheme: SearchScheme`（默认 `Ucb`），`SearchScheme::Sh { target_n, eliminate_z, final_z }`（推荐 `1.0` / `1.5`）；
  - `SearchOutput::with_terminals_and_best` 限定 `best_action_idx` 落在存活集内；
  - `FlatSearch` 新增 `search_with_terminal_and_ranker` / `search_with_ranker`、`ShRoundView`、`ShRanking`、`SearchProbe.sh_rounds`，同轮存活者共享 CRN 偏移、失败槽写 `None` 不压缩、保证有界收敛与并串行逐位一致；
  - **门禁**：`umasim` 86 passed（含 8 项 SH/UCB 新单测）、`fmt --check` 与 `clippy -D warnings` 全绿。
- **4A.2（`matsuri-core` / `matsuri-tools`）**：已完成接线（同步至最新 `fix/advice-luck-and-stage` 与上游 `umaai_next` `ea5422e`）
  - [`config.rs`](../crates/matsuri-core/src/config.rs) / [`matsuri_config.toml`](../data/matsuri_config.toml) 新增 `SearchSchemeKind`（保持默认 `"ucb"` + `8192`）；
  - [`search.rs`](../crates/matsuri-core/src/search.rs) 接入 `PairedQuantileSh`（第 1 轮冻结 $(\lambda, \delta, \text{Gate})$；$\lambda=0$ 走完整均值守卫，$\lambda>0$ 走 `darc::rank` 并跳过纯均值 `final_z`），`Advice` 在 `sh` 下直传启发式 Top-32 进引擎 SH（保留被淘汰 `hand_index` 供 `LuckTracker` 使用）；
  - [`audit_search.rs`](../crates/matsuri-tools/src/bin/audit_search.rs) 新增 `--scheme ucb|sh`，输出终局翻转率、早轮真最优误杀率与配对统计；
  - **门禁**：全 workspace 单测 / `clippy -D warnings` / `fmt --check` / `test_verify_tools.py`（17/17）全绿。
- **4A.3（固定根审计 + 300 对 CRN 实测与最终裁决）**：已完成
  - **固定根审计**（T10 / T32 / T50 × 20 种子 × 3 预算 = 180 次 SH 跑测）：`r0_elim_rate = 0.0000`、`final_elim_rate = 0.0000`；胶着 T50（前二真值差 `18.4`）上 `SH(4096)` 遗憾值优于 `UCB(4096)`（`2.76` vs `3.68`）。
  - **Colab 同种子块 300 对 CRN 横向验证**（`73300..73399`，每组 100 完整配对、0 丢弃）：
    - `UCB(8192)`（默认基线）：均分 `86435.5`，相对耗时 `1.000×`（`625.3s`）；
    - `SH(3072)` vs `UCB(8192)`：均分 `86339.6`（`-95.9`，`t = -0.96`，`shadow -262.4*` 显著回退，P90 `-250.7` / P99 `-225.6`），相对耗时 `1.014×`；
    - `SH(4096)` vs `UCB(8192)`：均分 `86457.9`（`+22.4`，`t = +0.20`，`48W/52L`），相对耗时 `1.399×`；
    - **`D-ARC + PairedQuantileSh(4096)` vs `D-ARC + Uniform(4096)`**：均分 `86470.3` vs `86341.7`（**`+128.6`，`t = +1.08`，`59W/38L/3T`，全场最高**），全分位抬升（P50 `+114.5` / P90 `+412.7` / P95 `+233.8` / P99 `+620.9`），`main`（`+196.7`）与 `shadow`（`+54.9`，P90 `+665.0`）双正向，且整局快于 `Uniform(4096)` **`1.099×`**（`795.7s` vs `874.2s`）。
  - **收口裁决**：纯均值默认档**维持 `scheme = "ucb"` + `search_n = 8192`**（保留最佳算力/得分前沿、零基线位移）；**`scheme = "sh"` + `search_n = 4096`** 确立为 D-ARC 官方推荐配对档；4B–4D 暂缓搁置。

### Wave 4B — Afterstate 特征 + $r$-条件化分位评论家 $Z_\theta(s, r)$（状态：暂缓）

**目标**：构建对 `pt_favor_rate ∈ [1.0, 5.5]` 线性解耦、严格单调、零外部推理依赖的 32 分位叶估网络。

- **4B.1 特征与采数**：
  - `crates/matsuri-core/src/features.rs`：在「`Stage::Begin` 结束、`Stage::Distribute` 开始前」提取定长零堆分配 `AfterstateFeatures`（全局 58 维 + 5 槽 × 22 维 = 168 维，附 `FEATURE_LAYOUT_HASH`；不含 `pt_favor_rate`）；
  - [`bench/`](../crates/matsuri-tools/src/bin/bench/) 新增 `bench quantile-data`：多构筑矩阵采 2,000–5,000 局（80% 主力 + 20% 探索），落盘无 $r$ 绑定双分量 `(final_official_score, final_pt_score, r_beh)` `.qdata`，按 `game_id` 严格划分 Train / Val / Test-OOD（含未见卡组/种马/转成）。
- **4B.2 训练与纯 Rust 推理**：
  - `scripts/train_quantile_critic.py`：Slot-Equivariant 编码 + 3 层 Pre-LN SiLU ResNet + FiLM $r$ 调制 + 严格单调 32 分位输出（Quantile Huber Loss，batch 动态采样 $r$），导出自描述 `data/quantile_critic.bin`（`MQCRITIC` + `FEATURE_LAYOUT_HASH`）；
  - `crates/matsuri-core/src/critic.rs`：纯 Rust 零依赖 `f32` 前向 `QuantileCritic` 与 `QuantileDist`（`degenerate`/`mean`/`median`/`ucvar`/`mix_equal`）。
- **4B.3 验收门禁**：
  - Rust vs PyTorch 最大绝对误差 `< 1e-4`；单次特征 + 推理 `< 60 µs`；
  - 留出测试集（含 OOD）在 $r \in \{1.0, 2.0, 3.5, 5.0\}$ 下 P50 MAE 显著优于手写启发式，P10/P50/P90/P95 覆盖率校准误差 `< 2.5%`；
  - **1-ply 实战闭环验真**：教诲窗口用 `QuantileCritic` 对全 120/24 排列打分筛 Top-16/32 送入 4A SH，配对 A/B 验证非劣且能召回高上限方案后再启动 4C。

### Wave 4C — 深度 2–3 步截断随机树（状态：待启动）

**目标**：突破 1-ply 天花板，原生发现跨 2–3 回合的留满槽锁人、彩圈/701/801 连携与合宿/URA 前夕布局。

- **设计契约**：
  - 完全落在 `crates/matsuri-core/src/tree.rs`，`umaai_next/` 零侵入；`[search.tree]` 默认关闭；
  - 根节点由输入 `rng` 派生确定性 CRN 种子表，优先复用 `umasim::search::par` 实现并串行逐位一致；
  - Chance Node 推进至下回合 Afterstate：终局直返 `QuantileDist::degenerate`，达 `max_depth` 调 `QuantileCritic::predict`（或可选末 $H$ 回合真实 rollout 校验），否则展开 $M_d$ 个 CRN 子分支并经 `QuantileDist::mix_equal` 回传完整 32 分位分布；
  - 非根 Decision Node 经 `inner_action_topk` 预筛后按根风险预算 $\lambda(s_0)$ 择优，复用 [`darc.md`](darc.md) 数学原语。
- **验收门禁**：
  - 确定性、`mix_equal` 守恒/单调、`D=1` 退化、残局精确终局 4 类单测全绿；
  - 500–2,000 局配对 A/B（`D=2`/`D=3` vs 4A `SH(4096)`）：Mean/P50 持平或提升（P50 降幅 `< 50` 分），P90/P95/P99 显著抬升，复盘确认跨回合连携行为自然涌现。

### Wave 4D — 离线动态转成 + 全 120 教诲分布评估（状态：待启动）

**目标**：解除 `T23/T47` 静态转成预设与教诲近视初筛约束，完成离线冲榜闭环（在线 UI 与小黑板展示后置）。

- **设计契约**：
  - [`game/advice.rs`](../crates/matsuri-core/src/game/advice.rs) 新增 `FusionPlan`、`legal_fusion_plans`（T23 20 种、T47 受 `401+801` 约束至多 6 种）与 `apply_fusion_plan`；
  - `[search.dynamic_fusion]` 默认关闭；开启时在普通教诲窗口（120/24 排列）与转成窗口（`T23: 20×120` / `T47: ≤6×24`）采用「阶段 1 Critic 全量毫秒级初筛 Top-K → 阶段 2 4C 树 / 4A SH 精修」。
- **条件扩展（主线外）**：风险条件化策略先验 $\pi_\phi(a \mid s, \lambda)$ 默认不实施；仅当 4C `D=3` 在千局配对中出现吞吐瓶颈且 `inner_action_topk` 静态剪枝造成明显遗憾时单独立项。
- **验收门禁**：≥ 1,000 局标准全分布 + 顺风种子块配对 A/B（4D vs 4C 静态转成）验证 P50 稳固、P90/P95/P99 进一步拉开，且 `T23/T47` 选择随 $\lambda$ 分位自适应分化。

---

## 4. 通用工程门禁与双端验证

每子步严格顺序执行（避免与 `target/` 锁冲突）：

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
deslop-please --allow .deslop-please.allow
python -m unittest scripts/test_verify_tools.py -v   # 涉及 scripts/ 改动时
```

- 双端配对验证沿用无云盘工具链：[`search_check.py`](../scripts/search_check.py)、[`colab_verify.py`](../scripts/colab_verify.py)、[`merge_verify.py`](../scripts/merge_verify.py)、[`merge_luck.py`](../scripts/merge_luck.py)。
