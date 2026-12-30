# benchmark/ — 基准与测卡数据

本目录存放**基准门禁数据、测卡夹具与试验结论归档**。需要留存的结论 `.md` 统一落盘至 `benchmark/_local/<主题>/`；`logs/` 仅用于运行期输出（`data/ai_config.toml` `[record].root`）。

## 目录分工

| 路径 | 跟踪状态 | 用途与说明 |
|---|---|---|
| `README.md` | ✅ 跟踪 | 本文件：目录分工、定卡/扫参门禁与种子块规范 |
| `baselines/` | ✅ 跟踪 | `a-normal.json` / `b-ideal.json` 与 [`baselines/README.md`](baselines/README.md)；`bench baseline` 门禁及 `repo_baselines_parse` 自检对象 |
| `decks/` | ✅ 跟踪 | 长期卡组夹具（`measured` / `panel` / `speed_build` / `stamina_build` / `wisdom_build.csv`），供 `cardtest` 与 `ga_trainer.py` 读取 |
| `_local/**/*.md` | ✅ 跟踪 | 实验结论归档（`.gitignore` `!` 例外放行）。历史记录中偶见的 `logs/<X>`、`baselines/*.json`、`decks/<夹具>.csv` 旧路径分别对应 `_local/<X>`、`baselines/*.json`、`decks/<夹具>.csv` |
| `_local/` 其余文件 | ❌ 忽略 | 原始 CSV / TXT / 帧数据等临时试验产物（`.gitignore` 过滤） |

## 定卡、扫参与种子块规范

- **定卡方法（单卡控制变量）**：固定其余 5 个位置，每次只换 1 个槽位；按 build × 类型/槽位做配对排名，先选主卡组并保留影子卡组对照。
- **判据门禁**：「独立块 95% CI 不跨零 + 影子卡组同向」才允许落入 `data/matsuri_config.toml` 的 `[decks.*]`，遵循「换卡与换参分开」原则。
- **配置入口**：测卡与扫参通过 `cardtest` / `bench` 的 `--matsuri-config` 传入变体配置（`matsuri-cli` 仅读取默认配置）。

| 用途 | 已分配种子块 |
|---|---|
| 基线重录（`a-normal` / `b-ideal`） | `73200`（+ `93000` 独立复核） |
| 定卡排名 / 定卡确认 | `85000–85999` / `86000–86999` |
| 扫参初筛 / 精修复核 / 留出确认 | `87000–89999` / `90000–90999` / `91000–92999` |
| GA `run2`（default）选择 / 复核 / 验收 | `5,000,000+` / `6,000,000` / `7,000,000` |
| GA `run3` 耐（+10M）/ 智（+20M） | `15,000,000+` / `16M` / `17M`；`25,000,000+` / `26M` / `27M` |
| 搜索档验收（N=8192） | `30,000,000–30,000,099`（2026-12-16 正式对照）；独立种子复核块待分配并登记 |
| 搜索档 N=1024 参数测试（基线 + SAU 同种子扫描） | `30,000,100–30,000,599`（2026-12-17 登记并跑完：5 卡组 × 500 局基线 + SAU 两臂；调参试点复用前 20 种子 × 3 非盲测档，见 race_sau.md §6.8） |
| 搜索档 N=1024 参照组初筛（Baseline D-ARC vs P0 vs APEX） | `30,001,000–30,001,199`（5 卡组 × 200 局；16 局冒烟复用前 16 种子） |
| 搜索档 N=8192 独立复核（`darc_base` / `apex_base` / `apex_dual_peak` / `v4_v2_final`） | `30,001,500–30,001,599`（2026-12-21/22 跑完：5 卡组 × 100 局） |
| 搜索档 N=8192 新版代码 APEX 复核（2 臂：`darc_base` / `apex_dual_peak`，`add9098` 旧双头口径） | `30,001,600–30,001,699`（2026-12-22 跑完：5 卡组 × 100 局，见 `_local/apex_rerun_20261222/README.md`） |
| P1 / v4 冲顶 Rollout 无搜索自检（`--search-n 0`） | `30,002,000–30,004,047`（5 卡组 × 2,048 局） |
| P1 / v4 冲顶 Rollout 搜索档初筛（`N=1024`） | `30,005,000–30,005,199`（5 卡组 × 200 局；先 100 局漏斗验真） |
| P1 / v4 离线 ExIt 与 RL 训练自博弈块 | `40,000,000–49,999,999`（仅 3 主卡组训练，严禁触碰影子卡组；`45M/46M` 为 Gen-1/Gen-2 APEX ExIt，`47M/48M` 为 v4/v2 纯高 $K$ PKPO） |

## 延伸指针

- 基线复跑与重录纪律：[`baselines/README.md`](baselines/README.md)
- 测试清单与基线快照：[`docs/tests_overview.md`](../docs/tests_overview.md)
- 性能剖面与火焰图（`bench prof` 缺省输出至 `_local/perf/`）：[`docs/perf_profiling.md`](../docs/perf_profiling.md)

## 搜索蒸馏权重

数据目录按搜索方案分置两套蒸馏与教诲权重（与 `matsuri_config.toml` 同目录，存在才加载；权重**不写进** `matsuri_config.toml`，配置里出现 `[distilled]` 段会严格报错）：

- **APEX / 默认方案**（`[search.apex] enabled = true`）：自动载入 `data/distilled_apex.toml`（1,985 参 v4 冲顶动作残差头）与 `data/advice_head_apex.toml`（1,217 参 v2 冲顶教诲宏观排序头）。
- **D-ARC 备选方案**（`[search.apex] enabled = false`、`[search.darc] enabled = true`）：自动载入 `data/distilled_darc.toml`（1,985 参 v4 均值动作残差头）与 `data/advice_head_darc.toml`（1,217 参 v2 均值教诲宏观排序头）。

普通动作残差头在守门链之后对普通动作打分叠加经 `±1500` 安全限幅的 MLP 残差（教诲、事件与守门分支不叠加；合宿、低体力与低干劲均已放行至打分+残差层）；配置带权重时，离线（`bench` / `cardtest` / `sweep`）与在线（`matsuri-cli`）全链路（含搜索 `fallback` 与 rollout 教师）自动启用对应方案权重。

```shell
cargo build --locked --release -p matsuri-tools --bin bench
# 默认：按当前配置方案载入对应权重（默认 APEX -> *_apex.toml）
./target/release/bench game --search-n 0 --uma 105902 --seed 500000 --games 2048
# 纯手写对照
./target/release/bench game --search-n 0 --no-distilled --uma 105902 --seed 500000 --games 2048
# 外部权重覆盖（实验；支持 TOML/JSON，与 --search-n >0 互斥）
./target/release/bench game --distilled-policy data/distilled_darc.toml --uma 105902 --seed 500000 --games 2048
# 搜索档 rollout 独立权重覆盖（实验；仅替换 rollout 教师，保持根部 fallback 与运气锚点不变）
./target/release/bench game --search-n 1024 --rollout-distilled data/distilled_apex.toml --rollout-advice-head data/advice_head_apex.toml --seed 30005000 --games 100
```

- 结构（`crates/matsuri-core/src/heads/distilled_head.rs`）：`State (24) + Cand (21) + group_bias[15][32] → ReLU(32) → clamp(±1500)`（1,985 个 `f32` 参数，0 堆分配，标准化已融合进首层权重，非训练动作走 9 维稀疏快路径）。`State` 含回合、体力、干劲、合宿状态与倒计时、检查点缺口与倒计时、友人段数与可用性、异常标记、五维最小上限余量、最高彩圈数、及演目/融合/技能池剩余容量与技能点/高光/待触发演目等全局进度；`Cand` 含五维/PT 期望增益、预期体力变化与溢出、失败率、彩圈、演目缺口、同回合相对手写差（`hand_gap_to_best` / `hand_gap_to_best_train`）、及演目满槽溢出/人头/未满演目等局部上下文。
- 教诲结构（`crates/matsuri-core/src/heads/advice_head.rs`）：`Global (7) + Act (14) + Effect (15) → ReLU(32) → 1`（1,217 个 `f32` 参数，三级预计算 `G → A → E` 零跳过、0 堆分配，覆盖五维缺口/上限余量、友人/合宿进度、阶段内进度与待融合窗口标记）。
- 与 `[decks.*.trainer.weights]` **不是同一层参数**：weights 是手写 base 的内部换算，本段是叠加在 base 之上的动作级残差，两者联合校准、不可互相折算。
- 覆盖目录放同方案名文件（如 `distilled_apex.toml` / `distilled_darc.toml` / `advice_head_{apex,darc}.toml`）可整段替换权重（不必改默认层）；未放则沿用默认层。
- 训练来源：3 套主卡组经两轮 APEX ExIt（`45.5M` Gen-1 → `46.5M` Gen-2，每卡组 100 局，`N=2048`）生成轨迹；`*_darc.toml` 由同批 Gen-2 轨迹按低方差官方均分（`mean_score` / `q_mean`）ListNet 拟合；`*_apex.toml` 由 Gen-2 均值头热启，经 `scripts/train_peak_rollout.py`（纯 PKPO `K=6, beta_kl=0.005, temp=50, 30 iters`）与 `scripts/train_peak_advice.py`（纯 PKPO `K=8, beta_kl=0.04, temp=40, 12 iters`）冲顶重训；`wisdom_shadow` / `stamina_shadow` 全程零泄漏盲测。
- 验收种子块：`500,000–541,999`（14 组 × 2048）与 `3,100,000–3,141,999`（独立复核），不得与定卡 / 扫参 / 基线块复用。
