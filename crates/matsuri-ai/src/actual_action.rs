//! 玩家实际动作回推器（纯账本差分 + 模拟器预览最近邻，严格遵守 G13）
//!
//! 在线模式下，本回合决策给出建议后，下一帧才会落盘玩家真实执行后的局面。
//! 本模块把「本回合决策点快照 + 下一帧账本」收口为单一确定性回推入口：
//!
//! 1. **教诲分配（`Advice`）**：直接比对下一帧 `festa.acts[0..5].advice_id`；
//! 2. **主训练回合（`Train`）**：按确定性账本分层优先匹配（`Race` → `FriendOuting`
//!    → `Clinic` → `ActTrain` 升级/满槽重置 → `Train` 训练次数 +1），再对合宿期 /
//!    休息 / 普通出行 / 训练失败等情况走**模拟器自身预览**最近邻匹配；
//! 3. **安全兜底**：无法清晰区分时回落 `FallbackChosen`（AI 推荐动作），绝不崩溃。
//!
//! 严格遵守 **G13**：绝不读取 `ParsedFrame::training`（`baseGame.training`）。

use matsuri_core::game::festa::{ACT_COUNT, FestaState};
use matsuri_core::game::{Action, MatsuriGame};
use matsuri_core::luck::{ActualChoiceInput, DecisionSurface};
use matsuri_core::search::SearchSummary;

use crate::frame::{LastActionFrame, ParsedFrame};
use crate::online::command_to_train;

/// 预览最近邻匹配的绝对距离上限（超出则视为噪声过大，回落 `FallbackChosen`）
const MAX_INFER_DIST: f64 = 180.0;
/// 预览最近邻与次优候选的最小分离比例（`best <= runner_up * RATIO`）
const MIN_SEPARATION_RATIO: f64 = 0.72;
/// 预览最近邻与次优候选的最小绝对间隔
const MIN_SEPARATION_MARGIN: f64 = 18.0;

/// 实际动作回推的命中来源
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionMatchKind {
    /// 确定性账本字段精确命中（比赛史 / 友人出行 / 医务室 / 演目升级或清槽 / 训练计数 / 教诲槽）
    ExactLedger,
    /// 由模拟器自身预览增量做最近邻推断（合宿期 / 休息 / 普通出行等）
    InferredPreview,
    /// 帧信息不足或候选歧义，安全回落到 AI 推荐动作
    FallbackChosen,
}

/// 实际动作回推结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionMatch {
    /// 命中动作在 `PendingDecision` 候选列表中的下标
    pub index: usize,
    /// 命中来源
    pub kind: ActionMatchKind,
}

/// 从帧提取的紧凑账本快照（绝不读取 `ParsedFrame::training`）
#[derive(Debug, Clone)]
struct FrameLedgerSnapshot {
    five_status: [i32; 5],
    five_status_limit: [i32; 5],
    skill_pt: i32,
    vital: i32,
    max_vital: i32,
    motivation: i32,
    is_ill: bool,
    race_history: Vec<i32>,
    friend_outgoing_used: i32,
    train_level_count: [i32; 5],
    acts_level: [i32; ACT_COUNT],
    acts_gauge: [i32; ACT_COUNT],
    acts_advice: [i32; ACT_COUNT],
    is_camp: bool,
}

impl FrameLedgerSnapshot {
    fn from_frame(frame: &ParsedFrame) -> Self {
        let mut acts_level = [0; ACT_COUNT];
        let mut acts_gauge = [0; ACT_COUNT];
        let mut acts_advice = [0; ACT_COUNT];
        extract_acts(
            &frame.festa,
            &mut acts_level,
            &mut acts_gauge,
            &mut acts_advice,
        );
        Self {
            five_status: frame.status.five_status,
            five_status_limit: frame.status.five_status_limit,
            skill_pt: frame.status.skill_pt,
            vital: frame.status.vital,
            max_vital: frame.status.max_vital,
            motivation: frame.status.motivation,
            is_ill: frame.status.is_ill,
            race_history: frame.status.race_history.clone(),
            friend_outgoing_used: frame.status.friend_outgoing_used,
            train_level_count: frame.status.train_level_count,
            acts_level,
            acts_gauge,
            acts_advice,
            is_camp: frame.festa.camp_remain.is_some_and(|r| r > 0),
        }
    }
}

/// 按 `act_type`（1..=5）提取 5 条演目的等级 / 槽 / 归一化的基础教诲 ID，避免数组顺序漂移
///
/// 与 `MatsuriGame::restore_advice` 同口径：未融合槽取 `advice_id`（101–501），
/// 已融合槽取 `fusion_id`（指回原基础教诲 101–501），确保跨融合窗口可按基础槽唯一对齐。
fn extract_acts(
    festa: &FestaState,
    levels: &mut [i32; ACT_COUNT],
    gauges: &mut [i32; ACT_COUNT],
    advices: &mut [i32; ACT_COUNT],
) {
    for act in &festa.acts {
        if (1..=ACT_COUNT as i32).contains(&act.act_type) {
            let idx = (act.act_type - 1) as usize;
            levels[idx] = act.level;
            gauges[idx] = act.gauge;
            advices[idx] = if act.fusion_id == 0 {
                act.advice_id
            } else {
                act.fusion_id
            };
        }
    }
}

/// 模拟器自身预测的单动作增量（仅基于 `MatsuriGame`，不读帧训练预览）
#[derive(Debug, Clone, Copy)]
struct SimGainPreview {
    five_delta: [i32; 5],
    pt_delta: i32,
    vital_delta: i32,
    motivation_delta: i32,
    gauge_delta: [i32; ACT_COUNT],
    failure_rate: f32,
}

impl SimGainPreview {
    fn of(game: &MatsuriGame, pre: &FrameLedgerSnapshot, action: &Action) -> Option<Self> {
        let res = game.preview_action_resources(action);
        match action {
            Action::Train(idx) => {
                let preview = game.preview_training(usize::from(*idx), false).ok()?;
                Some(Self::from_training_preview(
                    pre,
                    &preview.value,
                    res.gauge_delta,
                    preview.failure_rate,
                ))
            }
            Action::ActTrain(idx) => {
                let preview = game.preview_training(usize::from(*idx), true).ok()?;
                Some(Self::from_training_preview(
                    pre,
                    &preview.value,
                    res.gauge_delta,
                    preview.failure_rate,
                ))
            }
            Action::Rest => {
                let vital_delta = (pre.vital + 50).min(pre.max_vital) - pre.vital;
                Some(Self {
                    five_delta: [0; 5],
                    pt_delta: 0,
                    vital_delta,
                    motivation_delta: 0,
                    gauge_delta: res.gauge_delta,
                    failure_rate: 0.0,
                })
            }
            Action::NormalOuting => {
                let vital_delta = (pre.vital + 10).min(pre.max_vital) - pre.vital;
                let motivation_delta = (pre.motivation + 1).min(5) - pre.motivation;
                Some(Self {
                    five_delta: [0; 5],
                    pt_delta: 0,
                    vital_delta,
                    motivation_delta,
                    gauge_delta: res.gauge_delta,
                    failure_rate: 0.0,
                })
            }
            Action::Clinic => {
                let vital_delta = (pre.vital + 20).min(pre.max_vital) - pre.vital;
                Some(Self {
                    five_delta: [0; 5],
                    pt_delta: 0,
                    vital_delta,
                    motivation_delta: 0,
                    gauge_delta: res.gauge_delta,
                    failure_rate: 0.0,
                })
            }
            Action::Race
            | Action::FriendOuting
            | Action::AssignAdvice(_)
            | Action::ChooseFusion(_) => None,
        }
    }

    fn from_training_preview(
        pre: &FrameLedgerSnapshot,
        value: &umaai_core::gamedata::ActionValue,
        gauge_delta: [i32; ACT_COUNT],
        failure_rate: f32,
    ) -> Self {
        let mut five_delta = [0; 5];
        for (i, slot) in five_delta.iter_mut().enumerate() {
            let cap = (pre.five_status_limit[i] - pre.five_status[i]).max(0);
            *slot = value.status_pt[i].min(cap);
        }
        let vital_delta = (pre.vital + value.vital).clamp(0, pre.max_vital) - pre.vital;
        let motivation_delta = (pre.motivation + value.motivation).clamp(1, 5) - pre.motivation;
        Self {
            five_delta,
            pt_delta: value.status_pt[5],
            vital_delta,
            motivation_delta,
            gauge_delta,
            failure_rate,
        }
    }
}

/// 按失败率加权计算训练失败后的操作分增量
///
/// 先撤销该动作原假设（事前）带来的正向增益，再按失败率 $p$ 直接承担整回合失败全损
/// $p \cdot L_{\text{succ-fail}}$；当原本事前操作分已为负且高失败率时，额外叠加上限
/// 钳制为事后剩余损失 $(1 - p) L_{\text{succ-fail}}$，避免与事前分重复双扣：
///
/// $$\Delta\text{Skill}_t = \min\!\big(-p L,\; \Delta_{\text{ex}} - \min(p, 1 - p)\,L\big)$$
///
/// 在 $p \in [0, 1]$ 与 $\Delta_{\text{ex}} \in \mathbb{R}$ 上处处连续、单调、无倒挂。
#[must_use]
pub fn apply_training_failure_penalty(
    ex_ante_delta: f64,
    fail_prob: f64,
    succ_fail_loss: f64,
) -> f64 {
    let p = fail_prob.clamp(0.0, 1.0);
    let loss = if succ_fail_loss.is_finite() {
        succ_fail_loss.max(0.0)
    } else {
        0.0
    };
    let floor_penalty = -p * loss;
    let ex_ante_with_post = ex_ante_delta - p.min(1.0 - p) * loss;
    floor_penalty.min(ex_ante_with_post)
}

/// 挂起的在线决策点：持有动作列表、官方估值向量、前置账本快照与模拟器预览
#[derive(Debug, Clone)]
pub struct PendingDecision {
    turn: i32,
    surface: DecisionSurface,
    chosen_index: usize,
    hand_index: usize,
    official_q: Vec<f64>,
    /// 每候选相对手写基策的 CRN 配对确定性等价差 $\Delta\text{CE}_T$（不可用时为 `None`）
    ce_delta_vs_hand: Vec<Option<f64>>,
    /// 该动作下标是否真实进入本次搜索候选表（防止教诲两段剪枝未评估槽用占位分算虚假遗憾）
    evaluated: Vec<bool>,
    unbiased_chosen_official: Option<f64>,
    /// 本回合已捕获到的 `exec_command` 真值指令（防止后续 `check_event` 覆盖 `lastAction`）
    observed_last_action: Option<LastActionFrame>,
    actions: Vec<Action>,
    pre: FrameLedgerSnapshot,
    previews: Vec<Option<SimGainPreview>>,
    /// 决策前局面快照（仅当 `Train` 面存在 `failure_rate > 0` 的训练候选时保存，供训练失败后 CRN 评估扣分）
    pre_game: Option<MatsuriGame>,
}

impl PendingDecision {
    /// 由当前决策局面、帧、决策面、候选动作与搜索摘要构造挂起决策点
    #[must_use]
    pub fn from_decision(
        game: &MatsuriGame,
        frame: &ParsedFrame,
        surface: DecisionSurface,
        actions: &[Action],
        summary: &SearchSummary,
    ) -> Self {
        let mut pre = FrameLedgerSnapshot::from_frame(frame);
        // 教诲决策的 `actions` 基于 `game.advice_slots()` 生成（T2 已补 [101..=501]，
        // T23/T47 已完成 `apply_window_fusion` 与 `enforce_advice_constraints` 硬约束换位），
        // 必须直接采用局面当前基础槽，避免与原始帧未换位槽序错配；
        // 仅当局面尚未获得教诲（单测构造态）时沿用帧内归一化槽位。
        if surface == DecisionSurface::Auxiliary {
            let game_slots = game.advice_slots();
            if game_slots.iter().any(|&id| id != 0) {
                pre.acts_advice = game_slots;
            }
        } else if pre.acts_advice.iter().all(|&id| id == 0) {
            pre.acts_advice = game.advice_slots();
        }
        let mut official_q = vec![summary.expected_score; actions.len()];
        let mut ce_delta_vs_hand = vec![None; actions.len()];
        let mut evaluated = vec![false; actions.len()];
        for cand in &summary.candidates {
            if let Some(slot) = official_q.get_mut(cand.index) {
                *slot = cand.official_score;
            }
            if let Some(slot) = ce_delta_vs_hand.get_mut(cand.index) {
                *slot = cand.ce_delta_vs_hand;
            }
            if let Some(flag) = evaluated.get_mut(cand.index) {
                *flag = true;
            }
        }
        if let Some(slot) = ce_delta_vs_hand.get_mut(summary.hand_index) {
            *slot = Some(0.0);
        }
        let previews: Vec<Option<SimGainPreview>> = if surface == DecisionSurface::Train {
            actions
                .iter()
                .map(|action| SimGainPreview::of(game, &pre, action))
                .collect()
        } else {
            vec![None; actions.len()]
        };
        let has_risky_train = surface == DecisionSurface::Train
            && actions
                .iter()
                .zip(previews.iter())
                .any(|(action, preview)| {
                    matches!(action, Action::Train(_) | Action::ActTrain(_))
                        && preview.is_some_and(|p| p.failure_rate > 0.0)
                });
        let pre_game = has_risky_train.then(|| game.clone());
        Self {
            turn: frame.status.turn,
            surface,
            chosen_index: summary.chosen,
            hand_index: summary.hand_index,
            official_q,
            ce_delta_vs_hand,
            evaluated,
            unbiased_chosen_official: summary.chosen_unbiased_official_score,
            observed_last_action: None,
            actions: actions.to_vec(),
            pre,
            previews,
            pre_game,
        }
    }

    /// 决策发生回合
    #[must_use]
    pub fn turn(&self) -> i32 {
        self.turn
    }

    /// 决策所属界面
    #[must_use]
    pub fn surface(&self) -> DecisionSurface {
        self.surface
    }

    /// AI 推荐动作下标
    #[must_use]
    pub fn chosen_index(&self) -> usize {
        self.chosen_index
    }

    /// 确定性手写基策动作下标
    #[must_use]
    pub fn hand_index(&self) -> usize {
        self.hand_index
    }

    /// 捕获与本挂起决策同回合的 `exec_command` 真值指令（避免后续事件帧覆盖 `lastAction`）
    pub fn observe_last_action(&mut self, frame: &ParsedFrame) {
        if self.surface != DecisionSurface::Train {
            return;
        }
        if let Some(last) = frame.last_action.as_ref()
            && last.turn == Some(self.turn)
            && last.endpoint.as_deref() == Some("exec_command")
        {
            self.observed_last_action = Some(last.clone());
        }
    }

    /// 计算本步实际动作对应的操作分增量（优先 CRN 配对 $\Delta\text{CE}_T$，不可用时回落官方均分差）
    #[must_use]
    pub fn skill_delta(&self, matched: ActionMatch) -> Option<f64> {
        let effective_index = if self.evaluated.get(matched.index).copied().unwrap_or(false) {
            matched.index
        } else {
            self.chosen_index
        };
        if effective_index == self.hand_index {
            return Some(0.0);
        }
        if let Some(delta) = self
            .ce_delta_vs_hand
            .get(effective_index)
            .copied()
            .flatten()
            .filter(|v| v.is_finite())
        {
            return Some(delta);
        }
        let hand_q = *self.official_q.get(self.hand_index)?;
        let actual_q = *self.official_q.get(effective_index)?;
        let diff = actual_q - hand_q;
        diff.is_finite().then_some(diff)
    }

    /// 返回指定候选动作下标对应的模拟器五维预测增量（无预览或越界时为 `None`）
    #[must_use]
    pub fn predicted_five_delta(&self, index: usize) -> Option<[i32; 5]> {
        self.previews
            .get(index)
            .and_then(|slot| slot.as_ref())
            .map(|preview| preview.five_delta)
    }

    /// 检测本步实际执行的训练 / 演目排练是否失败；命中时返回 `(决策前局面, 动作, 失败率 p ∈ (0, 1])`
    ///
    /// 严格遵守 G13（不读 `baseGame.training`），仅依据账本差分与模拟器预览失败率判定：
    /// - 普通训练：下一帧 `train_level_count[slot]` 未增长；
    /// - 非合宿日常 / 空窗期演目排练（`turn < 72`）：下一帧 `acts_level[slot]` 未升且 `acts_gauge[slot]` 未清零；
    /// - 合宿期或 URA 演目排练：未发生升级 / 清槽，且出现负向五维 / 干劲 / 新增生病，
    ///   或相邻回合五维与 PT 均无正增长（预览增量非零时）。
    #[must_use]
    pub fn detect_training_failure(
        &self,
        matched: ActionMatch,
        next_frame: &ParsedFrame,
    ) -> Option<(&MatsuriGame, &Action, f64)> {
        if self.surface != DecisionSurface::Train {
            return None;
        }
        let effective_index = if self.evaluated.get(matched.index).copied().unwrap_or(false) {
            matched.index
        } else {
            self.chosen_index
        };
        let action = self.actions.get(effective_index)?;
        let preview = self
            .previews
            .get(effective_index)
            .and_then(|p| p.as_ref())?;
        if preview.failure_rate <= 0.0 {
            return None;
        }
        let pre_game = self.pre_game.as_ref()?;
        let next = FrameLedgerSnapshot::from_frame(next_frame);
        let failed = match *action {
            Action::Train(slot) => {
                let idx = usize::from(slot);
                idx < 5 && next.train_level_count[idx] <= self.pre.train_level_count[idx]
            }
            Action::ActTrain(slot) => {
                let idx = usize::from(slot);
                if idx >= ACT_COUNT {
                    false
                } else {
                    let act_advanced = next.acts_level[idx] > self.pre.acts_level[idx]
                        || (self.pre.acts_gauge[idx] >= 5
                            && next.acts_gauge[idx] < self.pre.acts_gauge[idx]);
                    if act_advanced {
                        false
                    } else if !self.pre.is_camp && self.turn < 72 {
                        true
                    } else {
                        let obs_five_neg =
                            (0..5).any(|i| next.five_status[i] < self.pre.five_status[i]);
                        let obs_motiv_neg = next.motivation < self.pre.motivation;
                        let new_ill = !self.pre.is_ill && next.is_ill;
                        let preview_positive =
                            preview.five_delta.iter().any(|&d| d > 0) || preview.pt_delta > 0;
                        let adjacent_zero_gain = next_frame.status.turn == self.turn + 1
                            && preview_positive
                            && (0..5).all(|i| next.five_status[i] <= self.pre.five_status[i])
                            && next.skill_pt <= self.pre.skill_pt;
                        obs_five_neg || obs_motiv_neg || new_ill || adjacent_zero_gain
                    }
                }
            }
            _ => false,
        };
        if !failed {
            return None;
        }
        let fail_prob = (f64::from(preview.failure_rate) / 100.0).clamp(0.0, 1.0);
        (fail_prob > 0.0).then_some((pre_game, action, fail_prob))
    }

    /// 根据下一帧账本回推玩家实际执行的动作
    #[must_use]
    pub fn resolve_actual(&self, next_frame: &ParsedFrame) -> ActionMatch {
        match self.surface {
            DecisionSurface::Auxiliary => self.resolve_advice(next_frame),
            DecisionSurface::Train => self.resolve_train(next_frame),
            DecisionSurface::Event => ActionMatch {
                index: self.chosen_index,
                kind: ActionMatchKind::FallbackChosen,
            },
        }
    }

    /// 将回推得到的实际动作映射为 [`ActualChoiceInput`]
    ///
    /// 仅当 `matched.index == self.chosen_index` 时透传 `unbiased_chosen_official`，
    /// 保证跟随 AI 推荐时零幽灵遗憾，而玩家偏离推荐时保持同估计器口径计算遗憾。
    #[must_use]
    pub fn to_actual_choice_input(&self, matched: ActionMatch) -> Option<ActualChoiceInput> {
        let hand_official_score = *self.official_q.get(self.hand_index)?;
        // 若命中的动作未进入搜索候选（如教诲两段剪枝中被滤掉的方案），`official_q` 里
        // 只是 `summary.expected_score` 占位值，不能拿来算遗憾或丢弃无偏重估，安全回落一选。
        let effective_index = if self.evaluated.get(matched.index).copied().unwrap_or(false) {
            matched.index
        } else {
            self.chosen_index
        };
        let actual_official_score = *self.official_q.get(effective_index)?;
        let chosen_official_score = *self.official_q.get(self.chosen_index)?;
        if !chosen_official_score.is_finite() {
            return None;
        }
        let unbiased_actual_official_score = if effective_index == self.chosen_index {
            self.unbiased_chosen_official
        } else {
            None
        };
        Some(ActualChoiceInput {
            hand_official_score,
            best_official_score: chosen_official_score,
            actual_official_score,
            unbiased_actual_official_score,
        })
    }

    fn resolve_advice(&self, next_frame: &ParsedFrame) -> ActionMatch {
        let mut next_levels = [0; ACT_COUNT];
        let mut next_gauges = [0; ACT_COUNT];
        let mut next_advices = [0; ACT_COUNT];
        extract_acts(
            &next_frame.festa,
            &mut next_levels,
            &mut next_gauges,
            &mut next_advices,
        );
        if next_advices.iter().all(|&id| id == 0) {
            return self.fallback();
        }
        let mut matched: Option<usize> = None;
        for (idx, action) in self.actions.iter().enumerate() {
            let Action::AssignAdvice(assign) = action else {
                continue;
            };
            let ok = assign.slots().iter().enumerate().all(|(dst, &src)| {
                src < ACT_COUNT && next_advices[dst] == self.pre.acts_advice[src]
            });
            if ok {
                if matched.is_some() {
                    return self.fallback();
                }
                matched = Some(idx);
            }
        }
        match matched {
            Some(index) => ActionMatch {
                index,
                kind: ActionMatchKind::ExactLedger,
            },
            None => self.fallback(),
        }
    }

    fn resolve_train(&self, next_frame: &ParsedFrame) -> ActionMatch {
        let next = FrameLedgerSnapshot::from_frame(next_frame);

        // 0. 帧内真值 `baseGame.lastAction`（同回合 `exec_command`）：覆盖训练失败 / 合宿 / 满级 URA / 治病
        let exec_last = self.observed_last_action.as_ref().or_else(|| {
            next_frame.last_action.as_ref().filter(|la| {
                la.turn == Some(self.turn) && la.endpoint.as_deref() == Some("exec_command")
            })
        });
        if let Some(last) = exec_last {
            match last.command_type {
                Some(1) => {
                    if let Some((train, _)) = last.command_id.and_then(command_to_train)
                        && let Some(index) = self.find_action(|a| {
                            matches!(a, Action::Train(slot) | Action::ActTrain(slot) if usize::from(*slot) == train)
                        })
                    {
                        return ActionMatch {
                            index,
                            kind: ActionMatchKind::ExactLedger,
                        };
                    }
                }
                Some(7) => {
                    if let Some(index) = self.find_action(|a| matches!(a, Action::Clinic)) {
                        return ActionMatch {
                            index,
                            kind: ActionMatchKind::ExactLedger,
                        };
                    }
                }
                _ => {}
            }
        }

        // 1. 比赛：必须命中 `self.turn` 本回合新增参赛记录。
        // 不可在跨强制赛桥接（`next_turn > self.turn + 1`）时仅凭 `race_history.len()` 增长判定，
        // 否则会把强制赛前一回合的训练/稽古/友人出行误判为当回合打了低分自选赛。
        let race_added =
            next.race_history.contains(&self.turn) && !self.pre.race_history.contains(&self.turn);
        if race_added && let Some(index) = self.find_action(|a| matches!(a, Action::Race)) {
            return ActionMatch {
                index,
                kind: ActionMatchKind::ExactLedger,
            };
        }

        // 2. 友人出行：friend_outgoing_used 递增
        if next.friend_outgoing_used > self.pre.friend_outgoing_used
            && let Some(index) = self.find_action(|a| matches!(a, Action::FriendOuting))
        {
            return ActionMatch {
                index,
                kind: ActionMatchKind::ExactLedger,
            };
        }

        // 已确认本回合指令为休息/出行（commandType == 3 且非友人出行）：
        // 直接跳过医务室/训练分支，仅在 Rest / NormalOuting 中做预览区分。
        let rest_or_outing_only = exec_last.is_some_and(|la| la.command_type == Some(3));
        if !rest_or_outing_only {
            // 预先检查演目稽古与普通训练的确定性计数变化
            let act_hits: Vec<usize> = (0..ACT_COUNT)
                .filter(|&i| {
                    next.acts_level[i] > self.pre.acts_level[i]
                        || (self.pre.acts_gauge[i] >= 5
                            && next.acts_gauge[i] < self.pre.acts_gauge[i])
                })
                .collect();
            let train_hits: Vec<usize> = (0..5)
                .filter(|&i| next.train_level_count[i] - self.pre.train_level_count[i] == 1)
                .collect();

            // 3. 医务室：生病痊愈、未发生训练/稽古，且排除事件加属性/加干劲或休息大额回体导致的连带痊愈
            let obs_vital = next.vital - self.pre.vital;
            let clinic_vital = (self.pre.vital + 20).min(self.pre.max_vital) - self.pre.vital;
            let no_five_gain = (0..5).all(|i| next.five_status[i] <= self.pre.five_status[i]);
            let no_motiv_gain = next.motivation <= self.pre.motivation;
            let not_big_rest = obs_vital <= clinic_vital + 15;
            if self.pre.is_ill
                && !next.is_ill
                && act_hits.is_empty()
                && train_hits.is_empty()
                && no_five_gain
                && no_motiv_gain
                && not_big_rest
                && let Some(index) = self.find_action(|a| matches!(a, Action::Clinic))
            {
                return ActionMatch {
                    index,
                    kind: ActionMatchKind::ExactLedger,
                };
            }

            // 4. 演目稽古：唯一演目 Lv+1 或满槽清零（友人出行已由步骤 2 排除）
            if act_hits.len() == 1
                && let Some(index) = self.find_action(
                    |a| matches!(a, Action::ActTrain(slot) if usize::from(*slot) == act_hits[0]),
                )
            {
                return ActionMatch {
                    index,
                    kind: ActionMatchKind::ExactLedger,
                };
            }

            // 5. 普通训练：唯一训练位 train_level_count +1
            if train_hits.len() == 1
                && let Some(index) = self.find_action(
                    |a| matches!(a, Action::Train(slot) if usize::from(*slot) == train_hits[0]),
                )
            {
                return ActionMatch {
                    index,
                    kind: ActionMatchKind::ExactLedger,
                };
            }
        }

        // 6. 模拟器预览最近邻推断（覆盖合宿期、休息 vs 普通出行、训练失败等）
        // 跳过已被外部结算污染的帧：
        // - `special` 帧（教诲/発表会/结算中间态，已叠加発表会或合宿前固定事件奖励）
        // - 跨强制赛桥接（`next_turn > self.turn + 1`，中间夹带强制赛奖励与多回合事件）
        // - 教诲/合宿前固定事件节点（T2 / T11 / T23 / T35 / T47 / T59）
        let polluted_boundary = next_frame.source() == "special"
            || next_frame.status.turn > self.turn + 1
            || matches!(next_frame.status.turn, 2 | 11 | 23 | 35 | 47 | 59);
        if !polluted_boundary {
            if let Some(index) = self.infer_by_preview(&next, rest_or_outing_only) {
                return ActionMatch {
                    index,
                    kind: ActionMatchKind::InferredPreview,
                };
            }
            if !rest_or_outing_only && let Some(index) = self.infer_failed_non_wit_train(&next) {
                return ActionMatch {
                    index,
                    kind: ActionMatchKind::InferredPreview,
                };
            }
        }

        self.fallback()
    }

    /// 无 `lastAction` 时的非智力训练失败护栏：观测到明确负面信号（掉五维 / 掉干劲 / 新增生病）
    /// 时，若场上仅有唯一高风险非智力训练（或唯一负轴恰命中某一高风险训练位），直接匹配该动作，
    /// 避免回落到 `failure_rate == 0` 的安全动作而漏判训练失败。
    fn infer_failed_non_wit_train(&self, next: &FrameLedgerSnapshot) -> Option<usize> {
        let mut neg_axes = Vec::new();
        for i in 0..5 {
            if next.five_status[i] < self.pre.five_status[i] {
                neg_axes.push(i);
            }
        }
        let has_failure_signal = !neg_axes.is_empty()
            || next.motivation < self.pre.motivation
            || (!self.pre.is_ill && next.is_ill);
        if !has_failure_signal {
            return None;
        }
        let risky_non_wit: Vec<(usize, usize)> = self
            .actions
            .iter()
            .zip(self.previews.iter())
            .enumerate()
            .filter_map(|(idx, (action, preview))| {
                let slot = match *action {
                    Action::Train(s) | Action::ActTrain(s) => usize::from(s),
                    _ => return None,
                };
                if slot >= 4 {
                    return None;
                }
                preview
                    .as_ref()
                    .filter(|p| p.failure_rate > 0.0)
                    .map(|_| (idx, slot))
            })
            .collect();
        if risky_non_wit.len() == 1 {
            return Some(risky_non_wit[0].0);
        }
        if neg_axes.len() == 1 {
            let axis = neg_axes[0];
            let axis_hits: Vec<usize> = risky_non_wit
                .iter()
                .filter_map(|&(idx, slot)| (slot == axis).then_some(idx))
                .collect();
            if axis_hits.len() == 1 {
                return Some(axis_hits[0]);
            }
        }
        None
    }

    fn infer_by_preview(
        &self,
        next: &FrameLedgerSnapshot,
        rest_or_outing_only: bool,
    ) -> Option<usize> {
        let mut obs_five = [0; 5];
        for (i, slot) in obs_five.iter_mut().enumerate() {
            *slot = next.five_status[i] - self.pre.five_status[i];
        }
        let obs_pt = next.skill_pt - self.pre.skill_pt;
        let obs_vital = next.vital - self.pre.vital;
        let obs_motiv = next.motivation - self.pre.motivation;
        let mut obs_gauge = [0; ACT_COUNT];
        for (i, slot) in obs_gauge.iter_mut().enumerate() {
            *slot = next.acts_gauge[i] - self.pre.acts_gauge[i];
        }

        // 训练失败 / 负面事件护栏：所有成功动作预览均不会扣减基础五维或干劲，
        // 观测到负向扣减时放弃最近邻匹配，避免把训练失败错配为休息或普通出行。
        if obs_five.iter().any(|&d| d < 0) || obs_motiv < 0 {
            return None;
        }

        // 污染护栏：单次训练/休息/出行不会让 4 维及以上同时上涨（典型为発表会/继承/剧本事件），
        // 且体力增量若明显超过所有候选预览上限，说明叠加了外部回复事件，放弃最近邻推断。
        let max_preview_five_axes = self
            .previews
            .iter()
            .flatten()
            .map(|p| p.five_delta.iter().filter(|&&d| d > 0).count())
            .max()
            .unwrap_or(0);
        if obs_five.iter().filter(|&&d| d > 0).count() >= 4 && max_preview_five_axes < 4 {
            return None;
        }
        let max_preview_vital = self
            .previews
            .iter()
            .flatten()
            .map(|p| p.vital_delta)
            .max()
            .unwrap_or(0);
        if obs_vital > max_preview_vital + 10 {
            return None;
        }

        let mut scored: Vec<(usize, f64)> = Vec::new();
        for (idx, (action, preview_opt)) in
            self.actions.iter().zip(self.previews.iter()).enumerate()
        {
            if rest_or_outing_only && !matches!(action, Action::Rest | Action::NormalOuting) {
                continue;
            }
            let Some(preview) = preview_opt else {
                continue;
            };
            // 非合宿期若没有生病，排除医务室
            if matches!(action, Action::Clinic) && !self.pre.is_ill {
                continue;
            }
            // 非合宿期且无任何五维/PT 增长时，优先匹配 Rest / NormalOuting；
            // 统一使用加权 L1 距离比较五维 + PT + 体力 + 干劲 + 演目槽
            let five_err: f64 = (0..5)
                .map(|i| f64::from((obs_five[i] - preview.five_delta[i]).abs()))
                .sum();
            let pt_err = f64::from((obs_pt - preview.pt_delta).abs()) * 0.5;
            let vital_err = f64::from((obs_vital - preview.vital_delta).abs()) * 0.8;
            let motiv_err = f64::from((obs_motiv - preview.motivation_delta).abs()) * 25.0;
            let gauge_err: f64 = if self.pre.is_camp {
                0.0
            } else {
                (0..ACT_COUNT)
                    .map(|i| f64::from((obs_gauge[i] - preview.gauge_delta[i]).abs()) * 12.0)
                    .sum()
            };
            let dist = five_err + pt_err + vital_err + motiv_err + gauge_err;
            scored.push((idx, dist));
        }

        scored.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (best_idx, best_dist) = *scored.first()?;
        if best_dist > MAX_INFER_DIST {
            return None;
        }
        if let Some(&(_, second_dist)) = scored.get(1) {
            let separated = best_dist <= second_dist * MIN_SEPARATION_RATIO
                || (second_dist - best_dist) >= MIN_SEPARATION_MARGIN;
            if !separated {
                return None;
            }
        }
        Some(best_idx)
    }

    fn find_action(&self, pred: impl Fn(&Action) -> bool) -> Option<usize> {
        self.actions.iter().position(pred)
    }

    fn fallback(&self) -> ActionMatch {
        ActionMatch {
            index: self.chosen_index,
            kind: ActionMatchKind::FallbackChosen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matsuri_core::game::advice::AdviceAssignment;
    use matsuri_core::game::festa::FestaAct;
    use matsuri_core::search::SearchCandidate;

    fn base_frame(turn: i32) -> ParsedFrame {
        let mut acts = Vec::new();
        for i in 0..5 {
            acts.push(FestaAct {
                act_type: i + 1,
                gauge: 2,
                level: 3,
                need_gauge: 5,
                advice_id: (i + 1) * 100 + 1,
                fusion_id: 0,
                outing_gain_level: 0,
            });
        }
        let mut frame = ParsedFrame {
            status: umaai::BaseStatus::default(),
            festa: FestaState {
                acts,
                ..FestaState::default()
            },
            training: std::collections::BTreeMap::new(),
            digest: 0,
            chara_effects: Vec::new(),
            story_id: None,
            proper_ground: Vec::new(),
            proper_distance: Vec::new(),
            skill_hints: None,
            last_action: None,
        };
        frame.status.turn = turn;
        frame.status.vital = 60;
        frame.status.max_vital = 100;
        frame.status.motivation = 3;
        frame.status.five_status = [400, 300, 350, 280, 320];
        frame.status.five_status_limit = [1800, 1600, 1600, 1500, 1500];
        frame.status.skill_pt = 200;
        frame
    }

    fn make_summary(
        actions: &[Action],
        chosen: usize,
        hand: usize,
        unbiased: Option<f64>,
    ) -> SearchSummary {
        let candidates = actions
            .iter()
            .enumerate()
            .map(|(i, _)| SearchCandidate {
                index: i,
                description: format!("a{i}"),
                score: 80_000.0 + i as f64 * 50.0,
                stdev: 1000.0,
                n: 64,
                five: [0.0; 5],
                pt: 0.0,
                official_score: 80_000.0 + i as f64 * 50.0,
                official_stdev: 1000.0,
                career_failed_rate: 0.0,
                paired_se: None,
                ce_delta_vs_hand: None,
                eliminated: false,
            })
            .collect();
        SearchSummary {
            candidates,
            chosen,
            hand_index: hand,
            chosen_unbiased_official_score: unbiased,
            baseline: 80_000.0,
            baseline_stdev: 1000.0,
            expected_score: 80_000.0,
            expected_rank: String::new(),
            display_baseline: None,
            darc: None,
            score_is_utility: false,
        }
    }

    #[test]
    fn exact_ledger_matches_race_friend_clinic_act_and_train() {
        let game = matsuri_core::testing::sample_game();
        let actions = vec![
            Action::Train(0),
            Action::Train(2),
            Action::ActTrain(1),
            Action::ActTrain(4),
            Action::Rest,
            Action::NormalOuting,
            Action::FriendOuting,
            Action::Clinic,
            Action::Race,
        ];
        let summary = make_summary(&actions, 0, 0, Some(80_005.0));

        // 1. Race
        let pre = base_frame(20);
        let pending =
            PendingDecision::from_decision(&game, &pre, DecisionSurface::Train, &actions, &summary);
        let mut next_race = base_frame(21);
        next_race.status.race_history.push(20);
        assert_eq!(
            pending.resolve_actual(&next_race),
            ActionMatch {
                index: 8,
                kind: ActionMatchKind::ExactLedger
            }
        );

        // 2. FriendOuting
        let mut next_friend = base_frame(21);
        next_friend.status.friend_outgoing_used = 1;
        next_friend.festa.acts[1].level = 4; // 友人出行也可能升演目等级，必须优先识别为友人出行
        assert_eq!(
            pending.resolve_actual(&next_friend),
            ActionMatch {
                index: 6,
                kind: ActionMatchKind::ExactLedger
            }
        );

        // 3. Clinic
        let mut pre_ill = base_frame(20);
        pre_ill.status.is_ill = true;
        let pending_ill = PendingDecision::from_decision(
            &game,
            &pre_ill,
            DecisionSurface::Train,
            &actions,
            &summary,
        );
        let mut next_cured = base_frame(21);
        next_cured.status.is_ill = false;
        assert_eq!(
            pending_ill.resolve_actual(&next_cured),
            ActionMatch {
                index: 7,
                kind: ActionMatchKind::ExactLedger
            }
        );

        // 4a. ActTrain via level up
        let mut next_act = base_frame(21);
        next_act.festa.acts[1].level = 4;
        next_act.festa.acts[1].gauge = 0;
        assert_eq!(
            pending.resolve_actual(&next_act),
            ActionMatch {
                index: 2,
                kind: ActionMatchKind::ExactLedger
            }
        );

        // 4b. ActTrain via Lv10 gauge reset (level stays 10, gauge 5 -> 0)
        let mut pre_lv10 = base_frame(50);
        pre_lv10.festa.acts[4].level = 10;
        pre_lv10.festa.acts[4].gauge = 5;
        let pending_lv10 = PendingDecision::from_decision(
            &game,
            &pre_lv10,
            DecisionSurface::Train,
            &actions,
            &summary,
        );
        let mut next_lv10 = pre_lv10.clone();
        next_lv10.status.turn = 51;
        next_lv10.festa.acts[4].gauge = 0;
        assert_eq!(
            pending_lv10.resolve_actual(&next_lv10),
            ActionMatch {
                index: 3,
                kind: ActionMatchKind::ExactLedger
            }
        );

        // 5. Normal Train via train_level_count
        let mut next_train = base_frame(21);
        next_train.status.train_level_count[2] = 1;
        assert_eq!(
            pending.resolve_actual(&next_train),
            ActionMatch {
                index: 1,
                kind: ActionMatchKind::ExactLedger
            }
        );
    }

    #[test]
    fn advice_matching_uses_post_constraint_game_slots_and_fused_base_ids() {
        let mut game = matsuri_core::testing::sample_game();
        // 模拟 T47 融合并经 401+801 硬约束换位后：局面槽序 [501, 101, 401, 301, 201]，
        // 与原始帧未换位前的 [201, 101, 301, 401, 501] 不同。
        game.set_advice(true, [501, 101, 401, 301, 201], [801, 601, 1001, 901, 701]);

        let mut pre = base_frame(47);
        let raw_pre = [(201, 701), (101, 601), (301, 0), (401, 0), (501, 0)];
        for (i, (base_id, fused_id)) in raw_pre.into_iter().enumerate() {
            if fused_id == 0 {
                pre.festa.acts[i].advice_id = base_id;
                pre.festa.acts[i].fusion_id = 0;
            } else {
                pre.festa.acts[i].advice_id = fused_id;
                pre.festa.acts[i].fusion_id = base_id;
            }
        }

        let actions = vec![
            Action::AssignAdvice(AdviceAssignment([0, 1, 2, 3, 4])),
            Action::AssignAdvice(AdviceAssignment([0, 2, 1, 4, 3])),
        ];
        let summary = make_summary(&actions, 0, 0, Some(80_010.0));
        let pending = PendingDecision::from_decision(
            &game,
            &pre,
            DecisionSurface::Auxiliary,
            &actions,
            &summary,
        );

        // 下一帧（T48）按 AI 推荐方案 0 落位：[801/501, 601/101, 1001/401, 901/301, 701/201]
        let mut next = base_frame(48);
        let landed = [(801, 501), (601, 101), (1001, 401), (901, 301), (701, 201)];
        for (i, (adv_id, fus_id)) in landed.into_iter().enumerate() {
            next.festa.acts[i].advice_id = adv_id;
            next.festa.acts[i].fusion_id = fus_id;
        }
        assert_eq!(
            pending.resolve_actual(&next),
            ActionMatch {
                index: 0,
                kind: ActionMatchKind::ExactLedger,
            }
        );
    }

    #[test]
    fn player_deviation_deducts_exact_regret_without_double_penalty() {
        use matsuri_core::luck::{DecisionInput, LuckTracker, P90Config};

        let game = matsuri_core::testing::sample_game();
        let pre = base_frame(25);
        // cand 0 (official 80_350), AI chosen = 1 (official 80_300),
        // 玩家手动偏离选 cand 2 (official 80_180，比 AI 推荐低 120), hand = 3 (official 80_000)
        let actions = vec![
            Action::Train(0),
            Action::Train(1),
            Action::Train(2),
            Action::Rest,
        ];
        let mut summary = make_summary(&actions, 1, 3, None);
        summary.candidates[0].official_score = 80_350.0;
        summary.candidates[1].official_score = 80_300.0; // AI chosen
        summary.candidates[2].official_score = 80_180.0; // 玩家偏离：比 AI 推荐低 120
        summary.candidates[3].official_score = 80_000.0; // hand

        let pending =
            PendingDecision::from_decision(&game, &pre, DecisionSurface::Train, &actions, &summary);
        let input_follow = pending
            .to_actual_choice_input(ActionMatch {
                index: 1,
                kind: ActionMatchKind::ExactLedger,
            })
            .expect("follow");
        let input_deviate = pending
            .to_actual_choice_input(ActionMatch {
                index: 2,
                kind: ActionMatchKind::ExactLedger,
            })
            .expect("deviate");

        let obs = DecisionInput {
            turn: 25,
            surface: DecisionSurface::Train,
            hand_official_score: 80_000.0,
            best_official_score: 80_350.0,
            rollout_stdev: 1000.0,
            career_failed_rate: 0.0,
            hard_quit_triggered: false,
        };
        let mut t_follow =
            LuckTracker::new(P90Config::default(), matsuri_core::MAX_TURN).expect("tracker");
        t_follow.observe_decision(obs).expect("obs");
        t_follow.record_actual(input_follow).expect("follow");
        let s_follow = t_follow.snapshot().expect("snap");

        let mut t_dev =
            LuckTracker::new(P90Config::default(), matsuri_core::MAX_TURN).expect("tracker");
        t_dev.observe_decision(obs).expect("obs");
        t_dev.record_actual(input_deviate).expect("dev");
        let s_dev = t_dev.snapshot().expect("snap");

        assert_eq!(s_follow.total_regret, 0.0);
        assert!((s_follow.total_skill - 300.0).abs() < 1e-9);
        assert!(
            (s_dev.total_regret - 120.0).abs() < 1e-9,
            "遗憾应精确等于相对 AI 推荐的 120 分偏离"
        );
        assert!(
            (s_follow.total_skill - s_dev.total_skill - 120.0).abs() < 1e-9,
            "total_skill 精确少 120，无二次扣减"
        );
    }
}
