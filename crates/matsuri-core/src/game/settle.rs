//! 回合末结算：発表会 / 本番 / 合宿终了 / 教诲窗口 / 育成终了
//!
//! 结算顺序（`End` 阶段）：**剧本结算（発表会 / 本番 → 合宿 +1）→ 教诲分配 / 融合**，
//! 与 `mechanism.md` §5.2 / §6.1 一致；発表会 buff 由 `check_points` 派生（累计行），
//! 一次性奖励直接在 `End` 入账（技能灵感不建模，登记 TBD）。

use anyhow::{Result, anyhow};
use rand::Rng;
use rand::rngs::StdRng;
use umaai_core::Data;
use umaai_core::gamedata::ActionValue;
use umasim::game::base::BaseAction;
use umasim::game::{Game, PersonType, Trainer};

use super::MatsuriGame;
use crate::data::{CheckPointResult, Reward, RewardResult};
use crate::diag;

impl MatsuriGame {
    /// 回合末剧本结算（在合宿计数之后、求解器推进回合之前调用）
    pub(crate) fn settle_turn_end(&mut self) -> Result<()> {
        // 1) 発表会 / 本番（turn 23 / 47 / 67 的 End）
        if let Some(index) = self.plan.check_point {
            self.settle_check_point(index);
        }
        // 2) 合宿结束：全演目 Lv +1（turn 15 / 39 / 63）
        if self.plan.camp_level_up {
            let before = self.acts.level;
            for act in 0..5 {
                self.add_act_level(act, 1);
            }
            diag!(
                "【合宿】T{} 结束 全演目 Lv+1 {before:?}→{:?}",
                self.turn(),
                self.acts.level
            );
        }
        // 3) 自选比赛义务区间：在区间最后一回合的 End 判定
        self.settle_free_race_deadline()?;
        Ok(())
    }

    /// 自选比赛义务区间判定（**区间最后一回合的 End**）
    ///
    /// - 达标：入队「生涯比赛胜利」奖励事件（同目标赛：五维 / PT 吃比赛与剧本赛后加成）；
    /// - 未达标：置 `career_failed`，`next()` 终止育成（终局跳过奖励）。
    fn settle_free_race_deadline(&mut self) -> Result<()> {
        let turn = self.turn();
        let mut failed = false;
        let mut met = 0usize;
        for free in &self.base.uma.free_races {
            if free.end_turn as i32 != turn {
                continue;
            }
            let won = self.base.uma.count_free_race(free);
            if won >= free.count {
                met += 1;
            } else {
                failed = true;
                diag!(
                    "【自选比赛】T{} 义务区间未达标（需 {} 场，已 {} 场）→ 育成失败（终止）",
                    turn,
                    free.count,
                    won
                );
            }
        }
        if failed {
            self.career_failed = true;
            return Ok(());
        }
        if met == 0 {
            return Ok(());
        }
        let data = Data::get()?;
        let scale = self.race_scale();
        let pt_rate = self.race_pt_rate();
        for _ in 0..met {
            let mut event = data.system_event("race_career")?.clone();
            event.map_status(|x| (f64::from(x) * scale).floor() as i32);
            if (pt_rate - 1.0).abs() > f64::EPSILON {
                let value = &mut event.choices[0][0].value;
                value.status_pt[5] = (f64::from(value.status_pt[5]) * pt_rate).floor() as i32;
            }
            diag!(
                "【自选比赛】T{} 义务区间达标 → 生涯比赛胜利奖励（scale={scale:.2} pt×{pt_rate:.2}）",
                turn
            );
            self.base.unresolved_events.push(event);
        }
        Ok(())
    }

    /// 进场（発表会 / 本番）结算：判定结果 → 永久 buff（派生）→ 一次性奖励
    fn settle_check_point(&mut self, index: usize) {
        if index >= self.check_points.len()
            || self.check_points[index] != CheckPointResult::NotReached
        {
            return;
        }
        let result = self.judge_presentation(index);
        self.check_points[index] = result;
        if index == 2 {
            self.finals_done = true;
        }
        if let Some(schedule) = self.data.schedule.get(index) {
            let reached = self
                .acts
                .level
                .iter()
                .filter(|level| **level >= schedule.need_act_level)
                .count();
            diag!(
                "【発表会】T{} 第{}回 {} 达标 {reached}/{} 演目 Lv≥{}",
                self.turn(),
                index + 1,
                check_point_result_name(result),
                schedule.need_act_num,
                schedule.need_act_level
            );
        }
        let schedule = index as i32 + 1;
        let Some(reward_result) = reward_result(result) else {
            return;
        };
        if let Some(reward) = self
            .data
            .check_point_rewards
            .iter()
            .find(|reward| reward.schedule == Some(schedule) && reward.result == reward_result)
            .cloned()
        {
            self.apply_reward(&reward);
        }
    }

    /// 一次性奖励入账（属性 / SP / 体力 / 干劲 / 训练等级 / 理事长羁绊；
    /// 技能灵感与粉丝不建模，见 `stubs.md`）
    fn apply_reward(&mut self, reward: &Reward) {
        let mut value = ActionValue::default();
        for point in &mut value.status_pt[..5] {
            *point += reward.status;
        }
        value.status_pt[5] += reward.skill_pt;
        value.vital += reward.vital;
        value.motivation += reward.motivation;
        self.uma_mut().add_value(&value);
        if reward.training_level_up > 0 {
            for bonus in &mut self.train_level_bonus {
                *bonus += reward.training_level_up;
            }
        }
        if reward.president_friendship > 0
            && let Some(index) = self.person_index_of_type(PersonType::Yayoi)
        {
            self.base
                .add_friendship(&mut self.persons, index, reward.president_friendship);
        }
        // `act_member_add`：第 2 批神驹的登场条件本身即「Classic 進捗発表会大成功」
        // （建局时已按 `needs_great_success` 门禁），此处不需要再补人头（U27 口径）。
        let _ = reward.act_member_add;
        diag!(
            "【奖励】T{} 五维+{} SP+{} 体力+{} 干劲+{} 訓練Lv+{} 理事长羁绊+{}",
            self.turn(),
            reward.status,
            reward.skill_pt,
            reward.vital,
            reward.motivation,
            reward.training_level_up,
            reward.president_friendship
        );
    }

    /// 教诲窗口（`End` 阶段、剧本结算之后）：融合（配置预设）→ 分配（交给 Trainer）
    ///
    /// 窗口表 = turn 2 / 11 / 23 / 35 / 47 / 59；真机时机：
    /// - 仅 `0`（T2 首次授予）在训练前，由 `stage.rs::begin_tail` 处理；
    /// - `1/3/5`（T11 / T35 / T59 合宿前改派）与 `2/4`（T23 / T47 発表会后融合）均在 `End`。
    pub(crate) fn settle_advice_window<T: Trainer<Self>>(
        &mut self,
        trainer: &T,
        decision: &mut StdRng,
    ) -> Result<()> {
        let Some(window) = self.plan.advice_window else {
            return Ok(());
        };
        if window == 0 {
            return Ok(());
        }
        // 融合窗口（turn 23 / 47）先补融合，再让 Trainer 选 5 槽分配；改派窗口（11 / 35 / 59）只做分配
        // 开启 `[search].dynamic_fusion` 时把全部合法融合组合交给 Trainer 决策；默认保持静态预设路径不变
        if self.is_fusion_window(window) {
            if self.config.search.dynamic_fusion {
                let candidates = self.fusion_candidates(window);
                match candidates.len() {
                    0 => {}
                    1 => self.apply_fusion_plan(&candidates[0])?,
                    _ => {
                        let actions: Vec<super::Action> = candidates
                            .iter()
                            .copied()
                            .map(super::Action::ChooseFusion)
                            .collect();
                        let index = trainer.select_action(self, &actions, decision)?;
                        let Some(super::Action::ChooseFusion(plan)) = actions.get(index) else {
                            anyhow::bail!("教诲融合决策返回了下标 {index}，但候选不是融合方案");
                        };
                        diag!(
                            "【教诲】T{} 动态融合决策 方案 {}",
                            self.turn(),
                            plan.describe()
                        );
                        self.apply_fusion_plan(plan)?;
                    }
                }
            } else {
                let outcome = self.apply_window_fusion(window)?;
                for (preset, actual, target) in &outcome.substituted {
                    diag!(
                        "【教诲】T{} 融合对账：预设 {}→{} 已被实机抢先融合，改由 {} 承接",
                        self.turn(),
                        preset,
                        target,
                        actual
                    );
                }
            }
        }
        self.decide_advice_assignment(trainer, decision)
    }

    /// 育成终了奖励（`on_simulation_end`）：三场全大成功 → 大成功档，否则成功档
    pub(crate) fn apply_career_end_reward(&mut self) {
        let all_great = self
            .check_points
            .iter()
            .all(|result| *result == CheckPointResult::GreatSuccess);
        let result = if all_great {
            RewardResult::GreatSuccess
        } else {
            RewardResult::Success
        };
        diag!(
            "【终局】T{} 三场结果 {:?} → {}档奖励｜演目Lv {:?}（上限 {}）",
            self.turn(),
            self.check_points,
            match result {
                RewardResult::GreatSuccess => "大成功",
                RewardResult::Success => "成功",
            },
            self.acts.level,
            self.act_level_cap()
        );
        if let Some(reward) = self
            .data
            .career_end_rewards
            .iter()
            .find(|reward| reward.result == result)
            .cloned()
        {
            self.apply_reward(&reward);
        }
    }
}

/// 発表会结果名（诊断日志用）
fn check_point_result_name(result: CheckPointResult) -> &'static str {
    match result {
        CheckPointResult::NotReached => "未达成",
        CheckPointResult::Success => "成功",
        CheckPointResult::GreatSuccess => "大成功",
    }
}

/// 発表会结果 → 奖励档（未达成无奖励）
fn reward_result(result: CheckPointResult) -> Option<RewardResult> {
    match result {
        CheckPointResult::NotReached => None,
        CheckPointResult::Success => Some(RewardResult::Success),
        CheckPointResult::GreatSuccess => Some(RewardResult::GreatSuccess),
    }
}

/// 友人出行段标签（诊断用；只在日志打开时格式化）
struct FriendOutingLabel(usize);

impl std::fmt::Display for FriendOutingLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "友人出行第{}段", self.0)
    }
}

/// 比赛 PT 倍率备注（诊断用；只在日志打开时格式化）
struct PtNote(f64);

impl std::fmt::Display for PtNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if (self.0 - 1.0).abs() > f64::EPSILON {
            write!(f, " PT×{:.2}", self.0)
        } else {
            Ok(())
        }
    }
}

impl MatsuriGame {
    /// 诊断：演目槽入账行（`label` = 动作名；`before` = 入账前槽位；无入账不输出）
    ///
    /// 摘要文本由 `diag!` 惰性求值：日志关闭时只做一次槽位数组比较。
    fn diag_gauge_gain(&self, label: impl std::fmt::Display, before: &[i32; 5]) {
        if self.acts.gauge != *before {
            diag!(
                "【演目槽】T{} {label} 入槽 {}",
                self.turn(),
                crate::game::diag::gauge_changes(before, &self.acts.gauge)
            );
        }
    }

    /// 比赛结算：目标赛 / URA 决赛 / 自选比赛统一走 [`BaseGame::push_race_event`]
    ///
    /// 五维系 = [`MatsuriGame::race_scale`]（卡面赛后 × 铁心五维倍率 × 剧本赛后）；
    /// PT 另按 [`MatsuriGame::race_pt_rate`] 缩放。取整（floor）由引擎统一做一次。
    /// 演目槽：目标赛（含 URA 决赛）+4（按 4 次 +1 三则落点）；自选比赛（非目标）+1。
    pub(crate) fn do_race(&mut self) -> Result<()> {
        let before = self.key_state();
        let goal = self.plan.race;
        let scale = self.race_scale();
        let pt_rate = self.race_pt_rate();
        self.base.push_race_event(scale, pt_rate)?;
        let gain = if goal {
            self.data.rules.act_gauge_gain.target_race
        } else {
            self.data.rules.act_gauge_gain.other
        };
        let kind = if self.plan.ura_race {
            "URA决赛"
        } else if goal {
            "目标赛"
        } else {
            "自选比赛"
        };
        self.gain_lowest_act_gauge(gain);
        self.diag_gauge_gain(kind, &before.gauge);
        diag!(
            "【动作】T{} {kind} 加成×{scale:.2}{}｜变化 {}",
            self.turn(),
            PtNote(pt_rate),
            before.diff(&self.key_state())
        );
        Ok(())
    }

    /// 休息：普通 / 合宿版走基础库默认（`is_xiahesu` = 原夏合宿窗口 36–39 / 60–63）；演目槽 +1
    ///
    /// 合宿版休息额外解除【变胖】（剧本口径）。
    pub(crate) fn do_rest(&mut self, rng: &mut impl Rng) -> Result<()> {
        let before = self.key_state();
        BaseAction::do_sleep(&mut self.base, rng)?;
        if self.plan.camp_rest {
            self.uma_mut().flags.ill.remove(umaai_core::Ill::FAT);
        }
        self.gain_lowest_act_gauge(self.data.rules.act_gauge_gain.other);
        self.diag_gauge_gain(
            if self.plan.camp_rest {
                "合宿版休息"
            } else {
                "休息"
            },
            &before.gauge,
        );
        diag!(
            "【动作】T{} 休息（{}）｜变化 {}",
            self.turn(),
            if self.plan.camp_rest {
                "合宿版"
            } else {
                "普通"
            },
            before.diff(&self.key_state())
        );
        Ok(())
    }

    /// 普通出行：通用出行事件挂入待结算队列（`AfterTrain` 结算）；演目槽 +1
    pub(crate) fn do_normal_outing(&mut self, rng: &mut impl Rng) -> Result<()> {
        let before = self.key_state();
        BaseAction::do_normal_outing(&mut self.base, rng)?;
        self.gain_lowest_act_gauge(self.data.rules.act_gauge_gain.other);
        self.diag_gauge_gain("普通出行", &before.gauge);
        diag!(
            "【动作】T{} 普通出行｜变化 {}",
            self.turn(),
            before.diff(&self.key_state())
        );
        Ok(())
    }

    /// 治病：基础库默认（+20 体力、清空生病位与不擅长训练）
    pub(crate) fn do_clinic(&mut self, rng: &mut impl Rng) -> Result<()> {
        let before = self.key_state();
        BaseAction::do_clinic(&mut self.base, rng)?;
        diag!(
            "【动作】T{} 治病｜变化 {}",
            self.turn(),
            before.diff(&self.key_state())
        );
        Ok(())
    }

    /// 友人（吾妻）出行：推进 5 段进度 + 按 `outing` 资产给最低演目 Lv+1 + 本段真实卡面事件入队
    ///
    /// 段事件 = `events.friend_events["1".."5"]`（吾妻 `809052011–015`）；数值为 memo 基础值，
    /// 结算时由引擎叠卡面「事件效果 / 回复量」加成。
    pub(crate) fn do_friend_outing(&mut self, _rng: &mut impl Rng) -> Result<()> {
        let before = self.key_state();
        if !self.base.can_friend_outing() {
            return Err(anyhow!("当前不能友人出行（未解锁 / 终盘 / 5 段已用完）"));
        }
        let step = self
            .base
            .friend
            .out_used
            .iter()
            .position(|used| !used)
            .ok_or_else(|| anyhow!("友人出行 5 段已全部用完"))?;
        let card_id = self
            .base
            .friend
            .card_id
            .ok_or_else(|| anyhow!("未带友人卡，不能友人出行"))?;
        let add_level = self
            .outing_add_level(card_id, step)
            .ok_or_else(|| anyhow!("出行资产缺行：card_id={card_id}, story_step={}", step + 1))?;
        // 先完成全部校验，再写状态：缺行时不留下「已用一段 / 已加 Lv」的半态
        let key = (step + 1).to_string();
        let event = Data::get()?
            .events
            .friend_events
            .get(&key)
            .cloned()
            .ok_or_else(|| anyhow!("友人出行段事件缺行: friend_events[{key}]"))?;
        self.base.friend.out_used[step] = true;
        self.add_lowest_act_level(add_level);
        self.gain_lowest_act_gauge(self.data.rules.act_gauge_gain.other);
        self.diag_gauge_gain(FriendOutingLabel(step + 1), &before.gauge);
        diag!(
            "【动作】T{} 友人出行 第{}段 演出目Lv+{} 事件#{}（已用 {}/5 段）",
            self.turn(),
            step + 1,
            add_level,
            event.id,
            self.base
                .friend
                .out_used
                .iter()
                .filter(|used| **used)
                .count()
        );
        diag!(
            "【动作】T{} 友人出行｜变化 {}",
            self.turn(),
            before.diff(&self.key_state())
        );
        self.unresolved_events.push(event);
        Ok(())
    }

    /// 当前友人出行段的最低演目 Lv 增加量（无友人 / 5 段用完 / 资产缺行 → `None`）
    pub(crate) fn friend_outing_add_level(&self) -> Option<i32> {
        let step = self.base.friend.out_used.iter().position(|used| !used)?;
        let card_id = self.base.friend.card_id?;
        self.outing_add_level(card_id, step)
    }

    /// 指定友人卡与段位的最低演目 Lv 增加量（`outing` 资产查表）
    fn outing_add_level(&self, card_id: u32, step: usize) -> Option<i32> {
        self.data
            .outing
            .iter()
            .find(|row| row.card_id == card_id && row.story_step == step as i32 + 1)
            .map(|row| row.add_level)
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use umasim::game::{Game, Person, PersonType, Trainer};

    use super::*;

    /// 保持现状的训练员（教诲分配返回 0 = 恒等排列）
    struct KeepTrainer;

    impl Trainer<MatsuriGame> for KeepTrainer {
        fn select_action(
            &self,
            _game: &MatsuriGame,
            _actions: &[crate::game::Action],
            _rng: &mut StdRng,
        ) -> Result<usize> {
            Ok(0)
        }

        fn select_choice(
            &self,
            _game: &MatsuriGame,
            _choices: &[Vec<umaai_core::gamedata::EventChoice>],
            _rng: &mut StdRng,
        ) -> Result<usize> {
            Ok(0)
        }
    }

    #[test]
    fn first_check_point_great_success_applies_reward() {
        let mut game = crate::testing::sample_game();
        game.acts.level = [3; 5];
        game.plan.check_point = Some(0);
        game.turn = 23;
        let before = game.uma().clone();
        game.settle_turn_end().expect("结算失败");
        assert_eq!(game.check_points[0], CheckPointResult::GreatSuccess);
        for (axis, (now, old)) in game
            .uma()
            .five_status
            .iter()
            .zip(&before.five_status)
            .enumerate()
        {
            assert_eq!(now - old, 5, "第 1 回大成功：五维各 +5（axis {axis}）");
        }
        assert_eq!(game.uma().skill_pt - before.skill_pt, 200, "SP +200");
        assert_eq!(game.train_level_bonus, [1; 5], "全部普通训练 Lv+1");
        let yayoi = game
            .persons()
            .iter()
            .position(|person| person.person_type() == PersonType::Yayoi)
            .expect("理事长人头");
        assert_eq!(game.persons()[yayoi].friendship(), 15, "理事长羁绊 +15");
        let bonus = game.presentation_bonus();
        assert_eq!(
            (bonus.friendship, bonus.deyilv, bonus.hint_rate),
            (5, 40, 50),
            "永久 buff 换到第 1 回大成功行"
        );
    }

    #[test]
    fn check_point_success_when_one_act_short() {
        let mut game = crate::testing::sample_game();
        game.acts.level = [3, 3, 3, 3, 2];
        game.plan.check_point = Some(0);
        let before = game.uma().clone();
        game.settle_turn_end().expect("结算失败");
        assert_eq!(game.check_points[0], CheckPointResult::Success);
        assert_eq!(
            game.uma().five_status[0] - before.five_status[0],
            3,
            "成功档五维各 +3"
        );
        assert_eq!(game.uma().skill_pt - before.skill_pt, 100, "成功档 SP +100");
        assert_eq!(game.train_level_bonus, [0; 5], "成功档不提升训练 Lv");
    }

    #[test]
    fn finals_sets_finals_done_and_reward() {
        let mut game = crate::testing::sample_game();
        game.acts.level = [6; 5];
        game.plan.check_point = Some(2);
        game.turn = 67;
        game.uma_mut().vital = 50;
        let before = game.uma().clone();
        game.settle_turn_end().expect("结算失败");
        assert_eq!(game.check_points[2], CheckPointResult::GreatSuccess);
        assert!(game.finals_done, "本番结算后置本番演出标记");
        assert_eq!(game.uma().five_status[0] - before.five_status[0], 15);
        assert_eq!(game.uma().skill_pt - before.skill_pt, 400);
        assert_eq!(game.uma().vital - before.vital, 30, "本番大成功体力 +30");
        assert_eq!(game.uma().motivation, before.motivation + 1);
        let bonus = game.presentation_bonus();
        assert_eq!(bonus.race_bonus, 100, "本番大成功比赛加成 +100%");
    }

    #[test]
    fn camp_level_up_raises_all_acts() {
        let mut game = crate::testing::sample_game();
        game.acts.level = [1, 2, 3, 4, 5];
        game.plan.camp_level_up = true;
        game.settle_turn_end().expect("结算失败");
        assert_eq!(game.acts.level, [2, 3, 4, 5, 6], "合宿结束全演目 Lv+1");
    }

    /// turn 2 的首次授予在 Begin 阶段完成，End 的窗口 0 不再授予（保持训练员 = 不重排）
    #[test]
    fn advice_window_zero_does_not_acquire_at_end() {
        let mut game = crate::testing::sample_game();
        game.plan.advice_window = Some(0);
        let mut decision = StdRng::seed_from_u64(3);
        game.settle_advice_window(&KeepTrainer, &mut decision)
            .expect("结算失败");
        assert!(!game.advice.acquired, "T2 首次授予在 Begin，End 不再授予");
    }

    #[test]
    fn advice_fusion_after_begin_acquire() {
        let mut game = crate::testing::sample_game();
        // T2 Begin 已完成首次授予（此处直接构造授予后的局面）
        game.acquire_advice();
        assert!(game.advice.acquired);
        assert_eq!(game.advice.slots, [101, 201, 301, 401, 501]);
        assert_eq!(game.advice.fused, [0; 5]);

        let mut decision = StdRng::seed_from_u64(3);
        game.plan.advice_window = Some(2);
        game.settle_advice_window(&KeepTrainer, &mut decision)
            .expect("结算失败");
        assert_eq!(game.advice.fused[0], 601, "第 2 年融合 101 → 601");
        assert_eq!(game.advice.fused[1], 701, "第 2 年融合 201 → 701");

        game.plan.advice_window = Some(4);
        game.settle_advice_window(&KeepTrainer, &mut decision)
            .expect("结算失败");
        assert!(
            game.advice.fused.iter().all(|fused| *fused != 0),
            "第 3 年全部融合"
        );
        let counts: Vec<usize> = (0..5)
            .map(|act| {
                game.persons
                    .iter()
                    .filter(|person| person.act == Some(act))
                    .count()
            })
            .collect();
        let target = (0..5)
            .max_by_key(|act| (counts[*act], usize::MAX - *act))
            .expect("5 演目");
        let slot = (0..5)
            .find(|act| game.advice.fused[*act] == 801)
            .expect("801 已融合");
        assert_eq!(
            slot, target,
            "401+801 硬约束到担当数最多的演目（{counts:?}）"
        );
    }

    #[test]
    fn career_end_rewards_by_presentation_results() {
        let mut game = crate::testing::sample_game();
        game.check_points = [CheckPointResult::GreatSuccess; 3];
        let before = game.uma().clone();
        game.apply_career_end_reward();
        for (now, old) in game.uma().five_status.iter().zip(&before.five_status) {
            assert_eq!(now - old, 30);
        }
        assert_eq!(game.uma().skill_pt - before.skill_pt, 350);

        let mut game = crate::testing::sample_game();
        game.check_points = [
            CheckPointResult::GreatSuccess,
            CheckPointResult::Success,
            CheckPointResult::Success,
        ];
        let before = game.uma().clone();
        game.apply_career_end_reward();
        assert_eq!(
            game.uma().five_status[0] - before.five_status[0],
            15,
            "非全大成功 → 成功档"
        );
        assert_eq!(game.uma().skill_pt - before.skill_pt, 150);
    }
}
