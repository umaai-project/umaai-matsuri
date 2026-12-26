//! 在线继承事件（T30 / T54）反事实 CRN 算分评估内核
//!
//! 本模块独立于离线模拟器（`traits.rs` `4012 | 4013`）与零漂移 `LuckTracker`，
//! 仅对在线搜索档 T30 / T54 提供只读诊断报告：
//!
//! 1. **反事实底座**：基于 T30 / T54 真实局面（`Stage::Train`，继承事件已结算、绝不重触发）
//!    扣回实测五维增量 $\Delta \mathbf{s}$、上限增量 $\Delta \mathbf{L}$ 与技能池快照，构造
//!    无继承基准 `s_noop` 与新上限基准 `s_with_limit`；
//! 2. **五维与上限估值**：使用同一批 `RolloutSeeds` 跑官方终局分（`Game::calc_score`）CRN 配对差分，
//!    分别得出上限独立增益 $\Delta V_{\text{limit}}$、5 轴当前边际价值 $w_i(t)$、相对总量基准
//!    `stat_sum_baseline`（默认 126）的总量/位置盈亏及加权净值 $\Delta V_{\text{stat}}$；
//! 3. **技能绝对增益**：基于 `s_noop` 终局平均 PT 与未来灵感增量，剥离重复先验后以两段凹
//!    单调防稀释公式计算 $\Delta V_{\text{skill}} \ge 0$。

use anyhow::{Result, bail, ensure};
use serde::Serialize;
use umaai_core::RolloutSeeds;
use umasim::game::Game;

use super::{CrnStateSample, MatsuriSearchTrainer};
use crate::config::{InheritEvalConfig, SkillEvalConfig};
use crate::game::MatsuriGame;
use crate::skill_eval::{DeckPoolPrior, eval_skill_score_parts, qie_discount_of};

/// 继承事件实测技能池增量（不含 PT）
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct InheritSkillDelta {
    /// 本次新出现在 `skillHints` 中的可购技能数
    pub new_skill_count: u32,
    /// 新增可购技能的未打折基础消耗总和（PT）
    pub new_base_cost_sum: f64,
    /// 继承前已存在技能的灵感等级正增量总和
    pub existing_hints_delta: i32,
    /// 本次新增技能自带的灵感等级总和
    pub new_hints_delta: i32,
    /// 继承前已观测技能条目数
    pub pre_observed_n: f64,
    /// 继承前已观测技能未打折基础消耗总和（PT）
    pub pre_observed_base_cost_sum: f64,
    /// 继承前已观测技能折扣等级总和
    pub pre_observed_hints: f64,
}

impl InheritSkillDelta {
    /// 灵感等级正增量总和（已有升级 + 新增自带）
    #[must_use]
    pub fn total_hints_delta(&self) -> i32 {
        self.existing_hints_delta
            .saturating_add(self.new_hints_delta)
    }
}

/// 一次继承事件观测到的实测增量（覆盖五维与属性上限，不含 PT）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InheritObservedDelta {
    /// 五维增量（速 / 耐 / 力 / 根 / 智，非负）
    pub five_status: [i32; 5],
    /// 五维属性上限增量（速 / 耐 / 力 / 根 / 智，非负）
    pub five_status_limit: [i32; 5],
    /// 技能池实测增量（帧缺失 `skillHints` 时为 `None`）
    pub skill: Option<InheritSkillDelta>,
}

/// 继承技能池绝对增益评估分项
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct InheritSkillEvalReport {
    /// 净新增可购技能数
    pub new_skill_count: u32,
    /// 新增技能未打折原价合计（PT）
    pub new_base_cost_sum: f64,
    /// 已有技能灵感等级正增量总和
    pub existing_hints_delta: i32,
    /// 新增技能灵感等级总和
    pub new_hints_delta: i32,
    /// `s_noop` 推演得到的终局平均纯技能点 $\bar{P}_{\text{end}}$
    pub terminal_pt_mean: f64,
    /// 技能池绝对增益（官方终局分，严格 $\ge 0$）
    pub score_delta: f64,
}

/// 在线继承事件（T30 / T54）完整算分诊断报告
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InheritEvalReport {
    /// 评估所在回合（0 基，通常为 30 或 54）
    pub turn: i32,
    /// 实测五维增量（速 / 耐 / 力 / 根 / 智）
    pub five_status_delta: [i32; 5],
    /// 实测五维增量总和
    pub five_status_sum: i32,
    /// 五维总量基准线（默认 `126.0`）
    pub stat_sum_baseline: f64,
    /// 实测五维属性上限增量
    pub five_status_limit_delta: [i32; 5],
    /// 各轴当前单位终局分边际价值 $w_i(t)$（官方评分点 / 属性点）
    pub axis_weights: [f64; 5],
    /// 五维边际价值均值 $\bar{w}(t)$
    pub mean_axis_weight: f64,
    /// 五维总量盈亏 $\Delta V_{\text{sum}}$（相对 `stat_sum_baseline`）
    pub sum_score_delta: f64,
    /// 五维位置价值盈亏 $\Delta V_{\text{pos}}$（相对 `stat_sum_baseline * w̄`）
    pub pos_score_delta: f64,
    /// 五维加权净盈亏 $\Delta V_{\text{stat}} = \alpha \Delta V_{\text{sum}} + (1 - \alpha) \Delta V_{\text{pos}}$
    pub stat_score_delta: f64,
    /// 属性上限抬升独立增益 $\Delta V_{\text{limit}}$
    pub limit_score_delta: f64,
    /// 技能池绝对增益（缺失 `skillHints` 时为 `None`）
    pub skill: Option<InheritSkillEvalReport>,
    /// 综合总盈亏 $\Delta V_{\text{total}} = \Delta V_{\text{stat}} + \Delta V_{\text{limit}} + \Delta V_{\text{skill}}$
    pub total_score_delta: f64,
    /// 有效 CRN 样本数（取 `s_noop` 基准有效条数）
    pub samples: usize,
}

/// 五维纯计算结果（总量盈亏、位置盈亏、加权净值、均值权重）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatEvalParts {
    /// 五维边际价值均值 $\bar{w}(t)$
    pub mean_axis_weight: f64,
    /// 五维总量盈亏 $\Delta V_{\text{sum}}$
    pub sum_score_delta: f64,
    /// 五维位置盈亏 $\Delta V_{\text{pos}}$
    pub pos_score_delta: f64,
    /// 五维加权净盈亏 $\Delta V_{\text{stat}}$
    pub stat_score_delta: f64,
}

/// 根据五维实测增量、单轴边际价值与可选精确位置收益计算五维盈亏分项
///
/// 当 `exact_pos_gain` 为 `Some(g)` 时直接采用精确 CRN 差分 $G_{\text{pos}} = g$；
/// 否则退回线性内积 $G_{\text{pos}} = \sum_{i=0}^{4} w_i \Delta s_i$。
#[must_use]
pub fn compute_stat_eval_from_weights(
    five_delta: [i32; 5],
    axis_weights: [f64; 5],
    exact_pos_gain: Option<f64>,
    stat_sum_baseline: f64,
    sum_weight: f64,
) -> StatEvalParts {
    let mean_axis_weight = axis_weights.iter().sum::<f64>() / 5.0;
    let stat_sum: f64 = five_delta.iter().map(|&v| f64::from(v)).sum();
    let baseline_score = stat_sum_baseline * mean_axis_weight;
    let sum_score_delta = (stat_sum - stat_sum_baseline) * mean_axis_weight;
    let pos_raw_gain = exact_pos_gain.unwrap_or_else(|| {
        five_delta
            .iter()
            .zip(axis_weights.iter())
            .map(|(&d, &w)| f64::from(d) * w)
            .sum()
    });
    let pos_score_delta = pos_raw_gain - baseline_score;
    let alpha = sum_weight.clamp(0.0, 1.0);
    let stat_score_delta = alpha * sum_score_delta + (1.0 - alpha) * pos_score_delta;
    StatEvalParts {
        mean_axis_weight,
        sum_score_delta,
        pos_score_delta,
        stat_score_delta,
    }
}

/// 计算剥离当前继承先验后的两段凹单调技能池绝对增益（严格 $\ge 0$）
///
/// - `turn < 54`（T30）：基线池保留剩余未来 T54 先验（`0.4 × inherit_skill_count`）与固定尾，
///   剥离本次 T30 自身先验；
/// - `turn >= 54`（T54）：无后续继承，基线池仅叠加剩余固定尾；
/// - 两步单调防稀释：先在原规模 $N_0$ 上施加已有技能等级增量 $\Delta H_{\text{exist}}$ 得
///   $\bar{h}_{\text{mid}}$，再对新增技能取 $\bar{h}_1 = \max(\bar{h}_{\text{mid}}, \bar{h}_{\text{raw}})$，
///   确保低等级新技能绝不反扣分、亦不吞并已有技能升级收益。
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn compute_skill_eval_monotonic(
    turn: i32,
    prior: DeckPoolPrior,
    skill_delta: &InheritSkillDelta,
    terminal_pt_mean: f64,
    future_hints_delta_mean: f64,
    qie_discount: f64,
    params: &SkillEvalConfig,
) -> f64 {
    let n_pre = skill_delta.pre_observed_n.max(0.0);
    let b_pre = skill_delta.pre_observed_base_cost_sum.max(0.0);
    let h_pre = skill_delta.pre_observed_hints.max(0.0);

    let (n_base, b_base) = if turn >= 54 {
        let rem_turns = f64::from((77 - turn).clamp(0, 23));
        let tail = params.post_inherit_fixed_tail * rem_turns / 23.0;
        let n0 = (n_pre + tail).max(1.0);
        let b0 = b_pre + tail * prior.avg_base_cost;
        (n0, b0)
    } else {
        let future_inherit = params.inherit_skill_count * 0.4;
        let tail = params.post_inherit_fixed_tail;
        let prior_floor = prior.n_deck + future_inherit;
        let n0 = (n_pre + tail + future_inherit).max(prior_floor).max(1.0);
        let extra_n = (n0 - n_pre).max(0.0);
        let b0 = b_pre + extra_n * prior.avg_base_cost;
        (n0, b0)
    };

    let h_base = (h_pre + future_hints_delta_mean.max(0.0)).max(0.0);
    let delta_n = f64::from(skill_delta.new_skill_count);
    let delta_b = skill_delta.new_base_cost_sum.max(0.0);
    let delta_h_exist = f64::from(skill_delta.existing_hints_delta.max(0));
    let delta_h_new = f64::from(skill_delta.new_hints_delta.max(0));

    let n_after = (n_base + delta_n).max(1.0);
    let b_after = b_base + delta_b;

    let h_mid_bar = ((h_base + delta_h_exist) / n_base).clamp(0.0, 5.0);
    let h_raw_bar = ((h_base + delta_h_exist + delta_h_new) / n_after).clamp(0.0, 5.0);
    let h_after_bar = h_mid_bar.max(h_raw_bar);
    let h_after_eff = h_after_bar * n_after;

    let (eff0, ov0) = eval_skill_score_parts(
        terminal_pt_mean,
        n_base,
        b_base,
        h_base,
        qie_discount,
        params,
    );
    let (eff1, ov1) = eval_skill_score_parts(
        terminal_pt_mean,
        n_after,
        b_after,
        h_after_eff,
        qie_discount,
        params,
    );
    ((eff1 + ov1) - (eff0 + ov0)).max(0.0)
}

impl MatsuriSearchTrainer {
    /// 在真实 T30 / T54 局面上执行反事实 CRN 继承事件评估
    ///
    /// 调用方应传入已还原至 `Stage::Train` 的真实继承后局面 `post_game` 与独立派生的 `root_seed`；
    /// 本函数不修改 `post_game`，不消费外部决策 RNG，离线 `traits.rs` 保持零改动。
    pub fn evaluate_inherit(
        &self,
        post_game: &MatsuriGame,
        delta: &InheritObservedDelta,
        cfg: &InheritEvalConfig,
        root_seed: u64,
    ) -> Result<InheritEvalReport> {
        cfg.validate()
            .map_err(|msg| anyhow::anyhow!("inherit_eval 配置非法: {msg}"))?;
        ensure!(cfg.noop_n > 0, "inherit_eval.noop_n 必须大于 0");

        let turn = post_game.turn();
        let seeds = RolloutSeeds::from_root(root_seed);
        let pre_skill = delta.skill.map(|s| {
            (
                s.pre_observed_n,
                s.pre_observed_base_cost_sum,
                s.pre_observed_hints,
            )
        });
        let noop_game =
            post_game.rollback_inherit(delta.five_status, delta.five_status_limit, pre_skill);
        let noop_samples = self.eval_state_crn_samples(&noop_game, &seeds, cfg.noop_n);
        let (noop_count, mean_terminal_pt, mean_future_hints) = summarize_noop(&noop_samples)?;

        // 新上限基准：仅当五维上限实际变化时才多跑 1 组 CRN rollout
        let has_limit_delta = delta.five_status_limit.iter().any(|&d| d > 0);
        let (with_limit_game, with_limit_samples, limit_score_delta) = if has_limit_delta {
            let mut g = noop_game.clone();
            g.uma_mut().five_status_limit = post_game.uma().five_status_limit;
            let samples = self.eval_state_crn_samples(&g, &seeds, cfg.noop_n);
            let diff = paired_score_diff(&samples, &noop_samples).unwrap_or(0.0);
            (g, samples, diff)
        } else {
            (noop_game, noop_samples, 0.0)
        };

        // 5 轴边际价值 w_i(t)（在实测新上限 `with_limit_game` 上探测）
        let mut axis_weights = [0.0_f64; 5];
        for (axis, slot) in axis_weights.iter_mut().enumerate() {
            let cur = with_limit_game.uma().five_status[axis];
            let lim = with_limit_game.uma().five_status_limit[axis];
            let step = cfg.probe_delta.min((lim - cur).max(0));
            if step <= 0 {
                *slot = 0.0;
                continue;
            }
            let mut probe_game = with_limit_game.clone();
            probe_game.uma_mut().five_status[axis] = cur + step;
            let probe_samples = self.eval_state_crn_samples(&probe_game, &seeds, cfg.noop_n);
            if let Some(diff) = paired_score_diff(&probe_samples, &with_limit_samples) {
                *slot = diff / f64::from(step);
            }
        }

        // 精确五维位置差分（在实测新上限与继承前技能快照上施加实测五维增量）
        let exact_pos_gain = if cfg.use_exact_pos_rollout {
            if delta.five_status.iter().all(|&d| d == 0) {
                Some(0.0)
            } else {
                let mut exact_game = with_limit_game.clone();
                let post_five = post_game.uma().five_status;
                let post_lim = post_game.uma().five_status_limit;
                for axis in 0..5 {
                    exact_game.uma_mut().five_status[axis] = post_five[axis].min(post_lim[axis]);
                }
                let exact_samples = self.eval_state_crn_samples(&exact_game, &seeds, cfg.noop_n);
                paired_score_diff(&exact_samples, &with_limit_samples)
            }
        } else {
            None
        };

        let stat_parts = compute_stat_eval_from_weights(
            delta.five_status,
            axis_weights,
            exact_pos_gain,
            cfg.stat_sum_baseline,
            cfg.sum_weight,
        );

        let skill_params = &self.rollout_config.score.skill_eval;
        let skill = delta.skill.map(|skill_delta| {
            let q = qie_discount_of(&post_game.uma().flags);
            let score_delta = compute_skill_eval_monotonic(
                turn,
                post_game.skill_pool_prior(),
                &skill_delta,
                mean_terminal_pt,
                mean_future_hints,
                q,
                skill_params,
            );
            InheritSkillEvalReport {
                new_skill_count: skill_delta.new_skill_count,
                new_base_cost_sum: skill_delta.new_base_cost_sum,
                existing_hints_delta: skill_delta.existing_hints_delta,
                new_hints_delta: skill_delta.new_hints_delta,
                terminal_pt_mean: mean_terminal_pt,
                score_delta,
            }
        });

        let total_score_delta =
            stat_parts.stat_score_delta + limit_score_delta + skill.map_or(0.0, |s| s.score_delta);

        Ok(InheritEvalReport {
            turn,
            five_status_delta: delta.five_status,
            five_status_sum: delta.five_status.iter().sum(),
            stat_sum_baseline: cfg.stat_sum_baseline,
            five_status_limit_delta: delta.five_status_limit,
            axis_weights,
            mean_axis_weight: stat_parts.mean_axis_weight,
            sum_score_delta: stat_parts.sum_score_delta,
            pos_score_delta: stat_parts.pos_score_delta,
            stat_score_delta: stat_parts.stat_score_delta,
            limit_score_delta,
            skill,
            total_score_delta,
            samples: noop_count,
        })
    }
}

/// 汇总 `s_noop` 有效样本：返回 `(count, mean_terminal_pt, mean_future_hints_delta)`
fn summarize_noop(samples: &[Option<CrnStateSample>]) -> Result<(usize, f64, f64)> {
    let mut count = 0usize;
    let mut pt_sum = 0.0_f64;
    let mut hints_sum = 0.0_f64;
    for sample in samples.iter().flatten() {
        if sample.official_score.is_finite()
            && sample.terminal_pt.is_finite()
            && sample.future_hints_delta.is_finite()
        {
            count += 1;
            pt_sum += sample.terminal_pt;
            hints_sum += sample.future_hints_delta;
        }
    }
    if count == 0 {
        bail!("继承评估 no-op rollout 无有效样本");
    }
    Ok((count, pt_sum / count as f64, hints_sum / count as f64))
}

/// 同种子配对官方分均差 `mean(target[k] - base[k])`（仅在双方均有限的公共槽位统计）
fn paired_score_diff(
    target: &[Option<CrnStateSample>],
    base: &[Option<CrnStateSample>],
) -> Option<f64> {
    let mut count = 0usize;
    let mut diff_sum = 0.0_f64;
    for (a, b) in target.iter().zip(base.iter()) {
        if let (Some(sa), Some(sb)) = (a, b)
            && sa.official_score.is_finite()
            && sb.official_score.is_finite()
        {
            diff_sum += sa.official_score - sb.official_score;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        let mean = diff_sum / count as f64;
        mean.is_finite().then_some(mean)
    }
}
