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
        let report = trainer
            .evaluate_inherit(post_game, &delta, cfg, root_seed)
            .ok()?;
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
