# 会话交接（二期 P1-b：复用 PKPO + CeSoR 管线重训教诲宏观头 `AdviceHead`）

> 更新：2026-12-20。下一阶段重心：**P1-b（复用 P1-a 已验证的纯栈 PKPO + CeSoR 管线，对 769 参教诲宏观排序头 `AdviceHead` 做冲顶重训）**；剧本通用待办见 [todo.md](todo.md)，架构债口径见 [ADR-0011](adr/已采纳/0011-已采纳-模块环与字段泄漏收敛方案.md)。

---

## 1. 当前基线与 P1-a 已完成状态

新会话开工前先在两仓跑 `git status --short` 与 `git log --oneline -5`：
- **引擎子模块 `umaai_next/`**（分支 `feat/if-paired-j-race`，`027cdeb` + `69bc219`）：本轮零改动、工作树干净（待二期 P1 全闭环后再统一提 PR）。
- **主仓 `umaai-matsuri`**（分支 `sync_upstream_step_dp`）：本轮 P1-a 改动已通过全量门禁，待提交（`benchmark/_local/` 原始数据与本地报告保持未入库）：
  - **Rollout 权重解耦**：[`crates/matsuri-core/src/config.rs`](../crates/matsuri-core/src/config.rs)（`MatsuriConfig.rollout_distilled`）、[`crates/matsuri-core/src/trainer.rs`](../crates/matsuri-core/src/trainer.rs)（`MatsuriTrainer::for_rollout`）、[`crates/matsuri-core/src/search/trainer.rs`](../crates/matsuri-core/src/search/trainer.rs)（5 处 rollout 教师改用 `for_rollout`，根部 `fallback` / 运气锚点保持隔离）与单测。
  - **并行采样器与 CLI**：[`crates/matsuri-tools/src/bin/bench/game.rs`](../crates/matsuri-tools/src/bin/bench/game.rs)（`--rollout-distilled <path>`）、[`crates/matsuri-tools/src/bin/bench/rl_sample.rs`](../crates/matsuri-tools/src/bin/bench/rl_sample.rs)（`bench rl-sample`，`std::thread::scope` 零新依赖并行导出 `.rlsamp` v1）。
  - **纯 NumPy 训练与单测**：[`scripts/train_peak_rollout.py`](../scripts/train_peak_rollout.py)（精确无偏连续 $\max@K$ LOO + CeSoR + PPO-Clip + 反向 KL 锚定，硬编码禁止影子卡组入训）与 [`scripts/test_peak_rollout.py`](../scripts/test_peak_rollout.py)。
  - **种子块登记**：[`benchmark/README.md`](../benchmark/README.md) 已登记 P1 训练块 `40,000,000–49,999,999`、无搜索初筛块 `30,002,000–30,004,047`、`N=1024` 初筛块 `30,005,000–30,005,199`（预留复核块 `30,001,500–30,001,699` 未动用）。

### P1-a 核心实测结论（为何接着推进 P1-b 教诲头）
本地最优权重已产出在 `benchmark/_local/p1_peak_rollout/distilled_peak.toml`（即 `k16_kl005/final.toml`，探索温度 `temp=50`，`beta_kl=0.005`）：
- **4 臂归因证伪 `K=1` 均值 RL**（`N=1024`, 500 对局，`stage3b_n1024/report_apex_4arm_100.md`）：`K=1` 在 0-ply 均分最高（`+611.2`），进 `APEX(2500)` 搜索后 6/6 全负（`Mean -17.1`, `BoN(20) -98.0`）；`k16_kl005` 全面胜出，证明 **`max@K` 冲顶训练是真实传导杠杆**。
- **1,000 对局扩样验证**（`N=1024`, 5 卡组 × 200 局，`30,005,000..30,005,199`，`stage3b_n1024_200/report_apex_200.md`）：
  - **全 5 档聚合**：**Mean `+162.5 [+63.7, +261.2]`（`t = +3.23`, `p ≈ 0.0012`）**、**P50 `+197.0*`**、**W/L `552/447/1`**（5/5 胜率 >50%）、墙钟 **`-0.3%`**、零早退（`0/1000`）；
  - **双盲测影子卡组（400 对局）**：Mean **`+294.3 [+130.3, +458.3]`**、P50 **`+328.5*`**、P90 `+196.4`、P95 `+79.0`（独立后半段 200 对局 6/6 全正 `ALL_POSITIVE`，`BoN(20) +309.6`）；
  - **进入 P1-b 的直接动因**：普通训练面在已深度调优的 `default` / `stamina_build` 上已逼近 1-ply 饱和（`wisdom_build` 则实现 `BoN(20) +345.5*` / `P99 +722.6*` 突破），而全 120 教诲分配（尤其是 701/801 高方差协同）目前仍由旧线性 PT 时期拟合的均值头 `data/advice_head.toml` 驱动，是剩余最高杠杆面。

---

## 2. 下一阶段（P1-b）：`AdviceHead` 冲顶重训入口与复用蓝图

### 关键代码入口（开工必读）
| 模块 | 路径 | 作用与复用点 |
|---|---|---|
| 769 参教诲宏观头 | [`crates/matsuri-core/src/heads/advice_head.rs`](../crates/matsuri-core/src/heads/advice_head.rs) | `30 → 24 → 1` ReLU MLP（`w1[24][30], b1[24], w2[24], b2`），5×5 槽矩阵打分，120/24 排列求和，0 堆分配 |
| 特征提取现成接口 | [`crates/matsuri-core/src/trainer.rs`](../crates/matsuri-core/src/trainer.rs#L106) | `MatsuriTrainer::extract_advice_slot_features(&self, game)` 已直接输出 `[[[f32; 30]; 5]; 5]` |
| 现有教诲头拟合脚本 | [`scripts/fit_macro_advice.py`](../scripts/fit_macro_advice.py) | 现行 ListNet 拟合与 `data/advice_head.toml` TOML 导出格式（可复用导出与校验） |
| P1-a 采样与训练管线 | [`crates/matsuri-tools/src/bin/bench/rl_sample.rs`](../crates/matsuri-tools/src/bin/bench/rl_sample.rs)、[`scripts/train_peak_rollout.py`](../scripts/train_peak_rollout.py) | 直接复用 `std::thread::scope` 并行框架、`pkpo_max_k_loo_advantages`、`resolve_k_schedule`、`clip_grad_norm`、PPO-Clip + 反向 KL 锚定逻辑 |
| 搜索 rollout 隔离接缝 | [`crates/matsuri-core/src/config.rs`](../crates/matsuri-core/src/config.rs)、[`crates/matsuri-core/src/search/trainer.rs`](../crates/matsuri-core/src/search/trainer.rs) | 可仿照 `rollout_distilled` 增加 `rollout_advice_head` 与 `--rollout-advice-head <path>`（注意现有 `bench game --advice-head` 会全局替换） |

### P1-b 数学与实现关键差异（比 P1-a 更轻更快）
1. **无 `hand_base` 残差项**：`AdviceHead` 直接输出 5×5 槽位得分矩阵 $S_{a, s}$，每个合法排列 $\pi_p$（T0/T11/T23/T35 共 120 个，T47/T59 在 801 锁定下为 24 个）的总分为 $\sum_{a=0}^4 S_{a, \pi_p(a)}$；反向传播只需将排列梯度 `d_logit[p]` 按 `P[p, a]` scatter-add 回 5×5 矩阵 `d_S`，再对 25 个槽位特征做标准 `30 → 24 → 1` MLP 反传。
2. **极速迭代**：每局仅 **6 个教诲窗口**（普通训练有 ~50 步）且仅 **769 参数**，单轮 3 主卡组 × 2,048 局仅 ~3.7 万窗口，纯 NumPy 单轮更新预计 **1–2 秒**；开工前务必先对教诲窗口标定一次 Softmax 探索温度 $\tau_{\text{adv}}$（避免复用普通训练的 `50` 导致过噪或过尖）。
3. **小样本评估建议**：阶段 A 实测表明 `N=200/档` 下单点 P95 与未去中心化 Pooled P95 噪声大且受跨卡组底分差截断影响，验收时建议同时看 **Mean / P50 / 去中心化 `BoN(20)` 与 `Top-10% CVaR` / 5 档宏均**。

### 下轮 `/grill-me` 前沿（待用户拍板）
1. **P1-b 采样基策**：训练 `AdviceHead` 时，普通训练面固定在默认 `data/distilled.toml`（严格单变量归因）还是叠加已验真的 `distilled_peak.toml`（联合协同优化）？
2. **搜索内作用面**：`rollout_advice_head` 只替换 5 处 rollout 教师，还是同时替换根部 `advice_coarse` 的手写 Top-48 预筛头？
3. **目标 $K$ 与窗口范围**：沿用 `K=1` 对照 + `K=16`（CeSoR）？是否维持 T47/T59 的 801 锁定 24 排列竞争集？
4. **最终合入与复核节奏**：P1-b 完成后再将 `distilled_peak` + `advice_head_peak` 一起在预留块 `30,001,500–30,001,699` 跑 `APEX` + `D-ARC` 最终独立复核并决定配置晋级与 `umaai_next` PR。

---

## 3. 保留未决项与环境避坑

- **既有未决**：U1 启动器 Windows 烟测（[release.md](release.md)）、U3 剧本待办（[todo.md](todo.md)）、U4 上游 SAU 归档口径（[race_sau.md](race_sau.md)）。
- **环境与工具纪律**：
  - Windows PowerShell 5.1（禁用 `&&`/`||`，用 `;` 与 `$LASTEXITCODE`）；Python 3.14 + NumPy 2.5.4（无 PyTorch/SciPy）；
  - `deslop-please` 路径为 `$env:USERPROFILE\.cargo\bin\deslop-please.exe`，与 `cargo` 共用 `target/` 锁须严格串行；
  - `bench --matsuri-config <path>` 按**完整配置文件**加载；`bench game` 跑测独占单进程保墙钟；原始数据与本地报告留 `benchmark/_local/` 不入库。
