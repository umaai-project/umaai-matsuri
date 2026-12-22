//! 手写训练员：守门链 + 打分表 + 事件选项 + 教诲分配择优
//!
//! 目标口径见 `value.rs`：官方评分（五维公式 + PT×折算率），PT 再乘配置的
//! `pt_favor_rate`（`1.0` = 官方评分）。所有决策都是**确定性**的（不消耗决策随机流），
//! 保证回放 / CRN / 基线可复现；策略旋钮全部来自 `MatsuriConfig.deck.trainer`（可扫参）。
//!
//! 决策面（引擎契约只给 `Trainer` 三个 hook，教诲分配由剧本在 `Begin` / `End` 主动询问）：
//! - `select_action`：普通动作候选 → 守门链 + 打分表；教诲分配候选 → 价值矩阵择优；
//! - `select_event_choice`：事件选项 → 通用期望值打分（追加稽古「上 / 下」等按语义自动比）；
//! - `select_choice`：无事件数据时的通用期望值兜底。

use std::sync::Arc;

use anyhow::{Result, bail};
use rand::rngs::StdRng;
use umaai_core::Ill;
use umaai_core::gamedata::{EventChoice, EventData};
use umasim::game::{Game, Trainer};

use crate::MAX_TURN;
use crate::advice_head::{ADVICE_FEAT_DIM, AdviceHead};
use crate::config::MatsuriConfig;
use crate::diag;
use crate::distilled_head::{DISTILLED_CAND_DIM, DISTILLED_STATE_DIM, DistilledPolicy};
use crate::game::{Action, MatsuriGame};
use crate::value::Model;

/// 友人出行可执行的最后回合上界（开区间；与 `BaseGame::can_friend_outing` 的 `turn < 72` 同口径）
const FRIEND_OUTING_END_TURN: i32 = 72;

/// 普通决策点最大合法动作数上界（5 训练 + 5 稽古 + 比赛 + 休息 + 普通出行 + 友人出行 + 治病 = 15）
pub const DISTILL_MAX_CANDIDATES: usize = 16;

/// 单条蒸馏 v3 候选特征（纯值 `Copy`，供 `bench distill` 离线采样与在线 MLP 打分同源复用）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistillCandidateFeatures {
    /// 在传入 `actions` 切片中的下标
    pub action_index: usize,
    /// 动作组下标（`0..15`）
    pub action_group: usize,
    /// 纯手写基线分（不含蒸馏残差）
    pub hand_base_score: f64,
    /// 13 维候选盘面与相对上下文特征
    pub cand: [f32; DISTILLED_CAND_DIM],
}

impl DistillCandidateFeatures {
    const EMPTY: Self = Self {
        action_index: 0,
        action_group: 0,
        hand_base_score: 0.0,
        cand: [0.0; DISTILLED_CAND_DIM],
    };
}

/// 单个普通决策点的完整蒸馏 v3 特征（纯栈固定缓冲，0 堆分配）
#[derive(Debug, Clone, Copy)]
pub struct DistillDecisionFeatures {
    /// 12 维全局状态与盘面汇总特征（同回合共享）
    pub state: [f32; DISTILLED_STATE_DIM],
    /// 有效候选数（`<= DISTILL_MAX_CANDIDATES`）
    pub len: usize,
    /// 各候选特征缓冲（仅前 `len` 项有效）
    pub candidates: [DistillCandidateFeatures; DISTILL_MAX_CANDIDATES],
}

impl DistillDecisionFeatures {
    /// 返回有效候选切片
    #[must_use]
    pub fn as_slice(&self) -> &[DistillCandidateFeatures] {
        &self.candidates[..self.len]
    }
}

/// 手写训练员（无状态：策略只来自随局配置；便于 `FlatSearch` rollout 复用）
pub struct MatsuriTrainer {
    policy: Option<Arc<DistilledPolicy>>,
    advice_head: Option<Arc<AdviceHead>>,
    /// 剧本配置（融合预设 + 训练员旋钮）
    config: MatsuriConfig,
    /// 教诲分配时是否强制忽略静态 `route` 先验（动态转成对称 rollout 评估用）
    ignore_route_prior: bool,
}

impl MatsuriTrainer {
    /// 用剧本配置构造训练员（纯手写，不含任何搜索）
    ///
    /// 配置同目录带对应方案的 `distilled_{darc,apex}.toml` / `advice_head_{darc,apex}.toml` 时自动启用；根部 `fallback` 与无搜索档走本入口。
    pub fn new(config: MatsuriConfig) -> Self {
        let policy = config.distilled.clone();
        let advice_head = config.advice_head.clone();
        Self {
            policy,
            advice_head,
            config,
            ignore_route_prior: false,
        }
    }

    /// 构造搜索 rollout 专用训练员：优先使用 `rollout_distilled` / `rollout_advice_head`，缺省分别回落默认权重
    ///
    /// 与 [`Self::new`] 解耦，允许搜索档 rollout 挂载独立冲顶权重，同时保持根部 `fallback` 与运气锚点不变。
    #[must_use]
    pub fn for_rollout(config: MatsuriConfig) -> Self {
        let policy = config
            .rollout_distilled
            .clone()
            .or_else(|| config.distilled.clone());
        let advice_head = config
            .rollout_advice_head
            .clone()
            .or_else(|| config.advice_head.clone());
        Self {
            policy,
            advice_head,
            config,
            ignore_route_prior: false,
        }
    }

    /// 开关教诲分配中的静态 `route` 先验（动态转成对称 rollout 评估时设为 `true`）
    #[must_use]
    pub fn with_ignore_route_prior(mut self, ignore: bool) -> Self {
        self.ignore_route_prior = ignore;
        self
    }

    /// 提取当前教诲窗口 5×5 槽位对的 30 维无量纲特征（供离线宏观头采样与训练复用）
    pub fn extract_advice_slot_features(
        &self,
        game: &MatsuriGame,
    ) -> Result<[[[f32; ADVICE_FEAT_DIM]; 5]; 5]> {
        let model = Model::new_for_advice(
            game,
            &self.config.deck.trainer,
            self.advice_head.as_deref(),
            self.ignore_route_prior,
        )?;
        Ok(model.advice_slot_features())
    }

    /// 在普通动作打分阶段启用指定的搜索蒸馏权重。
    pub fn with_distilled_policy(mut self, policy: DistilledPolicy) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// 下一未结算检查点（T23/T47/T67）的 `(turn, need_act_level)`；T67 之后返回 `None`
    fn next_checkpoint(game: &MatsuriGame) -> Option<(i32, i32)> {
        let turn = game.turn();
        game.data
            .schedule
            .iter()
            .find(|schedule| schedule.turn >= turn)
            .map(|schedule| (schedule.turn, schedule.need_act_level))
    }

    /// 距下一次合宿开始的归一化倒计时（合宿内或无后续合宿返回 `0.0`）
    fn turns_to_camp(game: &MatsuriGame, is_camp: bool) -> f32 {
        if is_camp {
            return 0.0;
        }
        let turn = game.turn();
        game.data
            .camp
            .windows
            .iter()
            .find(|w| w.start > turn)
            .map_or(0.0, |w| {
                let dt = (w.start - turn) as f32;
                1.0 / (1.0 + dt / 4.0)
            })
    }

    /// v4 局面全局状态特征（24 维；`state[11] best_train_shining` 与 `state[17] best_train_base_norm` 在候选扫描后回填）
    fn state_features_v4(
        game: &MatsuriGame,
        model: &Model<'_>,
        next_cp: Option<(i32, i32)>,
        friend_available: bool,
    ) -> [f32; DISTILLED_STATE_DIM] {
        let turn = game.turn();
        let turn_norm = turn.clamp(0, MAX_TURN) as f32 * (1.0 / MAX_TURN as f32);
        let uma = game.uma();
        let max_vital = uma.max_vital.max(1) as f32;
        let vital_ratio = uma.vital as f32 / max_vital;
        let motivation_norm = (uma.motivation - 1).clamp(0, 4) as f32 * 0.25;
        let is_camp_bool = game.plan.camp_train(game.forced_rest);
        let is_camp = if is_camp_bool { 1.0 } else { 0.0 };
        let turns_to_camp = Self::turns_to_camp(game, is_camp_bool);
        let (checkpoint_gap, turns_to_checkpoint) = match next_cp {
            Some((cp_turn, need_lv)) => {
                let sum_gap: i32 = game
                    .acts
                    .level
                    .iter()
                    .map(|&lv| (need_lv - lv).max(0))
                    .sum();
                let dt = (cp_turn - turn).max(0) as f32;
                (sum_gap as f32 * (1.0 / 15.0), 1.0 / (1.0 + dt * 0.25))
            }
            None => (0.0, 0.0),
        };
        let friend_used = game.friend.out_used.iter().filter(|used| **used).count();
        let friend_step_ratio = friend_used as f32 * 0.2;
        let friend_avail = if friend_available { 1.0 } else { 0.0 };
        let ill_flag = if uma.flags.bad_trainer || !uma.flags.ill.is_empty() {
            1.0
        } else {
            0.0
        };
        let mut min_headroom = i32::MAX;
        let mut stat_sum = 0i32;
        let mut cap_hits = 0usize;
        for (&limit, &stat) in uma.five_status_limit.iter().zip(uma.five_status.iter()) {
            let rem = (limit - stat).max(0);
            if rem < min_headroom {
                min_headroom = rem;
            }
            if rem == 0 {
                cap_hits += 1;
            }
            stat_sum += stat.max(0);
        }
        let min_headroom_ratio = (min_headroom.max(0) as f32 * 0.002).clamp(0.0, 1.0);
        let (pt_sat, hint_sat, qie_norm) = game.skill_pool_economy();
        let stat_sum_norm = (stat_sum as f32 * 0.0001).clamp(0.0, 1.5);
        let stat_cap_hits = cap_hits as f32 * 0.2;
        let lit_count_norm = model.lit_count() as f32 * 0.2;
        let endgame_pressure = (model.endgame_pressure() as f32).clamp(0.0, 2.0);
        let mut card_total = 0usize;
        let mut card_unmaxed = 0usize;
        for person in &game.persons {
            if person.origin == crate::PersonOrigin::Card {
                card_total += 1;
                if person.friendship() < 80 {
                    card_unmaxed += 1;
                }
            }
        }
        let unmaxed_card_ratio = if card_total > 0 {
            card_unmaxed as f32 / card_total as f32
        } else {
            0.0
        };
        let positive_thinking_flag = if uma.flags.positive_thinking_count > 0 {
            1.0
        } else {
            0.0
        };
        let fatigue_recovery_flag = if game.fatigue_recovery { 1.0 } else { 0.0 };
        let assist_support_norm = (game.assist_support_left.clamp(0, 3) as f32) * (1.0 / 3.0);
        [
            turn_norm,
            vital_ratio,
            motivation_norm,
            is_camp,
            turns_to_camp,
            checkpoint_gap,
            turns_to_checkpoint,
            friend_step_ratio,
            friend_avail,
            ill_flag,
            min_headroom_ratio,
            0.0, // [11] best_train_shining（扫描候选后回填）
            pt_sat,
            hint_sat,
            qie_norm,
            stat_sum_norm,
            stat_cap_hits,
            0.0, // [17] best_train_base_norm（扫描候选后回填）
            lit_count_norm,
            endgame_pressure,
            unmaxed_card_ratio,
            positive_thinking_flag,
            fatigue_recovery_flag,
            assist_support_norm,
        ]
    }

    /// 提取普通决策点全部合法候选的 v4 无量纲特征与纯手写基线分（纯栈 0 堆分配）
    fn build_v4_features(
        game: &MatsuriGame,
        model: &Model<'_>,
        actions: &[Action],
    ) -> DistillDecisionFeatures {
        let next_cp = Self::next_checkpoint(game);
        let next_need_lv = next_cp.map(|(_, lv)| lv);
        let uma = game.uma();
        let max_vital = f64::from(uma.max_vital.max(1));
        let inv_max_vital = (1.0 / max_vital) as f32;
        let cur_vital = uma.vital as f32;
        let max_vital_f32 = max_vital as f32;
        let inv_headroom: [f32; 5] = std::array::from_fn(|i| {
            let headroom = (uma.five_status_limit[i] - uma.five_status[i]).max(200) as f32;
            1.0 / headroom
        });
        let gauge_max = game.act_gauge_max();
        let scenario_started = game.scenario_started();
        let lowest_lv_act = game.lowest_act();
        let lowest_gauge_act = (0..5)
            .filter(|&i| game.acts.gauge[i] < gauge_max)
            .min_by_key(|&i| (game.acts.level[i], game.acts.gauge[i], i));
        let five_types = game.deck_has_five_types();

        let mut candidates = [DistillCandidateFeatures::EMPTY; DISTILL_MAX_CANDIDATES];
        let mut len = 0usize;
        let mut best_hand = f64::NEG_INFINITY;
        let mut best_train_hand = f64::NEG_INFINITY;
        let mut max_shining = 0usize;
        let mut friend_available = false;

        for (action_index, action) in actions.iter().enumerate() {
            let Some(action_group) = Self::action_group(action) else {
                continue;
            };
            if action_group == 13 {
                friend_available = true;
            }
            if len >= DISTILL_MAX_CANDIDATES {
                break;
            }
            let slot = Self::action_slot(action);
            let is_keiko = matches!(action, Action::ActTrain(_));
            let mut cand = [0.0_f32; DISTILLED_CAND_DIM];
            let mut is_train_like = false;

            let (hand_base_score, v_delta, expected_pt) =
                model.action_eval_v4(action, |preview, scan| {
                    is_train_like = true;
                    max_shining = max_shining.max(scan.shining);
                    let failure = preview.failure_rate * 0.01;
                    let success = 1.0 - failure;
                    for (dst, (&gain, &inv_h)) in cand[..5]
                        .iter_mut()
                        .zip(preview.value.status_pt[..5].iter().zip(inv_headroom.iter()))
                    {
                        *dst = gain as f32 * success * inv_h;
                    }
                    cand[5] = preview.value.status_pt[5] as f32 * success * 0.01;
                    cand[8] = failure;
                    cand[9] = (scan.shining as f32 * (1.0 / 3.0)).clamp(0.0, 1.5);
                    cand[10] = match (slot, next_need_lv) {
                        (Some(idx), Some(need_lv)) => {
                            let lv = game.acts.level.get(idx).copied().unwrap_or(need_lv);
                            (need_lv - lv).max(0) as f32 * 0.2
                        }
                        _ => 0.0,
                    };
                    if !is_keiko && scenario_started {
                        let mut eff_gauge_sum = 0i32;
                        let mut lights_new = false;
                        for act in 0..5 {
                            let add = scan.gauge_add[act];
                            if add <= 0 {
                                continue;
                            }
                            let old = game.acts.gauge[act];
                            let new = (old + add).min(gauge_max);
                            eff_gauge_sum += (new - old).max(0);
                            if old < gauge_max && new >= gauge_max {
                                lights_new = true;
                            }
                        }
                        cand[13] = (eff_gauge_sum as f32 * 0.2).clamp(0.0, 2.0);
                        cand[14] = if lights_new { 1.0 } else { 0.0 };
                    }
                    let lesson = scan.advice.relationship_gain;
                    let fs_total = scan.fs_base_weighted
                        + if lesson > 0 {
                            f64::from(lesson) * scan.fs_lesson_weight
                        } else {
                            0.0
                        };
                    cand[15] = (fs_total as f32 * (1.0 / 30.0)).clamp(0.0, 2.0);
                    cand[16] = if scan.friend_on_slot { 1.0 } else { 0.0 };
                    let all_hint = is_keiko
                        && five_types
                        && slot.is_some_and(|idx| game.act_effect(idx).all_hint);
                    let eff_hints = if all_hint {
                        scan.hint_count
                    } else {
                        scan.hint_count.min(1)
                    };
                    cand[17] = (eff_hints as f32 * (1.0 / 3.0)).clamp(0.0, 2.0);
                    cand[18] = if scan.kensan_hit { 1.0 } else { 0.0 };
                    cand[19] = if is_keiko && scan.advice.effect.support_assist {
                        1.0
                    } else {
                        0.0
                    };
                    cand[20] =
                        slot.map_or(0.0, |idx| game.acts.level[idx].clamp(1, 10) as f32 * 0.1);
                });

            if !is_train_like && hand_base_score.is_finite() {
                // 非训练动作：严格只写 `DISTILLED_NON_TRAIN_CAND_INDICES` ([5, 6, 7, 10, 11, 12, 13, 14, 20])
                cand[5] = (expected_pt as f32 * 0.01).clamp(0.0, 3.5);
                let adds_gauge = matches!(
                    action,
                    Action::Rest | Action::NormalOuting | Action::FriendOuting | Action::Race
                );
                if adds_gauge && scenario_started {
                    if let Some(low_g) = lowest_gauge_act {
                        cand[13] = 0.2;
                        if game.acts.gauge[low_g] + 1 >= gauge_max {
                            cand[14] = 1.0;
                        }
                    }
                    let target_act = if matches!(action, Action::FriendOuting) {
                        Some(lowest_lv_act)
                    } else {
                        lowest_gauge_act
                    };
                    if let (Some(idx), Some(need_lv)) = (target_act, next_need_lv) {
                        cand[10] = (need_lv - game.acts.level[idx]).max(0) as f32 * 0.2;
                    }
                }
                if matches!(action, Action::FriendOuting) {
                    cand[20] = game.acts.level[lowest_lv_act].clamp(1, 10) as f32 * 0.1;
                }
            }

            if hand_base_score.is_finite() {
                let vd = v_delta as f32;
                cand[6] = vd * inv_max_vital;
                cand[7] = (cur_vital + vd - max_vital_f32).max(0.0) * inv_max_vital;
                if hand_base_score > best_hand {
                    best_hand = hand_base_score;
                }
                if is_train_like && hand_base_score > best_train_hand {
                    best_train_hand = hand_base_score;
                }
            }

            candidates[len] = DistillCandidateFeatures {
                action_index,
                action_group,
                hand_base_score,
                cand,
            };
            len += 1;
        }

        let mut state = Self::state_features_v4(game, model, next_cp, friend_available);
        state[11] = (max_shining as f32 * (1.0 / 3.0)).clamp(0.0, 1.5);
        state[17] = if best_train_hand.is_finite() {
            (best_train_hand as f32 * 0.001).clamp(-1.0, 3.0)
        } else {
            0.0
        };

        for item in &mut candidates[..len] {
            if item.hand_base_score.is_finite() && best_hand.is_finite() {
                item.cand[11] =
                    ((item.hand_base_score - best_hand) * 0.005).clamp(-3.0, 0.0) as f32;
            } else {
                item.cand[11] = -3.0;
            }
            if item.hand_base_score.is_finite() && best_train_hand.is_finite() {
                item.cand[12] =
                    ((item.hand_base_score - best_train_hand) * 0.005).clamp(-3.0, 3.0) as f32;
            } else {
                item.cand[12] = 0.0;
            }
        }

        DistillDecisionFeatures {
            state,
            len,
            candidates,
        }
    }

    fn action_slot(action: &Action) -> Option<usize> {
        match action {
            Action::Train(i) | Action::ActTrain(i) => Some(usize::from(*i)),
            _ => None,
        }
    }

    /// 判断当前决策点是否会进入普通打分表（即 `actions.len() >= 2`、非教诲分配/融合且未触发守门链）
    #[must_use]
    pub fn is_ordinary_decision(&self, game: &MatsuriGame, actions: &[Action]) -> bool {
        if actions.len() < 2
            || actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_) | Action::ChooseFusion(_)))
        {
            return false;
        }
        if game.forced_race(actions).is_some() {
            return false;
        }
        if Self::needs_clinic(game) && actions.contains(&Action::Clinic) {
            return false;
        }
        if actions.contains(&Action::FriendOuting) && Self::friend_outing_deadline(game).is_some() {
            return false;
        }
        if game.uma().vital < 32
            && !game.plan.camp_train(game.forced_rest)
            && actions.contains(&Action::Rest)
            && !actions.contains(&Action::FriendOuting)
            && !Self::has_zero_failure_train(game, actions).unwrap_or(false)
        {
            return false;
        }
        if ((game.uma().motivation <= 2 && game.uma().vital > 50)
            || (game.uma().motivation == 3 && game.uma().vital >= 70 && game.turn() < 66))
            && !game.plan.camp_train(game.forced_rest)
            && (actions.contains(&Action::FriendOuting) || actions.contains(&Action::NormalOuting))
        {
            return false;
        }
        true
    }

    /// 提取单个普通决策点全部合法候选的 v4 无量纲特征与纯手写基线分（供 `bench distill` 离线采样）
    pub fn extract_v3_features(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
    ) -> Result<DistillDecisionFeatures> {
        let model = Model::new(game, &self.config.deck.trainer)?;
        Ok(Self::build_v4_features(game, &model, actions))
    }

    fn action_group(action: &Action) -> Option<usize> {
        Some(match action {
            Action::Train(i) => usize::from(*i),
            Action::ActTrain(i) => 5 + usize::from(*i),
            Action::Race => 10,
            Action::Rest => 11,
            Action::NormalOuting => 12,
            Action::FriendOuting => 13,
            Action::Clinic => 14,
            Action::AssignAdvice(_) | Action::ChooseFusion(_) => return None,
        })
    }

    /// 守门 ③：是否已触及友人外出截止线（剩余段数 ≥ 估算可用非赛回合数）
    ///
    /// 返回 `Some((remaining_uses, usable_turns))` 表示必须强制友人出行。
    fn friend_outing_deadline(game: &MatsuriGame) -> Option<(usize, usize)> {
        let remaining_uses = game.friend.out_used.iter().filter(|used| !**used).count();
        if remaining_uses == 0 {
            return None;
        }
        let remaining_turns = (FRIEND_OUTING_END_TURN - game.turn()).max(0) as usize;
        // 比赛/强制回合不可出行，按 82% 估算可用回合
        let usable_turns = (remaining_turns as f64 * 0.82) as usize;
        (remaining_uses >= usable_turns).then_some((remaining_uses, usable_turns))
    }

    /// 是否需要优先治病（变胖只影响训练速度、每回合 15% 自解，不占动作；不擅长 / 具名病才治）
    fn needs_clinic(game: &MatsuriGame) -> bool {
        let flags = &game.uma().flags;
        flags.bad_trainer || flags.ill.bits() & !Ill::FAT.bits() != 0
    }

    /// 是否存在失败率为 0 的合法训练或演目排练（901 不屈 / 剧本失败率下降 ≥100）
    ///
    /// 只用于守门 ④：有 0% 失败率训练 / 排练时不再无条件强制休息。失败率计算失败时保守按
    /// 「不存在」处理，维持原来的强制休息行为。
    fn has_zero_failure_train(game: &MatsuriGame, actions: &[Action]) -> Result<bool> {
        for action in actions {
            let train = match action {
                Action::Train(idx) | Action::ActTrain(idx) => usize::from(*idx),
                _ => continue,
            };
            let advice = game.participant_advice(train);
            let buffs = game.calc_training_buff(train)?;
            let rate = game.calc_training_failure_rate_inner(&buffs, train, &advice)?;
            if rate <= 0.0 {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// 一次决策的解释（只读；手动核对 / 离线分析用，正常跑局不调用）
#[derive(Debug, Clone)]
pub struct ActionExplanation {
    /// 中选动作下标
    pub chosen: usize,
    /// 中选原因（唯一候选 / 守门链 / 打分 / 教诲分配 / 搜索）
    pub reason: String,
    /// 全部候选评分 `(下标, 分数)`（按候选顺序；守门链命中时为空）
    pub candidates: Vec<(usize, f64)>,
}

/// 决策原因文本：只有解释模式才真正构造
///
/// 跑局 / rollout 丢弃原因，逐决策格式化一次 f64 会带来可观的分配与格式化开销；
/// 解释模式（explain_action）行为不变。
fn reason(explain: bool, args: std::fmt::Arguments<'_>) -> String {
    if explain {
        args.to_string()
    } else {
        String::new()
    }
}

impl MatsuriTrainer {
    /// 决策入口（动作 / 教诲分配共用）：返回 `(中选下标, 原因)`；诊断日志在此输出一次
    ///
    /// [`Trainer::select_action`] 与 [`Self::explain_action`] 共用本函数，保证「解释」与
    /// 实际决策同源（同一模型、同一守门顺序），不会出现两套口径。
    fn choose_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        explain: bool,
    ) -> Result<(usize, String)> {
        if actions.is_empty() {
            bail!("候选动作为空，无法选择");
        }
        if actions.len() == 1 {
            diag!(
                "【决策】T{} 唯一候选 {}（无需比较）",
                game.turn(),
                actions[0]
            );
            return Ok((0, reason(explain, format_args!("唯一候选"))));
        }
        // 教诲分配决策点：候选全是分配方案 → 价值矩阵择优（确定性）
        if actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)))
        {
            let model = Model::new_for_advice(
                game,
                &self.config.deck.trainer,
                self.advice_head.as_deref(),
                self.ignore_route_prior,
            )?;
            // 单遍取最大：与「全量排序取首项」等价（并列取最小下标；方案分不含 NaN）
            let mut best_value = f64::NEG_INFINITY;
            let mut best = 0;
            for (index, action) in actions.iter().enumerate() {
                let Action::AssignAdvice(assign) = action else {
                    continue;
                };
                let value = model.assignment_value(assign);
                debug_assert!(!value.is_nan(), "教诲分配方案分不应为 NaN");
                if value > best_value {
                    best_value = value;
                    best = index;
                }
            }
            diag!(
                "【决策】T{} 教诲分配 值={:.1} 方案 {}",
                game.turn(),
                best_value,
                actions
                    .get(best)
                    .map(ToString::to_string)
                    .unwrap_or_default()
            );
            return Ok((
                best,
                reason(explain, format_args!("教诲分配 值={best_value:.1}")),
            ));
        }
        // 教诲动态融合决策点：手写基策优先匹配当前卡组档预设方案（含非预设前置融合后的自动顶替），兜底 0
        if actions
            .iter()
            .all(|action| matches!(action, Action::ChooseFusion(_)))
        {
            let preset = game
                .plan
                .advice_window
                .and_then(|window| game.preset_fusion_plan(window));
            let chosen = preset
                .and_then(|target| {
                    actions.iter().position(
                        |action| matches!(action, Action::ChooseFusion(plan) if *plan == target),
                    )
                })
                .unwrap_or(0);
            diag!(
                "【决策】T{} 教诲融合 预设方案 {}",
                game.turn(),
                actions
                    .get(chosen)
                    .map(ToString::to_string)
                    .unwrap_or_default()
            );
            return Ok((chosen, reason(explain, format_args!("教诲融合·预设基线"))));
        }

        // 守门 ⓪：自选比赛义务补足（区间未达标 = 育成失败，优先于其它守门）
        if let Some(index) = game.forced_race(actions) {
            let (need, left) = game.free_race_progress().unwrap_or_default();
            diag!(
                "【决策】T{} 守门·自选比赛补足（剩{need}场 / 可赛{left}回合）",
                game.turn()
            );
            return Ok((
                index,
                reason(
                    explain,
                    format_args!("守门·自选比赛补足（剩{need}场 / 可赛{left}回合）"),
                ),
            ));
        }

        // 守门 ①：生病 / 不擅长且可选治病时优先治病
        if Self::needs_clinic(game)
            && let Some(index) = actions.iter().position(|action| *action == Action::Clinic)
        {
            diag!("【决策】T{} 守门·治病优先（不擅长 / 生病）", game.turn());
            return Ok((index, reason(explain, format_args!("守门·治病优先"))));
        }

        // 守门 ③：友人外出截止线（剩余次数 ≥ 剩余可用回合 → 强制友人外出）
        if let Some(index) = actions
            .iter()
            .position(|action| *action == Action::FriendOuting)
            && let Some((remaining_uses, usable_turns)) = Self::friend_outing_deadline(game)
        {
            diag!(
                "【决策】T{} 守门·友人外出截止（剩{}次/可用{}回合）",
                game.turn(),
                remaining_uses,
                usable_turns
            );
            return Ok((
                index,
                reason(
                    explain,
                    format_args!(
                        "守门·友人外出截止（剩{remaining_uses}次/可用{usable_turns}回合）"
                    ),
                ),
            ));
        }

        // 守门 ④：体力危险线（vital < 32 且非合宿且无友人出行 → 强制休息）
        // 例外：友人出行可用时或存在 0% 失败率的合法训练/排练时放行打分，
        // 避免压死「低体友人回体 + 演目 Lv+1」与「压体力 + 不屈保底连训」策略。
        if game.uma().vital < 32
            && !game.plan.camp_train(game.forced_rest)
            && !actions.contains(&Action::FriendOuting)
            && let Some(index) = actions.iter().position(|action| *action == Action::Rest)
        {
            if !Self::has_zero_failure_train(game, actions).unwrap_or(false) {
                diag!(
                    "【决策】T{} 守门·体力危险（{}<32）强制休息",
                    game.turn(),
                    game.uma().vital
                );
                return Ok((
                    index,
                    reason(
                        explain,
                        format_args!("守门·体力危险（{}<32）强制休息", game.uma().vital),
                    ),
                ));
            }
            diag!(
                "【决策】T{} 守门·体力危险（{}<32）但存在 0% 失败率训练，放行打分",
                game.turn(),
                game.uma().vital
            );
        }

        // 守门 ⑤：心情崩坏（干劲≤2 且体力>50，或 T66 前普通干劲=3 且体力≥70 → 强制出行修心情）
        // GA 战报「摆烂病」根因 + 作者确认：祭典杯友人不给心情盾，掉心情影响大
        if ((game.uma().motivation <= 2 && game.uma().vital > 50)
            || (game.uma().motivation == 3 && game.uma().vital >= 70 && game.turn() < 66))
            && !game.plan.camp_train(game.forced_rest)
        {
            // 优先友人出行（同时修心情 + 演目 Lv）
            if let Some(index) = actions
                .iter()
                .position(|action| *action == Action::FriendOuting)
            {
                diag!("【决策】T{} 守门·心情崩坏→友人出行", game.turn());
                return Ok((
                    index,
                    reason(explain, format_args!("守门·心情崩坏→友人出行")),
                ));
            }
            if let Some(index) = actions
                .iter()
                .position(|action| *action == Action::NormalOuting)
            {
                diag!("【决策】T{} 守门·心情崩坏→普通出行", game.turn());
                return Ok((
                    index,
                    reason(explain, format_args!("守门·心情崩坏→普通出行")),
                ));
            }
        }

        // 其余全部进入打分表（训练 / 稽古 / 休息 / 出行 / 比赛同权比较）
        let model = Model::new(game, &self.config.deck.trainer)?;
        let (best, best_value) = self.pick_best_ordinary(game, &model, actions);
        diag!(
            "【决策】T{} 动作 {} 值={:.1}",
            game.turn(),
            actions
                .get(best)
                .map(ToString::to_string)
                .unwrap_or_default(),
            best_value
        );
        Ok((best, reason(explain, format_args!("打分 {best_value:.1}"))))
    }

    /// 普通动作打分并选优（启用蒸馏时一次在栈上构建全候选 v3 特征 + MLP 残差，0 堆分配）
    fn pick_best_ordinary(
        &self,
        game: &MatsuriGame,
        model: &Model<'_>,
        actions: &[Action],
    ) -> (usize, f64) {
        let Some(policy) = self.policy.as_deref() else {
            let mut best = 0;
            let mut best_value = f64::NEG_INFINITY;
            for (index, action) in actions.iter().enumerate() {
                let value = model.action_value(action);
                if value.is_nan() {
                    continue;
                }
                if value > best_value {
                    best_value = value;
                    best = index;
                }
            }
            return (best, best_value);
        };

        let feats = Self::build_v4_features(game, model, actions);
        let h_state = policy.precompute_state(&feats.state);
        let mut best = 0;
        let mut best_value = f64::NEG_INFINITY;
        for item in feats.as_slice() {
            let value = if item.hand_base_score.is_finite() {
                item.hand_base_score
                    + policy.eval_candidate(&h_state, item.action_group, &item.cand)
            } else {
                item.hand_base_score
            };
            if value.is_nan() {
                continue;
            }
            if value > best_value {
                best_value = value;
                best = item.action_index;
            }
        }
        (best, best_value)
    }

    /// 解释一次动作决策：中选原因 + 全部候选打分（与 [`Trainer::select_action`] 同源）
    pub fn explain_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
    ) -> Result<ActionExplanation> {
        let (chosen, why) = self.choose_action(game, actions, true)?;
        let candidates = self.score_actions(game, actions)?;
        Ok(ActionExplanation {
            chosen,
            reason: why,
            candidates,
        })
    }

    /// 候选动作全量打分（只读；与 `choose_action` 的打分表同源）
    ///
    /// 教诲分配候选返回方案分；普通动作返回 `action_value`（NaN / 负无穷原样返回，
    /// 呈现层自行决定怎么显示）。
    pub(crate) fn score_actions(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
    ) -> Result<Vec<(usize, f64)>> {
        if actions
            .first()
            .is_some_and(|action| matches!(action, Action::AssignAdvice(_)))
        {
            let model = Model::new_for_advice(
                game,
                &self.config.deck.trainer,
                self.advice_head.as_deref(),
                self.ignore_route_prior,
            )?;
            return Ok(actions
                .iter()
                .enumerate()
                .map(|(index, action)| match action {
                    Action::AssignAdvice(assign) => (index, model.assignment_value(assign)),
                    _ => (index, f64::NAN),
                })
                .collect());
        }
        if actions
            .first()
            .is_some_and(|action| matches!(action, Action::ChooseFusion(_)))
        {
            let preset = game
                .plan
                .advice_window
                .and_then(|window| game.preset_fusion_plan(window));
            return Ok(actions
                .iter()
                .enumerate()
                .map(|(index, action)| match (action, preset) {
                    (Action::ChooseFusion(plan), Some(target)) if *plan == target => (index, 1.0),
                    (Action::ChooseFusion(_), _) => (index, 0.0),
                    _ => (index, f64::NAN),
                })
                .collect());
        }
        let model = Model::new(game, &self.config.deck.trainer)?;
        let Some(policy) = self.policy.as_deref() else {
            return Ok(actions
                .iter()
                .enumerate()
                .map(|(index, action)| (index, model.action_value(action)))
                .collect());
        };
        let feats = Self::build_v4_features(game, &model, actions);
        let h_state = policy.precompute_state(&feats.state);
        let mut out: Vec<(usize, f64)> = actions
            .iter()
            .enumerate()
            .map(|(index, action)| (index, model.action_value(action)))
            .collect();
        for item in feats.as_slice() {
            if item.hand_base_score.is_finite() {
                out[item.action_index].1 = item.hand_base_score
                    + policy.eval_candidate(&h_state, item.action_group, &item.cand);
            } else {
                out[item.action_index].1 = item.hand_base_score;
            }
        }
        Ok(out)
    }

    /// 事件选项期望值（与 `select_event_choice` 同源；供手动核对）
    pub fn explain_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
    ) -> Result<Vec<f64>> {
        let model = Model::new(game, &self.config.deck.trainer)?;
        Ok(choices
            .iter()
            .enumerate()
            .map(|(index, group)| model.event_choice_value(event.id, index, group))
            .collect())
    }

    /// 旧接口选项期望值（与 `select_choice` 同源；供手动核对）
    pub fn explain_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
    ) -> Result<Vec<f64>> {
        let model = Model::new(game, &self.config.deck.trainer)?;
        Ok(choices
            .iter()
            .enumerate()
            .map(|(index, group)| model.event_choice_value(0, index, group))
            .collect())
    }
}

impl Trainer<MatsuriGame> for MatsuriTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        let (index, _) = self.choose_action(game, actions, false)?;
        Ok(index)
    }
    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        if choices.is_empty() {
            return Ok(0);
        }
        if choices.len() == 1 {
            return Ok(0);
        }
        let model = Model::new_for_event(game, &self.config.deck.trainer)?;
        let mut best = 0;
        let mut best_value = f64::NEG_INFINITY;
        for (index, group) in choices.iter().enumerate() {
            let value = model.event_choice_value(0, index, group);
            if value > best_value {
                best_value = value;
                best = index;
            }
        }
        diag!(
            "【决策】T{} 选项 {best} 期望={:.1}（旧接口）",
            game.turn(),
            best_value
        );
        Ok(best)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        if choices.is_empty() {
            return Ok(0);
        }
        if choices.len() == 1 {
            return Ok(0);
        }
        let model = Model::new_for_event(game, &self.config.deck.trainer)?;
        let mut best = 0;
        let mut best_value = f64::NEG_INFINITY;
        for (index, group) in choices.iter().enumerate() {
            let value = model.event_choice_value(event.id, index, group);
            if value > best_value {
                best_value = value;
                best = index;
            }
        }
        diag!(
            "【决策】T{} 事件#{} {} 选项{} 期望={:.1}",
            game.turn(),
            event.id,
            event.name,
            best,
            best_value
        );
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;

    use super::*;

    #[test]
    fn trainer_prefers_heal_when_bad_trainer() {
        let mut game = crate::testing::sample_game();
        game.uma_mut().flags.bad_trainer = true;
        game.uma_mut().flags.ill.insert(Ill::BAD_TRAINER);
        let trainer = MatsuriTrainer::new(MatsuriConfig::default());
        let mut rng = StdRng::seed_from_u64(1);
        let actions = vec![Action::Train(0), Action::Clinic, Action::Rest];
        let index = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("选择动作");
        assert_eq!(actions[index], Action::Clinic, "不擅长训练时优先治病");
    }

    /// 守门 ④ 例外：901 不屈把失败率压到 0 时，低体力不再强制休息
    #[test]
    fn low_vital_rest_waived_by_zero_failure_advice() {
        let mut game = crate::testing::sample_game();
        game.base.turn = 10;
        game.plan = game.derive_plan();
        game.uma_mut().vital = 20;
        game.acts.level[0] = 10;
        game.set_advice(true, [901, 0, 0, 0, 0], [0; 5]);
        let person = game
            .persons
            .iter()
            .position(|person| person.act == Some(0))
            .expect("演目 0 的担当");
        game.base.distribution = vec![Vec::new(); 5];
        game.base.distribution[0] = vec![person as i32];

        let actions = vec![Action::Train(0), Action::Rest];
        assert!(
            MatsuriTrainer::has_zero_failure_train(&game, &actions).expect("失败率计算"),
            "901 Lv10 应把参与训练的失败率压到 0"
        );
        let act_actions = vec![Action::ActTrain(0), Action::Rest];
        assert!(
            MatsuriTrainer::has_zero_failure_train(&game, &act_actions).expect("排练失败率计算"),
            "合法 ActTrain 的 0% 失败率同样应被识别"
        );
        let no_match_actions = vec![Action::Train(1), Action::Rest];
        assert!(
            !MatsuriTrainer::has_zero_failure_train(&game, &no_match_actions)
                .expect("不合法槽应跳过"),
            "不在合法动作切片里的 0% 槽不应误放行"
        );
        let trainer = MatsuriTrainer::new(MatsuriConfig::default());
        let explanation = trainer.explain_action(&game, &actions).expect("解释决策");
        assert!(
            !explanation.reason.contains("守门·体力危险"),
            "存在 0% 失败率训练时应放行打分表，而不是强制休息：{}",
            explanation.reason
        );

        // 守门 ④：友人出行可用时放行打分表，不再硬锁休息
        let with_friend = vec![Action::Train(1), Action::Rest, Action::FriendOuting];
        assert!(
            trainer.is_ordinary_decision(&game, &with_friend),
            "低体力且友人出行可用时应放行普通打分"
        );

        // 守门 ⑤：T66 前 M=3 且 V>=70 触发出行修心情；T66 起放行
        let mut mood_game = crate::testing::sample_game();
        mood_game.base.turn = 20;
        mood_game.plan = mood_game.derive_plan();
        mood_game.uma_mut().vital = 80;
        mood_game.uma_mut().motivation = 3;
        let mood_actions = vec![Action::Train(0), Action::NormalOuting, Action::Rest];
        assert!(
            !trainer.is_ordinary_decision(&mood_game, &mood_actions),
            "T20 M=3 V=80 应命中守门 ⑤"
        );
        let mood_exp = trainer
            .explain_action(&mood_game, &mood_actions)
            .expect("解释心情守门");
        assert_eq!(mood_actions[mood_exp.chosen], Action::NormalOuting);
        mood_game.base.turn = 66;
        mood_game.plan = mood_game.derive_plan();
        assert!(
            trainer.is_ordinary_decision(&mood_game, &mood_actions),
            "T66 起 M=3 不再硬锁出行"
        );
    }

    /// 对照：没有 0% 失败率训练时，低体力仍强制休息
    #[test]
    fn low_vital_still_rests_without_zero_failure_advice() {
        let mut game = crate::testing::sample_game();
        game.base.turn = 10;
        game.plan = game.derive_plan();
        game.uma_mut().vital = 20;
        game.acts.level[0] = 10;
        game.set_advice(true, [101, 0, 0, 0, 0], [0; 5]);
        let person = game
            .persons
            .iter()
            .position(|person| person.act == Some(0))
            .expect("演目 0 的担当");
        game.base.distribution = vec![Vec::new(); 5];
        game.base.distribution[0] = vec![person as i32];

        let trainer = MatsuriTrainer::new(MatsuriConfig::default());
        let actions = vec![Action::Train(0), Action::Rest];
        let explanation = trainer.explain_action(&game, &actions).expect("解释决策");
        assert!(
            explanation.reason.contains("守门·体力危险"),
            "无保底训练时仍应强制休息：{}",
            explanation.reason
        );
    }

    /// 解释 API：候选评分与中选同源；守门原因可读；教诲分配 120 候选全有方案分
    #[test]
    fn explain_action_reports_candidates_and_reason() {
        let mut game = crate::testing::sample_game_with_uma(102102);
        let last = (29..=48)
            .rev()
            .find(|turn| game.base.uma.free_races[1].mask.contains_turn(*turn))
            .expect("第二区间应有可赛回合");
        game.turn = last;
        game.plan = game.derive_plan();
        let trainer = MatsuriTrainer::new(MatsuriConfig::default());
        let actions = vec![Action::Train(0), Action::Race, Action::Rest];
        let explain = trainer.explain_action(&game, &actions).expect("解释动作");
        assert_eq!(explain.chosen, 1, "应命中守门·自选比赛补足");
        assert!(
            explain.reason.contains("自选比赛补足"),
            "原因: {}",
            explain.reason
        );
        assert_eq!(explain.candidates.len(), actions.len());
        assert!(explain.candidates[1].1.is_finite(), "比赛候选应有分数");

        // 教诲分配：120 个排列全部给出方案分
        game.turn = 23;
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        let assigns = game.assignment_candidates();
        let actions: Vec<Action> = assigns
            .iter()
            .map(|assign| Action::AssignAdvice(*assign))
            .collect();
        let explain = trainer
            .explain_action(&game, &actions)
            .expect("解释教诲分配");
        assert_eq!(explain.candidates.len(), 120);
        assert!(
            explain
                .candidates
                .iter()
                .all(|(_, value)| value.is_finite()),
            "120 个候选都应有方案分"
        );
    }

    /// v3 无量纲特征：满上限无除零、T67 后 checkpoint_gap/act_slot_gap 归零，且与 score_actions 逐位一致
    #[test]
    fn v3_features_are_cap_safe_and_match_score_actions() {
        let mut game = crate::testing::sample_game_with_uma(105902);
        // 把五维压到生效上限（headroom == 0），验证不会除零或产生 NaN/Inf
        for i in 0..5 {
            game.uma_mut().five_status[i] = game.uma().five_status_limit[i];
        }
        game.turn = 10;
        game.plan = game.derive_plan();

        let actions = vec![
            Action::Train(0),
            Action::ActTrain(0),
            Action::Rest,
            Action::NormalOuting,
        ];
        let trainer = MatsuriTrainer::new(MatsuriConfig::default())
            .with_distilled_policy(DistilledPolicy::zero());
        let feats = trainer
            .extract_v3_features(&game, &actions)
            .expect("提取 v3 特征");
        assert_eq!(feats.len, actions.len());
        assert!(feats.state.iter().all(|v| v.is_finite()));
        assert!(feats.state[5] > 0.0, "T10 距 T23 检查点应有正缺口");
        assert!(feats.state[6] > 0.0, "T10 应有正的检查点倒计时");
        assert_eq!(feats.state[10], 0.0, "五维触顶时 min_headroom_ratio 应为 0");
        for item in feats.as_slice() {
            assert!(item.hand_base_score.is_finite());
            assert!(item.cand.iter().all(|v| v.is_finite()));
            assert!(item.cand[11] <= 0.0 && item.cand[11] >= -3.0);
        }
        assert!(
            feats
                .as_slice()
                .iter()
                .any(|item| (item.cand[11] - 0.0).abs() < 1e-6),
            "手写最优候选的 hand_gap_to_best 应为 0"
        );

        let scored = trainer
            .score_actions(&game, &actions)
            .expect("score_actions");
        for (item, &(_, val)) in feats.as_slice().iter().zip(scored.iter()) {
            assert!(
                (val - item.hand_base_score).abs() < 1e-9,
                "零权重下 score_actions 应与 hand_base_score 一致: val={val}, base={}",
                item.hand_base_score
            );
        }

        // T68（过 T67 最终检查点后）checkpoint_gap、turns_to_checkpoint 与 act_slot_gap 均为 0.0
        game.turn = 68;
        game.plan = game.derive_plan();
        let late = trainer
            .extract_v3_features(&game, &actions)
            .expect("T68 提取 v3 特征");
        assert_eq!(late.state[5], 0.0);
        assert_eq!(late.state[6], 0.0);
        assert_eq!(late.as_slice()[0].cand[10], 0.0);
    }

    /// 守门 ③：按 T72（非 max_turn=77）计算友人外出截止线，T68/T69 临界准确触发
    #[test]
    fn friend_outing_deadline_uses_turn_72_cutoff() {
        let mut game = crate::testing::sample_game_with_uma(100101);
        game.uma_mut().vital = 90;
        game.uma_mut().motivation = 5;
        let trainer = MatsuriTrainer::new(MatsuriConfig::default());
        let actions = vec![Action::Train(0), Action::FriendOuting, Action::Rest];

        // T68 剩 4 段：72 - 68 = 4 → usable = 3，4 >= 3 触发（旧逻辑 77 - 68 = 9 → usable = 7 会漏放）
        game.turn = 68;
        game.plan = game.derive_plan();
        game.friend.out_used = vec![true, false, false, false, false];
        assert_eq!(MatsuriTrainer::friend_outing_deadline(&game), Some((4, 3)));
        assert!(
            !trainer.is_ordinary_decision(&game, &actions),
            "T68 剩 4 段应被守门 ③ 拦截"
        );
        let explain = trainer.explain_action(&game, &actions).expect("解释决策");
        assert_eq!(actions[explain.chosen], Action::FriendOuting);
        assert!(
            explain.reason.contains("守门·友人外出截止"),
            "原因应命中守门 ③: {}",
            explain.reason
        );

        // T69 剩 3 段：72 - 69 = 3 → usable = 2，3 >= 2 触发（旧逻辑 77 - 69 = 8 → usable = 6 会漏放）
        game.turn = 69;
        game.plan = game.derive_plan();
        game.friend.out_used = vec![true, true, false, false, false];
        assert_eq!(MatsuriTrainer::friend_outing_deadline(&game), Some((3, 2)));
        assert!(
            !trainer.is_ordinary_decision(&game, &actions),
            "T69 剩 3 段应被守门 ③ 拦截"
        );
        let explain = trainer.explain_action(&game, &actions).expect("解释决策");
        assert_eq!(actions[explain.chosen], Action::FriendOuting);
        assert!(
            explain.reason.contains("守门·友人外出截止"),
            "原因应命中守门 ③: {}",
            explain.reason
        );

        // T60 剩 2 段：72 - 60 = 12 → usable = 9，不触发
        game.turn = 60;
        game.plan = game.derive_plan();
        game.friend.out_used = vec![true, true, true, false, false];
        assert_eq!(MatsuriTrainer::friend_outing_deadline(&game), None);
    }

    /// `for_rollout` 优先消费 `rollout_distilled`，缺省回落 `distilled`，且不影响 `new`
    #[test]
    fn for_rollout_uses_rollout_distilled_and_isolates_fallback() {
        let mut game = crate::testing::sample_game_with_uma(100101);
        game.turn = 20;
        game.plan = game.derive_plan();
        game.uma_mut().vital = 80;
        game.uma_mut().motivation = 5;
        let actions = vec![Action::Train(0), Action::Train(1), Action::Rest];

        let mut cfg = MatsuriConfig {
            distilled: Some(std::sync::Arc::new(DistilledPolicy::zero())),
            ..MatsuriConfig::default()
        };

        let base_new = MatsuriTrainer::new(cfg.clone())
            .explain_action(&game, &actions)
            .expect("base new");
        let base_rollout = MatsuriTrainer::for_rollout(cfg.clone())
            .explain_action(&game, &actions)
            .expect("base rollout");
        assert_eq!(
            base_new.candidates, base_rollout.candidates,
            "rollout_distilled 为 None 时应与 new 逐位一致"
        );

        let state_row = format!("[{}]", vec!["0.0"; crate::DISTILLED_STATE_DIM].join(", "));
        let cand_row = format!("[{}]", vec!["0.0"; crate::DISTILLED_CAND_DIM].join(", "));
        let h_zero = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM].join(", ");
        let mut h_one = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM];
        h_one[0] = "1.0";
        let h_one_s = h_one.join(", ");
        let mut w2_one = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM];
        w2_one[0] = "1200.0";
        let mut raw_toml = format!(
            "version = {}\nhidden = {}\nw_state = [\n",
            crate::DISTILLED_VERSION,
            crate::DISTILLED_HIDDEN_DIM
        );
        for _ in 0..crate::DISTILLED_HIDDEN_DIM {
            raw_toml.push_str(&format!("  {state_row},\n"));
        }
        raw_toml.push_str("]\nw_cand = [\n");
        for _ in 0..crate::DISTILLED_HIDDEN_DIM {
            raw_toml.push_str(&format!("  {cand_row},\n"));
        }
        raw_toml.push_str("]\ngroup_bias = [\n");
        for g in 0..crate::DISTILLED_GROUPS {
            if g == 11 {
                raw_toml.push_str(&format!("  [{h_one_s}],\n"));
            } else {
                raw_toml.push_str(&format!("  [{h_zero}],\n"));
            }
        }
        raw_toml.push_str(&format!(
            "]\nb1 = [{h_zero}]\nw2 = [{}]\nb2 = 0.0\n",
            w2_one.join(", ")
        ));
        let peak = DistilledPolicy::parse_toml(&raw_toml).expect("解析构造冲顶权重");
        cfg.rollout_distilled = Some(std::sync::Arc::new(peak));

        let after_new = MatsuriTrainer::new(cfg.clone())
            .explain_action(&game, &actions)
            .expect("new 不受 rollout_distilled 影响");
        let after_rollout = MatsuriTrainer::for_rollout(cfg)
            .explain_action(&game, &actions)
            .expect("for_rollout 应启用 rollout_distilled");
        assert_eq!(after_new.candidates, base_new.candidates);
        assert!(
            (after_rollout.candidates[2].1 - base_rollout.candidates[2].1 - 1200.0).abs() < 1e-6,
            "Rest（group=11）在 for_rollout 下应获得 +1200 残差"
        );
    }

    /// `for_rollout` 优先消费 `rollout_advice_head`，缺省回落 `advice_head`，且不影响 `new`
    #[test]
    fn for_rollout_uses_rollout_advice_head_and_isolates_fallback() {
        let mut game = crate::testing::sample_game();
        game.turn = 23;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        let actions: Vec<Action> = game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();
        assert_eq!(actions.len(), 120);

        let zero_row = format!("[{}]", vec!["0.0"; ADVICE_FEAT_DIM].join(", "));
        let zero_w1 = vec![zero_row.as_str(); crate::advice_head::ADVICE_HIDDEN_DIM].join(",\n  ");
        let zero_h = vec!["0.0"; crate::advice_head::ADVICE_HIDDEN_DIM].join(", ");
        let zero_toml = format!(
            "version = {}\nhidden = {}\nw1 = [\n  {zero_w1}\n]\nb1 = [{zero_h}]\nw2 = [{zero_h}]\nb2 = 0.0\n",
            crate::ADVICE_HEAD_VERSION,
            crate::advice_head::ADVICE_HIDDEN_DIM
        );
        let zero_head = AdviceHead::parse_toml(&zero_toml).expect("解析零教诲头");

        let mut cfg = MatsuriConfig {
            advice_head: Some(Arc::new(zero_head)),
            ..MatsuriConfig::default()
        };

        let base_new = MatsuriTrainer::new(cfg.clone())
            .explain_action(&game, &actions)
            .expect("base new advice");
        let base_rollout = MatsuriTrainer::for_rollout(cfg.clone())
            .explain_action(&game, &actions)
            .expect("base rollout advice");
        assert_eq!(
            base_new.candidates, base_rollout.candidates,
            "rollout_advice_head 为 None 时应与 new 逐位一致"
        );

        let mut bias_w1_rows = vec![zero_row.clone(); crate::advice_head::ADVICE_HIDDEN_DIM];
        let mut r0 = vec!["0.0"; ADVICE_FEAT_DIM];
        r0[0] = "1.0";
        bias_w1_rows[0] = format!("[{}]", r0.join(", "));
        let mut w2_v = vec!["0.0"; crate::advice_head::ADVICE_HIDDEN_DIM];
        w2_v[0] = "500.0";
        let peak_toml = format!(
            "version = {}\nhidden = {}\nw1 = [\n  {}\n]\nb1 = [{zero_h}]\nw2 = [{}]\nb2 = 10.0\n",
            crate::ADVICE_HEAD_VERSION,
            crate::advice_head::ADVICE_HIDDEN_DIM,
            bias_w1_rows.join(",\n  "),
            w2_v.join(", ")
        );
        let peak_head = AdviceHead::parse_toml(&peak_toml).expect("解析构造冲顶教诲头");
        cfg.rollout_advice_head = Some(Arc::new(peak_head));

        let after_new = MatsuriTrainer::new(cfg.clone())
            .explain_action(&game, &actions)
            .expect("new 不受 rollout_advice_head 影响");
        let after_rollout = MatsuriTrainer::for_rollout(cfg)
            .explain_action(&game, &actions)
            .expect("for_rollout 应启用 rollout_advice_head");
        assert_eq!(after_new.candidates, base_new.candidates);
        assert!(
            after_rollout
                .candidates
                .iter()
                .zip(base_rollout.candidates.iter())
                .all(|((_, a), (_, b))| (*a - *b) >= 49.9),
            "for_rollout 应生效构造教诲头的 b2=10.0×5=+50 偏移"
        );
    }
}
