//! FlatSearch 搜索训练员（ramen 式集成层）
//!
//! 决策面三类，全部走引擎 `FlatSearch`（扁平 MC + UCB + CRN），由
//! `matsuri_config [search]` 的 `search_n` 与开关控制：
//! - Train 主动作：`FlatSearch::search`，候选全量（ramen 口径，不剪枝）；
//! - 教诲分配：手写价值矩阵先剪到 top-16，再对子集搜索；
//! - 事件选项：`FlatSearch::search_with` + dummy action token，应用当前选项后
//!   从 `event_queue` 的下一个事件继续（`event_cursor` 留在局面上）。
//!
//! `search_n` 是**每个候选**的 rollout 次数（引擎口径）。搜索 interval 内全部
//! `diag!` 由引擎 `DiagGuard` 静默，结束后只打一行摘要。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, bail};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use umaai_core::Data;
use umaai_core::gamedata::{EventChoice, EventData};
use umasim::game::{Game, Trainer, UmaFlagsExt};
use umasim::search::{
    FlatSearch, FlatSearchGame, OrderedRollouts, RolloutOutcome, SearchConfig, SearchOutput,
    SearchProbe,
};

use crate::config::{MatsuriConfig, SearchScopeConfig};
use crate::darc::{BaselineHistory, DarcConfig, Gate as DarcGate};
use crate::diag;
use crate::game::{Action, MatsuriGame};
use crate::trainer::MatsuriTrainer;

/// 两段教诲 Successive Halving 粗筛候选宽度
const ADVICE_COARSE_TOPK: usize = 32;
/// 两段教诲 Successive Halving 粗筛单候选 rollout 上限
const ADVICE_COARSE_N: usize = 256;
/// 两段教诲 Successive Halving 精筛基础保送人数
const ADVICE_FINE_TOPK: usize = 8;
/// 两段教诲 Successive Halving 精筛置信扩容上限
const ADVICE_FINE_MAX: usize = 10;
/// 两段教诲 Successive Halving 边界置信保留 Z 阈值
const ADVICE_ELIMINATE_Z: f64 = 1.0;
/// 事件搜索最多支持的候选数（dummy token 容量：5 个 Train + 5 个 ActTrain）
const EVENT_MAX_CHOICES: usize = 10;

umasim::define_terminal_record!(
    /// 一次 rollout 的终局五维 / PT / 官方评分（只做观测展示，不参与搜索排序）
    MatsuriTerminal,
    /// 逐候选终局统计
    MatsuriTerminalStats {
        speed => { key: "speed", label: "速度", unit: "status" },
        stamina => { key: "stamina", label: "耐力", unit: "status" },
        power => { key: "power", label: "力量", unit: "status" },
        guts => { key: "guts", label: "根性", unit: "status" },
        wisdom => { key: "wisdom", label: "智力", unit: "status" },
        pt => { key: "pt", label: "PT", unit: "pt" },
        career_failed => { key: "career_failed", label: "育成失败", unit: "flag" },
        official_score => { key: "official_score", label: "官方评分", unit: "score" },
    }
);

impl MatsuriTerminal {
    /// 从终局局面提取展示用事实（`total_pt` / `calc_score` 失败只影响展示，记 0）
    fn of(game: &MatsuriGame) -> Self {
        let five = game.uma().five_status;
        Self {
            speed: f64::from(five[0]),
            stamina: f64::from(five[1]),
            power: f64::from(five[2]),
            guts: f64::from(five[3]),
            wisdom: f64::from(five[4]),
            pt: f64::from(game.uma().total_pt().unwrap_or(0)),
            // 育成失败（自选赛未达标）是合法终局，不是 rollout 错误；单独记一维供在线告警
            career_failed: if game.career_failed { 1.0 } else { 0.0 },
            // 官方终局评分（直接取 `calc_score`，不经 PT 偏好折算，供 TD 运气与 P90 统计）
            official_score: f64::from(game.uma().calc_score().unwrap_or(0)),
        }
    }
}

/// 搜索结果收口所需的动作元信息
struct ChoiceMeta {
    chosen: usize,
    hand_index: usize,
    unbiased_official_score: Option<f64>,
}

/// 候选按搜索次数加权的期望分（与 `DecisionRecord::baseline_score` 同口径）
fn weighted_baseline(candidates: &[SearchCandidate]) -> f64 {
    let (sum_score, sum_score_n, total_n) = candidates.iter().fold((0.0, 0.0, 0u32), |acc, c| {
        (
            acc.0 + c.score,
            acc.1 + c.score * f64::from(c.n),
            acc.2 + c.n,
        )
    });
    if candidates.is_empty() {
        return 0.0;
    }
    if total_n == 0 {
        sum_score / candidates.len() as f64
    } else {
        sum_score_n / f64::from(total_n)
    }
}

/// **单局终局分的标准差**（候选样本方差按搜索次数加权的合并）
///
/// `sqrt(Σ nᵢσᵢ² / N)`：语义是「照着搜索选出的走法打一局，终局得分相对期望的典型波动」，
/// 不随搜索预算收敛（「期望分本身估得准不准」是另一回事，不在本字段里）。在线运气行的
/// 「期望 ±σ」用它——玩家关心的是终局落在哪个区间，而不是期望分本身估得有多准。
fn pooled_stdev(candidates: &[SearchCandidate]) -> f64 {
    let total_n: f64 = candidates.iter().map(|c| f64::from(c.n)).sum();
    if candidates.is_empty() || total_n <= 0.0 {
        return 0.0;
    }
    let variance: f64 = candidates
        .iter()
        .map(|c| f64::from(c.n) * c.stdev * c.stdev)
        .sum();
    (variance / total_n).sqrt()
}

/// 终局 PT 数（原始值，非分数）的样本数加权均值——官方口径换算用
fn weighted_pt(candidates: &[SearchCandidate]) -> f64 {
    let total_n: f64 = candidates.iter().map(|c| f64::from(c.n)).sum();
    if candidates.is_empty() || total_n <= 0.0 {
        return 0.0;
    }
    candidates
        .iter()
        .map(|c| c.pt * f64::from(c.n))
        .sum::<f64>()
        / total_n
}

/// 叶子估值器接口（预留）
///
/// 当前引擎没有截断搜索的 leaf hook；生产 `max_depth = 0`，本接口不进入搜索路径。
/// 后续接截断时，由搜索侧在 depth 截断处调用，返回终局分估计。
pub trait LeafEvaluator: Send + Sync {
    /// 估计当前局面的终局评分
    fn evaluate(&self, game: &MatsuriGame) -> Result<f64>;
}

/// 占位实现：返回当前搜索分（`pt_favor = 1.0`），仅供接口接线与测试
pub struct ScoreLeaf;

impl LeafEvaluator for ScoreLeaf {
    fn evaluate(&self, game: &MatsuriGame) -> Result<f64> {
        game.search_score(1.0)
    }
}

/// 一次搜索里的单个候选（供在线输出 / 面板使用）
#[derive(Debug, Clone, PartialEq)]
pub struct SearchCandidate {
    /// 候选在下标空间里的原始位置（动作下标 / 事件选项下标）
    pub index: usize,
    /// 人类可读描述
    pub description: String,
    /// 排名加权均分（与搜索排序同口径）
    pub score: f64,
    /// 单候选均分样本标准差（展示分辨率用）
    pub stdev: f64,
    /// rollout 样本数
    pub n: u32,
    /// 终局五维均值（速 / 耐 / 力 / 根 / 智）
    pub five: [f64; 5],
    /// 终局 PT 均值
    pub pt: f64,
    /// 终局官方评分均值（直接累加 `Uma::calc_score`，不经 `pt_favor_rate` 折算；无样本时为 0.0）
    pub official_score: f64,
    /// 终局官方评分样本标准差（无有效样本时为 0.0）
    pub official_stdev: f64,
    /// 育成失败（自选赛未达标）比例（0.0–1.0；无样本时为 0.0）
    pub career_failed_rate: f64,
}

/// 最近一次搜索的摘要
///
/// `chosen`、`hand_index` 与 `candidates[].index` 都在**调用方传入的完整候选空间**里：
/// 教诲分配会在剪枝后搜索，本结构负责把子集下标映射回原动作下标。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchSummary {
    /// 全部候选（按搜索输入顺序）
    pub candidates: Vec<SearchCandidate>,
    /// 中选候选在完整候选空间里的下标
    pub chosen: usize,
    /// 确定性手写基策（`MatsuriTrainer`）在完整候选空间里选出的下标
    pub hand_index: usize,
    /// 对中选动作做独立单动作无偏重估后的官方终局均分（`with_unbiased_eval_n(0)` 时为 `None`）
    pub chosen_unbiased_official_score: Option<f64>,
    /// 本决策开始的期望分基线（候选按样本数加权；与运气分同口径）
    pub baseline: f64,
    /// 单局终局分标准差（候选样本方差按样本数加权的合并；0 = 无有效样本）
    pub baseline_stdev: f64,
    /// 期望分（**官方口径**：搜索分扣掉 PT 项放大差额，与终局得分同量纲）
    pub expected_score: f64,
    /// 期望分对应的评价档次名（`constants.rank_names`；数据未初始化时为空串）
    pub expected_rank: String,
}

/// 一次搜索的 rollout 健康度（在线告警 / eval 样本可信度）
///
/// 两条"失败"分开记：`failed` 是 rollout 真报错（引擎 `CandidateAccum.failed`），
/// `career_failed_rate` 是育成失败（自选赛未达标）比例——后者不是错误，但会让该候选
/// 的期望分系统性偏低，必须能被调用方看见。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RolloutHealth {
    /// 计划 rollout 总数
    pub planned: usize,
    /// 成功 rollout 总数
    pub succeeded: usize,
    /// 失败（`Err`）rollout 总数
    pub failed: usize,
    /// 每候选育成失败率（下标与 `SearchSummary.candidates` 对齐）
    pub career_failed_rate: Vec<f64>,
}

impl RolloutHealth {
    /// 是否完全干净（无 `Err`、无育成失败样本）
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.failed == 0 && self.max_career_failed_rate() <= f64::EPSILON
    }

    /// 候选里最高的育成失败率
    #[must_use]
    pub fn max_career_failed_rate(&self) -> f64 {
        self.career_failed_rate
            .iter()
            .copied()
            .fold(0.0f64, f64::max)
    }
}

/// FlatSearch 搜索训练员
pub struct MatsuriSearchTrainer {
    /// 引擎扁平搜索内核
    search: FlatSearch<MatsuriGame>,
    /// 教诲两段 Successive Halving 阶段 1 粗筛搜索器
    coarse_advice: FlatSearch<MatsuriGame>,
    /// 可选的单动作无偏重估内核（默认 `None`，零开销；启用时只对中选动作跑独立均匀 rollout）
    unbiased_eval: Option<FlatSearch<MatsuriGame>>,
    /// 供 `with_unbiased_eval_n` 构造 rollout 教师的剧本配置快照
    rollout_config: MatsuriConfig,
    /// 手写基策：fallback + rollout 教师（不带任何搜索）
    fallback: MatsuriTrainer,
    /// 搜索作用面（来自 `matsuri_config [search]`）
    scope: SearchScopeConfig,
    /// 搜索排序的 PT 偏好（与手写剪枝同口径）
    pt_favor_rate: f64,
    /// 最近一次搜索摘要（在线档取候选分；`None` = 本次走了手写 fallback）
    last: Mutex<Option<SearchSummary>>,
    /// 引擎探针输出（每次搜索 push 一条；取最后一条算 rollout 健康度）
    probe: Arc<Mutex<Vec<SearchProbe>>>,
    /// 最近一次搜索的按序号原始分（配对差 / eval 的 CI 用）
    last_ordered: Mutex<Option<OrderedRollouts>>,
    /// 最近一次搜索的健康度
    last_health: Mutex<Option<RolloutHealth>>,
    /// D-ARC 排序配置（`[search.darc]`；`enabled = false` 时排序口径逐位不变）
    darc: DarcConfig,
    /// 跨回合基线历史（算 `z_t`；只在本实例内累积，换局由调用方新建训练员）
    baselines: Mutex<BaselineHistory>,
}

impl MatsuriSearchTrainer {
    /// 用剧本配置 + 引擎搜索参数构造；`[search].search_n = 0` / `max_depth > 0` 直接拒绝
    ///
    /// `search_n` 以剧本配置为准（每候选 rollout 次数），入口层只需用 env / 覆盖层
    /// 改写 `matsuri_config.search.search_n`；引擎 `SearchConfig` 只提供内核参数。
    pub fn new(config: MatsuriConfig, mut search: SearchConfig) -> Result<Self> {
        if config.search.search_n == 0 {
            bail!("search.search_n 必须大于 0（0 = 手写档，不应构造搜索训练员）");
        }
        if search.max_depth != 0 {
            bail!("叶子估值器接口已预留，截断搜索未接；max_depth 必须为 0");
        }
        search.search_n = config.search.search_n;
        // 只改搜索排序口径：剧本 [search].pt_favor_rate 缺省时与手写档同值（手写逻辑不受此处影响）
        search.pt_favor_rate = config
            .search
            .pt_favor_rate
            .unwrap_or(config.deck.trainer.pt_favor_rate);
        let pt_favor_rate = search.pt_favor_rate;
        let scope = config.search.clone();
        let darc = config.search.darc.clone();
        if let Err(error) = darc.validate() {
            bail!("[search.darc] 配置非法：{error}");
        }
        // D-ARC 需要「候选 × 配对种子」的原始分；引擎默认不采集。开启后每候选保留
        // `search_n` 条 f64（8 候选 × 8192 ≈ 512 KiB），关闭时零开销。
        if darc.enabled {
            search.record_ordered_rollouts = true;
            // D-ARC 已用 UCVaR 显式处理右尾；再叠非零 radical_factor 就是双重加权，
            // 既不可解释也无法调参（评审红线）。开启 D-ARC 时强制锁 0。
            search.radical_factor_max = 0.0;
            // 分配阶段不能继续按均值加注：UCB 的 `value` 就是 weighted_mean，等于在末端
            // D-ARC 之前先用均值把样本倾斜给「当前领先者」，高上限动作根本拿不到样本。
            // 关掉 UCB → 引擎走 `search_uniform`（每候选等量 search_n），分配与排序解耦。
            // 代价：总次数 = 候选数 × search_n（16 候选 × 1024 ≈ 16k 次），不再是 UCB 的
            // 「1024×15 + 8192×1」那种倾斜预算。
            search.use_ucb = false;
        }
        let fallback = MatsuriTrainer::new(config.clone());
        let probe = Arc::new(Mutex::new(Vec::new()));
        let searcher = FlatSearch::<MatsuriGame>::new(search.clone())
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true)
            .with_probe(Arc::clone(&probe));
        let mut coarse_cfg = search;
        coarse_cfg.search_n = coarse_cfg.search_n.clamp(1, ADVICE_COARSE_N);
        coarse_cfg.use_ucb = false;
        coarse_cfg.radical_factor_max = 0.0;
        coarse_cfg.record_ordered_rollouts = false;
        let coarse_advice = FlatSearch::<MatsuriGame>::new(coarse_cfg)
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true);
        Ok(Self {
            search: searcher,
            coarse_advice,
            unbiased_eval: None,
            rollout_config: config,
            fallback,
            scope,
            pt_favor_rate,
            last: Mutex::new(None),
            probe,
            last_ordered: Mutex::new(None),
            last_health: Mutex::new(None),
            darc,
            baselines: Mutex::new(BaselineHistory::new()),
        })
    }

    /// 启用中选动作的独立单动作无偏重估（默认 `0` = 关闭，零额外开销）
    ///
    /// 当 `n > 0` 时，每次搜索选出 `chosen` 后，使用由当前决策 RNG 克隆并加盐派生的独立种子
    /// （绝不修改主 `rng`），仅对 `chosen` 单独跑 `n` 次均匀 rollout 并取官方评分均值写入
    /// [`SearchSummary::chosen_unbiased_official_score`]，以消除 argmax 赢家诅咒偏差。
    #[must_use]
    pub fn with_unbiased_eval_n(mut self, n: usize) -> Self {
        if n == 0 {
            self.unbiased_eval = None;
            return self;
        }
        let mut cfg = self.search.config().clone();
        cfg.search_n = n;
        cfg.use_ucb = false;
        cfg.record_ordered_rollouts = false;
        self.unbiased_eval = Some(
            FlatSearch::<MatsuriGame>::new(cfg)
                .with_rollout_trainer(MatsuriTrainer::new(self.rollout_config.clone()))
                .with_parallel(true),
        );
        self
    }

    /// 由主决策 RNG 的只读快照派生独立无偏重估 RNG（不消耗主 `rng`）
    fn derive_unbiased_rng(rng_snapshot: &StdRng, turn: i32, chosen: usize) -> StdRng {
        let mut cloned = rng_snapshot.clone();
        let seed = cloned.next_u64()
            ^ 0x9E37_79B9_7F4A_7C15
            ^ (turn as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
            ^ (chosen as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
        StdRng::seed_from_u64(seed)
    }

    /// 对单个动作（Train / Advice）执行独立无偏重估，返回官方评分均值
    fn eval_action_unbiased(
        &self,
        game: &MatsuriGame,
        action: &Action,
        chosen: usize,
        rng_snapshot: &StdRng,
    ) -> Result<Option<f64>> {
        let Some(eval) = &self.unbiased_eval else {
            return Ok(None);
        };
        let mut eval_rng = Self::derive_unbiased_rng(rng_snapshot, game.turn(), chosen);
        let out = eval.search::<MatsuriTerminal, _>(
            game,
            std::slice::from_ref(action),
            &mut eval_rng,
            MatsuriTerminal::of,
        )?;
        Ok(out
            .terminal_results
            .first()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite()))
    }

    /// 事件单次 rollout 执行体（供 `search_event` 与独立无偏重估共享）
    fn run_event_rollout(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        token: &Action,
        seed: u64,
    ) -> Result<RolloutOutcome<MatsuriTerminal>> {
        let choice = choice_of_token(token)?;
        let mut sim = game.fork_for_rollout(seed);
        if !sim.has_pending_event() {
            bail!("事件搜索缺少事件队列游标");
        }
        let mut streams = sim.base.take_rule_streams()?;
        sim.apply_event(event, choice, &mut streams.event)?;
        sim.event_cursor += 1;
        let mut sim_rng = StdRng::seed_from_u64(seed);
        while sim.has_pending_event() {
            let next = sim
                .take_event_at_cursor()
                .ok_or_else(|| anyhow::anyhow!("事件队列游标越界"))?;
            sim.run_event(&next, &self.fallback, &mut sim_rng, &mut streams.event)?;
            sim.event_cursor += 1;
        }
        sim.reset_event_queue();
        sim.base.put_rule_streams(streams);
        sim.finish_root_stage(token, &self.fallback, &mut sim_rng)?;
        while sim.next() {
            sim.run_stage(&self.fallback, &mut sim_rng)?;
        }
        sim.on_simulation_end(&self.fallback, &mut sim_rng)?;
        let score = sim.search_score(self.pt_favor_rate)?;
        Ok(RolloutOutcome {
            score,
            terminal: MatsuriTerminal::of(&sim),
        })
    }

    /// 对单个事件选项执行独立无偏重估，返回官方评分均值
    fn eval_event_unbiased(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        chosen: usize,
        rng_snapshot: &StdRng,
    ) -> Result<Option<f64>> {
        let Some(eval) = &self.unbiased_eval else {
            return Ok(None);
        };
        let token = event_token(chosen);
        let mut eval_rng = Self::derive_unbiased_rng(rng_snapshot, game.turn(), chosen);
        let out = eval.search_with_terminal(
            game,
            std::slice::from_ref(&token),
            &mut eval_rng,
            |g, tok, seed| self.run_event_rollout(g, event, tok, seed),
        )?;
        Ok(out
            .terminal_results
            .first()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite()))
    }

    /// 最近一次搜索摘要（在线档在 `select_action` / `select_event_choice` 之后取）
    ///
    /// 走手写 fallback 时返回 `None`（不构造伪分数，保持「0 = 无搜索分」口径）。
    #[must_use]
    pub fn last_search(&self) -> Option<SearchSummary> {
        self.last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 最近一次搜索的 rollout 健康度（`None` = 走了手写 fallback 或尚未搜索）
    #[must_use]
    pub fn last_health(&self) -> Option<RolloutHealth> {
        self.last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 最近一次搜索的按序号原始分（配对差用；需要 `record_ordered_rollouts`）
    #[must_use]
    pub fn last_ordered(&self) -> Option<OrderedRollouts> {
        self.last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 写入最近一次搜索摘要
    fn set_last(&self, summary: SearchSummary) {
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(summary);
    }

    /// 清空上一次摘要（本次走 fallback 时必须调用，避免把旧候选分贴到新决策上）
    fn clear_last(&self) {
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// 搜索结束后收集有序样本与健康度（探针取最后一条）
    fn record_rollout(&self, out: &SearchOutput<Action, MatsuriTerminalStats>) {
        *self
            .last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = out.ordered_rollouts.clone();
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        let career_failed_rate = out
            .terminal_results
            .iter()
            .map(|stats| stats.career_failed.mean())
            .collect();
        let health = match probe {
            Some(probe) => RolloutHealth {
                planned: probe.total_planned(),
                succeeded: probe.total_succeeded(),
                failed: probe.total_failed(),
                career_failed_rate,
            },
            None => RolloutHealth {
                career_failed_rate,
                ..RolloutHealth::default()
            },
        };
        *self
            .last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(health);
    }

    /// 从 `SearchOutput` 的第 `position` 个候选构造 [`SearchCandidate`]
    fn candidate_of(
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        position: usize,
        index: usize,
        description: String,
    ) -> Option<SearchCandidate> {
        let result = out.action_results.get(position)?;
        let terminal = out
            .terminal_results
            .get(position)
            .copied()
            .unwrap_or_default();
        let official_score = terminal.official_score.mean();
        let official_stdev = terminal.official_score.stdev();
        let career_failed_rate = terminal.career_failed.mean();
        Some(SearchCandidate {
            index,
            description,
            score: result.weighted_mean(out.radical_factor),
            stdev: result.stdev(),
            n: result.count(),
            five: [
                terminal.speed.mean(),
                terminal.stamina.mean(),
                terminal.power.mean(),
                terminal.guts.mean(),
                terminal.wisdom.mean(),
            ],
            pt: terminal.pt.mean(),
            official_score: if official_score.is_finite() {
                official_score
            } else {
                0.0
            },
            official_stdev: if official_stdev.is_finite() {
                official_stdev
            } else {
                0.0
            },
            career_failed_rate: if career_failed_rate.is_finite() {
                career_failed_rate
            } else {
                0.0
            },
        })
    }

    /// 搜索结果 → 摘要（`index_map` 把搜索输入下标映射回完整候选空间）
    ///
    /// `baseline` 留在搜索口径（PT 项被 `pt_favor_rate` 放大），因为运气分 / 候选分差都在这个空间里；
    /// 另给 `expected_score` = 官方口径（`official = search − Σpt×(favor−1)`），供呈现与档次判定。
    fn summary_of(
        &self,
        game: &MatsuriGame,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        index_map: impl Fn(usize) -> usize,
        describe: impl Fn(usize) -> String,
        meta: ChoiceMeta,
    ) -> SearchSummary {
        let candidates: Vec<SearchCandidate> = (0..out.action_results.len())
            .filter_map(|position| {
                let index = index_map(position);
                Self::candidate_of(out, position, index, describe(index))
            })
            .collect();
        let baseline = weighted_baseline(&candidates);
        let baseline_stdev = pooled_stdev(&candidates);
        // 官方口径期望分：搜索分把 PT 项乘了 `pt_favor_rate`（`parts.pt` 已含 ×2.0 与切者 / 小切因子），
        // 扣掉放大差额即回到与终局得分同量纲的分数
        let pt_mean = weighted_pt(&candidates);
        let data = Data::get().ok();
        let pt_rate = data
            .as_ref()
            .map_or(2.0, |data| f64::from(data.consts.pt_score_rate));
        let pt_factor = f64::from(game.uma().flags.pt_score_rate_factor());
        let expected_score = baseline - pt_mean * pt_rate * pt_factor * (self.pt_favor_rate - 1.0);
        // 期望分 → 评价档次（呈现用；`rank_names` 空表时 `get_rank_name` 会给兜底名）
        let expected_rank = data
            .map(|data| {
                data.consts
                    .get_rank_name(expected_score.round() as i32)
                    .to_string()
            })
            .unwrap_or_default();
        SearchSummary {
            candidates,
            chosen: meta.chosen,
            hand_index: meta.hand_index,
            chosen_unbiased_official_score: meta.unbiased_official_score,
            baseline,
            baseline_stdev,
            expected_score,
            expected_rank,
        }
    }

    /// 候选剪枝：手写分排序取前 K，并强制并入手写 argmax；返回 `(子集动作, 原下标表, 手写 argmax 原下标)`
    fn prune(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        topk: usize,
    ) -> Result<(Vec<Action>, Vec<usize>, usize)> {
        let mut scored = self.fallback.score_actions(game, actions)?;
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        // 保证搜索空间不劣于「本点走纯手写」：手写 argmax 必须在子集里。
        // 本函数只用于教诲分配（候选全是分配方案），手写分支就是同一批方案分取最大，
        // 直接复用排序首项，省掉第二次 Model 与 120 次方案打分。
        // 先取 hand 再滤非有限值，与 choose_action 在未过滤表上取首项的语义一致。
        let hand = scored.first().map_or(0, |(index, _)| *index);
        let mut keep: Vec<usize> = scored
            .into_iter()
            .filter(|(_, value)| value.is_finite())
            .take(topk)
            .map(|(i, _)| i)
            .collect();
        if !keep.contains(&hand) {
            if let Some(last) = keep.last_mut() {
                *last = hand;
            } else {
                keep.push(hand);
            }
        }
        keep.sort_unstable();
        keep.dedup();
        let subset = keep.iter().map(|&index| actions[index].clone()).collect();
        Ok((subset, keep, hand))
    }

    /// Train 主动作搜索
    fn search_train(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self.fallback.select_action(game, actions, &mut dummy_rng)?;
        // Train 全候选（ramen 口径）；唯一例外是自选比赛最后期限：其余动作必然育成失败，
        // 只搜比赛——必败候选不占预算、不进期望基线（否则该回合期望 / 运气被拉低、下回合弹回）
        let keep: Vec<usize> = match game.forced_race(actions) {
            Some(index) => vec![index],
            None => (0..actions.len()).collect(),
        };
        let subset: Vec<Action> = keep.iter().map(|&index| actions[index].clone()).collect();
        let started = Instant::now();
        // 与 ramen 一致：搜索从调用方决策流取种子；局面规则流由 `fork_for_rollout`
        // 独立派生，搜索不读 / 不改真实局面的规则流。
        let out =
            self.search
                .search::<MatsuriTerminal, _>(game, &subset, rng, MatsuriTerminal::of)?;
        let picked = self.darc_pick(game, &out, game.forced_race(actions).is_some());
        let chosen = keep[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| keep[position],
            |index| actions[index].decision_label(),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
            },
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} Train 候选 {} × {} → #{} {} 均值={:.0} 耗时={}ms",
            game.turn(),
            subset.len(),
            self.search.config().search_n,
            chosen,
            actions[chosen],
            mean,
            started.elapsed().as_millis()
        );
        Ok(chosen)
    }

    /// 教诲分配搜索：超过 `ADVICE_FINE_TOPK` 候选时走 32→8..10 两段 Successive Halving，否则直接精筛
    fn search_advice(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        if actions.len() > ADVICE_FINE_TOPK {
            return self.search_advice_two_stage(&self.coarse_advice, game, actions, rng);
        }
        let (subset, map, hand_index) = self.prune(game, actions, ADVICE_FINE_TOPK)?;
        if subset.len() < 2 {
            return self.fallback.select_action(game, actions, rng);
        }
        let started = Instant::now();
        let out =
            self.search
                .search::<MatsuriTerminal, _>(game, &subset, rng, MatsuriTerminal::of)?;
        let picked = self.darc_pick(game, &out, false);
        let chosen = map[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
            },
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} 教诲 候选 {}→{} × {} → 方案{} 均值={:.0} 耗时={}ms",
            game.turn(),
            actions.len(),
            subset.len(),
            self.search.config().search_n,
            chosen,
            mean,
            started.elapsed().as_millis()
        );
        Ok(chosen)
    }

    fn describe_advice_action(game: &MatsuriGame, action: &Action) -> String {
        match action {
            Action::AssignAdvice(assign) => {
                assign.describe(&game.advice_slots(), &game.advice_fused())
            }
            other => other.decision_label(),
        }
    }

    /// 两段教诲 Successive Halving：Stage 1 粗筛 top-32（均匀配对 `<=256`）→ 置信保留 8..=10 → Stage 2 精筛
    ///
    /// 若手写 `hand_index` 未晋级 Stage 2，仍将其 Stage 1 的无偏 [`SearchCandidate`] 追加进最终
    /// [`SearchSummary::candidates`]，保证 `LuckTracker` 始终可解析 `hand_index`，同时 `chosen`
    /// 严格仅从 Stage 2 晋级候选中产生。
    fn search_advice_two_stage(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let (coarse_subset, coarse_map, hand_index) =
            self.prune(game, actions, ADVICE_COARSE_TOPK)?;
        if coarse_subset.len() < 2 {
            return self.fallback.select_action(game, actions, rng);
        }
        let started = Instant::now();
        // 保持契约「每次搜索恰好消费决策流 1 次 next_u64」：由单字派生两段互不相交的子流
        let base_seed = rng.next_u64();
        let mut coarse_rng = StdRng::seed_from_u64(base_seed ^ 0x517C_C1B7_2722_0A95);
        let mut fine_rng = StdRng::seed_from_u64(base_seed ^ 0x94D0_49BB_1331_11EB);
        let coarse_out = coarse.search::<MatsuriTerminal, _>(
            game,
            &coarse_subset,
            &mut coarse_rng,
            MatsuriTerminal::of,
        )?;

        let mut ranked: Vec<(usize, usize, f64, f64)> = coarse_out
            .action_results
            .iter()
            .enumerate()
            .map(|(pos, res)| {
                let score = res.weighted_mean(coarse_out.radical_factor);
                let n = res.count();
                let se = if n > 0 {
                    res.stdev() / (n as f64).sqrt()
                } else {
                    0.0
                };
                (pos, coarse_map[pos], score, se)
            })
            .collect();
        ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));

        let n_coarse = ranked.len();
        let mut keep = ADVICE_FINE_TOPK.min(n_coarse);
        let max_keep = ADVICE_FINE_MAX.min(n_coarse);
        while keep < max_keep {
            let prev = ranked[keep - 1];
            let next = ranked[keep];
            let gap = (prev.2 - next.2).abs();
            let bound = ADVICE_ELIMINATE_Z * prev.3.hypot(next.3);
            if gap < bound {
                keep += 1;
            } else {
                break;
            }
        }

        let mut fine_map: Vec<usize> = ranked[..keep].iter().map(|&(_, orig, _, _)| orig).collect();
        fine_map.sort_unstable();

        // 若 hand 未进 Stage 2，保留 Stage 1 的候选观测供 LuckTracker 解析 hand_official_score
        let extra_hand_candidate = if fine_map.contains(&hand_index) {
            None
        } else {
            coarse_map
                .iter()
                .position(|&orig| orig == hand_index)
                .and_then(|pos| {
                    Self::candidate_of(
                        &coarse_out,
                        pos,
                        hand_index,
                        Self::describe_advice_action(game, &actions[hand_index]),
                    )
                })
        };

        let fine_subset: Vec<Action> = fine_map.iter().map(|&idx| actions[idx].clone()).collect();
        let fine_out = self.search.search::<MatsuriTerminal, _>(
            game,
            &fine_subset,
            &mut fine_rng,
            MatsuriTerminal::of,
        )?;
        let picked = fine_out.best_action_idx;
        let chosen = fine_map[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        let mean = fine_out.action_results[picked].weighted_mean(fine_out.radical_factor);
        let mut summary = self.summary_of(
            game,
            &fine_out,
            |position| fine_map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
            },
        );
        if let Some(hand_cand) = extra_hand_candidate {
            summary.candidates.push(hand_cand);
        }
        self.set_last(summary);
        self.record_rollout(&fine_out);
        diag!(
            "【搜索】T{} 教诲SH 候选 {}→{}→{} × {} → 方案{} 均值={:.0} 耗时={}ms",
            game.turn(),
            actions.len(),
            coarse_subset.len(),
            fine_subset.len(),
            self.search.config().search_n,
            chosen,
            mean,
            started.elapsed().as_millis()
        );
        Ok(chosen)
    }

    /// 事件选项搜索
    ///
    /// 事件不是 `Action`：用 dummy token 走 `FlatSearch::search_with` 复用同一套
    /// UCB / CRN；闭包内 fork → 应用当前选项 → 从 `event_queue` 下一事件继续 →
    /// 再跑后续 stage 到终局。
    fn search_event(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self
            .fallback
            .select_event_choice(game, event, choices, &mut dummy_rng)?;
        let tokens: Vec<Action> = (0..choices.len()).map(event_token).collect();
        let started = Instant::now();
        let out = self
            .search
            .search_with_terminal(game, &tokens, rng, |g, token, seed| {
                self.run_event_rollout(g, event, token, seed)
            })?;
        let picked = out.best_action_idx;
        let unbiased = self.eval_event_unbiased(game, event, picked, rng)?;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| position,
            |index| format!("选项{}", index + 1),
            ChoiceMeta {
                chosen: picked,
                hand_index,
                unbiased_official_score: unbiased,
            },
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} 事件#{} {} 选项{} × {} → 第{}项 均值={:.0} 耗时={}ms",
            game.turn(),
            event.id,
            event.name,
            choices.len(),
            self.search.config().search_n,
            picked,
            mean,
            started.elapsed().as_millis()
        );
        Ok(picked)
    }
}

impl Trainer<MatsuriGame> for MatsuriSearchTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        // 本次若走 fallback（单候选 / 关闭作用面），在线档不应看到上一次搜索的旧摘要
        self.clear_last();
        if actions.is_empty() {
            bail!("候选动作为空，无法选择");
        }
        if actions.len() == 1 {
            return self.fallback.select_action(game, actions, rng);
        }
        if actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)))
        {
            return if self.scope.advice {
                self.search_advice(game, actions, rng)
            } else {
                self.fallback.select_action(game, actions, rng)
            };
        }
        if self.scope.train {
            self.search_train(game, actions, rng)
        } else {
            self.fallback.select_action(game, actions, rng)
        }
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.fallback.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.clear_last();
        if !self.scope.event
            || choices.len() <= 1
            || choices.len() > EVENT_MAX_CHOICES
            || !game.has_pending_event()
        {
            return self.fallback.select_event_choice(game, event, choices, rng);
        }
        match self.search_event(game, event, choices, rng) {
            Ok(index) => Ok(index),
            Err(err) => {
                // 在线单帧决策不能因一次搜索失败而中断：回落手写并留下诊断
                diag!(
                    "【搜索】T{} 事件#{} 搜索失败，回退手写：{err:#}",
                    game.turn(),
                    event.id
                );
                self.clear_last();
                self.fallback.select_event_choice(game, event, choices, rng)
            }
        }
    }
}

/// dummy action token：0–4 用 `Train`，5–9 用 `ActTrain`（仅作候选标识）
fn event_token(index: usize) -> Action {
    if index < 5 {
        Action::Train(index as u8)
    } else {
        Action::ActTrain((index - 5) as u8)
    }
}

/// token → 事件选项下标
fn choice_of_token(token: &Action) -> Result<usize> {
    match token {
        Action::Train(index) => Ok(usize::from(*index)),
        Action::ActTrain(index) => Ok(usize::from(*index) + 5),
        other => bail!("非法事件搜索 token: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use rand::RngCore;

    use super::*;
    use crate::game::Stage;

    /// 期望分与单局终局 σ：候选按样本数加权合并
    #[test]
    fn baseline_and_stdev_weight_by_samples() {
        let candidate = |score: f64, stdev: f64, n: u32| SearchCandidate {
            index: 0,
            description: String::new(),
            score,
            stdev,
            n,
            five: [0.0; 5],
            pt: score,
            official_score: score,
            official_stdev: stdev,
            career_failed_rate: 0.0,
        };
        let candidates = [candidate(100.0, 10.0, 3), candidate(200.0, 20.0, 1)];
        assert!(
            (weighted_baseline(&candidates) - 125.0).abs() < 1e-9,
            "加权期望"
        );
        // σ² = (3×100 + 1×400) / 4 = 175
        assert!(
            (pooled_stdev(&candidates) - 175f64.sqrt()).abs() < 1e-9,
            "合并 σ"
        );
        // 无有效样本 → 0（在线运气行按 0 视为「不显示 σ」）
        assert_eq!(pooled_stdev(&[]), 0.0);
        assert_eq!(pooled_stdev(&[candidate(1.0, 5.0, 0)]), 0.0);
        assert_eq!(weighted_baseline(&[]), 0.0);
        // 官方口径换算用：PT 数按样本数加权（(100×3 + 200×1) / 4 = 125）
        assert!((weighted_pt(&candidates) - 125.0).abs() < 1e-9, "加权 PT");
        assert_eq!(weighted_pt(&[]), 0.0);
    }

    #[test]
    fn event_token_roundtrip() {
        for index in 0..EVENT_MAX_CHOICES {
            let token = event_token(index);
            assert_eq!(choice_of_token(&token).expect("token"), index);
        }
    }

    #[test]
    fn score_leaf_returns_search_score() {
        let game = crate::testing::sample_game();
        let leaf = ScoreLeaf;
        let value = leaf.evaluate(&game).expect("叶估");
        assert_eq!(
            value,
            game.search_score(1.0).expect("搜索分"),
            "占位叶估应等于 pt_favor=1.0 的搜索分"
        );
    }

    /// 开启 D-ARC 必须同时：记录配对原始分、锁 radical_factor、关 UCB 分配
    #[test]
    fn darc_forces_paired_recording_zero_radical_and_uniform_alloc() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 4;
        cfg.search.darc.enabled = true;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default()).expect("搜索训练员");
        let search = trainer.search.config();
        assert!(search.record_ordered_rollouts, "D-ARC 需要配对原始分");
        assert_eq!(search.radical_factor_max, 0.0, "radical 必须锁 0");
        assert!(!search.use_ucb, "分配必须走 uniform，不能按均值加注");
    }

    /// 最近一次搜索摘要：候选分 / 样本数 / 中选下标与返回值一致；fallback 时清空
    #[test]
    fn search_summary_matches_selected_candidate() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");
        let mut game = crate::testing::sample_game();
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];

        let actions = vec![Action::Train(0), Action::Rest];
        let mut rng = StdRng::seed_from_u64(42);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        let summary = trainer.last_search().expect("搜索路径应留下摘要");
        assert_eq!(summary.chosen, chosen, "摘要中选下标应与返回值一致");
        assert_eq!(
            summary.candidates.len(),
            actions.len(),
            "Train 搜索候选应覆盖全部动作"
        );
        for (position, candidate) in summary.candidates.iter().enumerate() {
            assert_eq!(candidate.index, position, "Train 摘要保留下标顺序");
            assert!(candidate.score.is_finite(), "候选分应为有限值");
            assert!(candidate.n > 0, "搜索过就应有样本");
            assert!(candidate.stdev >= 0.0, "候选分标准差非负");
            assert!(candidate.five.iter().all(|value| value.is_finite()));
            assert!(candidate.pt.is_finite());
            assert!(summary.baseline.is_finite());
            assert_eq!(candidate.description, actions[position].decision_label());
        }

        // 单候选走 fallback → 必须清空上一次摘要（在线档不能贴旧分）
        let single = vec![Action::Race];
        trainer
            .select_action(&game, &single, &mut rng)
            .expect("单候选决策");
        assert!(trainer.last_search().is_none(), "fallback 不应留下摘要");
    }

    /// 搜索随机流独立派生：不消费调用方决策流
    #[test]
    fn search_consumes_one_decision_draw() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer =
            MatsuriSearchTrainer::new(cfg, super::SearchConfig::default().with_search_n(1))
                .expect("搜索训练员");
        let mut game = crate::testing::sample_game();
        game.stage = crate::game::Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Rest];
        let mut rng = StdRng::seed_from_u64(123);
        let mut probe = StdRng::seed_from_u64(123);
        trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        // 与 ramen 一致：FlatSearch 从调用方决策流取一个 rollout 种子；
        // 局面规则流由 fork_for_rollout 独立派生，不读真实局面的规则流。
        probe.next_u64();
        assert_eq!(
            rng.next_u64(),
            probe.next_u64(),
            "搜索应恰好消费一个决策流随机字"
        );
    }

    /// 自选比赛最后期限：只搜比赛（必败候选不进期望基线）；中选与决策流消费不变
    #[test]
    fn deadline_turn_searches_race_only() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");
        let mut game = crate::testing::sample_game_with_uma(102102);
        game.turn = (29..=48)
            .rev()
            .find(|turn| game.base.uma.free_races[1].mask.contains_turn(*turn))
            .expect("第二区间应有可赛回合");
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = game.list_actions().expect("候选动作");
        let race = game
            .forced_race(&actions)
            .expect("期限回合只剩比赛可避免育成失败");
        assert!(actions.len() > 1, "期限回合仍列出其它动作：{actions:?}");

        let mut rng = StdRng::seed_from_u64(123);
        let mut probe = StdRng::seed_from_u64(123);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        assert_eq!(chosen, race, "中选仍是比赛");
        let summary = trainer.last_search().expect("仍走搜索、留下摘要");
        assert_eq!(summary.candidates.len(), 1, "只搜比赛");
        assert_eq!(summary.candidates[0].index, race);
        assert_eq!(summary.chosen, race);
        assert!(
            (summary.baseline - summary.candidates[0].score).abs() < 1e-9,
            "期望基线 = 比赛期望分"
        );
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64(), "决策流仍只消费一个随机字");
    }

    /// `MatsuriTerminal::of` 的 `official_score` 与 `uma.calc_score()` 逐点相等（含切者激活）
    #[test]
    fn official_score_matches_uma_score() {
        let mut game = crate::testing::sample_game();
        game.base.uma.skill_pt = 1500;
        let normal_score = game.uma().calc_score().expect("常规评分");
        let normal_term = MatsuriTerminal::of(&game);
        assert_eq!(
            normal_term.official_score,
            f64::from(normal_score),
            "常规状态下 official_score 应精确等于 calc_score"
        );

        // 开启切者（改变 pt_score_rate_factor）：official_score 仍应精确等于 calc_score
        game.base.uma.flags.qiezhe = true;
        game.base.uma.flags.xiaoqie = false;
        let qiezhe_score = game.uma().calc_score().expect("切者评分");
        assert_ne!(
            qiezhe_score, normal_score,
            "切者应改变有 skill_pt 时的官方评分"
        );
        let qiezhe_term = MatsuriTerminal::of(&game);
        assert_eq!(
            qiezhe_term.official_score,
            f64::from(qiezhe_score),
            "切者激活时 official_score 应精确等于 calc_score，无反推漂移"
        );
    }

    /// Train / Advice / Event 三决策面的 `hand_index` 与 `MatsuriTrainer` 一致且在搜索候选内
    #[test]
    fn hand_index_matches_fallback_across_surfaces() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        cfg.search.train = true;
        cfg.search.advice = true;
        cfg.search.event = true;
        let fallback = MatsuriTrainer::new(cfg.clone());
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");

        // 1. Train 决策面
        let mut train_game = crate::testing::sample_game();
        train_game.stage = Stage::Train;
        train_game.plan = train_game.derive_plan();
        train_game.base.distribution = vec![Vec::new(); 5];
        let train_actions = vec![Action::Train(0), Action::Train(4), Action::Rest];
        let expected_train = fallback
            .select_action(&train_game, &train_actions, &mut StdRng::seed_from_u64(0))
            .expect("Train 手写");
        let mut rng = StdRng::seed_from_u64(77);
        let mut probe = StdRng::seed_from_u64(77);
        trainer
            .select_action(&train_game, &train_actions, &mut rng)
            .expect("Train 搜索");
        let train_summary = trainer.last_search().expect("Train 摘要");
        assert_eq!(train_summary.hand_index, expected_train);
        assert!(
            train_summary
                .candidates
                .iter()
                .any(|c| c.index == train_summary.hand_index),
            "Train hand_index 应在 candidates 内"
        );
        for c in &train_summary.candidates {
            assert!(c.official_score.is_finite());
            assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
        }
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64(), "Train 决策流仅消费 1 字");

        // 2. Advice 决策面（120 候选剪枝到 top-16，hand_index 必须保留在候选子集内）
        let mut advice_game = crate::testing::sample_game();
        advice_game.stage = Stage::Begin;
        advice_game.ensure_base_advice();
        let advice_actions = advice_game.advice_actions();
        assert!(advice_actions.len() > ADVICE_FINE_TOPK);
        let expected_advice = fallback
            .select_action(&advice_game, &advice_actions, &mut StdRng::seed_from_u64(0))
            .expect("Advice 手写");
        let mut rng = StdRng::seed_from_u64(88);
        let mut probe = StdRng::seed_from_u64(88);
        trainer
            .select_action(&advice_game, &advice_actions, &mut rng)
            .expect("Advice 搜索");
        let advice_summary = trainer.last_search().expect("Advice 摘要");
        assert_eq!(advice_summary.hand_index, expected_advice);
        assert!(
            advice_summary
                .candidates
                .iter()
                .any(|c| c.index == advice_summary.hand_index),
            "Advice 剪枝后 hand_index 必须在 candidates 内"
        );
        for c in &advice_summary.candidates {
            assert!(c.official_score.is_finite());
            assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
        }
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64(), "Advice 决策流仅消费 1 字");

        // 3. Event 决策面
        let mut event_game = crate::testing::sample_game();
        event_game.stage = Stage::Begin;
        event_game.plan = event_game.derive_plan();
        let event = EventData {
            id: 999_001,
            name: "测试双选事件".to_string(),
            choices: vec![
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        status_pt: [20, 0, 0, 0, 0, 10],
                        ..umaai_core::gamedata::ActionValue::default()
                    },
                    ..EventChoice::default()
                }],
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        vital: 20,
                        ..umaai_core::gamedata::ActionValue::default()
                    },
                    ..EventChoice::default()
                }],
            ],
            ..EventData::default()
        };
        event_game.set_pending_events(vec![event.clone()]);
        let expected_event = fallback
            .select_event_choice(
                &event_game,
                &event,
                &event.choices,
                &mut StdRng::seed_from_u64(0),
            )
            .expect("Event 手写");
        let mut rng = StdRng::seed_from_u64(99);
        let mut probe = StdRng::seed_from_u64(99);
        trainer
            .select_event_choice(&event_game, &event, &event.choices, &mut rng)
            .expect("Event 搜索");
        let event_summary = trainer.last_search().expect("Event 摘要");
        assert_eq!(event_summary.hand_index, expected_event);
        assert!(
            event_summary
                .candidates
                .iter()
                .any(|c| c.index == event_summary.hand_index),
            "Event hand_index 应在 candidates 内"
        );
        for c in &event_summary.candidates {
            assert!(c.official_score.is_finite());
            assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
        }
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64(), "Event 决策流仅消费 1 字");
    }

    /// 开启 `with_unbiased_eval_n` 不改变中选动作与主决策 RNG，且三决策面均产出有限无偏官方评分
    #[test]
    fn unbiased_eval_preserves_rng_and_choice_across_surfaces() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 2;
        cfg.search.train = true;
        cfg.search.advice = true;
        cfg.search.event = true;
        let plain =
            MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(2))
                .expect("plain");
        let eval = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(2))
            .expect("eval")
            .with_unbiased_eval_n(4);

        // 1. Train
        let mut train_game = crate::testing::sample_game();
        train_game.stage = Stage::Train;
        train_game.plan = train_game.derive_plan();
        train_game.base.distribution = vec![Vec::new(); 5];
        let train_actions = vec![Action::Train(0), Action::Rest];
        let mut rng_plain = StdRng::seed_from_u64(314);
        let mut rng_eval = StdRng::seed_from_u64(314);
        let c_plain = plain
            .select_action(&train_game, &train_actions, &mut rng_plain)
            .expect("plain train");
        let c_eval = eval
            .select_action(&train_game, &train_actions, &mut rng_eval)
            .expect("eval train");
        assert_eq!(c_plain, c_eval, "Train 中选动作应逐比特一致");
        assert_eq!(
            rng_plain.next_u64(),
            rng_eval.next_u64(),
            "Train 主 RNG 不变"
        );
        assert!(
            plain
                .last_search()
                .expect("plain")
                .chosen_unbiased_official_score
                .is_none()
        );
        let u_train = eval
            .last_search()
            .expect("eval")
            .chosen_unbiased_official_score
            .expect("Train 应产出无偏评分");
        assert!(u_train.is_finite() && u_train > 0.0);

        // 2. Advice
        let mut advice_game = crate::testing::sample_game();
        advice_game.stage = Stage::Begin;
        advice_game.ensure_base_advice();
        let advice_actions = advice_game.advice_actions();
        let mut rng_plain = StdRng::seed_from_u64(271);
        let mut rng_eval = StdRng::seed_from_u64(271);
        let c_plain = plain
            .select_action(&advice_game, &advice_actions, &mut rng_plain)
            .expect("plain advice");
        let c_eval = eval
            .select_action(&advice_game, &advice_actions, &mut rng_eval)
            .expect("eval advice");
        assert_eq!(c_plain, c_eval, "Advice 中选动作应逐比特一致");
        assert_eq!(
            rng_plain.next_u64(),
            rng_eval.next_u64(),
            "Advice 主 RNG 不变"
        );
        let u_advice = eval
            .last_search()
            .expect("eval")
            .chosen_unbiased_official_score
            .expect("Advice 应产出无偏评分");
        assert!(u_advice.is_finite() && u_advice > 0.0);

        // 3. Event
        let mut event_game = crate::testing::sample_game();
        event_game.stage = Stage::Begin;
        event_game.plan = event_game.derive_plan();
        let event = EventData {
            id: 999_002,
            name: "无偏重估事件测试".to_string(),
            choices: vec![
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        status_pt: [15, 0, 0, 0, 0, 10],
                        ..umaai_core::gamedata::ActionValue::default()
                    },
                    ..EventChoice::default()
                }],
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        vital: 15,
                        ..umaai_core::gamedata::ActionValue::default()
                    },
                    ..EventChoice::default()
                }],
            ],
            ..EventData::default()
        };
        event_game.set_pending_events(vec![event.clone()]);
        let mut rng_plain = StdRng::seed_from_u64(161);
        let mut rng_eval = StdRng::seed_from_u64(161);
        let c_plain = plain
            .select_event_choice(&event_game, &event, &event.choices, &mut rng_plain)
            .expect("plain event");
        let c_eval = eval
            .select_event_choice(&event_game, &event, &event.choices, &mut rng_eval)
            .expect("eval event");
        assert_eq!(c_plain, c_eval, "Event 中选选项应逐比特一致");
        assert_eq!(
            rng_plain.next_u64(),
            rng_eval.next_u64(),
            "Event 主 RNG 不变"
        );
        let u_event = eval
            .last_search()
            .expect("eval")
            .chosen_unbiased_official_score
            .expect("Event 应产出无偏评分");
        assert!(u_event.is_finite() && u_event > 0.0);
    }

    #[test]
    fn route_dropped_on_substituted_fusion_and_non_standard_comp() {
        // 1. 标准默认卡组 [2,1,1,0,1] + 预设融合：is_route_deviated 必须为 false
        let mut std_game = crate::testing::sample_game();
        std_game.turn = 23;
        std_game.plan = std_game.derive_plan();
        std_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        assert!(
            !std_game.is_route_deviated(),
            "标准默认卡组在预设路线内不应触发偏离"
        );
        std_game.apply_window_fusion(2).expect("预设融合");
        assert!(
            !std_game.is_route_deviated(),
            "按预设完成的融合不应触发偏离"
        );

        // 2. 融合偏离（非预设 fused 配对 / 顶替）：is_route_deviated == true，且 route 权重自动失效（改大 route 不影响打分）
        let mut dev_game = crate::testing::sample_game();
        dev_game.turn = 47;
        dev_game.plan = dev_game.derive_plan();
        // 默认档 year2 融合 101->601, 201->701；此处改为 501->601（非预设配对）
        dev_game.set_advice(true, [101, 201, 301, 401, 501], [0, 0, 0, 0, 601]);
        assert!(
            dev_game.is_route_deviated(),
            "非预设融合配对必须触发 is_route_deviated"
        );
        let actions: Vec<Action> = dev_game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();
        let mut cfg_zero_route = dev_game.config.clone();
        let mut deck_zero = (*cfg_zero_route.deck).clone();
        deck_zero.trainer.advice.route = 0.0;
        cfg_zero_route.deck = Arc::new(deck_zero);
        let mut cfg_huge_route = dev_game.config.clone();
        let mut deck_huge = (*cfg_huge_route.deck).clone();
        deck_huge.trainer.advice.route = 500.0;
        cfg_huge_route.deck = Arc::new(deck_huge);
        let scores_zero = MatsuriTrainer::new(cfg_zero_route)
            .score_actions(&dev_game, &actions)
            .expect("zero route scores");
        let scores_huge = MatsuriTrainer::new(cfg_huge_route)
            .score_actions(&dev_game, &actions)
            .expect("huge route scores");
        let max_diff = scores_zero
            .iter()
            .zip(scores_huge.iter())
            .map(|(a, b)| (a.1 - b.1).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_diff < 1e-9,
            "偏离时 route 先验必须完全失效（max_diff={max_diff}）"
        );

        // 3. 非标准 3 速卡组 [3,1,0,0,1]（回落 default 且 != [2,1,1,0,1]）：is_route_deviated == true
        let mut non_std = crate::testing::sample_game();
        // 将第 3 张力量卡（card_type=2）改为速卡（card_type=0），构造 [3,1,0,0,1]
        for card in &mut non_std.base.deck {
            if card.card_type == 2 {
                card.card_type = 0;
                break;
            }
        }
        assert!(
            non_std.is_route_deviated(),
            "非标准 3 速卡组回落 default 时必须触发 is_route_deviated"
        );
    }

    #[test]
    fn two_stage_advice_sh_deterministic_and_preserves_hand_candidate() {
        let mut game = crate::testing::sample_game();
        game.turn = 23;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.apply_window_fusion(2).expect("year2 fusion");
        let actions: Vec<Action> = game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();
        assert_eq!(actions.len(), 120);

        let mut cfg = game.config.clone();
        cfg.search.search_n = 16;
        let search_cfg = SearchConfig::default().with_search_n(16);
        let t1 = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone())
            .expect("t1")
            .with_unbiased_eval_n(8);
        let t2 = MatsuriSearchTrainer::new(cfg, search_cfg)
            .expect("t2")
            .with_unbiased_eval_n(8);

        let mut rng1 = StdRng::seed_from_u64(4242);
        let mut rng2 = StdRng::seed_from_u64(4242);
        let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
        let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
        assert_eq!(c1, c2, "两段教诲 SH 同种子应逐位确定性一致");

        let summary = t1.last_search().expect("应产出 SearchSummary");
        assert_eq!(summary.chosen, c1);
        assert!(
            summary.candidates.iter().any(|c| c.index == summary.chosen),
            "chosen 必须在候选列表中"
        );
        let hand_cand = summary
            .candidates
            .iter()
            .find(|c| c.index == summary.hand_index)
            .expect("LuckTracker 契约：hand_index 必须始终可在 summary.candidates 中解析");
        assert!(hand_cand.official_score.is_finite() && hand_cand.official_score > 0.0);
        // Stage 2 候选数位于 8..=10，若追加 hand 则最多 11
        assert!(
            (ADVICE_FINE_TOPK..=ADVICE_FINE_MAX + 1).contains(&summary.candidates.len()),
            "两段 SH 最终候选数应在 8..=11，实得 {}",
            summary.candidates.len()
        );
    }
}
