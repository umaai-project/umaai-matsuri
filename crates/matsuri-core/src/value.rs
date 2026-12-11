//! 手写训练员估值层：局面 / 动作 / 事件 / 教诲分配 → 统一评分单位
//!
//! 目标口径：官方评分（`umaai_core::score::status_point` 单项属性公式 + PT × `pt_score_rate`），
//! PT 再乘训练员配置的 `pt_favor_rate`（`1.0` = 官方评分，引擎既有定档 `2.0`）。
//! 五维公式以原始属性为输入、没有属性上限；`data/constants.json` 已删除
//! `five_status_final_score` 表（该表在引擎侧仅为旧数据兼容保留）。
//! 全部估值都是**评分点**，训练员只比较同一量纲的分数，不加第二个评分轴。
//!
//! 纪律：只读局面（`preview_*` 不耗随机流、不写局面）；纯函数式打分，供手写训练员与
//! 手动面板复用。后续扫参只改 `[trainer]` 配置段，不改这里的公式骨架。

use std::cell::OnceCell;
use std::sync::OnceLock;

use anyhow::Result;
use umaai_core::gamedata::{ActionValue, EventChoice, EventData, ExtraStatus, GameConstants};
use umaai_core::{Data, Ill, UmaFlags};
use umasim::game::{Game, UmaFlagsExt};

use crate::advice_head::{
    ADVICE_FEAT_DIM, AdviceActInputs, AdviceHead, AdviceSlotInputs, extract_act_features,
    extract_effect_features, extract_slot_features,
};
use crate::deck_config::{AdviceWeights, TrainerConfig, ValueWeights};
use crate::game::advice::{AdviceAssignment, AdviceSlotEffect};
use crate::game::event::{EXTRA_TRAIN_EVENT_ID, KENSAN_EVENT_ID};
use crate::game::{Action, MatsuriGame, PersonOrigin};

/// 训练失败的机会成本（评分点；含失败后事件损失）
const FAIL_PENALTY_TRAIN: f64 = 120.0;
/// 演目稽古失败的机会成本（排练失败完全无效，损失更大）
const FAIL_PENALTY_KEIKO: f64 = 150.0;
/// 一次闪彩（友情训练）的额外价值
const SHINING_BONUS: f64 = 15.0;
/// 兑现「追加稽古」掷中的额外价值
const KENSAN_TRIGGER_BONUS: f64 = 200.0;
/// 多亮起囤积的惩罚（亮起会锁人、降低其他位置期望人头）
const LIT_HOARD_PENALTY: f64 = 60.0;
/// 友人外出「尽早用完」策略的加分
const FRIEND_OUTING_EARLY_BONUS: f64 = 120.0;
/// 治病的保底价值（生病 / 不擅长时）
const CLINIC_VALUE: f64 = 400.0;
/// 非变胖病位的惩罚
const OTHER_ILL_PENALTY: f64 = 40.0;
/// 「解一个 debuff」在非变胖目标上的价值（追加稽古上档）
const DEBUFF_CLEAR_VALUE: f64 = 60.0;
/// 单次比赛的保底价值（强制比赛回合只有比赛一个候选）
const FORCED_RACE_BASE: f64 = 500.0;
/// 满体力闲逛惩罚（vital ≥ 70 时休息 / 普通出行扣分；GA 验证行为修正）
const HIGH_VITAL_IDLE_PENALTY: f64 = 200.0;
/// 满体力阈值
const HIGH_VITAL_THRESHOLD: i32 = 70;
/// 友人出行满体惩罚的动态溢出门槛下限 / 上限
const FRIEND_OUTING_IDLE_MIN: i32 = 50;
const FRIEND_OUTING_IDLE_MAX: i32 = 70;
/// 友人出行满体惩罚检查点豁免视界（与 D-ARC 一致：未来 6 回合内未达标检查点豁免惩罚）
const FRIEND_OUTING_CHECKPOINT_HORIZON: i32 = 6;
/// 演目 Lv 上限（有 SSR 吾妻时可到 10）
const ACT_LEVEL_CAP: i32 = 10;
/// 第三年合宿结束后的稽古兑现窗口末回合（本番后空窗期结束、URA 前）
const ENDGAME_LAST_TURN: i32 = 71;

/// 五维评分公式查表上限（覆盖全部常规属性 0..=4095；超出回退原公式）
const STATUS_LUT_LEN: usize = 4096;

#[inline]
fn fast_status_point(value: i32) -> i32 {
    static LUT: OnceLock<Box<[i32; STATUS_LUT_LEN]>> = OnceLock::new();
    if value <= 0 {
        return 0;
    }
    let idx = value as usize;
    if idx < STATUS_LUT_LEN {
        let lut = LUT.get_or_init(|| {
            let mut arr = Box::new([0i32; STATUS_LUT_LEN]);
            for (i, slot) in arr.iter_mut().enumerate() {
                *slot = umaai_core::score::status_point(i as i32);
            }
            arr
        });
        lut[idx]
    } else {
        umaai_core::score::status_point(value)
    }
}

#[inline]
fn vital_curve_raw(vital: i32) -> f64 {
    let value = f64::from(vital.max(0));
    if value <= 50.0 {
        2.5 * value
    } else if value <= 70.0 {
        125.0 + 1.5 * (value - 50.0)
    } else {
        155.0 + (value - 70.0)
    }
}

fn normal_outing_events() -> &'static [&'static EventData] {
    static EVENTS: OnceLock<Vec<&'static EventData>> = OnceLock::new();
    EVENTS.get_or_init(|| {
        let Ok(data) = Data::get() else {
            return Vec::new();
        };
        data.events
            .system_events
            .iter()
            .filter(|(key, _)| key.starts_with("normal_outing"))
            .map(|(_, ev)| ev)
            .collect()
    })
}

/// 普通出行预期体力变化（静态事件表缓存，零运行期遍历）
fn normal_outing_expected_vital() -> f64 {
    static VITAL: OnceLock<f64> = OnceLock::new();
    *VITAL.get_or_init(|| {
        let events = normal_outing_events();
        if events.is_empty() {
            return 10.0;
        }
        let mut sum = 0.0;
        let mut count = 0usize;
        for event in events {
            if let Some(group) = event.choices.first() {
                let total_prob: f64 = group
                    .iter()
                    .map(|row| f64::from(row.prob.max(0)))
                    .sum::<f64>();
                if total_prob > 0.0 {
                    let ev: f64 = group
                        .iter()
                        .map(|row| f64::from(row.value.vital) * f64::from(row.prob.max(0)))
                        .sum::<f64>()
                        / total_prob;
                    sum += ev;
                    count += 1;
                }
            }
        }
        if count > 0 { sum / count as f64 } else { 10.0 }
    })
}

/// 教诲分配估算专用上下文（仅在教诲窗口首次调用 `build_advice_cache` 时惰性构造）
struct AdviceCtx {
    horizon: f64,
    train_turns: f64,
    keiko_turns: f64,
    camp_turns: f64,
    persons: [f64; 5],
    cards: [f64; 5],
    avg_friend: [f64; 5],
    share: [f64; 5],
    headroom: [f64; 5],
}

/// 估算上下文（构造时仅算普通回合必需不变量，教诲统计惰性延迟到教诲窗口）
struct Context {
    /// 距 Senior 合宿（第三次合宿窗口起点）还有多少回合
    senior_camp_left: f64,
    /// 下一次発表会 / 本番
    checkpoint: Option<CheckpointCtx>,
    /// 预合并的五维权重乘子（普通：`status_weights * dyn_status`）
    status_mult_normal: [f64; 5],
    /// 预合并的五维权重乘子（训练：`status_weights * dyn_status * overflow_factor`）
    status_mult_train: [f64; 5],
    #[cfg(test)]
    overflow_factor: [f64; 5],
    /// 体力影子价格乘子（`vital_decay`；1 = 关闭）
    vital_scale: f64,
    /// 近顶轴标记（按**生效上限**判定；`overflow.margin`）
    near_cap: [bool; 5],
    /// 第三年合宿结束～T71 的普通回合窗口
    endgame: bool,
    /// 满槽数超过剩余普通回合的比例（0–1）
    endgame_pressure: f64,
    /// 当前五维的基线评分（预计算，每次状态增量少查 1 次表）
    base_status_score: [f64; 5],
    /// 当前体力的曲线基线值（预计算）
    vital_base: f64,
    /// 当前亮起状态与数量（预计算）
    lit: [bool; 5],
    lit_count: usize,
    gauge_max: i32,
    /// 各演目 +1 Lv 的预计算价值
    level_values: [f64; 5],
    /// 本回合研鑽（701）所在演目（仅 `kensan_pending` 时非 None）
    kensan_act: Option<usize>,
}

/// 下一次発表会 / 本番的达标压力
struct CheckpointCtx {
    /// 需要的演目 Lv
    required: i32,
    /// 距该回合还剩多少回合
    turns_left: f64,
}

/// 教诲分配缓存
///
/// 120 个候选只由 5 个槽下标×5 个演目组合而成：槽位价值与候选无关，801 目标演目也与
/// 候选无关。首次分配打分时算一次，之后查表，结果与逐候选重算逐位一致。
struct AdviceCache {
    /// 槽位价值：[act][source]
    slot: [[f64; 5]; 5],
    /// 801 硬约束的目标演目（无 801 时为 None）
    target_801: Option<usize>,
    /// 落位先验命中表：[act][source]（先验只依赖槽内容 × 演目，候选侧只查表计数）
    route_hit: [[bool; 5]; 5],
}

/// 估值模型（借用局面；构造一次、给一批候选打分）
pub(crate) struct Model<'a> {
    game: &'a MatsuriGame,
    consts: &'static GameConstants,
    cfg: &'a TrainerConfig,
    /// 每点 PT 的评分（含 `pt_favor_rate`）
    pt_value: f64,
    weights: &'a ValueWeights,
    advice: &'a AdviceWeights,
    /// 可选教诲宏观排序头（`Some` 时替代手写 `slot_value` 填充 5×5 槽位价值矩阵）
    advice_head: Option<&'a AdviceHead>,
    /// 强制忽略静态 `route` 先验（动态转成对称 rollout 评估与诊断用）
    ignore_route_prior: bool,
    ctx: Context,
    /// 教诲分配查表缓存（首次分配打分时惰性建立）
    advice_cache: OnceCell<AdviceCache>,
}

impl<'a> Model<'a> {
    /// 构造模型（预计算局面上下文；跳过仅教诲窗口用到的统计，需要静态数据已初始化）
    pub(crate) fn new(game: &'a MatsuriGame, cfg: &'a TrainerConfig) -> Result<Self> {
        let consts = &Data::get()?.consts;
        let turn = game.turn();
        let senior_camp_left = game
            .data
            .camp
            .windows
            .get(2)
            .map_or(0.0, |w| f64::from((w.start - turn).max(0)));

        let checkpoint = game
            .data
            .schedule
            .iter()
            .find(|schedule| schedule.turn >= turn)
            .map(|schedule| CheckpointCtx {
                required: schedule.need_act_level,
                turns_left: f64::from((schedule.turn - turn).max(0)),
            });

        // ---- 动态权重（全部默认 0 → 乘子恒为 1，逐位退化成静态打分）----
        let dynamic = &cfg.dynamic;
        let max_turn = f64::from(game.max_turn().max(1));
        let phase = (f64::from(turn) / max_turn).clamp(0.0, 1.0);

        // ① 五维追赶：剩余空间占比高于均值的轴加权（速先满 → 把回合让给根 / 智）
        let dyn_status = if dynamic.status_catchup > 0.0 {
            let uma = game.uma();
            let head: [f64; 5] = std::array::from_fn(|axis| {
                let limit = uma.five_status_limit[axis].max(1);
                let value = uma.five_status[axis].clamp(0, limit);
                f64::from(limit - value) / f64::from(limit)
            });
            let mean = head.iter().sum::<f64>() / 5.0;
            std::array::from_fn(|axis| {
                (1.0 + dynamic.status_catchup * 2.0 * (head[axis] - mean)).max(0.0)
            })
        } else {
            [1.0; 5]
        };

        // ② 演目 Lv 追赶：落后于全队均值的演目升级更值钱（治 10/10/10/8/8 长尾）
        let level = game.acts.level;
        let dyn_act = if dynamic.act_catchup > 0.0 {
            let mean = level.iter().map(|value| f64::from(*value)).sum::<f64>() / 5.0;
            std::array::from_fn(|act| {
                let gap = (mean - f64::from(level[act])).max(0.0);
                (1.0 + dynamic.act_catchup * gap).clamp(0.0, 4.0)
            })
        } else {
            [1.0; 5]
        };

        // ③ 体力影子价格随回合衰减：末期每点体力换不到几次训练，不值钱了
        let vital_scale = 1.0 - dynamic.vital_decay * phase;

        // ④ 稽古节奏：与「达标线」比短板 Lv。落后 → 加速升级；领先 → 压低升级价值，
        //    让休息 / 出行有机会赢，即「卡回合」把回合留给更好的机会。
        //    达标线口径：Lv1 起，Senior 合宿前推到 `act_level_target`，收尾推到 Lv 上限。
        let tempo_scale = if dynamic.keiko_tempo > 0.0 {
            let target = f64::from(cfg.act_level_target.clamp(1, ACT_LEVEL_CAP));
            let cap = f64::from(ACT_LEVEL_CAP);
            let camp_turn = f64::from(game.data.camp.windows.get(2).map_or(60, |w| w.start));
            let now = f64::from(turn);
            let line = if now <= camp_turn {
                1.0 + (target - 1.0) * (now / camp_turn.max(1.0))
            } else {
                let end = target.max(cap);
                target + (end - target) * (now - camp_turn) / (max_turn - camp_turn).max(1.0)
            };
            let lead = f64::from(level.iter().min().copied().unwrap_or(1)) - line;
            (1.0 - dynamic.keiko_tempo * lead / 3.0).clamp(0.25, 4.0)
        } else {
            1.0
        };

        // ⑤ 溢出：按**生效上限**标记近顶轴，只放大非近顶轴；主属性近顶时另外保留
        //    副属性 / PT 的价值（见 `train_value` 的 `keep`）。
        let overflow = &cfg.overflow;
        let mut near_cap = [false; 5];
        let mut near_count = 0usize;
        if overflow.margin > 0.0 || overflow.tilt > 0.0 || overflow.keep > 0.0 {
            for (axis, near) in near_cap.iter_mut().enumerate() {
                let limit = game.uma().five_status_limit[axis].max(1);
                let value = game.uma().five_status[axis].clamp(0, limit);
                let ratio = f64::from(limit - value) / f64::from(limit);
                *near = ratio <= overflow.margin;
                if *near {
                    near_count += 1;
                }
            }
        }
        let overflow_factor: [f64; 5] = std::array::from_fn(|axis| {
            if near_count > 0 && !near_cap[axis] {
                1.0 + overflow.tilt * near_count as f64 / 5.0
            } else {
                1.0
            }
        });

        // ⑥ 第三年合宿结束～T71：只在普通回合统计「满槽数 vs 剩余普通回合」。
        //    URA（72–77）全稽古、每回合都能选一个，不进入本窗口。
        let camp_end = game
            .data
            .camp
            .windows
            .get(2)
            .map_or(63, |window| window.end);
        let endgame = turn > camp_end
            && turn <= ENDGAME_LAST_TURN
            && !game.plan.camp_zone
            && !game.plan.ura_period
            && !game.plan.race
            && !game.forced_rest;
        let endgame_pressure = if endgame {
            let pending = game.lit_acts().iter().filter(|lit| **lit).count();
            let normal_turns = (turn..=ENDGAME_LAST_TURN)
                .filter(|t| !game.uma().is_race_turn(*t))
                .count();
            if pending > normal_turns {
                (pending - normal_turns) as f64 / pending as f64
            } else {
                0.0
            }
        } else {
            0.0
        };

        let uma = game.uma();
        let base_status_score = std::array::from_fn(|axis| {
            let v = uma.five_status[axis]
                .min(uma.five_status_limit[axis])
                .max(0);
            f64::from(fast_status_point(v))
        });
        let max_vital = uma.max_vital.max(1);
        let clamped_vital = uma.vital.clamp(0, max_vital);
        let vital_base = vital_curve_raw(clamped_vital) * cfg.weights.vital * vital_scale;
        let gauge_max = game.act_gauge_max();
        let lit = game.lit_acts();
        let lit_count = lit.iter().filter(|flag| **flag).count();
        let level_values = std::array::from_fn(|act| {
            let mut value = cfg.weights.act_level;
            if let Some(cp) = &checkpoint
                && game.acts.level[act] < cp.required
            {
                let margin = f64::from(cfg.checkpoint_margin).max(1.0);
                let urgency = ((margin * 2.0 - cp.turns_left).max(0.0) / (margin * 2.0)).min(1.0);
                value += cfg.weights.checkpoint * (0.5 + urgency);
            }
            if cfg.act_level_target > 0
                && game.has_card_in_act[act]
                && senior_camp_left > 0.0
                && game.acts.level[act] < cfg.act_level_target
            {
                let urgency = ((30.0 - senior_camp_left).max(0.0) / 30.0).min(1.0);
                value += cfg.weights.act_level * (0.5 + urgency);
            }
            value * dyn_act[act] * tempo_scale
        });
        let status_mult_normal =
            std::array::from_fn(|axis| cfg.status_weights[axis] * dyn_status[axis]);
        let status_mult_train = std::array::from_fn(|axis| {
            cfg.status_weights[axis] * dyn_status[axis] * overflow_factor[axis]
        });
        let kensan_act = if game.kensan_pending {
            game.kensan_act()
        } else {
            None
        };

        Ok(Self {
            game,
            consts,
            cfg,
            pt_value: f64::from(consts.pt_score_rate)
                * cfg.pt_favor_rate
                * f64::from(uma.flags.pt_score_rate_factor()),
            weights: &cfg.weights,
            advice: &cfg.advice,
            advice_head: None,
            ignore_route_prior: false,
            advice_cache: OnceCell::new(),
            ctx: Context {
                senior_camp_left,
                checkpoint,
                status_mult_normal,
                status_mult_train,
                #[cfg(test)]
                overflow_factor,
                vital_scale,
                near_cap,
                endgame,
                endgame_pressure,
                base_status_score,
                vital_base,
                lit,
                lit_count,
                gauge_max,
                level_values,
                kensan_act,
            },
        })
    }

    /// 轻量构造（仅事件选项估值用：跳过人头 / 合宿 / 演目节奏等无关预计算）
    pub(crate) fn new_for_event(game: &'a MatsuriGame, cfg: &'a TrainerConfig) -> Result<Self> {
        let consts = &Data::get()?.consts;
        let turn = game.turn();
        let dynamic = &cfg.dynamic;
        let max_turn = f64::from(game.max_turn().max(1));
        let phase = (f64::from(turn) / max_turn).clamp(0.0, 1.0);
        let uma = game.uma();
        let dyn_status = if dynamic.status_catchup > 0.0 {
            let head: [f64; 5] = std::array::from_fn(|axis| {
                let limit = uma.five_status_limit[axis].max(1);
                let value = uma.five_status[axis].clamp(0, limit);
                f64::from(limit - value) / f64::from(limit)
            });
            let mean = head.iter().sum::<f64>() / 5.0;
            std::array::from_fn(|axis| {
                (1.0 + dynamic.status_catchup * 2.0 * (head[axis] - mean)).max(0.0)
            })
        } else {
            [1.0; 5]
        };
        let status_mult_normal =
            std::array::from_fn(|axis| cfg.status_weights[axis] * dyn_status[axis]);
        let vital_scale = 1.0 - dynamic.vital_decay * phase;
        let base_status_score = std::array::from_fn(|axis| {
            let v = uma.five_status[axis]
                .min(uma.five_status_limit[axis])
                .max(0);
            f64::from(fast_status_point(v))
        });
        let max_vital = uma.max_vital.max(1);
        let clamped_vital = uma.vital.clamp(0, max_vital);
        let vital_base = vital_curve_raw(clamped_vital) * cfg.weights.vital * vital_scale;
        Ok(Self {
            game,
            consts,
            cfg,
            pt_value: f64::from(consts.pt_score_rate)
                * cfg.pt_favor_rate
                * f64::from(uma.flags.pt_score_rate_factor()),
            weights: &cfg.weights,
            advice: &cfg.advice,
            advice_head: None,
            ignore_route_prior: false,
            advice_cache: OnceCell::new(),
            ctx: Context {
                senior_camp_left: 0.0,
                checkpoint: None,
                status_mult_normal,
                status_mult_train: status_mult_normal,
                #[cfg(test)]
                overflow_factor: [1.0; 5],
                vital_scale,
                near_cap: [false; 5],
                endgame: false,
                endgame_pressure: 0.0,
                base_status_score,
                vital_base,
                lit: [false; 5],
                lit_count: 0,
                gauge_max: 0,
                level_values: [0.0; 5],
                kensan_act: None,
            },
        })
    }

    /// 单动作估值（评分点）
    pub(crate) fn action_value(&self, action: &Action) -> f64 {
        self.action_with_board(action, |_, _| 0.0)
    }

    pub(crate) fn action_with_board(
        &self,
        action: &Action,
        correction: impl FnOnce(&crate::TrainingPreview, usize) -> f64,
    ) -> f64 {
        match action {
            Action::Train(train) => {
                self.train_value(usize::from(*train), false, action, correction)
            }
            Action::ActTrain(act) => {
                let act = usize::from(*act);
                let Some(row) = self.game.data.acts.get(act) else {
                    return f64::NEG_INFINITY;
                };
                self.train_value(row.train, true, action, correction)
            }
            Action::Race => self.race_value(),
            Action::Rest => self.rest_value(),
            Action::NormalOuting => self.normal_outing_value(),
            Action::FriendOuting => self.friend_outing_value(),
            Action::Clinic => self.clinic_value(),
            // 分配与融合方案不是动作集候选；训练员在对应决策点单独择优
            Action::AssignAdvice(_) | Action::ChooseFusion(_) => f64::NEG_INFINITY,
        }
    }

    /// 单遍同时求动作纯手写基线分与预期体力变化（v3 特征热路径用，零重复事件/查表遍历）
    pub(crate) fn action_eval_v3(
        &self,
        action: &Action,
        mut on_train: impl FnMut(&crate::TrainingPreview, usize),
    ) -> (f64, f64) {
        match action {
            Action::Train(train) => {
                let mut vital_delta = 0.0;
                let score = self.train_value(usize::from(*train), false, action, |p, sh| {
                    vital_delta = f64::from(p.value.vital);
                    on_train(p, sh);
                    0.0
                });
                (score, vital_delta)
            }
            Action::ActTrain(act) => {
                let act = usize::from(*act);
                let Some(row) = self.game.data.acts.get(act) else {
                    return (f64::NEG_INFINITY, 0.0);
                };
                let mut vital_delta = 0.0;
                let score = self.train_value(row.train, true, action, |p, sh| {
                    vital_delta = f64::from(p.value.vital);
                    on_train(p, sh);
                    0.0
                });
                (score, vital_delta)
            }
            Action::Race => (self.race_value(), -15.0),
            Action::Rest => self.rest_value_and_vital(),
            Action::NormalOuting => (self.normal_outing_value(), normal_outing_expected_vital()),
            Action::FriendOuting => self.friend_outing_value_and_vital(),
            Action::Clinic => (self.clinic_value(), 20.0),
            Action::AssignAdvice(_) | Action::ChooseFusion(_) => (f64::NEG_INFINITY, 0.0),
        }
    }

    /// 事件选项组估值（组内结果行按 `prob` 加权；`choice_index` 用于剧本额外效果）
    pub(crate) fn event_choice_value(
        &self,
        event_id: u32,
        choice_index: usize,
        group: &[EventChoice],
    ) -> f64 {
        if group.is_empty() {
            return 0.0;
        }
        let total_prob: i32 = group.iter().map(|row| row.prob.max(0)).sum();
        let mut total = 0.0;
        for row in group {
            let weight = if total_prob > 0 {
                f64::from(row.prob.max(0)) / f64::from(total_prob)
            } else {
                1.0 / group.len() as f64
            };
            total += weight * self.event_row_value(event_id, row);
        }
        // 剧本额外效果（引擎 ActionValue 表达不了的部分）
        if event_id == KENSAN_EVENT_ID && choice_index == 0 {
            // 上档：最低演目槽 +1（三则、满槽跳过）+ 解一个 debuff
            total += self.weights.gauge;
            total += self.debuff_clear_value();
        }
        // 「追加訓練」上档（体力 −5）：附带定点治疗变胖（`event.rs::apply_event_extra` 同口径）
        if event_id == EXTRA_TRAIN_EVENT_ID && choice_index == 0 && self.is_fat() {
            total += self.weights.fat;
        }
        total
    }

    /// 当前是否变胖（训练速度分量归零的状态）
    fn is_fat(&self) -> bool {
        self.game.uma().flags.ill.contains(Ill::FAT)
    }

    /// 附带可选教诲宏观头与 `route` 先验开关的模型构造（仅教诲决策点使用）
    pub(crate) fn new_for_advice(
        game: &'a MatsuriGame,
        cfg: &'a TrainerConfig,
        advice_head: Option<&'a AdviceHead>,
        ignore_route_prior: bool,
    ) -> Result<Self> {
        let mut model = Self::new(game, cfg)?;
        model.advice_head = advice_head;
        model.ignore_route_prior = ignore_route_prior;
        Ok(model)
    }

    /// 提取当前教诲窗口全部 5×5 槽位对的 30 维无量纲特征（供离线采样与宏观头推理共用）
    pub(crate) fn advice_slot_features(&self) -> [[[f32; ADVICE_FEAT_DIM]; 5]; 5] {
        let actx = self.build_advice_ctx();
        let turn = self.game.turn();
        let next_window = self
            .game
            .data
            .advice_windows
            .iter()
            .copied()
            .find(|&w| w > turn)
            .unwrap_or_else(|| self.game.max_turn());
        let ura_flag = next_window >= 72 && turn < 72;
        let cp_need = self.ctx.checkpoint.as_ref().map_or(0, |cp| cp.required);
        let mut out = [[[0.0f32; ADVICE_FEAT_DIM]; 5]; 5];
        for (act, row) in out.iter_mut().enumerate() {
            let level = self.game.acts.level[act].clamp(1, 10);
            let gauge = self.game.acts.gauge[act];
            let act_cp_gap = (cp_need - level).max(0);
            for (source, cell) in row.iter_mut().enumerate() {
                let effect = self.game.advice_effect_of(source, level as usize);
                *cell = extract_slot_features(&AdviceSlotInputs {
                    effect,
                    act_level: level,
                    act_gauge: gauge,
                    persons: actx.persons[act],
                    cards: actx.cards[act],
                    avg_friend: actx.avg_friend[act],
                    headroom: actx.headroom[act],
                    stat_weight: self.cfg.status_weights[act],
                    act_cp_gap,
                    turn,
                    horizon: actx.horizon,
                    camp_turns: actx.camp_turns,
                    ura_flag,
                });
            }
        }
        out
    }

    /// 教诲分配方案估值（与 `apply_assignment` 的 801 硬约束同口径）
    pub(crate) fn assignment_value(&self, assign: &AdviceAssignment) -> f64 {
        if assign.0.iter().any(|slot| *slot >= 5) {
            return f64::NEG_INFINITY;
        }
        let cache = self.advice_cache.get_or_init(|| self.build_advice_cache());
        let effective = self.effective_assignment(assign, cache.target_801);
        let mut total = 0.0;
        for (act, source) in effective.iter().enumerate() {
            total += cache.slot[act][usize::from(*source)];
        }
        if self.advice.route > 0.0 {
            let hits = effective
                .iter()
                .enumerate()
                .filter(|&(act, source)| cache.route_hit[act][usize::from(*source)])
                .count();
            total += hits as f64 * self.advice.route;
        }
        total
    }

    /// 惰性构造教诲分配专用统计（窗口级 horizon + 合宿/URA 排练占比 + 五维上限余量；仅在教诲窗口执行）
    fn build_advice_ctx(&self) -> AdviceCtx {
        let turn = self.game.turn();
        let next_window = self
            .game
            .data
            .advice_windows
            .iter()
            .copied()
            .find(|&w| w > turn)
            .unwrap_or_else(|| self.game.max_turn());
        let horizon = f64::from((next_window - turn).max(1));
        let mut camp_turns = 0.0;
        for window in &self.game.data.camp.windows {
            let start = window.start.max(turn + 1);
            let end = window.end.min(next_window);
            if end >= start {
                camp_turns += f64::from(end - start + 1);
            }
        }
        // T59 窗口直达终局，覆盖 3 个 URA 固定排练回合（T72/74/76）
        let ura_keiko = if next_window >= 72 && turn < 72 {
            3.0
        } else {
            0.0
        };
        let non_special = (horizon - camp_turns - ura_keiko).max(0.0);
        let keiko_turns = camp_turns + ura_keiko + non_special * 0.25;
        let train_turns = (non_special * 0.72).max(horizon * 0.20);
        let mut persons = [0.0f64; 5];
        let mut cards = [0.0f64; 5];
        let mut friend_sum = [0.0f64; 5];
        for (index, person) in self.game.persons.iter().enumerate() {
            let Some(act) = person.act else { continue };
            if act >= 5 || !self.game.person_is_available(index) {
                continue;
            }
            persons[act] += 1.0;
            if person.origin == PersonOrigin::Card {
                cards[act] += 1.0;
                friend_sum[act] += f64::from(person.friendship());
            }
        }
        let total: f64 = persons.iter().sum();
        let share: [f64; 5] = if total > 0.0 {
            persons.map(|count| count / total)
        } else {
            [0.2; 5]
        };
        let avg_friend = std::array::from_fn(|act| {
            if cards[act] > 0.0 {
                friend_sum[act] / cards[act]
            } else {
                0.0
            }
        });
        let uma = self.game.uma();
        let headroom = std::array::from_fn(|act| {
            let limit = uma.five_status_limit[act].max(1);
            let rem = (limit - uma.five_status[act]).max(0);
            (f64::from(rem) / 600.0).clamp(0.15, 1.0)
        });
        AdviceCtx {
            horizon,
            train_turns,
            keiko_turns,
            camp_turns,
            persons,
            cards,
            avg_friend,
            share,
            headroom,
        }
    }

    /// 建立教诲分配查表（槽位价值 5×5 + 801 目标演目）
    fn build_advice_cache(&self) -> AdviceCache {
        let mut slot = [[0.0f64; 5]; 5];
        let actx = self.build_advice_ctx();
        if let Some(head) = self.advice_head {
            let turn = self.game.turn();
            let next_window = self
                .game
                .data
                .advice_windows
                .iter()
                .copied()
                .find(|&w| w > turn)
                .unwrap_or_else(|| self.game.max_turn());
            let ura_flag = next_window >= 72 && turn < 72;
            let cp_need = self.ctx.checkpoint.as_ref().map_or(0, |cp| cp.required);
            for (act, row) in slot.iter_mut().enumerate() {
                let level = self.game.acts.level[act].clamp(1, 10);
                let act_feats = extract_act_features(&AdviceActInputs {
                    act_level: level,
                    act_gauge: self.game.acts.gauge[act],
                    persons: actx.persons[act],
                    cards: actx.cards[act],
                    avg_friend: actx.avg_friend[act],
                    headroom: actx.headroom[act],
                    stat_weight: self.cfg.status_weights[act],
                    act_cp_gap: (cp_need - level).max(0),
                    turn,
                    horizon: actx.horizon,
                    camp_turns: actx.camp_turns,
                    ura_flag,
                });
                let act_bias = head.precompute_act_bias(&act_feats);
                for (source, cell) in row.iter_mut().enumerate() {
                    let effect = self.game.advice_effect_of(source, level as usize);
                    let eff_feats = extract_effect_features(&effect);
                    *cell = head.eval_slot_with_act_bias(&eff_feats, &act_bias);
                }
            }
        } else {
            for (act, row) in slot.iter_mut().enumerate() {
                let level = self.game.acts.level[act].clamp(1, 10) as usize;
                for (source, cell) in row.iter_mut().enumerate() {
                    let effect = self.game.advice_effect_of(source, level);
                    *cell = self.slot_value(&effect, act, &actx);
                }
            }
        }
        let target_801 = self.game.advice_fused().contains(&801).then(|| {
            (0..5)
                .max_by_key(|act| {
                    (
                        self.game
                            .persons
                            .iter()
                            .filter(|person| person.act == Some(*act))
                            .count(),
                        usize::MAX - *act,
                    )
                })
                .unwrap_or(0)
        });
        // 落位先验：仅在未启用宏观排序头且未发生路线偏离时生效；
        // 宏观头启用时已覆盖全 6 窗且独立于静态路线，跳过静态先验以避免压偏非预设分支。
        let mut route_hit = [[false; 5]; 5];
        if self.advice_head.is_none()
            && !self.ignore_route_prior
            && !self.game.is_route_deviated()
            && self.advice.route > 0.0
            && let Some(prior) = self
                .game
                .plan
                .advice_window
                .and_then(|window| self.game.config.deck.advice.window(window))
        {
            for (slot_index, slot) in self.game.advice_slots().iter().enumerate().take(5) {
                for (act, expected) in prior.iter().enumerate() {
                    route_hit[act][slot_index] = *slot == *expected;
                }
            }
        }
        AdviceCache {
            slot,
            target_801,
            route_hit,
        }
    }

    // ------------------------------------------------------------------
    // 动作估值
    // ------------------------------------------------------------------

    /// 训练 / 演目稽古估值（成功收益 × (1-p) + 失败惩罚 × p；单遍融合扫描零重复遍历）
    fn train_value(
        &self,
        train: usize,
        keiko: bool,
        action: &Action,
        correction: impl FnOnce(&crate::TrainingPreview, usize) -> f64,
    ) -> f64 {
        let Ok((preview, scan)) = self.game.preview_training_eval(
            train,
            keiko,
            &self.consts.training_vital_threshold,
            self.ctx.kensan_act,
        ) else {
            return f64::NEG_INFINITY;
        };
        let shining = scan.shining;
        let fail_prob = (f64::from(preview.failure_rate) / 100.0).clamp(0.0, 1.0);
        let res_val = if keiko {
            self.keiko_resource_value(train)
        } else {
            self.train_resource_value(&scan.gauge_add)
        };
        let lesson = scan.advice.relationship_gain;
        let friendship_val = (scan.fs_base_weighted
            + if lesson > 0 {
                f64::from(lesson) * scan.fs_lesson_weight
            } else {
                0.0
            })
            * self.weights.friendship
            + f64::from(scan.hint_count) * self.weights.hint
            + shining as f64 * SHINING_BONUS;
        let kensan_val = if scan.kensan_hit {
            KENSAN_TRIGGER_BONUS
        } else {
            0.0
        };
        let mut success =
            self.value_of_with(&preview.value, true) + res_val + friendship_val + kensan_val;
        // 主属性近顶时，副属性 / PT 仍是速训练的价值来源：给一个小幅保留加分，
        // 避免溢出层把「速训练 → 力量 / PT」完全倾斜掉。
        if let Some(main) = self.train_axis(action)
            && self.ctx.near_cap[main]
            && self.cfg.overflow.keep > 0.0
        {
            let gains: [i32; 5] = std::array::from_fn(|axis| {
                if axis == main {
                    0
                } else {
                    preview.value.status_pt[axis]
                }
            });
            success += self.cfg.overflow.keep
                * (self.status_gain(&gains) + self.pt_gain(preview.value.status_pt[5]));
        }
        if keiko {
            success += self.endgame_keiko_bonus(action);
        }
        let fail = if keiko {
            -FAIL_PENALTY_KEIKO
        } else {
            -FAIL_PENALTY_TRAIN
        };
        let mut expected = success * (1.0 - fail_prob) + fail * fail_prob;
        // 末段普通回合：满槽 > 可兑现回合时，普通训练让位（只扣 Train，不扣休息 / 治病）。
        if !keiko
            && self.ctx.endgame
            && self.ctx.endgame_pressure > 0.0
            && matches!(action, Action::Train(_))
        {
            expected -= self.cfg.endgame.normal_penalty * self.ctx.endgame_pressure;
        }
        expected + correction(&preview, shining)
    }

    /// 训练动作对应的主属性轴（ActionResult 的下标）
    fn train_axis(&self, action: &Action) -> Option<usize> {
        match action {
            Action::Train(train) => Some(usize::from(*train)),
            Action::ActTrain(act) => self
                .game
                .data
                .acts
                .get(usize::from(*act))
                .map(|row| row.train),
            _ => None,
        }
    }

    /// 第三年合宿结束～T71 的满槽稽古加分（URA 不进入 `ctx.endgame`）
    fn endgame_keiko_bonus(&self, action: &Action) -> f64 {
        if !self.ctx.endgame || self.ctx.endgame_pressure <= 0.0 {
            return 0.0;
        }
        let Action::ActTrain(act) = action else {
            return 0.0;
        };
        let act = usize::from(*act);
        let Some(gauge) = self.game.acts.gauge.get(act) else {
            return 0.0;
        };
        let mut bonus = 0.0;
        if *gauge >= self.game.act_gauge_max() {
            bonus += self.cfg.endgame.keiko
                * (1.0 + self.cfg.endgame.scarcity * self.ctx.endgame_pressure);
        }
        let level = self.game.acts.level[act];
        if level < ACT_LEVEL_CAP {
            bonus += self.cfg.endgame.level * f64::from((ACT_LEVEL_CAP - level).min(2));
        }
        bonus
    }

    /// 休息估值（普通 / 合宿版；含演目槽 +1）
    fn rest_value(&self) -> f64 {
        self.rest_value_and_vital().0
    }

    /// 休息估值与预期回体（单遍共享计算）
    fn rest_value_and_vital(&self) -> (f64, f64) {
        let vital = self.game.uma().vital;
        let (mut value, expected_vital) = if self.game.plan.camp_rest {
            (self.vital_gain(vital, 40) + self.weights.motivation, 40.0)
        } else {
            let probs = &self.consts.rest_probs;
            let expected = if probs.len() >= 3 {
                let total: f64 = probs
                    .iter()
                    .map(|prob| f64::from(*prob))
                    .sum::<f64>()
                    .max(1.0);
                (f64::from(probs[0]) * 30.0
                    + f64::from(probs[1]) * 50.0
                    + f64::from(probs[2]) * 70.0)
                    / total
            } else {
                48.0
            };
            (self.vital_gain(vital, expected as i32), expected)
        };
        value += self.resource_value(&Action::Rest);
        // 低于休息阈值时再加权（阈值本身不硬守，仍由打分对比）
        let rest_vital = self.cfg.rest_vital;
        if vital < rest_vital {
            value += f64::from(rest_vital - vital) * self.weights.vital * 0.5;
        }
        // 满体力闲逛惩罚（GA 验证：vital ≥ 70 时休息是浪费）
        value -= self.idle_penalty(vital);
        (value, expected_vital)
    }

    /// 普通出行估值（出行事件期望 + 演目槽 +1）
    fn normal_outing_value(&self) -> f64 {
        let events = normal_outing_events();
        let expected = if events.is_empty() {
            60.0
        } else {
            let mut sum = 0.0;
            for event in events {
                if let Some(group) = event.choices.first() {
                    sum += self.event_choice_value(0, 0, group);
                }
            }
            sum / events.len() as f64
        };
        let mut value = expected + self.resource_value(&Action::NormalOuting);
        // 满体力闲逛惩罚（GA 验证：vital ≥ 70 时普通出行是浪费）
        value -= self.idle_penalty(self.game.uma().vital);
        value
    }

    /// 友人出行估值（段事件最优期望 + 最低演目 Lv+1 + 槽 +1 − 满体满心情闲置惩罚）
    fn friend_outing_value(&self) -> f64 {
        self.friend_outing_value_and_vital().0
    }

    /// 友人出行估值与最优选项预期回体（单遍共享，避免热路径重复遍历事件选项）
    fn friend_outing_value_and_vital(&self) -> (f64, f64) {
        if self.game.friend_outing_add_level().is_none() {
            return (f64::NEG_INFINITY, 0.0);
        }
        let step = self
            .game
            .friend
            .out_used
            .iter()
            .position(|used| !*used)
            .map(|index| index + 1)
            .unwrap_or(1);
        // 段键是固定 1–5 的字面量：直接借用查表，避免 `step.to_string()` 与整条事件深拷贝
        const STEP_KEYS: [&str; 5] = ["1", "2", "3", "4", "5"];
        let event = Data::get().ok().and_then(|data| {
            STEP_KEYS
                .get(step.saturating_sub(1))
                .and_then(|key| data.events.friend_events.get(*key))
        });
        let (expected, expected_vital) = match event {
            None => (50.0, 20.0),
            Some(event) if event.choices.is_empty() => (0.0, 0.0),
            Some(event) => {
                let mut best_val = f64::NEG_INFINITY;
                let mut best_idx = 0usize;
                for (idx, group) in event.choices.iter().enumerate() {
                    let v = self.event_choice_value(event.id, idx, group);
                    if v > best_val {
                        best_val = v;
                        best_idx = idx;
                    }
                }
                let group = &event.choices[best_idx];
                let total_prob: f64 = group
                    .iter()
                    .map(|row| f64::from(row.prob.max(0)))
                    .sum::<f64>();
                let raw_vital = if total_prob > 0.0 {
                    group
                        .iter()
                        .map(|row| f64::from(row.value.vital) * f64::from(row.prob.max(0)))
                        .sum::<f64>()
                        / total_prob
                } else {
                    0.0
                };
                let vital_bonus = self.game.friend.vital_bonus;
                let adj_vital = if raw_vital > 0.0
                    && vital_bonus != 0
                    && self.game.base.friend_event_ids.contains(&event.id)
                {
                    raw_vital * f64::from(100 + vital_bonus) / 100.0
                } else {
                    raw_vital
                };
                (best_val, adj_vital)
            }
        };
        let mut value = expected + self.resource_value(&Action::FriendOuting);
        if self.cfg.friend_outing_idle_scale > 0.0
            && self.game.uma().motivation >= 5
            && !self
                .game
                .is_checkpoint_tight(FRIEND_OUTING_CHECKPOINT_HORIZON)
        {
            let uma = self.game.uma();
            let threshold = if self.cfg.friend_outing_idle_vital > 0 {
                self.cfg.friend_outing_idle_vital
            } else {
                let actual_recovery = event.map_or(0, |event| {
                    let base_vital = event
                        .choices
                        .iter()
                        .flat_map(|group| group.iter())
                        .map(|row| row.value.vital.max(0))
                        .max()
                        .unwrap_or(0);
                    let vital_bonus = self.game.friend.vital_bonus;
                    if base_vital > 0
                        && vital_bonus != 0
                        && self.game.base.friend_event_ids.contains(&event.id)
                    {
                        base_vital * (100 + vital_bonus) / 100
                    } else {
                        base_vital
                    }
                });
                let max_vital = uma.max_vital.max(1);
                (max_vital - actual_recovery).clamp(FRIEND_OUTING_IDLE_MIN, FRIEND_OUTING_IDLE_MAX)
            };
            if uma.vital >= threshold {
                value -=
                    self.cfg.friend_outing_idle_scale * self.idle_penalty_at(uma.vital, threshold);
            }
        }
        if self.cfg.friend_outing_early {
            value += FRIEND_OUTING_EARLY_BONUS;
        }
        (value, expected_vital)
    }

    /// 自选比赛义务紧迫度（0–1）：区间剩余需打场数 / 剩余可赛回合数
    ///
    /// `1.0` = 再不打赢不了（训练员另有硬保底守门）；不在义务区间 / 已达标 → `0`。
    fn free_race_urgency(&self) -> f64 {
        self.game.free_race_progress().map_or(0.0, |(need, left)| {
            if need >= left {
                1.0
            } else {
                f64::from(need) / f64::from(left.max(1))
            }
        })
    }

    /// 比赛估值（强制比赛回合给保底；自选比赛受 `self_race` 开关控制）
    ///
    /// 义务自选赛（`freeRaces` 区间）另加紧迫度软加分：
    /// `free_race_urgency × urgency × 保底分`；`self_race = false` 时只保留义务补足相关价值，
    /// 纯额外自由赛不参与比较。
    fn race_value(&self) -> f64 {
        let forced = self.game.plan.race;
        let urgency = if forced {
            0.0
        } else {
            self.free_race_urgency()
        };
        if !forced && !self.cfg.self_race && urgency <= 0.0 {
            return f64::NEG_INFINITY;
        }
        let mut value = self.estimated_race_reward() + self.resource_value(&Action::Race);
        if forced {
            value += FORCED_RACE_BASE;
        }
        value += self.cfg.free_race_urgency * urgency * FORCED_RACE_BASE;
        value
    }

    /// 治病估值（生病 / 不擅长时才有价值；纯变胖按回体 + 解胖价值 − 满体闲置折算）
    fn clinic_value(&self) -> f64 {
        let flags = &self.game.uma().flags;
        if flags.ill.is_empty() && !flags.bad_trainer {
            return 0.0;
        }
        let non_fat = flags.bad_trainer || flags.ill.bits() & !Ill::FAT.bits() != 0;
        let mut value = if non_fat {
            CLINIC_VALUE
        } else {
            let vital = self.game.uma().vital;
            self.vital_gain(vital, 20) - self.idle_penalty(vital)
        };
        if flags.ill.contains(Ill::FAT) {
            value += self.weights.fat;
        }
        value
    }

    /// 比赛奖励期望（目标赛 / URA 决赛 / 自选赛按等级取事件；五维与 PT 分别吃倍率）
    fn estimated_race_reward(&self) -> f64 {
        let key = if self.game.plan.ura_race {
            match self.game.turn() {
                73 => "race_ura_qualifier",
                75 => "race_ura_semifinal",
                _ => "race_ura_final",
            }
        } else if self.game.plan.race {
            "race_career"
        } else {
            match self.game.race_grade().unwrap_or(4) {
                1 => "race_g1",
                2 => "race_g2",
                3 => "race_g3",
                _ => "race_g4",
            }
        };
        let Some(event) = Data::get()
            .ok()
            .and_then(|data| data.events.system_events.get(key))
        else {
            return 80.0;
        };
        let Some(group) = event.choices.first() else {
            return 0.0;
        };
        if group.is_empty() {
            return 0.0;
        }
        // 五维与 PT 倍率不同（铁心 PT ×0.46）：直接在栈上缩放面板，避免深拷贝 EventData
        let stats_scale = self.game.race_scale();
        let pt_scale = stats_scale * self.game.race_pt_rate();
        let total_prob: i32 = group.iter().map(|row| row.prob.max(0)).sum();
        let mut total = 0.0;
        for row in group {
            let weight = if total_prob > 0 {
                f64::from(row.prob.max(0)) / f64::from(total_prob)
            } else {
                1.0 / group.len() as f64
            };
            let mut scaled = row.value.clone();
            for point in &mut scaled.status_pt[..5] {
                *point = (f64::from(*point) * stats_scale).floor() as i32;
            }
            scaled.status_pt[5] = (f64::from(scaled.status_pt[5]) * pt_scale).floor() as i32;
            let row_val = self.value_of(&scaled)
                + self.extra_status_value(row.extra_status.as_ref())
                + self.flags_value(row.add_flags.as_ref(), 1.0)
                + self.flags_value(row.remove_flags.as_ref(), -1.0);
            total += weight * row_val;
        }
        total
    }

    // ------------------------------------------------------------------
    // 基础折算
    // ------------------------------------------------------------------

    /// 五维增量评分（含策略权重 `status_weights`）
    #[inline]
    fn status_gain(&self, gains: &[i32; 5]) -> f64 {
        self.status_gain_with(gains, false)
    }

    /// 五维增量评分；`training` = 是否套用溢出层的非近顶轴放大
    ///
    /// 事件 / 比赛 / 教诲分配走 `status_gain`（不放大），只有训练估值走 `training=true`，
    /// 避免溢出层污染事件与比赛口径。
    #[inline]
    fn status_gain_with(&self, gains: &[i32; 5], training: bool) -> f64 {
        let uma = self.game.uma();
        let mult = if training {
            &self.ctx.status_mult_train
        } else {
            &self.ctx.status_mult_normal
        };
        let mut total = 0.0;
        for (axis, &gain) in gains.iter().enumerate() {
            if gain == 0 {
                continue;
            }
            let current = uma.five_status[axis];
            let limit = uma.five_status_limit[axis];
            let after = (current + gain).min(limit).max(0);
            total += (f64::from(fast_status_point(after)) - self.ctx.base_status_score[axis])
                * mult[axis];
        }
        total
    }

    /// 单轴增量评分（含策略权重）
    fn status_gain_axis(&self, axis: usize, gain: i32) -> f64 {
        let mut gains = [0i32; 5];
        gains[axis] = gain;
        self.status_gain(&gains)
    }

    /// PT 增量评分（`pt_score_rate × pt_favor_rate`）
    fn pt_gain(&self, pt: i32) -> f64 {
        f64::from(pt) * self.pt_value
    }

    /// 体力价值曲线（分段递减；再乘配置权重）
    #[inline]
    fn vital_curve(&self, vital: i32) -> f64 {
        vital_curve_raw(vital) * self.weights.vital * self.ctx.vital_scale
    }

    /// 满体力闲置惩罚（通用门槛；`vital_idle` 让它随超出量线性放大）
    fn idle_penalty_at(&self, vital: i32, threshold: i32) -> f64 {
        if vital < threshold {
            return 0.0;
        }
        let over = f64::from(vital - threshold);
        HIGH_VITAL_IDLE_PENALTY * (1.0 + self.cfg.dynamic.vital_idle * over / 30.0)
    }

    /// 满体力闲置惩罚（休息 / 普通出行；`vital_idle` 让它随超出量线性放大）
    fn idle_penalty(&self, vital: i32) -> f64 {
        self.idle_penalty_at(vital, HIGH_VITAL_THRESHOLD)
    }

    /// 体力增量价值（按上限夹取）
    #[inline]
    fn vital_gain(&self, current: i32, delta: i32) -> f64 {
        if delta == 0 {
            return 0.0;
        }
        let max = self.game.uma().max_vital.max(1);
        let after = (current.clamp(0, max) + delta).clamp(0, max);
        if current == self.game.uma().vital {
            self.vital_curve(after) - self.ctx.vital_base
        } else {
            self.vital_curve(after) - self.vital_curve(current.clamp(0, max))
        }
    }

    /// 一次 `ActionValue` 的评分折算（属性 + PT + 体力 + 干劲 + 羁绊 + 灵感）
    fn value_of(&self, value: &ActionValue) -> f64 {
        self.value_of_with(value, false)
    }

    /// `ActionValue` 折算；`training` = 是否套用溢出层的非近顶轴放大
    fn value_of_with(&self, value: &ActionValue, training: bool) -> f64 {
        let gains: [i32; 5] = std::array::from_fn(|axis| value.status_pt[axis]);
        self.status_gain_with(&gains, training)
            + self.pt_gain(value.status_pt[5])
            + self.vital_gain(self.game.uma().vital, value.vital)
            + f64::from(value.motivation) * self.weights.motivation
            + f64::from(value.friendship) * self.weights.friendship
            + f64::from(value.hint_level) * self.weights.hint
    }

    /// 普通训练的演目资源价值（直接消费单遍扫描的 `gauge_add`，零 `ActLedger` 克隆）
    #[inline]
    fn train_resource_value(&self, gauge_add: &[i32; 5]) -> f64 {
        if !self.game.scenario_started() {
            return 0.0;
        }
        let max = self.ctx.gauge_max;
        let lit = self.ctx.lit;
        let lit_count = self.ctx.lit_count;
        let mut total = 0.0;
        for act in 0..5 {
            let add = gauge_add[act];
            if add <= 0 {
                continue;
            }
            let old = self.game.acts.gauge[act];
            let new = (old + add).min(max);
            let delta = new - old;
            if delta > 0 {
                total += f64::from(delta) * self.weights.gauge;
                if !lit[act] && new >= max && lit_count >= 1 {
                    total -= LIT_HOARD_PENALTY;
                }
            }
        }
        total
    }

    /// 演目稽古的资源价值（单演目直接计算，零 `ActLedger` 克隆与 5 轴循环）
    #[inline]
    fn keiko_resource_value(&self, train: usize) -> f64 {
        if self.game.plan.camp_train(self.game.forced_rest) {
            return 0.0;
        }
        let act = self.game.act_of_train(train);
        let old_lv = self.game.acts.level[act];
        let new_lv = (old_lv + 1).min(self.game.act_level_cap());
        let level_delta = new_lv - old_lv;
        let gauge_delta = -self.game.acts.gauge[act];
        f64::from(gauge_delta) * self.weights.gauge
            + f64::from(level_delta) * self.ctx.level_values[act]
    }

    #[cfg(test)]
    fn kensan_bonus(&self, action: &Action) -> f64 {
        let Some(kensan_act) = self.ctx.kensan_act else {
            return 0.0;
        };
        let train = match action {
            Action::Train(train) => usize::from(*train),
            Action::ActTrain(act) => self
                .game
                .data
                .acts
                .get(usize::from(*act))
                .map_or(usize::from(*act), |row| row.train),
            _ => return 0.0,
        };
        let hit = self.game.base.distribution.get(train).is_some_and(|slot| {
            slot.iter().any(|index| {
                *index >= 0
                    && self
                        .game
                        .persons
                        .get(*index as usize)
                        .is_some_and(|person| person.act == Some(kensan_act))
            })
        });
        if hit { KENSAN_TRIGGER_BONUS } else { 0.0 }
    }

    /// 动作的演目资源价值（槽 / Lv / 达标急迫 / 亮起囤积惩罚；跳过 DiagGuard 原子操作与重复计算）
    fn resource_value(&self, action: &Action) -> f64 {
        if matches!(
            action,
            Action::Clinic | Action::AssignAdvice(_) | Action::ChooseFusion(_)
        ) {
            return 0.0;
        }
        // Rest / NormalOuting 恒为三则 +other（通常为 1），直接单次选最低演目，零 ActLedger 克隆
        if matches!(action, Action::Rest | Action::NormalOuting)
            && self.game.data.rules.act_gauge_gain.other == 1
        {
            if !self.game.scenario_started() {
                return 0.0;
            }
            let max = self.ctx.gauge_max;
            let mut best: Option<usize> = None;
            let mut best_key = (i32::MAX, i32::MAX, i32::MAX);
            for act in 0..5 {
                let g = self.game.acts.gauge[act];
                if g < max {
                    let key = (self.game.acts.level[act], g, act as i32);
                    if key < best_key {
                        best_key = key;
                        best = Some(act);
                    }
                }
            }
            let Some(act) = best else {
                return 0.0;
            };
            let mut total = self.weights.gauge;
            if !self.ctx.lit[act] && self.game.acts.gauge[act] + 1 >= max && self.ctx.lit_count >= 1
            {
                total -= LIT_HOARD_PENALTY;
            }
            return total;
        }
        let mut acts = self.game.acts.clone();
        self.game.act_resources_on_fast(&mut acts, action);
        let lit = self.ctx.lit;
        let lit_count = self.ctx.lit_count;
        let gauge_max = self.ctx.gauge_max;
        let mut total = 0.0;
        for (act, &is_lit) in lit.iter().enumerate() {
            let gauge_delta = acts.gauge[act] - self.game.acts.gauge[act];
            let level_delta = acts.level[act] - self.game.acts.level[act];
            if gauge_delta != 0 {
                total += f64::from(gauge_delta) * self.weights.gauge;
                // 多亮起囤积惩罚：本动作把某演目推满、且已有其他亮起时
                if gauge_delta > 0 && !is_lit && acts.gauge[act] >= gauge_max && lit_count >= 1 {
                    total -= LIT_HOARD_PENALTY;
                }
            }
            if level_delta != 0 {
                total += f64::from(level_delta) * self.ctx.level_values[act];
            }
        }
        total
    }

    // ------------------------------------------------------------------
    // 事件估值
    // ------------------------------------------------------------------

    /// 单行事件结果估值（含友人卡加成 / ExtraStatus / 状态增删）
    fn event_row_value(&self, event_id: u32, row: &EventChoice) -> f64 {
        let mut value = row.value.clone();
        if self.game.base.friend_event_ids.contains(&event_id) {
            let bonus = self.game.friend.event_bonus;
            if bonus != 0 {
                for slot in &mut value.status_pt {
                    if *slot != 0 {
                        *slot = *slot * (100 + bonus) / 100;
                    }
                }
            }
            let vital_bonus = self.game.friend.vital_bonus;
            if vital_bonus != 0 && value.vital > 0 {
                value.vital = value.vital * (100 + vital_bonus) / 100;
            }
        }
        self.value_of(&value)
            + self.extra_status_value(row.extra_status.as_ref())
            + self.flags_value(row.add_flags.as_ref(), 1.0)
            + self.flags_value(row.remove_flags.as_ref(), -1.0)
    }

    /// `ExtraStatus` 的期望价值（随机项按当前五维平均边际；上次训练项取 `last_train` 轴）
    fn extra_status_value(&self, extra: Option<&ExtraStatus>) -> f64 {
        match extra {
            Some(ExtraStatus::Random { count, value }) => {
                let count = usize::from(*count).min(5) as f64;
                let value = f64::from(*value);
                let average: f64 = (0..5)
                    .map(|axis| self.status_gain_axis(axis, 1))
                    .sum::<f64>()
                    / 5.0;
                count * value * average
            }
            Some(ExtraStatus::LastTrain { value }) => match self.game.base.last_train {
                Some(train) if train < 5 => self.status_gain_axis(train, *value),
                _ => 0.0,
            },
            None => 0.0,
        }
    }

    /// 状态增删的估值（`sign`：+1 = 移除（收益），-1 = 添加（惩罚））
    fn flags_value(&self, flags: Option<&UmaFlags>, sign: f64) -> f64 {
        let Some(flags) = flags else {
            return 0.0;
        };
        let mut harm = 0.0;
        let mut benefit = 0.0;
        if flags.ill.contains(Ill::FAT) {
            harm += self.weights.fat;
        }
        for kind in [Ill::SKIN, Ill::HEADACHE, Ill::LAZY, Ill::NIGHT] {
            if flags.ill.contains(kind) {
                harm += OTHER_ILL_PENALTY;
            }
        }
        // `bad_trainer` 与 `Ill::BAD_TRAINER` 同置同清，只计一次
        if flags.bad_trainer || flags.ill.contains(Ill::BAD_TRAINER) {
            harm += OTHER_ILL_PENALTY;
        }
        if flags.aijiao || flags.good_trainer {
            benefit += 30.0;
        }
        if flags.refresh_mind > 0 || flags.lucky_count > 0 {
            benefit += 20.0;
        }
        (benefit - harm) * sign
    }

    /// 追加稽古上档「解一个 debuff」的估值
    ///
    /// 与 `event.rs::clear_one_debuff` 的清除顺序同口径：**不擅长训练 → 变胖 → 其余具名病位**，
    /// 取实际会被清掉那个的价值；只带 `UNKNOWN`（线上病种未辨）时无人可清 → 0。
    fn debuff_clear_value(&self) -> f64 {
        const OTHERS: Ill = Ill::from_bits(
            Ill::SKIN.bits() | Ill::HEADACHE.bits() | Ill::LAZY.bits() | Ill::NIGHT.bits(),
        );
        let flags = &self.game.uma().flags;
        if flags.bad_trainer || flags.ill.contains(Ill::BAD_TRAINER) {
            return DEBUFF_CLEAR_VALUE;
        }
        if flags.ill.contains(Ill::FAT) {
            return self.weights.fat;
        }
        if flags.ill.bits() & OTHERS.bits() != 0 {
            return DEBUFF_CLEAR_VALUE;
        }
        0.0
    }

    // ------------------------------------------------------------------
    // 教诲分配估值
    // ------------------------------------------------------------------

    /// 应用 `apply_assignment` 的 801 硬约束后的有效分配（估值与落地同口径）
    ///
    /// 目标演目由查表缓存给出（与逐候选重算的 max_by_key 同值）。
    fn effective_assignment(
        &self,
        assign: &AdviceAssignment,
        target_801: Option<usize>,
    ) -> [u8; 5] {
        let mut effective = assign.0;
        let Some(target) = target_801 else {
            return effective;
        };
        let Some(source) = (0..5).find(|slot| self.game.advice_fused()[*slot] == 801) else {
            return effective;
        };
        if usize::from(effective[target]) == source {
            return effective;
        }
        let Some(position) = (0..5).find(|act| usize::from(effective[*act]) == source) else {
            return effective;
        };
        effective.swap(target, position);
        effective
    }

    /// 单个教诲槽在指定演目上的估值（按演目担当人数、支援卡数、轴权重与上限余量物理折算）
    fn slot_value(&self, effect: &AdviceSlotEffect, act: usize, actx: &AdviceCtx) -> f64 {
        let train = self.act_train_est(act, actx);
        let keiko = self.act_keiko_est(act, actx);
        let friend = Self::friend_training_prob(act, actx);
        let non_friend = 1.0 - friend;
        let persons = actx.persons[act];
        let staff = persons.max(1.0);
        let cards = actx.cards[act];
        let card_factor = if cards > 0.0 {
            0.5 + 0.5 * cards.min(2.0)
        } else {
            0.15
        };
        let stat_w = self.cfg.status_weights[act].clamp(0.15, 1.5);
        let headroom = actx.headroom[act];
        // 训练值类（按参与担当数与轴价值叠乘；得意率与灵感率仅作用于编组支援卡）
        let mut train_value = 0.0;
        train_value += f64::from(effect.main_gain) * 0.6 * train * staff * stat_w * headroom;
        train_value += f64::from(effect.non_friend_training_effect)
            * 0.6
            * (train + keiko)
            * non_friend
            * staff
            * card_factor;
        train_value +=
            f64::from(effect.dual_sub_gain) * 0.35 * (train + keiko * 0.5) * staff * card_factor;
        train_value += f64::from(effect.deyilv) / 50.0 * 3.0 * train * cards;
        train_value += f64::from(effect.hint_rate) / 80.0 * 0.5 * train * cards;
        let mut value = train_value * self.advice.train;
        // 稽古类（按窗口内预计排练次数、参与人数与卡位有效度折算）
        let mut keiko_value = 0.0;
        keiko_value += f64::from(effect.keiko_main_bonus) * 0.6 * keiko * staff * stat_w * headroom;
        keiko_value += f64::from(effect.keiko_training_effect) * 0.6 * keiko * staff * card_factor;
        keiko_value += f64::from(effect.keiko_vital_cost_drop) * 0.4 * keiko * staff;
        keiko_value += f64::from(effect.keiko_friendship) * 0.6 * keiko * cards * friend;
        keiko_value += f64::from(effect.keiko_hint_level) * 4.0 * keiko * cards;
        value += keiko_value * self.advice.keiko;
        // 羁绊 / 协力（吃卡数权重）
        value += (f64::from(effect.relationship_gain) * 2.0 * (train + keiko) * card_factor
            + f64::from(effect.cooperate_friendship) * 0.6 * (train + keiko) * cards * friend)
            * self.advice.card;
        // 分身 / 合宿额外人（吃担当数权重）
        value += (f64::from(effect.cooperate_split) * persons * 4.0
            + f64::from(effect.camp_extra_person) * persons * actx.camp_turns * 2.5)
            * self.advice.npc;
        // 研习（701 追加排练：每回合共通掷骰一次，该演目任意担当在场即触发）
        let kensan_hit_prob = 1.0 - 0.82_f64.powf(persons);
        value += f64::from(effect.kensan_rate) / 100.0
            * kensan_hit_prob
            * actx.horizon
            * 22.0
            * self.advice.level;
        // 特化上限（601 特別稽古）：仅编组卡所在演目才能触及单训上限，按卡位/轴权重/余量折算
        let status_limit_w = if self.advice.status_limit > 0.0 {
            self.advice.status_limit
        } else {
            0.25
        };
        value += f64::from(effect.status_limit)
            * cards
            * stat_w
            * headroom
            * (train * 0.4 + keiko * 1.2)
            * status_limit_w;
        // 助力支撑（401）：非友情训练与排练的保底增益
        if effect.support_assist {
            let assist_w = if self.advice.assist > 0.0 {
                self.advice.assist
            } else {
                1.5
            };
            value += (train + keiko) * non_friend * staff * card_factor * assist_w;
        }
        // 不屈（901）：按免失败覆盖区间与担当人数折算（高 Lv 低门槛更有价值，且不抢占主属性卡位）
        if let Some(threshold) = effect.fail_vital_threshold {
            let cover = (1.0 - f64::from(threshold) / 50.0).clamp(0.1, 1.0);
            value += cover * staff * actx.horizon * 0.5;
        }
        value
    }

    /// 预计该演目训练位上的普通训练次数（含达标急迫加权）
    fn act_train_est(&self, act: usize, actx: &AdviceCtx) -> f64 {
        let urgency = self.act_urgency(act, actx);
        actx.train_turns * actx.share[act] * (1.0 + self.advice.milestone * urgency)
    }

    /// 预计该演目的稽古次数（合宿均摊 + 亮起排练）
    fn act_keiko_est(&self, act: usize, actx: &AdviceCtx) -> f64 {
        let urgency = self.act_urgency(act, actx);
        actx.keiko_turns / 5.0 * (1.0 + self.advice.milestone * urgency)
    }

    /// 该演目训练触发友情（彩圈）的粗略概率（用于「非友情」条件的期望）
    fn friend_training_prob(act: usize, actx: &AdviceCtx) -> f64 {
        if actx.cards[act] <= 0.0 {
            return 0.0;
        }
        let average = actx.avg_friend[act] / 100.0;
        (actx.cards[act] * average / 3.0).clamp(0.0, 0.85)
    }

    /// 达标急迫度（0–1；発表会缺 Lv / Senior 合宿前目标）
    fn act_urgency(&self, act: usize, actx: &AdviceCtx) -> f64 {
        let mut urgency = 0.0f64;
        if let Some(checkpoint) = &self.ctx.checkpoint
            && self.game.acts.level[act] < checkpoint.required
        {
            let margin = f64::from(self.cfg.checkpoint_margin).max(1.0);
            urgency = urgency
                .max(((margin * 2.0 - checkpoint.turns_left).max(0.0) / (margin * 2.0)).min(1.0));
        }
        if self.cfg.act_level_target > 0
            && actx.cards[act] > 0.0
            && self.ctx.senior_camp_left > 0.0
            && self.game.acts.level[act] < self.cfg.act_level_target
        {
            urgency = urgency.max(((30.0 - self.ctx.senior_camp_left).max(0.0) / 30.0).min(1.0));
        }
        urgency
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::sample_game;

    #[test]
    fn flags_value_signs_benefit_and_harm() {
        let game = sample_game();
        let cfg = TrainerConfig::default();
        let model = Model::new(&game, &cfg).expect("模型");
        let good = UmaFlags {
            good_trainer: true,
            ..Default::default()
        };
        let bad = UmaFlags {
            bad_trainer: true,
            ill: Ill::BAD_TRAINER,
            ..Default::default()
        };
        assert!(
            model.flags_value(Some(&good), 1.0) > 0.0,
            "加好调应为正收益"
        );
        assert!(model.flags_value(Some(&bad), 1.0) < 0.0, "加不调应为负收益");
        assert_eq!(
            model.flags_value(Some(&bad), -1.0),
            -model.flags_value(Some(&bad), 1.0),
            "移除与添加应反号"
        );
        assert_eq!(
            model.flags_value(Some(&bad), 1.0),
            -40.0,
            "BAD_TRAINER 不应双计"
        );
    }

    #[test]
    fn assignment_value_rejects_out_of_range_slots() {
        let game = sample_game();
        let cfg = TrainerConfig::default();
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(
            model
                .assignment_value(&AdviceAssignment([9, 0, 0, 0, 0]))
                .is_infinite()
        );
    }

    /// 义务自选赛参与打分：有 freeRaces 的马娘在区间内 Race 可比较；无义务 + self_race=false 时不参与
    #[test]
    fn race_value_uses_free_race_urgency() {
        let mut game = crate::testing::sample_game_with_uma(102102);
        game.turn = 47;
        game.plan = game.derive_plan();
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        assert!(
            model.action_value(&Action::Race).is_finite(),
            "义务补足时自选赛应参与打分"
        );

        // 100101（特别周）无义务自选赛；显式指定，避免受默认测试马娘切换影响
        let mut plain = crate::testing::sample_game_with_uma(100101);
        plain.turn = 47;
        plain.plan = plain.derive_plan();
        let model = Model::new(&plain, &plain.config.deck.trainer).expect("模型");
        assert!(
            model.action_value(&Action::Race).is_infinite(),
            "无义务 + self_race=false 时自选赛不参与比较"
        );
    }

    /// 大胃王：体力充足时避开变胖风险；体力见底时吃大份
    #[test]
    fn big_eater_choice_follows_vital() {
        let mut game = sample_game();
        let event = Data::get()
            .expect("数据已初始化")
            .events
            .uma_events
            .iter()
            .find(|event| event.id == 5010)
            .expect("大胃王事件")
            .clone();
        game.uma_mut().vital = 90;
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        let high_small = model.event_choice_value(5010, 0, &event.choices[0]);
        let high_big = model.event_choice_value(5010, 1, &event.choices[1]);
        assert!(high_small > high_big, "体力充足时避免变胖风险");
        game.uma_mut().vital = 5;
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        let low_small = model.event_choice_value(5010, 0, &event.choices[0]);
        let low_big = model.event_choice_value(5010, 1, &event.choices[1]);
        assert!(low_big > low_small, "体力见底时吃大份");
    }

    /// 追加稽古兑现判断：稽古也按「训练位参与者」判定（与 `try_kensan` 同口径）
    #[test]
    fn kensan_bonus_uses_participants_for_keiko() {
        let mut game = sample_game();
        game.acquire_advice();
        game.set_advice_fused([701, 0, 0, 0, 0]);
        game.acts.level = [5; 5];
        game.kensan_pending = true;
        let person = game
            .persons
            .iter()
            .position(|person| person.act == Some(0))
            .expect("演目 0 应有担当");
        // 研鑽担当放在训练位 2（非它自己的演目位）
        game.base.distribution = vec![vec![], vec![], vec![person as i32], vec![], vec![]];
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        assert!(
            model.kensan_bonus(&Action::ActTrain(2)) > 0.0,
            "稽古训练位的参与者含研鑽担当 → 应兑现追加稽古"
        );
        assert_eq!(
            model.kensan_bonus(&Action::ActTrain(0)),
            0.0,
            "研鑽演目自己的稽古位没有担当 → 不应兑现"
        );
        assert!(
            model.kensan_bonus(&Action::Train(2)) > 0.0,
            "普通训练与稽古同口径"
        );
        assert_eq!(model.kensan_bonus(&Action::Race), 0.0);
    }

    /// 教诲分配：价值矩阵会把 801 槽放到担当数最多的演目（与 apply_assignment 硬约束同口径）
    #[test]
    fn assignment_puts_801_on_most_assigned_act() {
        let mut game = sample_game();
        game.acquire_advice();
        game.set_advice_fused([801, 0, 0, 0, 0]);
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        let candidates = game.assignment_candidates();
        let best = candidates
            .iter()
            .max_by(|left, right| {
                model
                    .assignment_value(left)
                    .partial_cmp(&model.assignment_value(right))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("120 个候选")
            .to_owned();
        let mut probe = game.clone();
        probe.apply_assignment(&best).expect("合法分配");
        let counts: Vec<usize> = (0..5)
            .map(|act| {
                probe
                    .persons
                    .iter()
                    .filter(|person| person.act == Some(act))
                    .count()
            })
            .collect();
        let target = (0..5)
            .max_by_key(|act| (counts[*act], usize::MAX - *act))
            .expect("5 演目");
        let slot = (0..5)
            .find(|act| probe.advice_fused()[*act] == 801)
            .expect("801 已分配");
        assert_eq!(slot, target, "801 应落在担当数最多的演目（{counts:?}）");
    }

    /// 五维边际评分：正增量有分、到上限后为 0
    #[test]
    fn status_marginal_saturates_at_limit() {
        let mut game = sample_game();
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        assert!(model.status_gain(&[50, 0, 0, 0, 0]) > 0.0, "速度增量应有分");
        let limit = game.uma().five_status_limit[0];
        game.uma_mut().five_status[0] = limit;
        let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
        assert_eq!(
            model.status_gain(&[50, 0, 0, 0, 0]),
            0.0,
            "到上限后边际为 0"
        );
    }

    /// 溢出层：按生效上限标记近顶轴，只放大非近顶轴；全 0 时因子恒 1
    #[test]
    fn overflow_tilts_away_from_capped_axis() {
        let mut game = sample_game();
        let limit = game.uma().five_status_limit[0];
        game.uma_mut().five_status[0] = limit;
        let mut cfg = game.config.deck.trainer.clone();
        cfg.overflow = crate::deck_config::OverflowConfig {
            margin: 0.01,
            tilt: 0.5,
            keep: 0.0,
        };
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(model.ctx.near_cap[0], "速顶满应标记近顶");
        assert_eq!(model.ctx.overflow_factor[0], 1.0, "近顶轴不再额外压低");
        assert!(
            model.ctx.overflow_factor[3] > 1.0,
            "非近顶轴应被放大: {:?}",
            model.ctx.overflow_factor
        );

        cfg.overflow = crate::deck_config::OverflowConfig::default();
        let model = Model::new(&game, &cfg).expect("模型");
        assert_eq!(model.ctx.overflow_factor, [1.0; 5], "全 0 = 关闭");
    }

    /// 溢出保留：主属性顶满时，速训练的副属性 / PT 仍给 `keep` 加分
    #[test]
    fn overflow_keep_preserves_secondary_value_when_main_capped() {
        let mut game = sample_game();
        game.uma_mut().five_status[0] = game.uma().five_status_limit[0];
        let mut cfg = game.config.deck.trainer.clone();
        cfg.overflow = crate::deck_config::OverflowConfig {
            margin: 0.0,
            tilt: 0.0,
            keep: 0.0,
        };
        let without = Model::new(&game, &cfg)
            .expect("模型")
            .action_value(&Action::Train(0));
        cfg.overflow.keep = 0.2;
        let with = Model::new(&game, &cfg)
            .expect("模型")
            .action_value(&Action::Train(0));
        assert!(
            with > without,
            "keep 应保留速训练的副属性 / PT 价值: {without} -> {with}"
        );
    }

    /// 末段稽古：第三年合宿后～T71 的普通回合，满槽数超过剩余普通回合时给满槽加分
    #[test]
    fn endgame_keiko_pressure_boosts_full_gauges() {
        let mut game = crate::testing::sample_game_with_uma(106301);
        game.turn = 70;
        game.plan = game.derive_plan();
        game.acts.gauge = [5; 5];
        game.acts.level = [9; 5];
        let mut cfg = game.config.deck.trainer.clone();
        cfg.endgame = crate::deck_config::EndgameConfig {
            keiko: 250.0,
            scarcity: 1.0,
            level: 80.0,
            normal_penalty: 120.0,
        };
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(model.ctx.endgame, "T70 应进入末段窗口");
        assert!(
            model.ctx.endgame_pressure > 0.0,
            "满槽 5 > 剩余普通回合 1，应有超额压力"
        );
        assert!(
            model.endgame_keiko_bonus(&Action::ActTrain(3)) > 0.0,
            "满槽稽古应有加分"
        );
        assert_eq!(
            model.endgame_keiko_bonus(&Action::Train(3)),
            0.0,
            "普通训练不吃稽古加分"
        );

        // 普通训练的机会成本：pressure 越高扣得越多
        let before = model.action_value(&Action::Train(3));
        cfg.endgame.normal_penalty = 0.0;
        let model = Model::new(&game, &cfg).expect("模型");
        let after = model.action_value(&Action::Train(3));
        assert!(
            before < after,
            "普通训练应被末段机会成本压低: {before} vs {after}"
        );
    }

    /// 末段窗口不含 URA：T72 起不进入，避免了把全稽古回合当成“浪费”
    #[test]
    fn endgame_window_excludes_ura() {
        let mut game = crate::testing::sample_game_with_uma(106301);
        game.turn = 72;
        game.plan = game.derive_plan();
        game.acts.gauge = [5; 5];
        let mut cfg = game.config.deck.trainer.clone();
        cfg.endgame = crate::deck_config::EndgameConfig {
            keiko: 250.0,
            scarcity: 1.0,
            level: 80.0,
            normal_penalty: 120.0,
        };
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(!model.ctx.endgame, "URA 回合不进入末段窗口");
        assert_eq!(model.ctx.endgame_pressure, 0.0);
        assert_eq!(model.endgame_keiko_bonus(&Action::ActTrain(3)), 0.0);
    }

    /// 末段窗口从第三年合宿结束时开始：T63（合宿中）不进入，T64 进入
    #[test]
    fn endgame_window_starts_after_third_camp() {
        let mut game = crate::testing::sample_game_with_uma(106301);
        game.turn = 63;
        game.plan.camp_zone = true;
        game.plan.race = false;
        game.plan.ura_period = false;
        game.forced_rest = false;
        let cfg = game.config.deck.trainer.clone();
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(!model.ctx.endgame, "合宿中不进入末段窗口");

        game.turn = 64;
        game.plan.camp_zone = false;
        let model = Model::new(&game, &cfg).expect("模型");
        assert!(model.ctx.endgame, "第三年合宿结束时起进入末段窗口");
    }

    /// 友人出行满体满心情闲置惩罚：满体绝好调扣分；低体 / 掉心情 / 检查点紧迫豁免；scale=0 关闭；固定门槛 55 精确生效
    #[test]
    fn friend_outing_idle_penalty_applies_and_exempts() {
        let mut game = sample_game();
        game.turn = 10;
        game.plan = game.derive_plan();
        game.uma_mut().vital = 90;
        game.uma_mut().motivation = 5;
        assert!(
            !game.is_checkpoint_tight(FRIEND_OUTING_CHECKPOINT_HORIZON),
            "T10 不应处于检查点紧迫窗口"
        );

        let cfg_on = TrainerConfig {
            friend_outing_early: false,
            friend_outing_idle_scale: 1.0,
            friend_outing_idle_vital: 0,
            ..TrainerConfig::default()
        };

        let mut cfg_off = cfg_on.clone();
        cfg_off.friend_outing_idle_scale = 0.0;

        let penalized = Model::new(&game, &cfg_on)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let unpenalized = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert!(
            penalized < unpenalized - 100.0,
            "满体绝好调非检查点紧迫时应扣分: {penalized} vs {unpenalized}"
        );

        // 低体豁免
        game.uma_mut().vital = 30;
        let low_on = Model::new(&game, &cfg_on)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let low_off = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert_eq!(low_on, low_off, "低体应豁免满体惩罚");

        // 掉心情（motivation <= 4）豁免
        game.uma_mut().vital = 90;
        game.uma_mut().motivation = 4;
        let mood_on = Model::new(&game, &cfg_on)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let mood_off = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert_eq!(mood_on, mood_off, "干劲 <= 4 应豁免满体惩罚");

        // 检查点紧迫（is_checkpoint_tight(6)）豁免：T18 距 T23 检查点 5 回合且演目未达标
        game.turn = 18;
        game.plan = game.derive_plan();
        game.acts.level = [1; 5];
        game.uma_mut().vital = 90;
        game.uma_mut().motivation = 5;
        assert!(
            game.is_checkpoint_tight(FRIEND_OUTING_CHECKPOINT_HORIZON),
            "T18 Lv1 应命中检查点紧迫"
        );
        let tight_on = Model::new(&game, &cfg_on)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let tight_off = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert_eq!(tight_on, tight_off, "检查点紧迫时应豁免满体惩罚");

        // 默认固定门槛 55 精确生效：54 不扣，55 扣分
        game.turn = 10;
        game.plan = game.derive_plan();
        let cfg_fixed = TrainerConfig::default();
        assert_eq!(cfg_fixed.friend_outing_idle_vital, 55);
        game.uma_mut().vital = 54;
        let at_54 = Model::new(&game, &cfg_fixed)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let at_54_off = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert_eq!(at_54, at_54_off, "固定门槛 55 下 vital=54 不应扣分");

        game.uma_mut().vital = 55;
        let at_55 = Model::new(&game, &cfg_fixed)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let at_55_off = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert!(
            (at_55_off - at_55 - HIGH_VITAL_IDLE_PENALTY).abs() < 1e-6,
            "固定门槛 55 下 vital=55 应精确扣除基础闲置惩罚: diff={}",
            at_55_off - at_55
        );
    }

    /// 第 3 段（809052013）高体时能看到选项 2 收益，同时仍按选项 1 回体施加满体惩罚
    #[test]
    fn friend_outing_step3_sees_choice2_and_keeps_idle_penalty() {
        let mut game = sample_game();
        game.turn = 10;
        game.plan = game.derive_plan();
        game.friend.out_used = vec![true, true, false, false, false];
        game.uma_mut().vital = game.uma().max_vital;
        game.uma_mut().motivation = 5;

        let event = Data::get()
            .expect("数据已初始化")
            .events
            .friend_events
            .get("3")
            .expect("友人第 3 段事件");
        assert!(event.choices.len() >= 2, "友人第 3 段应有双选项");

        let cfg_off = TrainerConfig {
            friend_outing_early: false,
            friend_outing_idle_scale: 0.0,
            friend_outing_idle_vital: 0,
            ..TrainerConfig::default()
        };

        let model_off = Model::new(&game, &cfg_off).expect("模型");
        let c0 = model_off.event_choice_value(event.id, 0, &event.choices[0]);
        let c1 = model_off.event_choice_value(event.id, 1, &event.choices[1]);
        assert!(
            c1 > c0,
            "满体时第 3 段选项 2（三维/PT）期望应高于选项 1（回体）: c0={c0}, c1={c1}"
        );
        let val_off = model_off.action_value(&Action::FriendOuting);
        let expected_off = c1 + model_off.resource_value(&Action::FriendOuting);
        assert!(
            (val_off - expected_off).abs() < 1e-6,
            "friend_outing_value 应取全选项最优期望: val={val_off}, expected={expected_off}"
        );

        // 动态门槛下仍按选项 1 的大回体（base_vital=50）计算溢出门槛（clamp 到 50），vital=55 仍受惩罚
        game.uma_mut().vital = 55;
        let mut cfg_on = cfg_off.clone();
        cfg_on.friend_outing_idle_scale = 1.0;
        let val_on = Model::new(&game, &cfg_on)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        let val_off_55 = Model::new(&game, &cfg_off)
            .expect("模型")
            .action_value(&Action::FriendOuting);
        assert!(
            val_on < val_off_55 - 100.0,
            "第 3 段 vital=55 应按选项 1 回体门槛受满体惩罚: on={val_on}, off={val_off_55}"
        );
    }

    /// 纯变胖（`Ill::FAT`）保健室估值应随体力单调下降，高体时施加满体闲置惩罚
    #[test]
    fn clinic_value_fat_penalizes_high_vital() {
        let mut game = sample_game();
        game.uma_mut().flags.ill.insert(Ill::FAT);
        let cfg = TrainerConfig::default();

        game.uma_mut().vital = 30;
        let low = Model::new(&game, &cfg)
            .expect("模型")
            .action_value(&Action::Clinic);
        game.uma_mut().vital = 90;
        let high = Model::new(&game, &cfg)
            .expect("模型")
            .action_value(&Action::Clinic);
        assert!(
            low > high + 200.0 && high < 0.0,
            "纯变胖高体保健室应显著低于低体且为负: low={low}, high={high}"
        );
    }
}
