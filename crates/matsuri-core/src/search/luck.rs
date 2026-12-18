//! 在线运气注入与零漂移追踪状态（拆分自 `search`）

use super::*;

/// 在线会话向 [`MatsuriSearchTrainer`] 注入的权威运气上下文
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ExternalLuck {
    /// 尚未观测本回合的权威 `LuckTracker` 只读克隆（搜索完成后在克隆上试算本回合实时 `z_luck` / `sigma_rem`）
    Preview(LuckTracker),
    /// 本 `(turn, surface)` 已完成观测的幂等固定快照（真机重复帧复算时避免重复推进）
    Resolved {
        /// 当前已实现运气标准化 Z 值
        z_luck: Option<f64>,
        /// 当前经解析上界钳制后的剩余不确定度标准差
        sigma_rem: Option<f64>,
    },
}

/// 离线自博弈的内部零漂移运气追踪状态（由 `Mutex` 保护以保持 `Send + Sync`）
pub(crate) struct OfflineLuckState {
    pub(crate) tracker: LuckTracker,
    pub(crate) last_turn: Option<i32>,
}

impl OfflineLuckState {
    pub(crate) fn new(p90: P90Config) -> Result<Self> {
        let tracker = LuckTracker::new(p90, crate::MAX_TURN)
            .map_err(|msg| anyhow::anyhow!("初始化内部 LuckTracker 失败: {msg}"))?;
        Ok(Self {
            tracker,
            last_turn: None,
        })
    }

    pub(crate) fn preview_clone(&self, turn: i32) -> LuckTracker {
        let mut cloned = self.tracker.clone();
        if turn == 0 || self.last_turn.is_some_and(|prev| turn < prev) {
            cloned.reset();
        }
        cloned
    }

    /// 只读查询当前局的实时运气 Z 值（若已切入新局则视作未观测返回 `None`，不修改状态）
    pub(crate) fn current_z_luck(&self, turn: i32) -> Option<f64> {
        if turn == 0 || self.last_turn.is_some_and(|prev| turn < prev) {
            None
        } else {
            self.tracker.z_luck()
        }
    }

    pub(crate) fn commit_selfplay(&mut self, decision: DecisionInput, actual: ActualChoiceInput) {
        if decision.turn == 0 || self.last_turn.is_some_and(|prev| decision.turn < prev) {
            self.tracker.reset();
        }
        if self.tracker.observe_decision(decision).is_ok() {
            let _ = self.tracker.record_actual(actual);
        }
        self.last_turn = Some(decision.turn);
    }
}

/// 格式化 `diag!` 末尾的 D-ARC 摘要后缀（未启用时返回空串）
pub(crate) fn darc_diag_suffix(trace: Option<DarcTrace>) -> String {
    let Some(t) = trace else {
        return String::new();
    };
    let gate = if t.gate.is_safe() { "ok" } else { "closed" };
    format!(" darc[λ={:.2} gate={gate} flip={}]", t.lambda, t.flipped)
}

/// 在只读克隆的 `LuckTracker` 上试算本回合实时 `(z_luck, sigma_rem)`
pub(crate) fn preview_on_tracker(
    mut tracker: LuckTracker,
    input: DecisionInput,
) -> (Option<f64>, Option<f64>) {
    if tracker.observe_decision(input).is_ok() {
        (tracker.z_luck(), tracker.sigma_rem())
    } else {
        (None, None)
    }
}

/// 把索引候选的搜索结果换成真实动作列表（候选空间与 `actions` 一致时）
pub(crate) fn with_actions<A, D>(
    out: SearchOutput<usize, D>,
    actions: Vec<A>,
) -> SearchOutput<A, D> {
    SearchOutput {
        actions,
        action_results: out.action_results,
        terminal_results: out.terminal_results,
        best_action_idx: out.best_action_idx,
        radical_factor: out.radical_factor,
        ordered_rollouts: out.ordered_rollouts,
    }
}

/// 从搜索输出提取运气追踪所需的官方分与波动。
pub(crate) fn extract_luck_stats<A>(
    out: &SearchOutput<A, MatsuriTerminalStats>,
    index_map: &[usize],
    hand_index: usize,
    fallback_hand: Option<&SearchCandidate>,
) -> (f64, f64, f64, f64) {
    luck_stats_for_pick(
        &out.action_results,
        &out.terminal_results,
        out.best_action_idx,
        index_map,
        hand_index,
        fallback_hand,
    )
}

pub(crate) fn luck_stats_for_pick(
    action_results: &[ActionResult],
    terminal_results: &[MatsuriTerminalStats],
    engine_pick: usize,
    index_map: &[usize],
    hand_index: usize,
    fallback_hand: Option<&SearchCandidate>,
) -> (f64, f64, f64, f64) {
    let engine_official = terminal_results
        .get(engine_pick)
        .map(|t| t.official_score.mean())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let hand_pos = index_map.iter().position(|&orig| orig == hand_index);
    let hand_official = hand_pos
        .and_then(|pos| terminal_results.get(pos))
        .map(|t| t.official_score.mean())
        .filter(|v| v.is_finite())
        .or_else(|| {
            fallback_hand
                .map(|c| c.official_score)
                .filter(|v| v.is_finite())
        })
        .unwrap_or(engine_official);
    let mut best_official = terminal_results
        .iter()
        .map(|t| t.official_score.mean())
        .filter(|v| v.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    if let Some(hand_cand) = fallback_hand
        && hand_cand.official_score.is_finite()
    {
        best_official = best_official.max(hand_cand.official_score);
    }
    if !best_official.is_finite() {
        best_official = hand_official;
    }
    let rollout_stdev = terminal_results
        .get(engine_pick)
        .map(|t| t.official_score.stdev())
        .filter(|sd| sd.is_finite() && *sd > 0.0)
        .or_else(|| {
            hand_pos
                .and_then(|pos| terminal_results.get(pos))
                .map(|t| t.official_score.stdev())
                .filter(|sd| sd.is_finite() && *sd > 0.0)
        })
        .or_else(|| {
            action_results
                .get(engine_pick)
                .map(|r| r.stdev())
                .filter(|sd| sd.is_finite() && *sd > 0.0)
        })
        .unwrap_or(0.0);
    let career_failed_rate = terminal_results
        .get(engine_pick)
        .map(|t| t.career_failed.mean())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    (
        hand_official,
        best_official,
        rollout_stdev,
        career_failed_rate,
    )
}

/// **单局终局分的标准差**（候选样本方差按搜索次数加权的合并）
///
/// `sqrt(Σ nᵢσᵢ² / N)`：语义是「照着搜索选出的走法打一局，终局得分相对期望的典型波动」，
/// 不随搜索预算收敛（「期望分本身估得准不准」是另一回事，不在本字段里）。在线运气行的
/// 「期望 ±σ」用它——玩家关心的是终局落在哪个区间，而不是期望分本身估得有多准。
pub(crate) fn pooled_stdev(candidates: &[SearchCandidate]) -> f64 {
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

/// **单局官方终局分的标准差**（同 `pooled_stdev` 口径，但用官方评分列）
///
/// SAU 下 `SearchCandidate.score`/`stdev` 是效用尺度，展示与运气追踪必须继续使用
/// 官方口径；非 SAU 与 `pooled_stdev` 数值相同。
pub(crate) fn pooled_official_stdev(candidates: &[SearchCandidate]) -> f64 {
    let total_n: f64 = candidates.iter().map(|c| f64::from(c.n)).sum();
    if candidates.is_empty() || total_n <= 0.0 {
        return 0.0;
    }
    let variance: f64 = candidates
        .iter()
        .map(|c| f64::from(c.n) * c.official_stdev * c.official_stdev)
        .sum();
    (variance / total_n).sqrt()
}

/// 终局 PT 数（原始值，非分数）的样本数加权均值——官方口径换算用
pub(crate) fn weighted_pt(candidates: &[SearchCandidate]) -> f64 {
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
