//! 在线继承事件（T30 / T54）前序帧快照、差分提取与同回合幂等缓存
//!
//! 职责边界：
//! - 仅缓存上一回合（T29 / T53）末帧的轻量状态（五维、属性上限、`skillHints`、`is_post_action`），
//!   不克隆整棵 `MatsuriGame`；
//! - T30 / T54 `Route::Train` 首帧到达时提取五维/上限/技能池增量：
//!   - 若末帧仍为训练前帧，优先扣除由 `PendingDecision` 回推的模拟器预览五维增量；
//!   - 若扣除后任一轴为负，判定上回合训练失败，放弃扣减并回退未扣减原始差分（负分量夹取 0）；
//! - 评估结果按回合缓存（同局换局或读档回退 `turn < last_turn` 自动清空），同回合重复进出训练屏
//!   直接复用缓存，不重复跑 CRN rollout。

use std::collections::BTreeMap;

use matsuri_core::inherit_eval::evaluate_inherit;
use matsuri_core::skill_eval::CardSkillPool;
use matsuri_core::{
    InheritEvalConfig, InheritEvalReport, InheritObservedDelta, InheritSkillDelta, MatsuriGame,
    MatsuriSearchTrainer,
};
use umaai_core::rng;

use crate::frame::ParsedFrame;

/// 继承评估 CRN 独立决策面判别号（避开 `online.rs` 的 1=Train / 2=Event / 3=Advice）
const INHERIT_EVAL_SEED_SURFACE: u64 = 4;

/// 继承前（T29 / T53 末帧）轻量快照
#[derive(Debug, Clone)]
struct PreInheritSnapshot {
    turn: i32,
    five_status: [i32; 5],
    five_status_limit: [i32; 5],
    skill_hints: Option<BTreeMap<u32, i32>>,
    /// 是否为动作已结算后的帧（`AfterTrain` 或训练后 `event` 帧；`true` 时无需再扣训练预览）
    is_post_action: bool,
}

/// 在线会话持有的继承前快照与同局评估缓存
#[derive(Debug, Default)]
pub(crate) struct InheritTracker {
    pre_snapshot: Option<PreInheritSnapshot>,
    cached_reports: BTreeMap<i32, InheritEvalReport>,
    last_turn: Option<i32>,
}

impl InheritTracker {
    /// 清空快照与缓存（换局 `sync_epoch` 或同局读档回退时调用）
    pub(crate) fn reset(&mut self) {
        self.pre_snapshot = None;
        self.cached_reports.clear();
        self.last_turn = None;
    }

    /// 观测当前帧：读档回退时自动重置；命中 T29 / T53 时覆写为该回合最新末帧快照
    pub(crate) fn observe_frame(&mut self, frame: &ParsedFrame, is_post_action: bool) {
        let turn = frame.status.turn;
        if self.last_turn.is_some_and(|prev| turn < prev) {
            self.reset();
        }
        self.last_turn = Some(turn);
        if matches!(turn, 29 | 53) {
            self.pre_snapshot = Some(PreInheritSnapshot {
                turn,
                five_status: frame.status.five_status,
                five_status_limit: frame.status.five_status_limit,
                skill_hints: frame.skill_hints.clone(),
                is_post_action,
            });
        }
    }

    /// 提取 T30 / T54 继承实测增量（不含 PT）
    pub(crate) fn extract_delta(
        &self,
        post_frame: &ParsedFrame,
        pool: &CardSkillPool,
        fallback_base_cost: f64,
        predicted_prev_five: Option<[i32; 5]>,
    ) -> Option<InheritObservedDelta> {
        let turn = post_frame.status.turn;
        if !matches!(turn, 30 | 54) {
            return None;
        }
        let snap = self.pre_snapshot.as_ref()?;
        if snap.turn != turn - 1 {
            return None;
        }

        let mut raw_five = [0_i32; 5];
        for (i, slot) in raw_five.iter_mut().enumerate() {
            *slot = post_frame.status.five_status[i] - snap.five_status[i];
        }
        let five_status = if !snap.is_post_action
            && let Some(pred) = predicted_prev_five
        {
            let mut adjusted = [0_i32; 5];
            for (i, slot) in adjusted.iter_mut().enumerate() {
                *slot = raw_five[i] - pred[i];
            }
            // 扣除训练预览后任一轴为负 → 判定上回合训练失败，放弃扣减改用未扣减原始差分
            if adjusted.iter().any(|&d| d < 0) {
                raw_five.map(|d| d.max(0))
            } else {
                adjusted
            }
        } else {
            raw_five.map(|d| d.max(0))
        };

        let mut five_status_limit = [0_i32; 5];
        for (i, slot) in five_status_limit.iter_mut().enumerate() {
            *slot = (post_frame.status.five_status_limit[i] - snap.five_status_limit[i]).max(0);
        }

        let skill = match (&snap.skill_hints, &post_frame.skill_hints) {
            (Some(pre_map), Some(post_map)) => Some(diff_skill_hints(
                pre_map,
                post_map,
                pool,
                fallback_base_cost,
            )),
            _ => None,
        };

        Some(InheritObservedDelta {
            five_status,
            five_status_limit,
            skill,
        })
    }

    /// 获取缓存或即时执行 T30 / T54 继承评估（同回合幂等复用；失败时返回 `None` 不阻断决策）
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_eval(
        &mut self,
        trainer: &MatsuriSearchTrainer,
        post_game: &MatsuriGame,
        post_frame: &ParsedFrame,
        pool: &CardSkillPool,
        cfg: &InheritEvalConfig,
        fallback_base_cost: f64,
        predicted_prev_five: Option<[i32; 5]>,
        master: u64,
    ) -> Option<InheritEvalReport> {
        if !cfg.enabled {
            return None;
        }
        let turn = post_frame.status.turn;
        if !matches!(turn, 30 | 54) {
            return None;
        }
        if let Some(cached) = self.cached_reports.get(&turn) {
            return Some(cached.clone());
        }
        let delta =
            self.extract_delta(post_frame, pool, fallback_base_cost, predicted_prev_five)?;
        let root_seed = rng::decision_seed(master, turn as u64, INHERIT_EVAL_SEED_SURFACE, 0);
        let report = evaluate_inherit(trainer, post_game, &delta, cfg, root_seed).ok()?;
        self.cached_reports.insert(turn, report.clone());
        Some(report)
    }
}

/// 计算继承前后两份 `skillHints` 的技能池增量（拆分为已有升级与新增技能）
fn diff_skill_hints(
    pre_map: &BTreeMap<u32, i32>,
    post_map: &BTreeMap<u32, i32>,
    pool: &CardSkillPool,
    fallback_base_cost: f64,
) -> InheritSkillDelta {
    let pre_observed_n = pre_map.len() as f64;
    let mut pre_observed_base_cost_sum = 0.0_f64;
    let mut pre_observed_hints = 0.0_f64;
    for (&skill_id, &lv) in pre_map {
        pre_observed_base_cost_sum += pool.base_cost_or(skill_id, fallback_base_cost);
        pre_observed_hints += f64::from(lv.max(0));
    }

    let mut new_skill_count = 0_u32;
    let mut new_base_cost_sum = 0.0_f64;
    let mut existing_hints_delta = 0_i32;
    let mut new_hints_delta = 0_i32;
    for (&skill_id, &post_lv) in post_map {
        let post_lv = post_lv.max(0);
        match pre_map.get(&skill_id) {
            Some(&pre_lv) => {
                existing_hints_delta += (post_lv - pre_lv.max(0)).max(0);
            }
            None => {
                new_skill_count += 1;
                new_base_cost_sum += pool.base_cost_or(skill_id, fallback_base_cost);
                new_hints_delta += post_lv;
            }
        }
    }

    InheritSkillDelta {
        new_skill_count,
        new_base_cost_sum,
        existing_hints_delta,
        new_hints_delta,
        pre_observed_n,
        pre_observed_base_cost_sum,
        pre_observed_hints,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matsuri_core::game::festa::FestaState;
    use umasim::game::Game;

    fn mk_frame(
        turn: i32,
        five: [i32; 5],
        limit: [i32; 5],
        hints: Option<BTreeMap<u32, i32>>,
    ) -> ParsedFrame {
        let status = umaai::BaseStatus {
            turn,
            five_status: five,
            five_status_limit: limit,
            ..Default::default()
        };
        ParsedFrame {
            status,
            festa: FestaState::default(),
            training: BTreeMap::new(),
            digest: turn as u64,
            chara_effects: Vec::new(),
            story_id: None,
            proper_ground: Vec::new(),
            proper_distance: Vec::new(),
            skill_hints: hints,
            last_action: None,
        }
    }

    /// T29 command 扣减预览、失败负轴自动回退、末帧 AfterTrain 优先覆盖与技能差分
    #[test]
    fn extract_delta_handles_preview_subtraction_failure_fallback_and_post_action_override() {
        let pool = CardSkillPool::parse(
            r#"{
                "schemaVersion": 1,
                "skills": {
                    "1001": { "groupId": 100, "rarity": 1, "baseCost": 120, "gradeValue": 217 },
                    "1002": { "groupId": 101, "rarity": 2, "baseCost": 180, "gradeValue": 508 }
                }
            }"#,
        )
        .expect("合成技能池");

        let pre_hints = BTreeMap::from([(1001_u32, 2)]);
        let post_hints = BTreeMap::from([(1001_u32, 4), (1002_u32, 1), (9999_u32, 3)]);

        // 1. 常规：T29 command + 扣除训练预览 [40, 0, 10, 0, 0]
        let mut tracker = InheritTracker::default();
        let f29 = mk_frame(
            29,
            [500, 400, 450, 300, 400],
            [3200, 2500, 2400, 2200, 2400],
            Some(pre_hints.clone()),
        );
        tracker.observe_frame(&f29, false);
        let f30 = mk_frame(
            30,
            [580, 420, 490, 320, 430],
            [3295, 2500, 2400, 2200, 2400],
            Some(post_hints.clone()),
        );
        let delta = tracker
            .extract_delta(&f30, &pool, 165.0, Some([40, 0, 10, 0, 0]))
            .expect("应产出 T30 增量");
        assert_eq!(delta.five_status, [40, 20, 30, 20, 30]);
        assert_eq!(delta.five_status_limit, [95, 0, 0, 0, 0]);
        let skill = delta.skill.expect("应产出技能增量");
        assert_eq!(skill.new_skill_count, 2);
        assert!((skill.new_base_cost_sum - (180.0 + 165.0)).abs() < 1e-9);
        assert_eq!(skill.existing_hints_delta, 2);
        assert_eq!(skill.new_hints_delta, 4);

        // 2. 扣除预览出现负轴 → 判定训练失败，放弃扣减改用未扣减原始差分（负值夹 0）
        let f30_failed = mk_frame(
            30,
            [510, 420, 470, 320, 430],
            [3295, 2500, 2400, 2200, 2400],
            None,
        );
        let failed_delta = tracker
            .extract_delta(&f30_failed, &pool, 165.0, Some([60, 0, 10, 0, 0]))
            .expect("失败回退应产出增量");
        assert_eq!(failed_delta.five_status, [10, 20, 20, 20, 30]);
        assert!(
            failed_delta.skill.is_none(),
            "缺失 skillHints 时技能项为 None"
        );

        // 3. T29 末帧为 AfterTrain / event 帧时覆盖 command 帧，且不再重复扣减训练预览
        let f29_after = mk_frame(
            29,
            [540, 400, 460, 300, 400],
            [3200, 2500, 2400, 2200, 2400],
            Some(pre_hints),
        );
        tracker.observe_frame(&f29_after, true);
        let after_delta = tracker
            .extract_delta(&f30, &pool, 165.0, Some([40, 0, 10, 0, 0]))
            .expect("末帧为 post_action 时应直接差分");
        assert_eq!(after_delta.five_status, [40, 20, 30, 20, 30]);

        // 4. 读档回退（turn < last_turn）自动清空快照
        let f28_back = mk_frame(28, [480; 5], [3200, 2500, 2400, 2200, 2400], None);
        tracker.observe_frame(&f28_back, false);
        assert!(
            tracker.extract_delta(&f30, &pool, 165.0, None).is_none(),
            "读档回退后旧 T29 快照应被清空"
        );
    }

    /// `get_or_eval` 同回合幂等缓存、换局 `reset` 清空
    #[test]
    fn get_or_eval_caches_per_turn_and_resets_cleanly() {
        let mut cfg = matsuri_core::MatsuriConfig::default();
        cfg.search.search_n = 4;
        let trainer = MatsuriSearchTrainer::new(cfg, umasim::search::SearchConfig::default())
            .expect("搜索器");

        let mut game = matsuri_core::testing::sample_game();
        game.turn = 54;
        game.stage = matsuri_core::Stage::Train;
        game.set_advice(true, [501, 101, 401, 301, 201], [801, 601, 1001, 901, 701]);
        game.plan = matsuri_core::TurnPlan::default();
        game.base.distribution = vec![vec![0]; 5];
        game.uma_mut().five_status = [1200, 900, 1000, 700, 950];
        game.uma_mut().five_status_limit = [3295, 2500, 2400, 2200, 2400];
        game.set_rule_master(999);

        let pool = CardSkillPool::empty();
        let eval_cfg = InheritEvalConfig {
            noop_n: 4,
            ..InheritEvalConfig::default()
        };
        let mut tracker = InheritTracker::default();
        let f53 = mk_frame(
            53,
            [1160, 880, 960, 680, 920],
            [3200, 2500, 2400, 2200, 2400],
            None,
        );
        tracker.observe_frame(&f53, true);
        let f54 = mk_frame(
            54,
            [1200, 900, 1000, 700, 950],
            [3295, 2500, 2400, 2200, 2400],
            None,
        );
        let first = tracker
            .get_or_eval(&trainer, &game, &f54, &pool, &eval_cfg, 165.0, None, 42)
            .expect("首次 T54 应产出报告");
        // 同回合重进（即使换成不同 master）应直接命中缓存返回同一份报告
        let second = tracker
            .get_or_eval(&trainer, &game, &f54, &pool, &eval_cfg, 165.0, None, 9999)
            .expect("重复帧应命中缓存");
        assert_eq!(first, second);

        tracker.reset();
        assert!(
            tracker
                .get_or_eval(&trainer, &game, &f54, &pool, &eval_cfg, 165.0, None, 42)
                .is_none(),
            "reset 清空后缺前序快照不应产出报告"
        );
    }
}
