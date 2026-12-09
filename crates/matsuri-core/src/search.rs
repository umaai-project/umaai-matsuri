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
use rayon::prelude::*;
use umaai_core::diag::DiagGuard;
use umaai_core::gamedata::{EventChoice, EventData};
use umaai_core::{Data, RolloutSeeds};
use umasim::game::{Game, Trainer, UmaFlagsExt};
use umasim::search::{
    ActionResult, FlatSearch, FlatSearchGame, OrderedRollouts, RolloutOutcome, SearchConfig,
    SearchOutput, SearchProbe, SearchScheme, ShRanking, ShRoundView, TerminalRecord,
};

use crate::config::{MatsuriConfig, SearchSchemeKind, SearchScopeConfig};
use crate::darc::{self, DarcTrace, Gate as DarcGate};
use crate::diag;
use crate::game::{Action, MatsuriGame};
use crate::luck::{ActualChoiceInput, DecisionInput, DecisionSurface, LuckTracker, P90Config};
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
/// 自适应 CRN 配对 Racing 首轮批次样本数
const RACE_INIT_N: usize = 64;
/// 全 120 教诲两段 Race 的粗筛首轮样本数（复用至后续轮次，零浪费）
const ADVICE_RACE_COARSE_N: usize = 16;
/// 全 120 教诲两段 Race 粗筛后保留进入标准 Race 的候选上限
const ADVICE_RACE_COARSE_KEEP: usize = 24;
/// 自适应 CRN 配对 Racing 触发统计显著性淘汰所需的最小有效配对数
const RACE_MIN_PAIRED: usize = 32;

/// 自适应 CRN 配对 Racing 的统计显著性 Z 阈值（随累计样本量递增逐步收紧）
fn race_z_threshold(n_planned: usize) -> f64 {
    if n_planned < 128 {
        3.5
    } else if n_planned < 256 {
        3.25
    } else if n_planned < 1024 {
        3.0
    } else {
        2.75
    }
}

/// 在共同有效且有限的 CRN 槽位上计算 `a - b` 的配对差分统计 `(有效配对数, 差分均值, 配对标准误)`
fn race_paired_diff(a: &[Option<f64>], b: &[Option<f64>]) -> (usize, f64, f64) {
    let mut count = 0usize;
    let mut sum = 0.0;
    for (va, vb) in a.iter().zip(b.iter()) {
        if let (Some(x), Some(y)) = (*va, *vb)
            && x.is_finite()
            && y.is_finite()
        {
            sum += x - y;
            count += 1;
        }
    }
    if count == 0 {
        return (0, 0.0, 0.0);
    }
    let mean = sum / count as f64;
    if count == 1 {
        return (1, mean, 0.0);
    }
    let mut ss = 0.0;
    for (va, vb) in a.iter().zip(b.iter()) {
        if let (Some(x), Some(y)) = (*va, *vb)
            && x.is_finite()
            && y.is_finite()
        {
            let diff = (x - y) - mean;
            ss += diff * diff;
        }
    }
    let se = (ss / ((count - 1) as f64 * count as f64)).max(0.0).sqrt();
    (count, mean, se)
}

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
    darc: Option<DarcTrace>,
    display_baseline: Option<f64>,
    extra_candidate: Option<SearchCandidate>,
}

/// D-ARC 单次决策排序的中间结果（供后续无偏重估与离线 tracker 提交）
struct DarcDecision {
    picked: usize,
    trace: Option<DarcTrace>,
    hand_official: f64,
    best_official: f64,
    is_external: bool,
}

/// SH 首轮冻结的 D-ARC 风险上下文（本决策后续轮次全程复用，绝不漂移）
#[derive(Debug, Clone, Copy)]
struct FrozenDarcContext {
    lambda: f64,
    z_luck: Option<f64>,
    sigma_rem: Option<f64>,
    gate: DarcGate,
}

/// SH × D-ARC 配对分位排名器：首轮冻结风险预算，后续轮次在存活集上零漂移排序
struct PairedQuantileSh<'a> {
    trainer: &'a MatsuriSearchTrainer,
    game: &'a MatsuriGame,
    surface: DecisionSurface,
    index_map: &'a [usize],
    hand_index: usize,
    external_peek: Option<ExternalLuck>,
    frozen: Option<FrozenDarcContext>,
    /// 末轮 `(chosen_sub, engine_sub, top_pick)`；供 `finalize` 校验 `chosen_sub == out.best_action_idx`
    last_top_pick: Option<(usize, usize, darc::Pick)>,
}

impl<'a> PairedQuantileSh<'a> {
    fn new(
        trainer: &'a MatsuriSearchTrainer,
        game: &'a MatsuriGame,
        surface: DecisionSurface,
        index_map: &'a [usize],
        hand_index: usize,
    ) -> Self {
        Self {
            trainer,
            game,
            surface,
            index_map,
            hand_index,
            external_peek: trainer.peek_external_luck(),
            frozen: None,
            last_top_pick: None,
        }
    }

    fn mean_ordered(view: &ShRoundView<'_, MatsuriTerminalStats>) -> Vec<usize> {
        let mut ordered_alive = view.alive.to_vec();
        ordered_alive.sort_by(|&a, &b| {
            view.action_results[b]
                .weighted_mean(view.radical_factor)
                .total_cmp(&view.action_results[a].weighted_mean(view.radical_factor))
        });
        ordered_alive
    }

    fn freeze_round_zero(&self, view: &ShRoundView<'_, MatsuriTerminalStats>) -> FrozenDarcContext {
        let hand_pos = self
            .index_map
            .iter()
            .position(|&orig| orig == self.hand_index);
        let r0_best = view
            .alive
            .iter()
            .copied()
            .max_by(|&a, &b| {
                view.action_results[a]
                    .weighted_mean(view.radical_factor)
                    .total_cmp(&view.action_results[b].weighted_mean(view.radical_factor))
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or(0);
        let r0_best_official = view
            .terminal_results
            .get(r0_best)
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let hand_official = hand_pos
            .and_then(|pos| view.terminal_results.get(pos))
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(r0_best_official);
        let mut best_official = view
            .terminal_results
            .iter()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .fold(f64::NEG_INFINITY, f64::max);
        if !best_official.is_finite() {
            best_official = hand_official;
        }
        let rollout_stdev = hand_pos
            .and_then(|pos| view.terminal_results.get(pos))
            .map(|t| t.official_score.stdev())
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .or_else(|| {
                view.terminal_results
                    .get(r0_best)
                    .map(|t| t.official_score.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .or_else(|| {
                view.action_results
                    .get(r0_best)
                    .map(|r| r.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .unwrap_or(0.0);
        let career_failed_rate = view
            .terminal_results
            .get(r0_best)
            .map(|t| t.career_failed.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let preview_input = DecisionInput {
            turn: self.game.turn(),
            surface: self.surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            missed_great_success: false,
        };
        let (z_luck, sigma_rem) = self
            .trainer
            .preview_luck(self.external_peek.as_ref(), preview_input);
        let gate = self.trainer.build_gate(self.game);
        let lambda = darc::effective_lambda(&self.trainer.scope.darc, z_luck, gate);
        FrozenDarcContext {
            lambda,
            z_luck,
            sigma_rem,
            gate,
        }
    }

    fn rank_round(&mut self, view: &ShRoundView<'_, MatsuriTerminalStats>) -> Result<ShRanking> {
        let frozen = match self.frozen {
            Some(ctx) => ctx,
            None => {
                let ctx = self.freeze_round_zero(view);
                self.frozen = Some(ctx);
                ctx
            }
        };
        if frozen.lambda == 0.0 {
            self.last_top_pick = None;
            return Ok(ShRanking {
                ordered_alive: Self::mean_ordered(view),
                apply_mean_racing_guards: true,
            });
        }
        let mut engine_pick_local = 0usize;
        let mut best_mean = f64::NEG_INFINITY;
        for (local, &idx) in view.alive.iter().enumerate() {
            let m = view.action_results[idx].weighted_mean(view.radical_factor);
            if m > best_mean {
                best_mean = m;
                engine_pick_local = local;
            }
        }
        let alive_rows: Vec<Vec<Option<f64>>> = view
            .alive
            .iter()
            .map(|&idx| view.ordered_scores[idx].clone())
            .collect();
        if let Some(picks) = darc::rank(
            &alive_rows,
            engine_pick_local,
            &self.trainer.scope.darc,
            frozen.z_luck,
            frozen.sigma_rem,
            frozen.gate,
        ) {
            let ordered_alive = picks.iter().map(|p| view.alive[p.index]).collect();
            if let Some(top) = picks.first() {
                self.last_top_pick =
                    Some((view.alive[top.index], view.alive[engine_pick_local], *top));
            }
            Ok(ShRanking {
                ordered_alive,
                apply_mean_racing_guards: false,
            })
        } else {
            self.last_top_pick = None;
            Ok(ShRanking {
                ordered_alive: Self::mean_ordered(view),
                apply_mean_racing_guards: true,
            })
        }
    }

    fn finalize(self, out: &SearchOutput<Action, MatsuriTerminalStats>) -> DarcDecision {
        let external = self.trainer.take_external_luck();
        let picked = out.best_action_idx;
        let (hand_official, best_official, rollout_stdev, career_failed_rate) =
            extract_luck_stats(out, self.index_map, self.hand_index, None);
        let frozen = self.frozen.unwrap_or_else(|| {
            let preview_input = DecisionInput {
                turn: self.game.turn(),
                surface: self.surface,
                hand_official_score: hand_official,
                best_official_score: best_official,
                rollout_stdev,
                career_failed_rate,
                missed_great_success: false,
            };
            let (z_luck, sigma_rem) = self.trainer.preview_luck(external.as_ref(), preview_input);
            let gate = self.trainer.build_gate(self.game);
            let lambda = darc::effective_lambda(&self.trainer.scope.darc, z_luck, gate);
            FrozenDarcContext {
                lambda,
                z_luck,
                sigma_rem,
                gate,
            }
        });
        let trace = if frozen.lambda > 0.0
            && let Some((chosen_sub, engine_sub, top)) = self.last_top_pick
            && chosen_sub == picked
        {
            let chosen_orig = self.index_map[picked];
            let engine_orig = self.index_map[engine_sub];
            Some(DarcTrace {
                lambda: frozen.lambda,
                z_luck: frozen.z_luck,
                sigma_rem: frozen.sigma_rem,
                delta: top.delta,
                gate: frozen.gate,
                engine_pick: engine_orig,
                flipped: chosen_orig != engine_orig,
                chosen_ucvar: top.ucvar,
                chosen_objective: top.objective,
                chosen_penalty: top.penalty,
            })
        } else {
            out.ordered_rollouts
                .as_ref()
                .and_then(|ordered| ordered.per_candidate.get(picked))
                .and_then(|row| {
                    darc::pick(
                        std::slice::from_ref(row),
                        0,
                        &self.trainer.scope.darc,
                        frozen.z_luck,
                        frozen.sigma_rem,
                        frozen.gate,
                    )
                })
                .map(|pick| {
                    let orig = self.index_map[picked];
                    DarcTrace {
                        lambda: frozen.lambda,
                        z_luck: frozen.z_luck,
                        sigma_rem: frozen.sigma_rem,
                        delta: pick.delta,
                        gate: frozen.gate,
                        engine_pick: orig,
                        flipped: false,
                        chosen_ucvar: pick.ucvar,
                        chosen_objective: pick.objective,
                        chosen_penalty: pick.penalty,
                    }
                })
        };
        DarcDecision {
            picked,
            trace,
            hand_official,
            best_official,
            is_external: external.is_some(),
        }
    }
}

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
struct OfflineLuckState {
    tracker: LuckTracker,
    last_turn: Option<i32>,
}

impl OfflineLuckState {
    fn new(p90: P90Config) -> Result<Self> {
        let tracker = LuckTracker::new(p90)
            .map_err(|msg| anyhow::anyhow!("初始化内部 LuckTracker 失败: {msg}"))?;
        Ok(Self {
            tracker,
            last_turn: None,
        })
    }

    fn preview_clone(&self, turn: i32) -> LuckTracker {
        let mut cloned = self.tracker.clone();
        if turn == 0 || self.last_turn.is_some_and(|prev| turn < prev) {
            cloned.reset();
        }
        cloned
    }

    fn commit_selfplay(&mut self, decision: DecisionInput, actual: ActualChoiceInput) {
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
fn darc_diag_suffix(trace: Option<DarcTrace>) -> String {
    let Some(t) = trace else {
        return String::new();
    };
    let gate = if t.gate.is_safe() { "ok" } else { "closed" };
    format!(" darc[λ={:.2} gate={gate} flip={}]", t.lambda, t.flipped)
}

/// 在只读克隆的 `LuckTracker` 上试算本回合实时 `(z_luck, sigma_rem)`
fn preview_on_tracker(
    mut tracker: LuckTracker,
    input: DecisionInput,
) -> (Option<f64>, Option<f64>) {
    if tracker.observe_decision(input).is_ok() {
        (tracker.z_luck(), tracker.sigma_rem())
    } else {
        (None, None)
    }
}

/// 从搜索输出提取 `LuckTracker` 所需的 `(hand_official, best_official, rollout_stdev, career_failed_rate)`
fn extract_luck_stats(
    out: &SearchOutput<Action, MatsuriTerminalStats>,
    index_map: &[usize],
    hand_index: usize,
    fallback_hand: Option<&SearchCandidate>,
) -> (f64, f64, f64, f64) {
    let engine_pick = out.best_action_idx;
    let engine_official = out
        .terminal_results
        .get(engine_pick)
        .map(|t| t.official_score.mean())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let hand_pos = index_map.iter().position(|&orig| orig == hand_index);
    let hand_official = hand_pos
        .and_then(|pos| out.terminal_results.get(pos))
        .map(|t| t.official_score.mean())
        .filter(|v| v.is_finite())
        .or_else(|| {
            fallback_hand
                .map(|c| c.official_score)
                .filter(|v| v.is_finite())
        })
        .unwrap_or(engine_official);
    let mut best_official = out
        .terminal_results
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
    let rollout_stdev = out
        .terminal_results
        .get(engine_pick)
        .map(|t| t.official_score.stdev())
        .filter(|sd| sd.is_finite() && *sd > 0.0)
        .or_else(|| {
            hand_pos
                .and_then(|pos| out.terminal_results.get(pos))
                .map(|t| t.official_score.stdev())
                .filter(|sd| sd.is_finite() && *sd > 0.0)
        })
        .or_else(|| {
            out.action_results
                .get(engine_pick)
                .map(|r| r.stdev())
                .filter(|sd| sd.is_finite() && *sd > 0.0)
        })
        .unwrap_or(0.0);
    let career_failed_rate = out
        .terminal_results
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
    /// 相对 `chosen` 的 CRN 配对差分标准误（`chosen` 自身及无 ≥2 对公共有效样本时为 `None`）
    pub paired_se: Option<f64>,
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
    /// 期望分（**官方口径**：搜索分扣掉 PT 项放大差额，与终局得分同量纲）
    pub expected_score: f64,
    /// 期望分对应的评价档次名（`constants.rank_names`；数据未初始化时为空串）
    pub expected_rank: String,
    /// D-ARC 阶段 1 分布排序诊断摘要（`[search.darc].enabled = false` 或 Event 面时为 `None`）
    pub darc: Option<DarcTrace>,
    /// 展示层专用分差基线（事件搜索时为无事件 no-op CRN 推算基准；其余决策面为 `None`，回落 `baseline`）
    pub display_baseline: Option<f64>,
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
    /// 动态融合对称搜索器（启用 `dynamic_fusion` 时构造，rollout 强制跳过静态 route 先验）
    fusion_search: Option<FlatSearch<MatsuriGame>>,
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
    /// 离线自博弈的内部零漂移运气追踪状态
    offline_luck: Mutex<OfflineLuckState>,
    /// 在线会话注入的单次决策权威运气上下文（消费后自动清空）
    external_luck: Mutex<Option<ExternalLuck>>,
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
        let darc_enabled = config.search.darc.enabled;
        match config.search.scheme {
            SearchSchemeKind::Ucb => {
                if darc_enabled {
                    search.radical_factor_max = 0.0;
                    search.use_ucb = false;
                    search.record_ordered_rollouts = true;
                } else if config.search.event {
                    search.record_ordered_rollouts = true;
                }
            }
            SearchSchemeKind::Sh => {
                search.scheme = SearchScheme::sh(config.search.search_n);
                search.search_group_size = SH_GROUP_ALIGN;
                search.record_ordered_rollouts = true;
                if darc_enabled {
                    search.radical_factor_max = 0.0;
                }
            }
            SearchSchemeKind::Race => {
                search.record_ordered_rollouts = true;
                if darc_enabled {
                    search.radical_factor_max = 0.0;
                }
            }
        }
        let pt_favor_rate = search.pt_favor_rate;
        let scope = config.search.clone();
        let fallback = MatsuriTrainer::new(config.clone());
        let probe = Arc::new(Mutex::new(Vec::new()));
        let searcher = FlatSearch::<MatsuriGame>::new(search.clone())
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true)
            .with_probe(Arc::clone(&probe));
        let fusion_search = config.search.dynamic_fusion.then(|| {
            FlatSearch::<MatsuriGame>::new(search.clone())
                .with_rollout_trainer(
                    MatsuriTrainer::new(config.clone()).with_ignore_route_prior(true),
                )
                .with_parallel(true)
                .with_probe(Arc::clone(&probe))
        });
        let mut coarse_cfg = search;
        coarse_cfg.scheme = SearchScheme::Ucb;
        coarse_cfg.search_n = coarse_cfg.search_n.clamp(1, ADVICE_COARSE_N);
        coarse_cfg.use_ucb = false;
        coarse_cfg.radical_factor_max = 0.0;
        coarse_cfg.record_ordered_rollouts = darc_enabled;
        let coarse_advice = FlatSearch::<MatsuriGame>::new(coarse_cfg)
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true);
        let offline_luck = OfflineLuckState::new(config.p90.clone())?;
        let trainer = Self {
            search: searcher,
            coarse_advice,
            fusion_search,
            unbiased_eval: None,
            rollout_config: config,
            fallback,
            scope,
            pt_favor_rate,
            last: Mutex::new(None),
            probe,
            last_ordered: Mutex::new(None),
            last_health: Mutex::new(None),
            offline_luck: Mutex::new(offline_luck),
            external_luck: Mutex::new(None),
        };
        if darc_enabled {
            let eval_n = DARC_DEFAULT_UNBIASED_EVAL_N.min(trainer.scope.search_n);
            Ok(trainer.with_unbiased_eval_n(eval_n))
        } else {
            Ok(trainer)
        }
    }

    /// 注入或清空在线会话的权威运气上下文（单次决策消费后自动清空，避免串帧泄漏）
    pub fn set_external_luck(&self, ctx: Option<ExternalLuck>) {
        *self
            .external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ctx;
    }

    /// 只读克隆外部运气上下文（供两段教诲 Stage 1 粗筛试算，不提前消费）
    fn peek_external_luck(&self) -> Option<ExternalLuck> {
        self.external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 取出并清空外部运气上下文（供最终决策消费）
    fn take_external_luck(&self) -> Option<ExternalLuck> {
        self.external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// 构造当前局面的 D-ARC 安全门控
    fn build_gate(&self, game: &MatsuriGame) -> DarcGate {
        DarcGate {
            early_turn: game.turn() < self.scope.darc.min_turn,
            obligation_pending: game.is_obligation_pending(DARC_OBLIGATION_SLACK),
            checkpoint_tight: game.is_checkpoint_tight(DARC_GATE_HORIZON),
            ill: !game.uma().flags.ill.is_empty(),
        }
    }

    /// 在只读上下文上试算本回合实时 `(z_luck, sigma_rem)`（绝不修改任何追踪器）
    fn preview_luck(
        &self,
        external: Option<&ExternalLuck>,
        input: DecisionInput,
    ) -> (Option<f64>, Option<f64>) {
        match external {
            Some(ExternalLuck::Resolved { z_luck, sigma_rem }) => (*z_luck, *sigma_rem),
            Some(ExternalLuck::Preview(tracker)) => preview_on_tracker(tracker.clone(), input),
            None => {
                let cloned = self
                    .offline_luck
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .preview_clone(input.turn);
                preview_on_tracker(cloned, input)
            }
        }
    }

    /// 执行 D-ARC 零滞后排序（消费外部上下文；关闭时直接走引擎首选）
    fn resolve_darc_decision(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        index_map: &[usize],
        hand_index: usize,
        fallback_hand: Option<&SearchCandidate>,
    ) -> DarcDecision {
        let external = self.take_external_luck();
        let engine_pick = out.best_action_idx;
        if !self.scope.darc.enabled {
            return DarcDecision {
                picked: engine_pick,
                trace: None,
                hand_official: 0.0,
                best_official: 0.0,
                is_external: external.is_some(),
            };
        }
        let (hand_official, best_official, rollout_stdev, career_failed_rate) =
            extract_luck_stats(out, index_map, hand_index, fallback_hand);
        let preview_input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            missed_great_success: false,
        };
        let (z_luck, sigma_rem) = self.preview_luck(external.as_ref(), preview_input);
        let gate = self.build_gate(game);
        let picked_darc = out.ordered_rollouts.as_ref().and_then(|ordered| {
            darc::pick(
                &ordered.per_candidate,
                engine_pick,
                &self.scope.darc,
                z_luck,
                sigma_rem,
                gate,
            )
        });
        let (picked, trace) = match picked_darc {
            Some(best) => {
                let chosen_orig = index_map[best.index];
                let engine_orig = index_map[engine_pick];
                (
                    best.index,
                    Some(DarcTrace {
                        lambda: best.lambda,
                        z_luck,
                        sigma_rem,
                        delta: best.delta,
                        gate,
                        engine_pick: engine_orig,
                        flipped: chosen_orig != engine_orig,
                        chosen_ucvar: best.ucvar,
                        chosen_objective: best.objective,
                        chosen_penalty: best.penalty,
                    }),
                )
            }
            None => (engine_pick, None),
        };
        DarcDecision {
            picked,
            trace,
            hand_official,
            best_official,
            is_external: external.is_some(),
        }
    }

    /// 离线模式下向内部 `LuckTracker` 提交本回合观测与实际动作（含无偏重估）
    fn commit_offline_darc_luck(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        decision: &DarcDecision,
        unbiased_official: Option<f64>,
    ) {
        if !self.scope.darc.enabled || decision.is_external {
            return;
        }
        let chosen_official = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(decision.hand_official);
        let rollout_stdev = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.official_score.stdev())
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .or_else(|| {
                out.action_results
                    .get(decision.picked)
                    .map(|r| r.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .unwrap_or(0.0);
        let career_failed_rate = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.career_failed.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: decision.hand_official,
            best_official_score: decision.best_official,
            rollout_stdev,
            career_failed_rate,
            missed_great_success: false,
        };
        let actual = ActualChoiceInput {
            hand_official_score: decision.hand_official,
            best_official_score: chosen_official,
            actual_official_score: chosen_official,
            unbiased_actual_official_score: unbiased_official,
        };
        self.offline_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commit_selfplay(input, actual);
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
        cfg.scheme = SearchScheme::Ucb;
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

    /// 无事件（no-op）单次 rollout：跳过当前事件的 `apply_event`，推进剩余队列与后续舞台至终局
    fn run_event_noop_rollout(&self, game: &MatsuriGame, seed: u64) -> Result<f64> {
        let mut sim = game.fork_for_rollout(seed);
        if !sim.has_pending_event() {
            bail!("事件搜索缺少事件队列游标");
        }
        let mut streams = sim.base.take_rule_streams()?;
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
        sim.finish_root_stage(&event_token(0), &self.fallback, &mut sim_rng)?;
        while sim.next() {
            sim.run_stage(&self.fallback, &mut sim_rng)?;
        }
        sim.on_simulation_end(&self.fallback, &mut sim_rng)?;
        sim.search_score(self.pt_favor_rate)
    }

    /// 计算事件搜索的无事件（no-op）CRN 展示基线
    ///
    /// 使用与选项搜索完全相同的 `RolloutSeeds::from_root(root_seed)` 前 `n_noop` 颗种子（零主 RNG 消费），
    /// 在双方均有限的配对槽位上计算首选相对无事件的低方差净收益 `delta_chosen`，
    /// 返回 `chosen_mean - delta_chosen` 供展示层渲染。
    fn compute_event_noop_baseline(
        &self,
        game: &MatsuriGame,
        root_seed: u64,
        chosen_scores: &[Option<f64>],
        chosen_mean: f64,
    ) -> Option<f64> {
        if !chosen_mean.is_finite() || chosen_scores.is_empty() {
            return None;
        }
        let n_noop = chosen_scores.len().min(EVENT_NOOP_MAX_N);
        let seeds = RolloutSeeds::from_root(root_seed);
        let _diag_guard = DiagGuard::suppress();
        let noop_scores: Vec<Option<f64>> = (0..n_noop)
            .into_par_iter()
            .map(|k| {
                self.run_event_noop_rollout(game, seeds.seed_at(k))
                    .ok()
                    .filter(|v| v.is_finite())
            })
            .collect();
        let mut pair_count = 0usize;
        let mut delta_sum = 0.0;
        for (chosen_v, noop_v) in chosen_scores[..n_noop].iter().zip(noop_scores.iter()) {
            if let (Some(c), Some(n)) = (*chosen_v, *noop_v)
                && c.is_finite()
                && n.is_finite()
            {
                delta_sum += c - n;
                pair_count += 1;
            }
        }
        if pair_count == 0 {
            return None;
        }
        let delta_chosen = delta_sum / pair_count as f64;
        let baseline = chosen_mean - delta_chosen;
        baseline.is_finite().then_some(baseline)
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

    /// 搜索结束后统一收口：单次取出最新探针，构建并保存摘要、有序样本与 rollout 健康度
    fn finish_search(
        &self,
        game: &MatsuriGame,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        index_map: impl Fn(usize) -> usize,
        describe: impl Fn(usize) -> String,
        meta: ChoiceMeta,
    ) {
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        let alive = probe
            .as_ref()
            .and_then(|p| p.sh_rounds.last())
            .map(Vec::as_slice);
        let summary = self.summary_of(game, out, index_map, describe, alive, meta);
        self.set_last(summary);
        self.record_rollout(out, probe);
    }

    /// 搜索结束后收集有序样本与健康度（复用 `finish_search` 取出的探针）
    fn record_rollout(
        &self,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        probe: Option<SearchProbe>,
    ) {
        *self
            .last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = out.ordered_rollouts.clone();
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
        paired_se: Option<f64>,
        eliminated: bool,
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
            paired_se,
            eliminated,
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
        alive: Option<&[usize]>,
        meta: ChoiceMeta,
    ) -> SearchSummary {
        let num_cands = out.action_results.len();
        let chosen_pos = (0..num_cands).find(|&pos| index_map(pos) == meta.chosen);
        let per_candidate = out
            .ordered_rollouts
            .as_ref()
            .map(|ordered| ordered.per_candidate.as_slice());
        let chosen_row = chosen_pos.and_then(|pos| per_candidate.and_then(|rows| rows.get(pos)));
        let alive_set = alive.filter(|set| !set.is_empty() && num_cands > 1);
        let mut candidates: Vec<SearchCandidate> = (0..num_cands)
            .filter_map(|position| {
                let index = index_map(position);
                let is_chosen = Some(position) == chosen_pos;
                let eliminated = if let Some(survivors) = alive_set {
                    !is_chosen && !survivors.contains(&position)
                } else {
                    false
                };
                let paired_se = if is_chosen {
                    None
                } else if let (Some(chosen_scores), Some(cand_scores)) = (
                    chosen_row,
                    per_candidate.and_then(|rows| rows.get(position)),
                ) {
                    let (pair_count, _mean_d, se) = race_paired_diff(chosen_scores, cand_scores);
                    (pair_count >= 2 && se.is_finite()).then_some(se)
                } else {
                    None
                };
                Self::candidate_of(out, position, index, describe(index), paired_se, eliminated)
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
        if let Some(extra) = meta.extra_candidate {
            candidates.push(extra);
        }
        SearchSummary {
            candidates,
            chosen: meta.chosen,
            hand_index: meta.hand_index,
            chosen_unbiased_official_score: meta.unbiased_official_score,
            baseline,
            baseline_stdev,
            expected_score,
            expected_rank,
            darc: meta.darc,
            display_baseline: meta.display_baseline,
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

    /// 自适应 CRN 配对 Racing 搜索内核（支持纯均值与 D-ARC 存活集/右尾保护对齐）
    ///
    /// 从 `RACE_INIT_N = 64` 起步按倍增批次推进至 `search_n` 上限；所有存活候选共享同索引 CRN 种子，
    /// 每轮计算头名与各候选的配对差均值与配对标准误，按自适应 Z 阈值淘汰统计显著落后候选；
    /// 仅剩 1 个存活候选时提前终止。严格只消耗 1 次 decision RNG。
    ///
    /// 当 `darc_ctx` 为 `Some`（`Race + D-ARC`）时：
    /// - 首轮结束冻结 `(lambda, z_luck, sigma_rem, gate)`，后续轮次零漂移复用；
    /// - 当 `lambda > 0` 时，每轮在同 `n` 存活集上以 `darc::rank` 保护 D-ARC 首选与目标分不劣于
    ///   均值头名的右尾候选，避免高方差胡牌路线在均值淘汰轮被误杀；
    /// - 终局仅在同 `n` 存活集 `alive` 内裁决 D-ARC 最优动作，杜绝不等样本数下的 UCVaR 偏差。
    fn run_race_search_inner<F>(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
        darc_ctx: Option<(DecisionSurface, &[usize], usize)>,
        rollout: F,
    ) -> Result<(
        SearchOutput<Action, MatsuriTerminalStats>,
        Option<DarcDecision>,
    )>
    where
        F: Fn(&MatsuriGame, &Action, u64) -> Result<RolloutOutcome<MatsuriTerminal>> + Sync,
    {
        if actions.is_empty() {
            bail!("没有可用动作");
        }
        let cfg = self.search.config();
        let target_n = cfg.search_n.max(1);
        let total_turns = game.max_turn() as usize + 1;
        let remain_turns = total_turns.saturating_sub(game.turn() as usize) as f64;
        let radical_factor = (remain_turns / total_turns as f64).powf(0.5) * cfg.radical_factor_max;
        let seeds = RolloutSeeds::from_rng(rng);
        let stage_key = game.crn_stage_key();
        let _diag_guard = DiagGuard::suppress();
        let probe_started = Instant::now();

        let num_actions = actions.len();
        let mut action_results: Vec<ActionResult> =
            (0..num_actions).map(|_| ActionResult::new()).collect();
        let mut terminal_results: Vec<MatsuriTerminalStats> =
            vec![MatsuriTerminalStats::default(); num_actions];
        let mut ordered_scores: Vec<Vec<Option<f64>>> =
            (0..num_actions).map(|_| Vec::new()).collect();
        let mut planned = vec![0usize; num_actions];
        let mut failed = vec![0usize; num_actions];
        let mut alive: Vec<usize> = (0..num_actions).collect();
        let mut n_planned = 0usize;
        let mut race_rounds: Vec<Vec<usize>> = Vec::new();
        let best_action_idx: usize;

        let external_peek = darc_ctx.as_ref().and_then(|_| self.peek_external_luck());
        let mut frozen_darc: Option<FrozenDarcContext> = None;

        // 全 120 教诲两段粗筛：仅当候选数 > ADVICE_COARSE_TOPK (32) 且预算 > 16 时触发，
        // 先以 n=16 共享 CRN 全扫一遍并复用样本，保留均值 Top-24（加保手写 argmax 供 LuckTracker 使用），
        // 再无缝进入标准 n=64 起步 Race；关闭 advice_full_race 时逐位不触发。
        if num_actions > ADVICE_COARSE_TOPK && target_n > ADVICE_RACE_COARSE_N {
            let batch = ADVICE_RACE_COARSE_N;
            let total_jobs = alive.len() * batch;
            let outcomes: Vec<Result<RolloutOutcome<MatsuriTerminal>>> = (0..total_jobs)
                .into_par_iter()
                .map(|job| {
                    let alive_pos = job / batch;
                    let k = job % batch;
                    let cand_idx = alive[alive_pos];
                    rollout(game, &actions[cand_idx], seeds.seed_at(k))
                })
                .collect();
            for (alive_pos, &cand_idx) in alive.iter().enumerate() {
                planned[cand_idx] += batch;
                let base = alive_pos * batch;
                for k in 0..batch {
                    match &outcomes[base + k] {
                        Ok(v) => {
                            action_results[cand_idx].add(v.score);
                            v.terminal.accumulate_into(&mut terminal_results[cand_idx]);
                            ordered_scores[cand_idx].push(Some(v.score));
                        }
                        Err(_) => {
                            failed[cand_idx] += 1;
                            ordered_scores[cand_idx].push(None);
                        }
                    }
                }
            }
            n_planned = batch;
            alive.retain(|&idx| action_results[idx].count() > 0);
            if alive.is_empty() {
                bail!("全 120 粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
            }
            let hand_pos = darc_ctx.and_then(|(_, index_map, hand_index)| {
                index_map.iter().position(|&orig| orig == hand_index)
            });
            alive.sort_by(|&a, &b| {
                action_results[b]
                    .weighted_mean(radical_factor)
                    .total_cmp(&action_results[a].weighted_mean(radical_factor))
                    .then_with(|| a.cmp(&b))
            });
            alive.truncate(ADVICE_RACE_COARSE_KEEP);
            if let Some(hp) = hand_pos
                && action_results[hp].count() > 0
                && !alive.contains(&hp)
            {
                alive.push(hp);
            }
            alive.sort_unstable();
            race_rounds.push(alive.clone());
        }

        loop {
            let next_target = if n_planned < RACE_INIT_N {
                RACE_INIT_N.min(target_n)
            } else {
                (n_planned * 2).min(target_n)
            };
            let batch = next_target.saturating_sub(n_planned);
            let offset = n_planned;

            let total_jobs = alive.len() * batch;
            let outcomes: Vec<Result<RolloutOutcome<MatsuriTerminal>>> = (0..total_jobs)
                .into_par_iter()
                .map(|job| {
                    let alive_pos = job / batch;
                    let k = job % batch;
                    let cand_idx = alive[alive_pos];
                    rollout(game, &actions[cand_idx], seeds.seed_at(offset + k))
                })
                .collect();

            for (alive_pos, &cand_idx) in alive.iter().enumerate() {
                planned[cand_idx] += batch;
                let base = alive_pos * batch;
                for k in 0..batch {
                    match &outcomes[base + k] {
                        Ok(v) => {
                            action_results[cand_idx].add(v.score);
                            v.terminal.accumulate_into(&mut terminal_results[cand_idx]);
                            ordered_scores[cand_idx].push(Some(v.score));
                        }
                        Err(_) => {
                            failed[cand_idx] += 1;
                            ordered_scores[cand_idx].push(None);
                        }
                    }
                }
            }
            n_planned = next_target;

            alive.retain(|&idx| action_results[idx].count() > 0);
            if alive.is_empty() {
                bail!("所有存活候选动作的 rollout 均失败，搜索结果不可用");
            }

            let leader = alive
                .iter()
                .copied()
                .max_by(|&a, &b| {
                    action_results[a]
                        .weighted_mean(radical_factor)
                        .total_cmp(&action_results[b].weighted_mean(radical_factor))
                        .then_with(|| b.cmp(&a))
                })
                .unwrap_or(alive[0]);

            // 首轮结束后冻结 D-ARC 上下文（与 PairedQuantileSh 零漂移口径一致）
            if let (None, Some((surface, index_map, hand_index))) = (frozen_darc, darc_ctx) {
                let hand_pos = index_map.iter().position(|&orig| orig == hand_index);
                let r0_best_official = terminal_results
                    .get(leader)
                    .map(|t| t.official_score.mean())
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                let hand_official = hand_pos
                    .and_then(|pos| terminal_results.get(pos))
                    .map(|t| t.official_score.mean())
                    .filter(|v| v.is_finite())
                    .unwrap_or(r0_best_official);
                let mut best_official = terminal_results
                    .iter()
                    .map(|t| t.official_score.mean())
                    .filter(|v| v.is_finite())
                    .fold(f64::NEG_INFINITY, f64::max);
                if !best_official.is_finite() {
                    best_official = hand_official;
                }
                let rollout_stdev = hand_pos
                    .and_then(|pos| terminal_results.get(pos))
                    .map(|t| t.official_score.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
                    .or_else(|| {
                        terminal_results
                            .get(leader)
                            .map(|t| t.official_score.stdev())
                            .filter(|sd| sd.is_finite() && *sd > 0.0)
                    })
                    .or_else(|| {
                        action_results
                            .get(leader)
                            .map(|r| r.stdev())
                            .filter(|sd| sd.is_finite() && *sd > 0.0)
                    })
                    .unwrap_or(0.0);
                let career_failed_rate = terminal_results
                    .get(leader)
                    .map(|t| t.career_failed.mean())
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                let preview_input = DecisionInput {
                    turn: game.turn(),
                    surface,
                    hand_official_score: hand_official,
                    best_official_score: best_official,
                    rollout_stdev,
                    career_failed_rate,
                    missed_great_success: false,
                };
                let (z_luck, sigma_rem) = self.preview_luck(external_peek.as_ref(), preview_input);
                let gate = self.build_gate(game);
                let lambda = darc::effective_lambda(&self.scope.darc, z_luck, gate);
                frozen_darc = Some(FrozenDarcContext {
                    lambda,
                    z_luck,
                    sigma_rem,
                    gate,
                });
            }

            if alive.len() == 1 || n_planned >= target_n {
                race_rounds.push(alive.clone());
                best_action_idx = leader;
                break;
            }

            // 当 D-ARC 激活（lambda > 0）时，在同 n 存活集上保护右尾候选不被均值检验误杀
            let mut darc_protected = vec![false; num_actions];
            if let Some(frozen) = frozen_darc
                && frozen.lambda > 0.0
                && let Some(leader_local) = alive.iter().position(|&idx| idx == leader)
            {
                let alive_rows: Vec<Vec<Option<f64>>> = alive
                    .iter()
                    .map(|&idx| ordered_scores[idx].clone())
                    .collect();
                if let Some(picks) = darc::rank(
                    &alive_rows,
                    leader_local,
                    &self.scope.darc,
                    frozen.z_luck,
                    frozen.sigma_rem,
                    frozen.gate,
                ) {
                    if let Some(top) = picks.first() {
                        darc_protected[alive[top.index]] = true;
                    }
                    let leader_obj = picks
                        .iter()
                        .find(|p| p.index == leader_local)
                        .map(|p| p.objective)
                        .unwrap_or(f64::NEG_INFINITY);
                    for p in &picks {
                        if p.objective >= leader_obj {
                            darc_protected[alive[p.index]] = true;
                        }
                    }
                }
            }

            let z = race_z_threshold(n_planned);
            let leader_wmean = action_results[leader].weighted_mean(radical_factor);
            alive.retain(|&idx| {
                if idx == leader || darc_protected[idx] {
                    return true;
                }
                if action_results[idx].weighted_mean(radical_factor) >= leader_wmean {
                    return true;
                }
                let (pair_count, mean_d, paired_se) =
                    race_paired_diff(&ordered_scores[leader], &ordered_scores[idx]);
                !(pair_count >= RACE_MIN_PAIRED && mean_d > 0.0 && mean_d >= z * paired_se)
            });
            race_rounds.push(alive.clone());

            if alive.len() == 1 {
                best_action_idx = alive[0];
                break;
            }
        }

        // 在同 n 存活集 alive 上完成终局 D-ARC 裁决（避免已淘汰小样本候选的 UCVaR 偏差）
        let mut final_best = best_action_idx;
        let darc_decision = if let Some((_surface, index_map, hand_index)) = darc_ctx {
            let external = self.take_external_luck();
            let frozen = frozen_darc.unwrap_or(FrozenDarcContext {
                lambda: 0.0,
                z_luck: None,
                sigma_rem: None,
                gate: self.build_gate(game),
            });
            let engine_sub = best_action_idx;
            let leader_local = alive.iter().position(|&idx| idx == engine_sub).unwrap_or(0);
            let alive_rows: Vec<Vec<Option<f64>>> = alive
                .iter()
                .map(|&idx| ordered_scores[idx].clone())
                .collect();
            let picked_darc = darc::pick(
                &alive_rows,
                leader_local,
                &self.scope.darc,
                frozen.z_luck,
                frozen.sigma_rem,
                frozen.gate,
            );
            let (picked, trace) = match picked_darc {
                Some(best) => {
                    let chosen_sub = alive[best.index];
                    let chosen_orig = index_map[chosen_sub];
                    let engine_orig = index_map[engine_sub];
                    (
                        chosen_sub,
                        Some(DarcTrace {
                            lambda: frozen.lambda,
                            z_luck: frozen.z_luck,
                            sigma_rem: frozen.sigma_rem,
                            delta: best.delta,
                            gate: frozen.gate,
                            engine_pick: engine_orig,
                            flipped: chosen_orig != engine_orig,
                            chosen_ucvar: best.ucvar,
                            chosen_objective: best.objective,
                            chosen_penalty: best.penalty,
                        }),
                    )
                }
                None => (engine_sub, None),
            };
            final_best = picked;
            let tmp_out = SearchOutput::with_terminals_and_best(
                actions.to_vec(),
                action_results.clone(),
                terminal_results.clone(),
                radical_factor,
                engine_sub,
            )?;
            let (hand_official, best_official, _, _) =
                extract_luck_stats(&tmp_out, index_map, hand_index, None);
            Some(DarcDecision {
                picked,
                trace,
                hand_official,
                best_official,
                is_external: external.is_some(),
            })
        } else {
            None
        };

        let mut out = SearchOutput::with_terminals_and_best(
            actions.to_vec(),
            action_results,
            terminal_results,
            radical_factor,
            final_best,
        )?;
        if cfg.record_ordered_rollouts {
            out.ordered_rollouts = Some(OrderedRollouts {
                root_seed: seeds.root(),
                per_candidate: ordered_scores,
            });
        }

        let succeeded: Vec<usize> = out
            .action_results
            .iter()
            .map(|r| r.count() as usize)
            .collect();
        let probe = SearchProbe {
            turn: game.turn() as usize,
            stage_key,
            candidates: num_actions,
            planned,
            succeeded,
            failed,
            radical_factor,
            best_action_idx: final_best,
            sh_rounds: race_rounds,
            started: probe_started,
            elapsed: probe_started.elapsed(),
        };
        if let Ok(mut list) = self.probe.lock() {
            list.push(probe);
        }
        Ok((out, darc_decision))
    }

    /// 自适应 CRN 配对 Racing 搜索内核（无 D-ARC，供 Event 与固定根评测复用）
    fn run_race_search<F>(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<Action, MatsuriTerminalStats>>
    where
        F: Fn(&MatsuriGame, &Action, u64) -> Result<RolloutOutcome<MatsuriTerminal>> + Sync,
    {
        let (out, _) = self.run_race_search_inner(game, actions, rng, None, rollout)?;
        Ok(out)
    }

    /// 对给定根局面与候选动作执行单次底层搜索并返回输出与成本探针（供评测工具复用）
    pub fn search_root_with_probe(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<(
        SearchOutput<Action, MatsuriTerminalStats>,
        Option<SearchProbe>,
    )> {
        let out = match self.scope.scheme {
            SearchSchemeKind::Race => self.run_race_search(game, actions, rng, |g, a, seed| {
                self.search
                    .simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)
            })?,
            SearchSchemeKind::Ucb | SearchSchemeKind::Sh => self
                .search
                .search::<MatsuriTerminal, _>(game, actions, rng, MatsuriTerminal::of)?,
        };
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        Ok((out, probe))
    }

    /// 执行一次动作搜索（Train / Advice / Fusion 共用）：`Sh + D-ARC` 走 `PairedQuantileSh` 回调，`Race` 走自适应配对早停（含 D-ARC 存活集与右尾保护），其余走原生搜索
    fn run_action_search(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        subset: &[Action],
        index_map: &[usize],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<(SearchOutput<Action, MatsuriTerminalStats>, DarcDecision)> {
        self.run_action_search_with(
            &self.search,
            game,
            surface,
            subset,
            index_map,
            hand_index,
            rng,
        )
    }

    /// 指定底层 `FlatSearch` 实例执行一次动作搜索（允许动态融合使用无静态先验偏置的对称 rollout 搜索器）
    #[allow(clippy::too_many_arguments)]
    fn run_action_search_with(
        &self,
        searcher: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        surface: DecisionSurface,
        subset: &[Action],
        index_map: &[usize],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<(SearchOutput<Action, MatsuriTerminalStats>, DarcDecision)> {
        if self.scope.scheme == SearchSchemeKind::Race {
            if self.scope.darc.enabled {
                let (out, decision) = self.run_race_search_inner(
                    game,
                    subset,
                    rng,
                    Some((surface, index_map, hand_index)),
                    |g, a, seed| {
                        searcher.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)
                    },
                )?;
                let decision = decision.expect("darc_ctx=Some 必须返回 DarcDecision");
                return Ok((out, decision));
            }
            let out = self.run_race_search(game, subset, rng, |g, a, seed| {
                searcher.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)
            })?;
            let decision =
                self.resolve_darc_decision(game, surface, &out, index_map, hand_index, None);
            return Ok((out, decision));
        }
        if self.scope.scheme == SearchSchemeKind::Sh && self.scope.darc.enabled {
            let mut ranker = PairedQuantileSh::new(self, game, surface, index_map, hand_index);
            let out = searcher.search_with_ranker::<MatsuriTerminal, _, _>(
                game,
                subset,
                rng,
                MatsuriTerminal::of,
                |view| ranker.rank_round(view),
            )?;
            let decision = ranker.finalize(&out);
            return Ok((out, decision));
        }
        let out = searcher.search::<MatsuriTerminal, _>(game, subset, rng, MatsuriTerminal::of)?;
        let decision = self.resolve_darc_decision(game, surface, &out, index_map, hand_index, None);
        Ok((out, decision))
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
        let (out, darc_decision) = self.run_action_search(
            game,
            DecisionSurface::Train,
            &subset,
            &keep,
            hand_index,
            rng,
        )?;
        let picked = darc_decision.picked;
        let chosen = keep[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        self.commit_offline_darc_luck(game, DecisionSurface::Train, &out, &darc_decision, unbiased);
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        self.finish_search(
            game,
            &out,
            |position| keep[position],
            |index| actions[index].decision_label(),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} Train 候选 {} × {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                subset.len(),
                self.search.config().search_n,
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} Train SH target={} 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                subset.len(),
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} Train Race target={} 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                subset.len(),
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
        }
        Ok(chosen)
    }

    /// 教诲分配搜索：`Sh` 统一走 Top-32 直入引擎 SH；`Ucb` 保留 32→8..10 两段兼容路径
    fn search_advice(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        if self.scope.scheme == SearchSchemeKind::Ucb && actions.len() > ADVICE_FINE_TOPK {
            return self.search_advice_two_stage(&self.coarse_advice, game, actions, rng);
        }
        let (subset, map, hand_index) = if self.scope.scheme == SearchSchemeKind::Race
            && self.scope.advice_full_race
            && actions.len() > ADVICE_COARSE_TOPK
        {
            let scored = self.fallback.score_actions(game, actions)?;
            let hand = scored
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map_or(0, |(idx, _)| *idx);
            (actions.to_vec(), (0..actions.len()).collect(), hand)
        } else {
            let topk = match self.scope.scheme {
                SearchSchemeKind::Sh | SearchSchemeKind::Race => ADVICE_COARSE_TOPK,
                SearchSchemeKind::Ucb => ADVICE_FINE_TOPK,
            };
            self.prune(game, actions, topk)?
        };
        if subset.len() < 2 {
            self.set_external_luck(None);
            return self.fallback.select_action(game, actions, rng);
        }
        let started = Instant::now();
        let (out, darc_decision) = self.run_action_search(
            game,
            DecisionSurface::Advice,
            &subset,
            &map,
            hand_index,
            rng,
        )?;
        let picked = darc_decision.picked;
        let chosen = map[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Advice,
            &out,
            &darc_decision,
            unbiased,
        );
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        self.finish_search(
            game,
            &out,
            |position| map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} 教诲 候选 {}→{} × {} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                actions.len(),
                subset.len(),
                self.search.config().search_n,
                chosen,
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} 教诲 SH target={} 候选 {}→{} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                actions.len(),
                subset.len(),
                chosen,
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} 教诲 Race target={} 候选 {}→{} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                actions.len(),
                subset.len(),
                chosen,
                mean,
                started.elapsed().as_millis(),
                darc_suffix
            ),
        }
        Ok(chosen)
    }

    /// 教诲动态融合搜索（T23 20 候选 / T47 6 候选）：全量入模并用对称 rollout 评估，消除静态 `route` 偏置
    fn search_fusion(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self.fallback.select_action(game, actions, &mut dummy_rng)?;
        let map: Vec<usize> = (0..actions.len()).collect();
        let started = Instant::now();
        let searcher = self.fusion_search.as_ref().unwrap_or(&self.search);
        let (out, darc_decision) = self.run_action_search_with(
            searcher,
            game,
            DecisionSurface::Advice,
            actions,
            &map,
            hand_index,
            rng,
        )?;
        let picked = darc_decision.picked;
        let chosen = map[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Advice,
            &out,
            &darc_decision,
            unbiased,
        );
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        self.finish_search(
            game,
            &out,
            |position| map[position],
            |index| actions[index].decision_label(),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        diag!(
            "【搜索】T{} 动态融合 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
            game.turn(),
            actions.len(),
            chosen,
            actions[chosen].decision_label(),
            mean,
            started.elapsed().as_millis(),
            darc_suffix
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
            self.set_external_luck(None);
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

        let se_of = |pos: usize| -> f64 {
            let res = &coarse_out.action_results[pos];
            let n = res.count();
            if n > 0 {
                res.stdev() / (n as f64).sqrt()
            } else {
                0.0
            }
        };
        let ranked: Vec<(usize, usize, f64, f64)> = if self.scope.darc.enabled {
            let external_peek = self.peek_external_luck();
            let (hand_official, best_official, rollout_stdev, career_failed_rate) =
                extract_luck_stats(&coarse_out, &coarse_map, hand_index, None);
            let preview_input = DecisionInput {
                turn: game.turn(),
                surface: DecisionSurface::Advice,
                hand_official_score: hand_official,
                best_official_score: best_official,
                rollout_stdev,
                career_failed_rate,
                missed_great_success: false,
            };
            let (z_luck, sigma_rem) = self.preview_luck(external_peek.as_ref(), preview_input);
            let gate = self.build_gate(game);
            let darc_picks = coarse_out.ordered_rollouts.as_ref().and_then(|ordered| {
                darc::rank(
                    &ordered.per_candidate,
                    coarse_out.best_action_idx,
                    &self.scope.darc,
                    z_luck,
                    sigma_rem,
                    gate,
                )
            });
            if let Some(picks) = darc_picks {
                picks
                    .into_iter()
                    .map(|p| (p.index, coarse_map[p.index], p.objective, se_of(p.index)))
                    .collect()
            } else {
                let mut fallback_ranked: Vec<(usize, usize, f64, f64)> = coarse_out
                    .action_results
                    .iter()
                    .enumerate()
                    .map(|(pos, res)| {
                        (
                            pos,
                            coarse_map[pos],
                            res.weighted_mean(coarse_out.radical_factor),
                            se_of(pos),
                        )
                    })
                    .collect();
                fallback_ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
                fallback_ranked
            }
        } else {
            let mut mean_ranked: Vec<(usize, usize, f64, f64)> = coarse_out
                .action_results
                .iter()
                .enumerate()
                .map(|(pos, res)| {
                    (
                        pos,
                        coarse_map[pos],
                        res.weighted_mean(coarse_out.radical_factor),
                        se_of(pos),
                    )
                })
                .collect();
            mean_ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
            mean_ranked
        };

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
        // （与 Stage 2 不共享 CRN 种子，显式标 paired_se: None, eliminated: true）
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
                        None,
                        true,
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
        let darc_decision = self.resolve_darc_decision(
            game,
            DecisionSurface::Advice,
            &fine_out,
            &fine_map,
            hand_index,
            extra_hand_candidate.as_ref(),
        );
        let picked = darc_decision.picked;
        let chosen = fine_map[picked];
        let unbiased = self.eval_action_unbiased(game, &actions[chosen], chosen, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Advice,
            &fine_out,
            &darc_decision,
            unbiased,
        );
        let mean = fine_out.action_results[picked].weighted_mean(fine_out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        self.finish_search(
            game,
            &fine_out,
            |position| fine_map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: extra_hand_candidate,
            },
        );
        diag!(
            "【搜索】T{} 教诲SH 候选 {}→{}→{} × {} → 方案{} 均值={:.0} 耗时={}ms{}",
            game.turn(),
            actions.len(),
            coarse_subset.len(),
            fine_subset.len(),
            self.search.config().search_n,
            chosen,
            mean,
            started.elapsed().as_millis(),
            darc_suffix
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
        let out = match self.scope.scheme {
            SearchSchemeKind::Race => {
                self.run_race_search(game, &tokens, rng, |g, token, seed| {
                    self.run_event_rollout(g, event, token, seed)
                })?
            }
            SearchSchemeKind::Ucb | SearchSchemeKind::Sh => {
                self.search
                    .search_with_terminal(game, &tokens, rng, |g, token, seed| {
                        self.run_event_rollout(g, event, token, seed)
                    })?
            }
        };
        let picked = out.best_action_idx;
        let unbiased = self.eval_event_unbiased(game, event, picked, rng)?;
        if self.scope.darc.enabled && self.peek_external_luck().is_none() {
            let index_map: Vec<usize> = (0..choices.len()).collect();
            let (hand_official, best_official, _, _) =
                extract_luck_stats(&out, &index_map, hand_index, None);
            let event_decision = DarcDecision {
                picked,
                trace: None,
                hand_official,
                best_official,
                is_external: false,
            };
            self.commit_offline_darc_luck(
                game,
                DecisionSurface::Event,
                &out,
                &event_decision,
                unbiased,
            );
        }
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let display_baseline = out.ordered_rollouts.as_ref().and_then(|ordered| {
            let chosen_scores = ordered.per_candidate.get(picked)?;
            self.compute_event_noop_baseline(game, ordered.root_seed, chosen_scores, mean)
        });
        self.finish_search(
            game,
            &out,
            |position| position,
            |index| format!("选项{}", index + 1),
            ChoiceMeta {
                chosen: picked,
                hand_index,
                unbiased_official_score: unbiased,
                darc: None,
                display_baseline,
                extra_candidate: None,
            },
        );
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} 事件#{} {} 选项{} × {} → 第{}项 均值={:.0} 耗时={}ms",
                game.turn(),
                event.id,
                event.name,
                choices.len(),
                self.search.config().search_n,
                picked,
                mean,
                started.elapsed().as_millis()
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} 事件#{} {} SH target={} 选项{} → 第{}项 均值={:.0} 耗时={}ms",
                game.turn(),
                event.id,
                event.name,
                self.search.config().search_n,
                choices.len(),
                picked,
                mean,
                started.elapsed().as_millis()
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} 事件#{} {} Race target={} 选项{} → 第{}项 均值={:.0} 耗时={}ms",
                game.turn(),
                event.id,
                event.name,
                self.search.config().search_n,
                choices.len(),
                picked,
                mean,
                started.elapsed().as_millis()
            ),
        }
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
            self.set_external_luck(None);
            return self.fallback.select_action(game, actions, rng);
        }
        if actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)))
        {
            return if self.scope.advice {
                self.search_advice(game, actions, rng)
            } else {
                self.set_external_luck(None);
                self.fallback.select_action(game, actions, rng)
            };
        }
        if actions
            .iter()
            .all(|action| matches!(action, Action::ChooseFusion(_)))
        {
            return if self.scope.advice {
                self.search_fusion(game, actions, rng)
            } else {
                self.set_external_luck(None);
                self.fallback.select_action(game, actions, rng)
            };
        }
        if self.scope.train {
            self.search_train(game, actions, rng)
        } else {
            self.set_external_luck(None);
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
            paired_se: None,
            eliminated: false,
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
        cfg.search.darc.enabled = false;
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
        cfg.search.scheme = SearchSchemeKind::Ucb;
        cfg.search.darc.enabled = false;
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

    /// `darc.enabled = false` 与原生 `use_ucb = true` 逐位一致且 `summary.darc == None`；
    /// `darc.enabled = true, lambda_max = 0.0` 与均匀引擎基线在 Train / Advice 两面逐位一致。
    #[test]
    fn darc_disabled_and_lambda_zero_bitwise_match_engine() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MatsuriSearchTrainer>();

        // 1. darc.enabled = false vs 原生 UCB
        let mut cfg_off = MatsuriConfig::default();
        cfg_off.search.search_n = 8;
        cfg_off.search.darc.enabled = false;
        let search_ucb = SearchConfig::default().with_search_n(8);
        let t_off_a =
            MatsuriSearchTrainer::new(cfg_off.clone(), search_ucb.clone()).expect("off_a");
        let t_off_b = MatsuriSearchTrainer::new(cfg_off, search_ucb).expect("off_b");

        let mut train_game = crate::testing::sample_game();
        train_game.stage = Stage::Train;
        train_game.plan = train_game.derive_plan();
        train_game.base.distribution = vec![Vec::new(); 5];
        let train_actions = vec![Action::Train(0), Action::Train(4), Action::Rest];

        let mut rng_a = StdRng::seed_from_u64(1010);
        let mut rng_b = StdRng::seed_from_u64(1010);
        let ca = t_off_a
            .select_action(&train_game, &train_actions, &mut rng_a)
            .expect("off_a train");
        let cb = t_off_b
            .select_action(&train_game, &train_actions, &mut rng_b)
            .expect("off_b train");
        assert_eq!(ca, cb);
        assert!(
            t_off_a.last_search().expect("summary").darc.is_none(),
            "darc 关闭时 summary.darc 必须为 None"
        );

        // 2. darc.enabled = true, lambda_max = 0.0 vs 均匀引擎基线（Train + Advice 两面）
        let mut cfg_uniform = MatsuriConfig::default();
        cfg_uniform.search.search_n = 8;
        cfg_uniform.search.darc.enabled = false;
        let mut search_uniform = SearchConfig::default().with_search_n(8);
        search_uniform.use_ucb = false;
        search_uniform.radical_factor_max = 0.0;

        let mut cfg_darc_zero = MatsuriConfig::default();
        cfg_darc_zero.search.search_n = 8;
        cfg_darc_zero.search.darc.enabled = true;
        cfg_darc_zero.search.darc.lambda_max = 0.0;

        let t_base = MatsuriSearchTrainer::new(cfg_uniform, search_uniform).expect("uniform base");
        // 即使传入 use_ucb=true + radical>0，darc.enabled=true 也会锁定均匀 + radical=0
        let mut search_with_ucb = SearchConfig::default().with_search_n(8);
        search_with_ucb.use_ucb = true;
        search_with_ucb.radical_factor_max = 0.5;
        let t_darc =
            MatsuriSearchTrainer::new(cfg_darc_zero, search_with_ucb).expect("darc lambda=0");

        // Train 面逐位一致
        let mut rng_base = StdRng::seed_from_u64(2020);
        let mut rng_darc = StdRng::seed_from_u64(2020);
        let c_base = t_base
            .select_action(&train_game, &train_actions, &mut rng_base)
            .expect("base train");
        let c_darc = t_darc
            .select_action(&train_game, &train_actions, &mut rng_darc)
            .expect("darc train");
        assert_eq!(
            c_base, c_darc,
            "lambda_max=0 在 Train 面应与均匀基线逐位一致"
        );
        let trace_train = t_darc
            .last_search()
            .expect("darc summary")
            .darc
            .expect("darc.enabled=true 应写出 DarcTrace");
        assert_eq!(trace_train.lambda, 0.0);
        assert!(!trace_train.flipped);
        assert_eq!(rng_base.next_u64(), rng_darc.next_u64());

        // Advice 两段 SH 面逐位一致
        let mut advice_game = crate::testing::sample_game();
        advice_game.turn = 23;
        advice_game.plan = advice_game.derive_plan();
        advice_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        advice_game.apply_window_fusion(2).expect("year2 fusion");
        let advice_actions: Vec<Action> = advice_game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();

        let mut rng_base = StdRng::seed_from_u64(3030);
        let mut rng_darc = StdRng::seed_from_u64(3030);
        let a_base = t_base
            .select_action(&advice_game, &advice_actions, &mut rng_base)
            .expect("base advice");
        let a_darc = t_darc
            .select_action(&advice_game, &advice_actions, &mut rng_darc)
            .expect("darc advice");
        assert_eq!(
            a_base, a_darc,
            "lambda_max=0 在 Advice 面应与均匀基线逐位一致"
        );
        let trace_advice = t_darc
            .last_search()
            .expect("darc advice summary")
            .darc
            .expect("Advice 应写出 DarcTrace");
        assert_eq!(trace_advice.lambda, 0.0);
        assert!(!trace_advice.flipped);
        assert_eq!(rng_base.next_u64(), rng_darc.next_u64());
    }

    /// 离线内部 `LuckTracker` 与在线 `ExternalLuck::Preview` / `Resolved` 给出完全一致的
    /// `(z_luck, sigma_rem, lambda)`，重复帧幂等，且 `search_event` 不受 D-ARC 影响。
    #[test]
    fn darc_zero_lag_offline_and_external_luck_match() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 8;
        cfg.search.darc.enabled = true;
        // 放宽死区以确保能观测到非零 lambda（若 z_luck 为正）或稳定有限信号
        cfg.search.darc.z_cut = -10.0;
        cfg.search.darc.lambda_eps = 0.0;

        let search_cfg = SearchConfig::default().with_search_n(8);
        let t_offline = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone())
            .expect("offline")
            .with_unbiased_eval_n(4);
        let t_external = MatsuriSearchTrainer::new(cfg.clone(), search_cfg)
            .expect("external")
            .with_unbiased_eval_n(4);

        // Turn 0：离线跑一次建立首回合基准；同时用外部 LuckTracker 复现同一笔结算
        let mut g0 = crate::testing::sample_game();
        g0.turn = 0;
        g0.stage = Stage::Train;
        g0.plan = g0.derive_plan();
        g0.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Rest];

        let mut rng_off_0 = StdRng::seed_from_u64(5001);
        t_offline
            .select_action(&g0, &actions, &mut rng_off_0)
            .expect("offline t0");
        let s0 = t_offline.last_search().expect("s0");
        let trace0 = s0.darc.expect("t0 trace");
        assert!(
            trace0.z_luck.is_none(),
            "首回合 elapsed_turns=0 尚无 z_luck"
        );

        // 用外部权威 LuckTracker 按相同 Turn 0 结果推进
        let mut ext_tracker = LuckTracker::new(cfg.p90.clone()).expect("ext tracker");
        let hand0 = s0
            .candidates
            .iter()
            .find(|c| c.index == s0.hand_index)
            .expect("hand0");
        let chosen0 = s0
            .candidates
            .iter()
            .find(|c| c.index == s0.chosen)
            .expect("chosen0");
        let best0 = s0
            .candidates
            .iter()
            .map(|c| c.official_score)
            .fold(f64::NEG_INFINITY, f64::max);
        let sd0 = if chosen0.official_stdev > 0.0 {
            chosen0.official_stdev
        } else {
            s0.baseline_stdev
        };
        ext_tracker
            .observe_decision(DecisionInput {
                turn: 0,
                surface: DecisionSurface::Train,
                hand_official_score: hand0.official_score,
                best_official_score: best0,
                rollout_stdev: sd0,
                career_failed_rate: chosen0.career_failed_rate,
                missed_great_success: false,
            })
            .expect("ext observe t0");
        ext_tracker
            .record_actual(ActualChoiceInput {
                hand_official_score: hand0.official_score,
                best_official_score: best0,
                actual_official_score: chosen0.official_score,
                unbiased_actual_official_score: s0.chosen_unbiased_official_score,
            })
            .expect("ext actual t0");

        // Turn 2（< min_turn = 12）：即便存在强正 z_luck，早盘保护门控仍必须强制压零 lambda
        let mut g2 = crate::testing::sample_game();
        g2.turn = 2;
        g2.stage = Stage::Train;
        g2.plan = g2.derive_plan();
        g2.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        g2.base.distribution = vec![Vec::new(); 5];
        t_external.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.5),
            sigma_rem: Some(500.0),
        }));
        let mut rng_ext_2 = StdRng::seed_from_u64(5009);
        t_external
            .select_action(&g2, &actions, &mut rng_ext_2)
            .expect("external resolved t2");
        let trace_t2 = t_external
            .last_search()
            .expect("s2 ext")
            .darc
            .expect("t2 ext trace");
        assert!(
            trace_t2.gate.early_turn,
            "T2 < min_turn(12) 必须触发 early_turn 门控"
        );
        assert!(!trace_t2.gate.is_safe());
        assert_eq!(
            trace_t2.lambda, 0.0,
            "早盘保护门控生效时即便正 z_luck 也必须严格压零 lambda"
        );

        // Turn 12（>= min_turn = 12）：离线自动零滞后 vs 在线 ExternalLuck::Preview
        let mut g12 = crate::testing::sample_game();
        g12.turn = 12;
        g12.stage = Stage::Train;
        g12.plan = g12.derive_plan();
        g12.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        g12.base.distribution = vec![Vec::new(); 5];

        let mut rng_off_12 = StdRng::seed_from_u64(5002);
        let c_off = t_offline
            .select_action(&g12, &actions, &mut rng_off_12)
            .expect("offline t12");
        let trace_off = t_offline
            .last_search()
            .expect("s12 off")
            .darc
            .expect("t12 off trace");

        t_external.set_external_luck(Some(ExternalLuck::Preview(ext_tracker.clone())));
        let mut rng_ext_12 = StdRng::seed_from_u64(5002);
        let c_ext = t_external
            .select_action(&g12, &actions, &mut rng_ext_12)
            .expect("external preview t12");
        let s12_off = t_offline.last_search().expect("s12 off");
        let trace_ext = t_external
            .last_search()
            .expect("s12 ext")
            .darc
            .expect("t12 ext trace");

        assert_eq!(c_off, c_ext, "离线与在线 Preview 应做出完全一致的选择");
        assert!(
            !trace_off.gate.early_turn,
            "T12 >= min_turn(12) 早盘保护已放行"
        );
        assert!(trace_off.z_luck.is_some(), "T12 应产出实时零滞后 z_luck");
        assert!(trace_off.lambda > 0.0, "T12 放宽死区后应产出正 lambda");
        assert_eq!(trace_off.z_luck, trace_ext.z_luck);
        assert_eq!(trace_off.sigma_rem, trace_ext.sigma_rem);
        assert_eq!(trace_off.lambda, trace_ext.lambda);

        // 重复帧幂等：ExternalLuck::Resolved 注入相同快照，结果完全一致
        t_external.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: trace_ext.z_luck,
            sigma_rem: trace_ext.sigma_rem,
        }));
        let mut rng_dup = StdRng::seed_from_u64(5002);
        let c_dup = t_external
            .select_action(&g12, &actions, &mut rng_dup)
            .expect("external resolved dup");
        let trace_dup = t_external
            .last_search()
            .expect("s12 dup")
            .darc
            .expect("t12 dup trace");
        assert_eq!(c_dup, c_ext);
        assert_eq!(trace_dup.z_luck, trace_ext.z_luck);
        assert_eq!(trace_dup.sigma_rem, trace_ext.sigma_rem);
        assert_eq!(trace_dup.lambda, trace_ext.lambda);

        // 同步推进外部 tracker 的 T12 Train 结算，随后校验 T13 Event 的纯均值与零漂移同步
        let hand12 = s12_off
            .candidates
            .iter()
            .find(|c| c.index == s12_off.hand_index)
            .expect("hand12");
        let chosen12 = s12_off
            .candidates
            .iter()
            .find(|c| c.index == s12_off.chosen)
            .expect("chosen12");
        let best12 = s12_off
            .candidates
            .iter()
            .map(|c| c.official_score)
            .fold(f64::NEG_INFINITY, f64::max);
        let sd12 = if chosen12.official_stdev > 0.0 {
            chosen12.official_stdev
        } else {
            s12_off.baseline_stdev
        };
        ext_tracker
            .observe_decision(DecisionInput {
                turn: 12,
                surface: DecisionSurface::Train,
                hand_official_score: hand12.official_score,
                best_official_score: best12,
                rollout_stdev: sd12,
                career_failed_rate: chosen12.career_failed_rate,
                missed_great_success: false,
            })
            .expect("ext observe t12");
        ext_tracker
            .record_actual(ActualChoiceInput {
                hand_official_score: hand12.official_score,
                best_official_score: best12,
                actual_official_score: chosen12.official_score,
                unbiased_actual_official_score: s12_off.chosen_unbiased_official_score,
            })
            .expect("ext actual t12");

        // T13 Event：保持纯均值（summary.darc == None），同时离线提交 DecisionSurface::Event 防止技术泄漏
        let mut event_game = crate::testing::sample_game();
        event_game.turn = 13;
        event_game.stage = Stage::Begin;
        event_game.plan = event_game.derive_plan();
        event_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        let event = EventData {
            id: 999_003,
            name: "D-ARC 事件纯均值校验".to_string(),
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
        let mut rng_ev = StdRng::seed_from_u64(5003);
        t_offline
            .select_event_choice(&event_game, &event, &event.choices, &mut rng_ev)
            .expect("event search");
        let s_ev = t_offline.last_search().expect("ev summary");
        assert!(
            s_ev.darc.is_none(),
            "Event 面应保持纯均值，不写入 DarcTrace"
        );
        let hand_ev = s_ev
            .candidates
            .iter()
            .find(|c| c.index == s_ev.hand_index)
            .expect("hand_ev");
        let chosen_ev = s_ev
            .candidates
            .iter()
            .find(|c| c.index == s_ev.chosen)
            .expect("chosen_ev");
        let best_ev = s_ev
            .candidates
            .iter()
            .map(|c| c.official_score)
            .fold(f64::NEG_INFINITY, f64::max);
        let sd_ev = if chosen_ev.official_stdev > 0.0 {
            chosen_ev.official_stdev
        } else {
            s_ev.baseline_stdev
        };
        ext_tracker
            .observe_decision(DecisionInput {
                turn: 13,
                surface: DecisionSurface::Event,
                hand_official_score: hand_ev.official_score,
                best_official_score: best_ev,
                rollout_stdev: sd_ev,
                career_failed_rate: chosen_ev.career_failed_rate,
                missed_great_success: false,
            })
            .expect("ext observe t13 event");
        ext_tracker
            .record_actual(ActualChoiceInput {
                hand_official_score: hand_ev.official_score,
                best_official_score: best_ev,
                actual_official_score: chosen_ev.official_score,
                unbiased_actual_official_score: s_ev.chosen_unbiased_official_score,
            })
            .expect("ext actual t13 event");

        // T14 Train：离线与包含 T13 Event 结算的外部 tracker 必须给出完全一致的 z_luck / sigma_rem / lambda
        let mut g14 = crate::testing::sample_game();
        g14.turn = 14;
        g14.stage = Stage::Train;
        g14.plan = g14.derive_plan();
        g14.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        g14.base.distribution = vec![Vec::new(); 5];

        let mut rng_off_14 = StdRng::seed_from_u64(5004);
        t_offline
            .select_action(&g14, &actions, &mut rng_off_14)
            .expect("offline t14");
        let trace_off_14 = t_offline
            .last_search()
            .expect("s14 off")
            .darc
            .expect("t14 off trace");

        t_external.set_external_luck(Some(ExternalLuck::Preview(ext_tracker)));
        let mut rng_ext_14 = StdRng::seed_from_u64(5004);
        t_external
            .select_action(&g14, &actions, &mut rng_ext_14)
            .expect("external preview t14");
        let trace_ext_14 = t_external
            .last_search()
            .expect("s14 ext")
            .darc
            .expect("t14 ext trace");

        assert_eq!(
            trace_off_14.z_luck, trace_ext_14.z_luck,
            "Event 提交到 offline_luck 后，后续回合 z_luck 必须与外部全事件追踪逐位一致"
        );
        assert_eq!(trace_off_14.sigma_rem, trace_ext_14.sigma_rem);
        assert_eq!(trace_off_14.lambda, trace_ext_14.lambda);
    }

    /// 自选比赛义务门控按 `left <= need + 2` 临近触发，`left > need + 2` 不误触
    #[test]
    fn darc_obligation_gate_respects_slack() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("trainer");
        let mut game = crate::testing::sample_game_with_uma(102102);
        let free = &game.base.uma.free_races[1];
        let eligible_turns: Vec<i32> = (free.start_turn as i32..=free.end_turn as i32)
            .filter(|&t| free.mask.contains_turn(t))
            .collect();
        let need = free.count as usize;
        assert!(
            eligible_turns.len() > need + DARC_OBLIGATION_SLACK as usize,
            "第二自选赛区间应有足够可赛回合覆盖 slack 边界"
        );

        // 恰好 left == need + 2（倒数第 need + 2 个可赛回合）：应触发 obligation_pending
        let tight_turn =
            eligible_turns[eligible_turns.len() - (need + DARC_OBLIGATION_SLACK as usize)];
        game.turn = tight_turn;
        let (p_need, p_left) = game.free_race_progress().expect("应处于自选赛义务区间");
        assert_eq!(p_left, p_need + DARC_OBLIGATION_SLACK);
        assert!(game.is_obligation_pending(DARC_OBLIGATION_SLACK));
        let tight_gate = trainer.build_gate(&game);
        assert!(tight_gate.obligation_pending);
        assert!(!tight_gate.is_safe());

        // 恰好 left == need + 3（宽容度外 1 个可赛回合）：不应触发 obligation_pending
        let slack_turn =
            eligible_turns[eligible_turns.len() - (need + DARC_OBLIGATION_SLACK as usize + 1)];
        game.turn = slack_turn;
        let (p_need, p_left) = game.free_race_progress().expect("仍处于自选赛义务区间");
        assert_eq!(p_left, p_need + DARC_OBLIGATION_SLACK + 1);
        assert!(!game.is_obligation_pending(DARC_OBLIGATION_SLACK));
        let relaxed_gate = trainer.build_gate(&game);
        assert!(!relaxed_gate.obligation_pending);
    }

    /// 默认配置为 `Race` + `D-ARC` + `8192`，且显式 `scheme = Ucb, darc = false` 路径与 Wave 3 逐位一致
    #[test]
    fn sh_disabled_ucb_bitwise_identical_to_wave3() {
        let default_cfg = MatsuriConfig::default();
        assert_eq!(default_cfg.search.scheme, SearchSchemeKind::Race);
        assert!(default_cfg.search.darc.enabled);
        assert_eq!(default_cfg.search.search_n, 8192);

        let mut cfg = default_cfg;
        cfg.search.scheme = SearchSchemeKind::Ucb;
        cfg.search.darc.enabled = false;
        cfg.search.search_n = 8;
        let mut search_cfg = SearchConfig::default().with_search_n(8);
        search_cfg.search_group_size = 1024;
        let t1 = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone()).expect("t1");
        let t2 = MatsuriSearchTrainer::new(cfg, search_cfg).expect("t2");
        assert_eq!(t1.search.config().scheme, SearchScheme::Ucb);
        assert_eq!(t1.search.config().search_group_size, 1024);

        let mut game = crate::testing::sample_game();
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Train(4), Action::Rest];

        let mut rng1 = StdRng::seed_from_u64(7701);
        let mut rng2 = StdRng::seed_from_u64(7701);
        let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
        let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
        assert_eq!(c1, c2);
        assert_eq!(t1.last_search(), t2.last_search());
    }

    /// `Sh` 教诲直传 Top-32 进引擎 SH：即使 `hand_index` 早轮淘汰，仍完整保留在 `SearchSummary` 供 `LuckTracker` 解析
    #[test]
    fn sh_advice_preserves_eliminated_hand_index_for_luck_tracker() {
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
        cfg.search.scheme = SearchSchemeKind::Sh;
        cfg.search.search_n = 20;
        let mut search_cfg = SearchConfig::default().with_search_n(20);
        search_cfg.search_group_size = 1024;
        let trainer = MatsuriSearchTrainer::new(cfg, search_cfg).expect("sh advice trainer");
        assert_eq!(trainer.search.config().search_group_size, SH_GROUP_ALIGN);
        assert_eq!(trainer.search.config().scheme, SearchScheme::sh(20));

        let mut rng = StdRng::seed_from_u64(7702);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("sh advice");
        let summary = trainer.last_search().expect("summary");
        assert_eq!(summary.chosen, chosen);
        assert_eq!(
            summary.candidates.len(),
            ADVICE_COARSE_TOPK,
            "SH 教诲应保留全部 Top-32 候选（含早轮淘汰项）"
        );
        let hand_cand = summary
            .candidates
            .iter()
            .find(|c| c.index == summary.hand_index)
            .expect("hand_index 必须可从 SH 摘要中解析");
        assert!(hand_cand.official_score.is_finite() && hand_cand.official_score > 0.0);
        assert!(hand_cand.n > 0);
        let min_n = summary.candidates.iter().map(|c| c.n).min().unwrap_or(0);
        let max_n = summary.candidates.iter().map(|c| c.n).max().unwrap_or(0);
        assert!(
            max_n > min_n,
            "SH 应产生逐轮淘汰（max_n={max_n}, min_n={min_n}）"
        );
        let chosen_cand = summary
            .candidates
            .iter()
            .find(|c| c.index == chosen)
            .expect("chosen cand");
        assert_eq!(chosen_cand.n, max_n, "中选动作必须来自终局存活集");
    }

    /// `PairedQuantileSh` 首轮冻结 `lambda`，`lambda == 0` 与均值 SH 逐位一致，`lambda > 0` 跳过 `final_z` 并写入 `DarcTrace`
    #[test]
    fn paired_quantile_sh_freezes_lambda_after_round_zero() {
        let mut game = crate::testing::sample_game();
        // T14 远离 T23 检查点视界（> DARC_GATE_HORIZON=6）且 >= min_turn(12)，安全门控放行
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Train(3),
            Action::Train(4),
            Action::Rest,
        ];

        // 1. 直接校验 PairedQuantileSh 首轮冻结：后续轮次即便 terminal_results 变化，lambda 绝不漂移
        let mut cfg_freeze = MatsuriConfig::default();
        cfg_freeze.search.scheme = SearchSchemeKind::Sh;
        cfg_freeze.search.search_n = 12;
        cfg_freeze.search.darc.enabled = true;
        let t_freeze =
            MatsuriSearchTrainer::new(cfg_freeze, SearchConfig::default().with_search_n(12))
                .expect("t_freeze");
        t_freeze.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.0),
            sigma_rem: Some(1500.0),
        }));
        let idx_map = [0usize, 1, 2, 3];
        let mut ranker =
            PairedQuantileSh::new(&t_freeze, &game, DecisionSurface::Train, &idx_map, 0);
        let mut ar = vec![umasim::search::ActionResult::new(); 4];
        let mut tr = vec![MatsuriTerminalStats::default(); 4];
        let mut ordered = vec![Vec::new(); 4];
        for (i, base) in [1000.0, 1020.0, 990.0, 980.0].into_iter().enumerate() {
            for k in 0..4 {
                let s = base + k as f64 * (if i == 1 { 40.0 } else { 5.0 });
                ar[i].add(s);
                tr[i].official_score.add(s);
                ordered[i].push(Some(s));
            }
        }
        let view0 = ShRoundView {
            round: 0,
            n_planned: 4,
            alive: &[0, 1, 2, 3],
            action_results: &ar,
            terminal_results: &tr,
            ordered_scores: &ordered,
            radical_factor: 0.0,
        };
        let r0 = ranker.rank_round(&view0).expect("round 0");
        assert!(
            !r0.apply_mean_racing_guards,
            "lambda > 0 应关闭纯均值 racing 守卫"
        );
        let frozen_r0 = ranker.frozen.expect("round 0 必须冻结上下文");
        assert!(frozen_r0.lambda > 0.0);

        // 改写外部运气后跑第 1 轮，验证已冻结上下文纹丝不动
        t_freeze.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(-5.0),
            sigma_rem: Some(100.0),
        }));
        let view1 = ShRoundView {
            round: 1,
            n_planned: 8,
            alive: &r0.ordered_alive[..2],
            action_results: &ar,
            terminal_results: &tr,
            ordered_scores: &ordered,
            radical_factor: 0.0,
        };
        let r1 = ranker.rank_round(&view1).expect("round 1");
        assert!(!r1.apply_mean_racing_guards);
        let frozen_r1 = ranker.frozen.expect("round 1 冻结上下文");
        assert_eq!(frozen_r0.lambda, frozen_r1.lambda);
        assert_eq!(frozen_r0.z_luck, frozen_r1.z_luck);
        assert_eq!(frozen_r0.sigma_rem, frozen_r1.sigma_rem);

        // 2. lambda == 0 与纯均值 SH（radical=0）逐位一致
        let mut cfg_mean_sh = MatsuriConfig::default();
        cfg_mean_sh.search.scheme = SearchSchemeKind::Sh;
        cfg_mean_sh.search.search_n = 12;
        cfg_mean_sh.search.darc.enabled = false;
        let mut sc_mean = SearchConfig::default().with_search_n(12);
        sc_mean.radical_factor_max = 0.0;
        let t_mean = MatsuriSearchTrainer::new(cfg_mean_sh, sc_mean).expect("t_mean");

        let mut cfg_darc_zero = MatsuriConfig::default();
        cfg_darc_zero.search.scheme = SearchSchemeKind::Sh;
        cfg_darc_zero.search.search_n = 12;
        cfg_darc_zero.search.darc.enabled = true;
        cfg_darc_zero.search.darc.lambda_max = 0.0;
        let t_darc_zero =
            MatsuriSearchTrainer::new(cfg_darc_zero, SearchConfig::default().with_search_n(12))
                .expect("t_darc_zero");

        let mut rng_m = StdRng::seed_from_u64(7703);
        let mut rng_z = StdRng::seed_from_u64(7703);
        let cm = t_mean
            .select_action(&game, &actions, &mut rng_m)
            .expect("mean sh");
        let cz = t_darc_zero
            .select_action(&game, &actions, &mut rng_z)
            .expect("darc zero sh");
        assert_eq!(
            cm, cz,
            "lambda == 0 的 PairedQuantileSh 必须与均值 SH 逐位一致"
        );
        let trace_z = t_darc_zero
            .last_search()
            .expect("summary_z")
            .darc
            .expect("trace_z");
        assert_eq!(trace_z.lambda, 0.0);
        assert!(!trace_z.flipped);

        // 3. lambda > 0 端到端产出完整 DarcTrace
        let mut cfg_darc_pos = MatsuriConfig::default();
        cfg_darc_pos.search.scheme = SearchSchemeKind::Sh;
        cfg_darc_pos.search.search_n = 12;
        cfg_darc_pos.search.darc.enabled = true;
        let t_darc_pos =
            MatsuriSearchTrainer::new(cfg_darc_pos, SearchConfig::default().with_search_n(12))
                .expect("t_darc_pos");
        t_darc_pos.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.0),
            sigma_rem: Some(1500.0),
        }));
        let mut rng_p = StdRng::seed_from_u64(7704);
        t_darc_pos
            .select_action(&game, &actions, &mut rng_p)
            .expect("darc pos sh");
        let trace_p = t_darc_pos
            .last_search()
            .expect("summary_p")
            .darc
            .expect("trace_p");
        assert!(trace_p.lambda > 0.0);
        assert_eq!(trace_p.z_luck, Some(2.0));
        assert_eq!(trace_p.sigma_rem, Some(1500.0));
        assert!(trace_p.chosen_ucvar.is_finite());
        assert!(trace_p.chosen_objective.is_finite());
    }

    /// D-ARC + SH 相对 D-ARC + Uniform 在多候选搜索下总 rollout 预算下降 >= 50%
    #[test]
    fn paired_quantile_sh_rollout_budget_reduction() {
        let mut game = crate::testing::sample_game();
        // T14 安全门控放行，lambda > 0 走严格配对减半
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        // 12 个候选（5 普通训练 + 5 稽古 + 休息 + 外出），模拟真实 Train 宽度
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Train(3),
            Action::Train(4),
            Action::ActTrain(0),
            Action::ActTrain(1),
            Action::ActTrain(2),
            Action::ActTrain(3),
            Action::ActTrain(4),
            Action::Rest,
            Action::NormalOuting,
        ];

        let mut cfg_unif = MatsuriConfig::default();
        cfg_unif.search.scheme = SearchSchemeKind::Ucb;
        cfg_unif.search.search_n = 16;
        cfg_unif.search.darc.enabled = true;
        let t_unif = MatsuriSearchTrainer::new(cfg_unif, SearchConfig::default().with_search_n(16))
            .expect("t_unif")
            .with_unbiased_eval_n(0);

        let mut cfg_sh = MatsuriConfig::default();
        cfg_sh.search.scheme = SearchSchemeKind::Sh;
        cfg_sh.search.search_n = 16;
        cfg_sh.search.darc.enabled = true;
        let t_sh = MatsuriSearchTrainer::new(cfg_sh, SearchConfig::default().with_search_n(16))
            .expect("t_sh")
            .with_unbiased_eval_n(0);

        t_unif.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.0),
            sigma_rem: Some(1500.0),
        }));
        t_sh.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.0),
            sigma_rem: Some(1500.0),
        }));

        let mut rng_u = StdRng::seed_from_u64(7705);
        let mut rng_s = StdRng::seed_from_u64(7705);
        t_unif
            .select_action(&game, &actions, &mut rng_u)
            .expect("darc uniform");
        t_sh.select_action(&game, &actions, &mut rng_s)
            .expect("darc sh");

        let unif_planned = t_unif.last_health().expect("unif health").planned;
        let sh_planned = t_sh.last_health().expect("sh health").planned;
        assert_eq!(unif_planned, actions.len() * 16);
        assert!(
            sh_planned * 2 <= unif_planned,
            "D-ARC + SH 总 rollout ({sh_planned}) 应相对 D-ARC + Uniform ({unif_planned}) 下降 >= 50%"
        );
    }

    /// `race_z_threshold` 与 `race_paired_diff` 配对统计正确性
    #[test]
    fn race_z_threshold_and_paired_diff_math() {
        assert_eq!(race_z_threshold(64), 3.5);
        assert_eq!(race_z_threshold(127), 3.5);
        assert_eq!(race_z_threshold(128), 3.25);
        assert_eq!(race_z_threshold(255), 3.25);
        assert_eq!(race_z_threshold(256), 3.0);
        assert_eq!(race_z_threshold(1023), 3.0);
        assert_eq!(race_z_threshold(1024), 2.75);

        let a = vec![Some(100.0), Some(110.0), None, Some(120.0), Some(130.0)];
        let b = vec![
            Some(90.0),
            Some(102.0),
            Some(99.0),
            Some(108.0),
            Some(120.0),
        ];
        // 有效配对差: [10, 8, 12, 10], mean = 10.0, var = (0 + 4 + 4 + 0)/3 = 8/3, se = sqrt(8/12) = sqrt(2/3)
        let (n, mean, se) = race_paired_diff(&a, &b);
        assert_eq!(n, 4);
        assert!((mean - 10.0).abs() < 1e-12);
        assert!((se - (2.0_f64 / 3.0).sqrt()).abs() < 1e-12);
    }

    /// `Race` 确定性、单次决策 RNG 消耗、`SearchSummary` / `hand_index` 合法性与 `OrderedRollouts`
    #[test]
    fn race_deterministic_single_rng_draw_and_summary_contract() {
        let mut game = crate::testing::sample_game();
        game.turn = 32;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Rest,
        ];

        let mut cfg = game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.search_n = RACE_INIT_N;
        let mut sc = SearchConfig::default().with_search_n(RACE_INIT_N);
        sc.record_ordered_rollouts = true;

        let t1 = MatsuriSearchTrainer::new(cfg.clone(), sc.clone()).expect("t1");
        let t2 = MatsuriSearchTrainer::new(cfg, sc).expect("t2");

        let mut rng1 = StdRng::seed_from_u64(8801);
        let mut rng2 = StdRng::seed_from_u64(8801);
        let mut probe = StdRng::seed_from_u64(8801);

        let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
        let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
        assert_eq!(c1, c2, "Race 同种子决策必须逐位确定性一致");
        assert_eq!(t1.last_search(), t2.last_search(), "Race 摘要必须完全一致");

        probe.next_u64();
        assert_eq!(
            rng1.next_u64(),
            probe.next_u64(),
            "Race 必须严格只消耗 1 次 decision RNG"
        );

        let summary = t1.last_search().expect("summary");
        assert_eq!(summary.chosen, c1);
        assert_eq!(summary.candidates.len(), actions.len());
        assert!(
            summary
                .candidates
                .iter()
                .any(|c| c.index == summary.hand_index),
            "hand_index 必须可在 candidates 中解析"
        );
        for c in &summary.candidates {
            assert!(c.n >= RACE_INIT_N as u32);
            assert!(c.score.is_finite());
            assert!(c.official_score.is_finite() && c.official_score > 0.0);
        }

        let ordered = t1
            .last_ordered()
            .expect("开启 record_ordered_rollouts 应填充 OrderedRollouts");
        assert_eq!(ordered.per_candidate.len(), actions.len());
        for (i, row) in ordered.per_candidate.iter().enumerate() {
            assert_eq!(row.len(), summary.candidates[i].n as usize);
        }
    }

    /// `Race` 配对统计显著性淘汰：明显劣势候选在首轮 64 局即被淘汰，提前终止节省预算
    #[test]
    fn race_eliminates_dominated_candidate_and_early_stops() {
        let mut game = crate::testing::sample_game();
        game.turn = 32;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Train(1), Action::Rest];

        let mut cfg = game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.search_n = 512;
        let sc = SearchConfig::default().with_search_n(512);
        let trainer = MatsuriSearchTrainer::new(cfg, sc).expect("trainer");

        let mut rng = StdRng::seed_from_u64(8802);
        let out = trainer
            .run_race_search(&game, &actions, &mut rng, |_g, action, seed| {
                // 共享噪声模拟 CRN：动作 0 显著领先动作 1 (+500) 与动作 2 (+2000)
                let noise = ((seed % 1000) as f64) - 500.0;
                let bonus = match action {
                    Action::Train(0) => 85_000.0,
                    Action::Train(1) => 84_500.0,
                    _ => 83_000.0,
                };
                Ok(RolloutOutcome {
                    score: bonus + noise,
                    terminal: MatsuriTerminal::of(_g),
                })
            })
            .expect("synthetic race");

        assert_eq!(out.best_action_idx, 0, "头名必须为动作 0");
        assert_eq!(
            out.action_results[0].count(),
            RACE_INIT_N as u32,
            "仅剩 1 个存活候选时应在首轮 64 局即早停"
        );
        assert_eq!(out.action_results[1].count(), RACE_INIT_N as u32);
        assert_eq!(out.action_results[2].count(), RACE_INIT_N as u32);
    }

    /// `Race` 在 Advice 决策面保留全部 Top-32 候选与 `hand_index`，并可对 Event 决策面运行
    #[test]
    fn race_advice_and_event_surfaces() {
        let mut advice_game = crate::testing::sample_game();
        advice_game.turn = 23;
        advice_game.plan = advice_game.derive_plan();
        advice_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        advice_game.apply_window_fusion(2).expect("year2 fusion");
        let advice_actions: Vec<Action> = advice_game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();

        let mut cfg = advice_game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.search_n = 16;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(16))
            .expect("race");
        let mut rng = StdRng::seed_from_u64(8803);
        let mut probe = StdRng::seed_from_u64(8803);
        let chosen = trainer
            .select_action(&advice_game, &advice_actions, &mut rng)
            .expect("race advice");
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64());
        let summary = trainer.last_search().expect("advice summary");
        assert_eq!(summary.chosen, chosen);
        assert_eq!(summary.candidates.len(), advice_actions.len());
        assert!(
            summary
                .candidates
                .iter()
                .any(|c| c.index == summary.hand_index)
        );
        // 显式关闭 advice_full_race 时退回 Top-32 剪枝路径
        let mut pruned_cfg = advice_game.config.clone();
        pruned_cfg.search.scheme = SearchSchemeKind::Race;
        pruned_cfg.search.advice_full_race = false;
        pruned_cfg.search.search_n = 16;
        let pruned_trainer =
            MatsuriSearchTrainer::new(pruned_cfg, SearchConfig::default().with_search_n(16))
                .expect("race pruned");
        let mut pruned_rng = StdRng::seed_from_u64(8803);
        let _ = pruned_trainer
            .select_action(&advice_game, &advice_actions, &mut pruned_rng)
            .expect("race advice pruned");
        assert_eq!(
            pruned_trainer
                .last_search()
                .expect("pruned summary")
                .candidates
                .len(),
            ADVICE_COARSE_TOPK
        );

        // Event 决策面
        let mut event_game = crate::testing::sample_game();
        event_game.stage = Stage::Begin;
        event_game.plan = event_game.derive_plan();
        let event = EventData {
            id: 999_004,
            name: "Race 事件测试".to_string(),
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
        let mut rng_ev = StdRng::seed_from_u64(8804);
        let mut probe_ev = StdRng::seed_from_u64(8804);
        let ev_chosen = trainer
            .select_event_choice(&event_game, &event, &event.choices, &mut rng_ev)
            .expect("race event");
        probe_ev.next_u64();
        assert_eq!(rng_ev.next_u64(), probe_ev.next_u64());
        let ev_summary = trainer.last_search().expect("event summary");
        assert_eq!(ev_summary.chosen, ev_chosen);
        assert_eq!(ev_summary.candidates.len(), 2);
        assert!(
            ev_summary
                .candidates
                .iter()
                .any(|c| c.index == ev_summary.hand_index)
        );
    }

    /// `Race + D-ARC` 当 `lambda == 0` 时与纯均值 `Race`（`radical=0`）逐位一致
    #[test]
    fn race_darc_lambda_zero_matches_mean_race() {
        let mut game = crate::testing::sample_game();
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Rest,
        ];

        let mut cfg_mean = MatsuriConfig::default();
        cfg_mean.search.scheme = SearchSchemeKind::Race;
        cfg_mean.search.search_n = RACE_INIT_N;
        cfg_mean.search.darc.enabled = false;
        let mut sc_mean = SearchConfig::default().with_search_n(RACE_INIT_N);
        sc_mean.radical_factor_max = 0.0;
        let t_mean = MatsuriSearchTrainer::new(cfg_mean, sc_mean).expect("t_mean");

        let mut cfg_darc = MatsuriConfig::default();
        cfg_darc.search.scheme = SearchSchemeKind::Race;
        cfg_darc.search.search_n = RACE_INIT_N;
        cfg_darc.search.darc.enabled = true;
        cfg_darc.search.darc.lambda_max = 0.0;
        let t_darc =
            MatsuriSearchTrainer::new(cfg_darc, SearchConfig::default().with_search_n(RACE_INIT_N))
                .expect("t_darc");

        let mut rng_m = StdRng::seed_from_u64(8901);
        let mut rng_d = StdRng::seed_from_u64(8901);
        let cm = t_mean
            .select_action(&game, &actions, &mut rng_m)
            .expect("mean race");
        let cd = t_darc
            .select_action(&game, &actions, &mut rng_d)
            .expect("darc0 race");
        assert_eq!(
            cm, cd,
            "lambda == 0 的 Race + D-ARC 必须与纯均值 Race 逐位一致"
        );
        assert_eq!(rng_m.next_u64(), rng_d.next_u64());
        let trace = t_darc
            .last_search()
            .expect("summary")
            .darc
            .expect("darc trace");
        assert_eq!(trace.lambda, 0.0);
        assert!(!trace.flipped);
    }

    /// `Race + D-ARC`（`lambda > 0`）：保护高右尾候选不被均值检验误杀，同时淘汰劣势候选，终局仅在同 `n` 存活集裁决
    #[test]
    fn race_darc_protects_right_tail_and_picks_from_survivors() {
        let mut game = crate::testing::sample_game();
        // T14 安全门控放行
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Train(1), Action::Rest];

        let mut cfg = MatsuriConfig::default();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.search_n = 256;
        cfg.search.darc.enabled = true;
        cfg.search.darc.lambda_max = 0.50;
        cfg.search.darc.delta_ratio = 0.50;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(256))
            .expect("race darc")
            .with_unbiased_eval_n(0);
        trainer.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.5),
            sigma_rem: Some(2000.0),
        }));

        let index_map = [0usize, 1, 2];
        let mut rng = StdRng::seed_from_u64(8902);
        let (out, decision) = trainer
            .run_race_search_inner(
                &game,
                &actions,
                &mut rng,
                Some((DecisionSurface::Train, &index_map, 0)),
                |g, action, seed| {
                    let common = ((seed % 400) as f64) - 200.0;
                    let bucket = seed % 10;
                    let score = match action {
                        // 候选 0：稳健均值 85,000（均值头名）
                        Action::Train(0) => 85_000.0 + common,
                        // 候选 1：均值略低（约 84,840，80% 场合 -400、20% 场合 +1200），纯均值显著落后但右尾 UCVaR 极高
                        Action::Train(1) => {
                            let tail = if bucket < 2 { 1200.0 } else { -400.0 };
                            85_000.0 + common + tail
                        }
                        // 候选 2：均值与右尾均显著劣势，应首轮 64 局即淘汰
                        _ => 82_000.0 + common,
                    };
                    Ok(RolloutOutcome {
                        score,
                        terminal: MatsuriTerminal::of(g),
                    })
                },
            )
            .expect("race darc inner");
        let decision = decision.expect("darc decision");
        let trace = decision.trace.expect("darc trace");

        assert_eq!(
            out.action_results[2].count(),
            RACE_INIT_N as u32,
            "劣势候选 2 应在首轮 64 局即被淘汰"
        );
        assert_eq!(
            out.action_results[0].count(),
            256,
            "均值头名候选 0 应存活至满额"
        );
        assert_eq!(
            out.action_results[1].count(),
            256,
            "高右尾候选 1 应受 D-ARC 保护不被均值淘汰，与候选 0 同 n 存活至终局"
        );
        assert_eq!(
            decision.picked, 1,
            "终局同 n 存活集 D-ARC 裁决应翻选高右尾候选 1"
        );
        assert_eq!(out.best_action_idx, 1);
        assert!(trace.flipped, "DarcTrace 应记录相对均值头名的翻转");
        assert_eq!(trace.engine_pick, 0);
        assert!(trace.lambda > 0.0);
    }

    /// `Race` 与 `Sh`（开/关 D-ARC）均准确填充 `paired_se` 与 `eliminated`（含末轮同 `n` 被淘汰者）
    #[test]
    fn race_and_sh_populate_paired_se_and_eliminated() {
        let mut game = crate::testing::sample_game();
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Train(3),
            Action::Train(4),
            Action::Rest,
        ];

        // 1. Race 末轮淘汰亚军与 chosen 同 n（均为 RACE_INIT_N = 64）时，仍准确标记 eliminated == true
        for darc_enabled in [false, true] {
            let mut cfg = game.config.clone();
            cfg.search.scheme = SearchSchemeKind::Race;
            cfg.search.search_n = 512;
            cfg.search.darc.enabled = darc_enabled;
            let trainer =
                MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(512))
                    .expect("race trainer")
                    .with_unbiased_eval_n(0);
            let mut rng = StdRng::seed_from_u64(9001);
            let synth_actions = vec![Action::Train(0), Action::Train(1), Action::Rest];
            let out = trainer
                .run_race_search(&game, &synth_actions, &mut rng, |g, action, seed| {
                    let common = ((seed % 1000) as f64) - 500.0;
                    // 加入微小非零配对噪声使 paired_se > 0 且确定淘汰
                    let jitter = ((seed % 7) as f64) - 3.0;
                    let score = match action {
                        Action::Train(0) => 85_000.0 + common,
                        Action::Train(1) => 84_500.0 + common + jitter,
                        _ => 83_000.0 + common - jitter,
                    };
                    Ok(RolloutOutcome {
                        score,
                        terminal: MatsuriTerminal::of(g),
                    })
                })
                .expect("synthetic race");
            trainer.finish_search(
                &game,
                &out,
                |pos| pos,
                |idx| synth_actions[idx].decision_label(),
                ChoiceMeta {
                    chosen: out.best_action_idx,
                    hand_index: 0,
                    unbiased_official_score: None,
                    darc: None,
                    display_baseline: None,
                    extra_candidate: None,
                },
            );
            let summary = trainer.last_search().expect("race summary");
            assert!(summary.display_baseline.is_none());
            assert_eq!(summary.chosen, 0);
            assert_eq!(summary.candidates[0].n, RACE_INIT_N as u32);
            assert_eq!(summary.candidates[1].n, RACE_INIT_N as u32);
            assert_eq!(summary.candidates[2].n, RACE_INIT_N as u32);
            assert!(
                !summary.candidates[0].eliminated,
                "chosen 恒不为 eliminated"
            );
            assert!(
                summary.candidates[0].paired_se.is_none(),
                "chosen 自身 paired_se 为 None"
            );
            assert!(
                summary.candidates[1].eliminated,
                "darc={darc_enabled}: 末轮同 n 被淘汰亚军必须标 eliminated == true"
            );
            assert!(
                summary.candidates[2].eliminated,
                "darc={darc_enabled}: 末轮同 n 被淘汰者必须标 eliminated == true"
            );
            for pos in [1, 2] {
                let se = summary.candidates[pos]
                    .paired_se
                    .expect("非 chosen 候选应填充 paired_se");
                assert!(se.is_finite() && se > 0.0, "paired_se 应为有限正值");
            }
        }

        // 2. Sh（开/关 D-ARC）：6 候选多轮淘汰，验证 finalists 为 false、淘汰项为 true、paired_se 完整
        for darc_enabled in [false, true] {
            let mut cfg = game.config.clone();
            cfg.search.scheme = SearchSchemeKind::Sh;
            cfg.search.search_n = 16;
            cfg.search.darc.enabled = darc_enabled;
            let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(16))
                .expect("sh trainer")
                .with_unbiased_eval_n(0);
            let mut rng = StdRng::seed_from_u64(9002);
            let chosen = trainer
                .select_action(&game, &actions, &mut rng)
                .expect("sh select");
            let summary = trainer.last_search().expect("sh summary");
            assert!(summary.display_baseline.is_none());
            assert_eq!(summary.chosen, chosen);
            let eliminated_count = summary.candidates.iter().filter(|c| c.eliminated).count();
            let survivor_count = summary.candidates.iter().filter(|c| !c.eliminated).count();
            assert!(
                eliminated_count > 0,
                "darc={darc_enabled}: SH 6 候选应存在淘汰项"
            );
            assert!(
                (1..=2).contains(&survivor_count),
                "darc={darc_enabled}: SH 终局存活集应为 1..=2，实得 {survivor_count}"
            );
            for cand in &summary.candidates {
                if cand.index == chosen {
                    assert!(!cand.eliminated, "chosen 恒为未淘汰");
                    assert!(cand.paired_se.is_none(), "chosen 自身 paired_se 应为 None");
                } else {
                    let se = cand
                        .paired_se
                        .expect("darc={darc_enabled}: SH 应无条件记录有序样本并填充 paired_se");
                    assert!(se.is_finite() && se >= 0.0);
                }
            }
        }
    }

    /// 事件搜索（2 选 1 / 3 选 1，含 Race 与关闭 D-ARC 的 Ucb）填充 `display_baseline` 且不改主 RNG / 选优结果
    #[test]
    fn event_noop_display_baseline_preserves_choice_and_rng() {
        let mut event_game = crate::testing::sample_game();
        event_game.turn = 10;
        event_game.stage = Stage::Begin;
        event_game.plan = event_game.derive_plan();
        event_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);

        let event_two = EventData {
            id: 999_101,
            name: "测试二选事件".to_string(),
            choices: vec![
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        status_pt: [25, 0, 0, 0, 0, 15],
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
        let event_three = EventData {
            id: 999_102,
            name: "测试三选事件".to_string(),
            choices: vec![
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        status_pt: [25, 0, 0, 0, 0, 15],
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
                vec![EventChoice {
                    value: umaai_core::gamedata::ActionValue {
                        status_pt: [0, 0, 20, 0, 0, 10],
                        ..umaai_core::gamedata::ActionValue::default()
                    },
                    ..EventChoice::default()
                }],
            ],
            ..EventData::default()
        };

        for (scheme, darc_enabled) in [
            (SearchSchemeKind::Race, true),
            (SearchSchemeKind::Ucb, false),
        ] {
            let mut cfg = MatsuriConfig::default();
            cfg.search.scheme = scheme;
            cfg.search.search_n = 8;
            cfg.search.darc.enabled = darc_enabled;
            let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(8))
                .expect("event trainer")
                .with_unbiased_eval_n(0);

            for (seed, event) in [(9101u64, &event_two), (9102u64, &event_three)] {
                let mut g = event_game.clone();
                g.set_pending_events(vec![event.clone()]);
                let mut rng = StdRng::seed_from_u64(seed);
                let mut probe = StdRng::seed_from_u64(seed);
                let chosen = trainer
                    .select_event_choice(&g, event, &event.choices, &mut rng)
                    .expect("event search");
                probe.next_u64();
                assert_eq!(
                    rng.next_u64(),
                    probe.next_u64(),
                    "事件 no-op 基准不得额外消费主 RNG"
                );
                let summary = trainer.last_search().expect("event summary");
                assert_eq!(summary.chosen, chosen);
                let disp_base = summary
                    .display_baseline
                    .expect("事件搜索应填充 display_baseline");
                assert!(disp_base.is_finite());
                assert!(
                    (summary.baseline - weighted_baseline(&summary.candidates)).abs() < 1e-9,
                    "summary.baseline 原口径必须保持不变"
                );
                let chosen_cand = summary
                    .candidates
                    .iter()
                    .find(|c| c.index == chosen)
                    .expect("chosen cand");
                for cand in &summary.candidates {
                    let rendered_diff = (cand.score - disp_base) - (chosen_cand.score - disp_base);
                    let true_diff = cand.score - chosen_cand.score;
                    assert!(
                        (rendered_diff - true_diff).abs() < 1e-9,
                        "展示基线平移必须严格保持全样本选项分差"
                    );
                }
                // 与手工以同一 root_seed 计算的 no-op 基准逐位一致
                let ordered = trainer.last_ordered().expect("event ordered rollouts");
                let recomputed = trainer
                    .compute_event_noop_baseline(
                        &g,
                        ordered.root_seed,
                        &ordered.per_candidate[chosen],
                        chosen_cand.score,
                    )
                    .expect("recomputed noop baseline");
                assert_eq!(disp_base.to_bits(), recomputed.to_bits());
            }
        }
    }

    /// 离线 `commit_offline_darc_luck` 在 D-ARC 翻选时 `total_regret == 0.0`（消除幽灵遗憾）
    #[test]
    fn offline_darc_flip_produces_zero_regret() {
        let mut game = crate::testing::sample_game();
        game.turn = 14;
        game.stage = Stage::Train;
        game.plan = game.derive_plan();

        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 8;
        cfg.search.darc.enabled = true;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(8))
            .expect("trainer")
            .with_unbiased_eval_n(0);

        let actions = vec![Action::Train(0), Action::Train(1)];
        let mut action_results = vec![ActionResult::new(), ActionResult::new()];
        action_results[0].add(85_000.0);
        action_results[1].add(84_500.0);
        let mut terminal_results = vec![MatsuriTerminalStats::default(); 2];
        terminal_results[0].official_score.add(85_000.0);
        terminal_results[1].official_score.add(84_500.0);
        let out = SearchOutput::with_terminals_and_best(
            actions,
            action_results,
            terminal_results,
            0.0,
            1,
        )
        .expect("synthetic search output");

        // 模拟 D-ARC 翻选：均值最优 85_000，D-ARC 选了候选 1（官方均分 84_500）
        let decision = DarcDecision {
            picked: 1,
            trace: None,
            hand_official: 84_000.0,
            best_official: 85_000.0,
            is_external: false,
        };
        trainer.commit_offline_darc_luck(&game, DecisionSurface::Train, &out, &decision, None);

        let snap = trainer
            .offline_luck
            .lock()
            .expect("offline_luck lock")
            .tracker
            .snapshot()
            .expect("应产出快照");
        assert_eq!(
            snap.total_regret, 0.0,
            "离线自博弈严格执行 AI 推荐（含 D-ARC 翻选），total_regret 必须为 0.0"
        );
    }

    /// 离线动态融合闭环：开启 `dynamic_fusion` 后 T23(20) / T47(6) 均走 `ChooseFusion` 搜索且零 rollout 失败
    #[test]
    fn dynamic_fusion_search_completes_cleanly_on_t23_and_t47() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 4;
        cfg.search.train = false;
        cfg.search.event = false;
        cfg.search.advice = true;
        cfg.search.dynamic_fusion = true;
        cfg.search.darc.enabled = false;
        let search_trainer =
            MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(4))
                .expect("dynamic fusion trainer");

        let mut game = crate::testing::sample_game().with_config(cfg);
        game.set_rule_master(42_000_001);
        let mut rng = StdRng::seed_from_u64(42_000_001);
        let mut seen_fusion_counts = Vec::new();
        loop {
            if game.stage == Stage::End
                && let Some(w) = game.plan.advice_window
                && game.is_fusion_window(w)
            {
                seen_fusion_counts.push((game.turn(), game.fusion_candidates(w).len()));
            }
            game.run_stage(&search_trainer, &mut rng)
                .expect("动态融合阶段推进不应报错");
            if let Some(health) = search_trainer.last_health() {
                assert_eq!(health.failed, 0, "动态融合搜索不应出现 rollout 失败");
            }
            if !game.next() {
                break;
            }
        }
        assert_eq!(
            seen_fusion_counts,
            vec![(23, 20), (47, 6)],
            "整局应完整经过 T23(20) 与 T47(6) 两个动态融合决策点"
        );
        assert!(
            game.advice_fused().iter().all(|&f| f != 0),
            "终局 5 槽应全部完成融合"
        );
    }
}
