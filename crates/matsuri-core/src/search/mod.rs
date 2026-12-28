//! FlatSearch 搜索训练员（ramen 式集成层）
//!
//! 训练、教诲和事件由剧本选候选，采样与淘汰由引擎 `FlatSearch` 执行。
//! Race 的训练/教诲在首轮归约后冻结剧本风险上下文；事件直接搜索选项索引。
//!
//! `search_n` 是**每个候选**的 rollout 次数（引擎口径）。搜索 interval 内全部
//! `diag!` 由引擎 `DiagGuard` 静默，结束后只打一行摘要。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, bail};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use rayon::prelude::*;
use umaai_core::diag::DiagGuard;
use umaai_core::gamedata::{EventChoice, EventData};
use umaai_core::{Data, RolloutSeeds};
use umasim::game::{Game, Trainer};
use umasim::search::objective::risk::{self as risk, RiskContext, RiskGate, RiskPick};
use umasim::search::{
    ActionResult, FlatSearch, FlatSearchGame, OrderedRollouts, RolloutOutcome, SearchConfig,
    SearchOutput, SearchProbe, SearchScheme, ShRanking, ShRoundView,
};

use crate::config::{MatsuriConfig, SearchSchemeKind, SearchScopeConfig};
use crate::diag;
use crate::game::{Action, MatsuriGame};
use crate::luck::{ActualChoiceInput, DecisionInput, DecisionSurface, LuckTracker, P90Config};
use crate::risk_config::DarcTrace;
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
/// 事件无事件（no-op）CRN 基准的最大 rollout 样本数上限
const EVENT_NOOP_MAX_N: usize = 512;
/// D-ARC 安全门控向前检查発表会 / 本番检查点的回合视界
const DARC_GATE_HORIZON: i32 = 6;
/// D-ARC 自选比赛义务区间临近保护的剩余回合宽容度（`left <= need + slack`）
const DARC_OBLIGATION_SLACK: u32 = 2;
/// 启用 D-ARC 时离线自博弈默认的单动作无偏重估预算上限
const DARC_DEFAULT_UNBIASED_EVAL_N: usize = 256;
/// 引擎 SH 单轮样本组对齐粒度（覆盖引擎 `ai_config.toml` 的 UCB 1024 组长）
const SH_GROUP_ALIGN: usize = 256;
/// 验证 Race 既有首轮预算的固定样本数。
#[cfg(test)]
const RACE_INIT_N: usize = 64;
/// 全 120 教诲两阶段引擎 Race 的粗筛样本数（首段全扫用 `SearchScheme::Race` + `search_n = 16`）
const ADVICE_RACE_COARSE_N: usize = 16;
/// 全 120 教诲两阶段引擎 Race 粗筛后保留进入正式 Race 的候选上限
const ADVICE_RACE_COARSE_KEEP: usize = 24;
/// SAU 教诲粗筛审计用影子 Top-48（对照正式 Race 中选是否落在其中）
const ADVICE_RACE_COARSE_SHADOW: usize = 48;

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
    /// 从终局局面提取展示用事实（`calc_score` 失败只影响展示，记 0）
    fn of(game: &MatsuriGame) -> Self {
        let five = game.uma().five_status;
        Self {
            speed: f64::from(five[0]),
            stamina: f64::from(five[1]),
            power: f64::from(five[2]),
            guts: f64::from(five[3]),
            wisdom: f64::from(five[4]),
            pt: f64::from(game.uma().skill_pt),
            // 育成失败（自选赛未达标）是合法终局，不是 rollout 错误；单独记一维供在线告警
            career_failed: if game.career_failed { 1.0 } else { 0.0 },
            // 官方终局评分（直接取 `Game::calc_score`，不经 PT 偏好折算，供 TD 运气与 P90 统计）
            official_score: f64::from(game.calc_score().unwrap_or(0)),
        }
    }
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
    /// 终局官方评分均值（直接累加 `Game::calc_score`，不经 `pt_favor_rate` 折算；无样本时为 0.0）
    pub official_score: f64,
    /// 终局官方评分样本标准差（无有效样本时为 0.0）
    pub official_stdev: f64,
    /// 育成失败（自选赛未达标）比例（0.0–1.0；无样本时为 0.0）
    pub career_failed_rate: f64,
    /// 相对 `chosen` 的 CRN 配对差分标准误（与 [`SearchSummary::display_score`] 同量纲；
    /// 非效用模式为搜索分尺度，APEX 且 `pt_favor_rate == 1.0` 时经无损逆映射为官方分尺度；
    /// `chosen` 自身、不可逆效用模式及无 ≥2 对公共有效样本时为 `None`）
    pub paired_se: Option<f64>,
    /// 相对手写基策（`hand_index`）的 CRN 配对确定性等价差 $\Delta\text{CE}_T$
    /// （合并官方均分差与右尾上限溢价；`hand_index` 自身为 `Some(0.0)`，无官方分尺度
    /// 有序样本或无公共有效样本时为 `None`）
    pub ce_delta_vs_hand: Option<f64>,
    /// 该候选是否在 `Race` / `Sh` 搜索过程中被提前淘汰（存活至终局集或非淘汰制搜索为 `false`）
    pub eliminated: bool,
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
    /// 期望分（**官方口径**：候选 `official_score` 按样本数加权均值，与终局得分同量纲）
    pub expected_score: f64,
    /// 期望分对应的评价档次名（`constants.rank_names`；数据未初始化时为空串）
    pub expected_rank: String,
    /// D-ARC 阶段 1 分布排序诊断摘要（`[search.darc].enabled = false` 或 Event 面时为 `None`）
    pub darc: Option<DarcTrace>,
    /// 展示层专用分差基线（事件搜索时为无事件 no-op CRN 推算基准；其余决策面为 `None`，回落 `baseline`）
    pub display_baseline: Option<f64>,
    /// 候选分与基线是否处于终局效用尺度（SAU / APEX：`true` 时 `candidates[].score` / `baseline`
    /// 为效用值，面板与记录须改用 `official_score` / `expected_score`）
    pub score_is_utility: bool,
}

impl SearchSummary {
    /// 候选的展示/记录分：SAU / APEX 效用尺度下返回官方评分均值，其余返回搜索分
    #[must_use]
    pub fn display_score(&self, candidate: &SearchCandidate) -> f64 {
        if self.score_is_utility {
            candidate.official_score
        } else {
            candidate.score
        }
    }

    /// 展示/记录用基线：优先使用事件 no-op 基准 `display_baseline`；缺失时效用模式回落按样本数加权的
    /// 官方评分均值（无样本时回落 `expected_score`），其余模式回落 `baseline`
    #[must_use]
    pub fn display_score_baseline(&self) -> f64 {
        if let Some(baseline) = self.display_baseline {
            return baseline;
        }
        if !self.score_is_utility {
            return self.baseline;
        }
        let total_n: u64 = self.candidates.iter().map(|c| u64::from(c.n)).sum();
        if total_n == 0 {
            return self.expected_score;
        }
        let weighted: f64 = self
            .candidates
            .iter()
            .map(|c| c.official_score * f64::from(c.n))
            .sum();
        weighted / total_n as f64
    }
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
    /// 全 120 教诲两阶段引擎 Race 阶段 1 粗筛搜索器（`search_n = 16`，不依赖 `audit-arms`）
    advice_full_coarse: Option<FlatSearch<MatsuriGame>>,
    /// 动态融合对称搜索器（启用 `dynamic_fusion` 时构造，rollout 强制跳过静态 route 先验）
    fusion_search: Option<FlatSearch<MatsuriGame>>,
    /// 可选的单动作无偏重估内核（默认 `None`，零开销；启用时只对中选动作跑独立均匀 rollout）
    unbiased_eval: Option<FlatSearch<MatsuriGame>>,
    /// 供 `with_unbiased_eval_n` 构造 rollout 教师的剧本配置快照
    rollout_config: MatsuriConfig,
    /// 手写基策：fallback 决策与手写锚点（不带任何搜索）
    fallback: MatsuriTrainer,
    /// 搜索 rollout 专用训练员（与 `FlatSearch` 共享 `for_rollout` 权重，供事件搜索等路径统一推演）
    rollout_trainer: MatsuriTrainer,
    /// 搜索作用面（来自 `matsuri_config [search]`）
    scope: SearchScopeConfig,
    /// 搜索排序的 PT 偏好（与手写剪枝同口径）
    pt_favor_rate: f64,
    /// APEX 指数效用平稳化参考分（由生效 `pt_favor_rate` 在构造期确定）
    apex_ref_score: f64,
    /// 最近一次搜索摘要（在线档取候选分；`None` = 本次走了手写 fallback）
    last: Mutex<Option<SearchSummary>>,
    /// 引擎探针输出（每次搜索 push 一条；取最后一条算 rollout 健康度）
    probe: Arc<Mutex<Vec<SearchProbe>>>,
    /// 最近一次搜索的按序号原始分（配对差 / eval 的 CI 用）
    last_ordered: Mutex<Option<OrderedRollouts>>,
    /// 最近一次搜索的健康度
    last_health: Mutex<Option<RolloutHealth>>,
    /// 离线自博弈的内部零漂移运气追踪状态
    offline_luck: Mutex<OfflineLuckState>,
    /// 在线会话注入的单次决策权威运气上下文（消费后自动清空）
    external_luck: Mutex<Option<ExternalLuck>>,
}

impl MatsuriSearchTrainer {
    /// 只读克隆外部运气上下文（供两段教诲 Stage 1 粗筛试算，不提前消费）
    pub(crate) fn peek_external_luck(&self) -> Option<ExternalLuck> {
        self.external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 只读读取当前局面的实时 `z_luck`（不消费外部上下文、不修改内部追踪器）
    pub(crate) fn peek_current_z_luck(&self, turn: i32) -> Option<f64> {
        match self.peek_external_luck() {
            Some(ExternalLuck::Resolved { z_luck, .. }) => z_luck,
            Some(ExternalLuck::Preview(tracker)) => tracker.z_luck(),
            None => self
                .offline_luck
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .current_z_luck(turn),
        }
    }

    /// 构造当前局面的 D-ARC 安全门控
    pub(crate) fn build_gate(&self, game: &MatsuriGame) -> RiskGate {
        RiskGate {
            early_turn: game.turn() < self.scope.darc.min_turn,
            obligation_pending: game.is_obligation_pending(DARC_OBLIGATION_SLACK),
            scenario_blocked: game.is_checkpoint_tight(DARC_GATE_HORIZON),
            ill: !game.uma().flags.ill.is_empty(),
        }
    }

    /// 是否处于终局效用排序模式（SAU 或 APEX）
    #[must_use]
    pub(crate) fn is_utility_mode(&self) -> bool {
        self.scope.sau.is_enabled() || self.scope.apex.is_enabled()
    }

    /// 当前有序 rollout 效用样本是否可无损逆映射回官方分（APEX 且 `pt_favor_rate == 1.0`）
    #[must_use]
    pub(crate) fn can_invert_ordered_to_official(&self) -> bool {
        self.scope.apex.is_enabled() && (self.pt_favor_rate - 1.0).abs() <= 1e-12
    }

    /// 当前有序 rollout 样本是否处于（或可无损还原为）官方评分尺度
    #[must_use]
    pub(crate) fn has_official_ordered_scale(&self) -> bool {
        let unit_pt = (self.pt_favor_rate - 1.0).abs() <= 1e-12;
        (!self.is_utility_mode() && unit_pt) || self.can_invert_ordered_to_official()
    }

    /// 将单条候选的 APEX 有序效用样本还原为官方分样本（调用前须确认 [`Self::can_invert_ordered_to_official`]）
    pub(crate) fn map_ordered_row_for_display(&self, row: &[Option<f64>]) -> Vec<Option<f64>> {
        row.iter()
            .map(|slot| slot.and_then(|u| self.scope.apex.invert_score(u, self.apex_ref_score)))
            .collect()
    }

    /// SAU / APEX 启用时把 rollout 的搜索分覆写为终局效用值；关闭时原样返回
    pub(crate) fn with_utility_score(
        &self,
        mut out: RolloutOutcome<MatsuriTerminal>,
    ) -> RolloutOutcome<MatsuriTerminal> {
        if self.scope.sau.is_enabled() {
            out.score = self.scope.sau.utility(out.terminal.official_score);
        } else if self.scope.apex.is_enabled() {
            out.score = self.scope.apex.utility(out.score, self.apex_ref_score);
        }
        out
    }
}

mod advice;
mod apex;
mod darc;
mod game;
pub mod inherit_eval;
mod luck;
pub mod sau;
mod trainer;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tests_extra;

pub(crate) use darc::*;
pub use luck::ExternalLuck;
use luck::*;
pub(crate) use trainer::CrnStateSample;
