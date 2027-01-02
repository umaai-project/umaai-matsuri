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

use crate::advice_effect::AdviceSlotEffect;
use crate::advice_head::{
    ADVICE_FEAT_DIM, AdviceActInputs, AdviceGlobalInputs, AdviceHead, concat_slot_features,
    extract_act_features, extract_effect_features, extract_global_features,
};
use crate::deck_config::{AdviceWeights, TrainerConfig, ValueWeights};
use crate::game::advice::AdviceAssignment;
use crate::game::event::{EXTRA_TRAIN_EVENT_ID, KENSAN_EVENT_ID};
use crate::game::{Action, MatsuriGame, PersonOrigin, Stage};

/// 一次闪彩（友情训练）的额外价值
const SHINING_BONUS: f64 = 15.0;
/// 干劲动态估值的默认配置基准权重（用于保留各卡组 `weights.motivation` 的相对缩放）
const DEFAULT_MOTIVATION_WEIGHT: f64 = 10.93116;
/// 非 URA 期间固定白嫖 +1 干劲的剧本节点（合宿申し出 T11/T35/T59 与 URA 起点 T72）
const FREE_MOTIVATION_TURNS: [i32; 4] = [11, 35, 59, 72];
/// 干劲单级有效持续训练回合上限（折现/波动软上限）
const MOTIVATION_HORIZON_CAP: f64 = 8.0;
/// 兑现「追加稽古」掷中的额外价值
const KENSAN_TRIGGER_BONUS: f64 = 200.0;
/// 多亮起囤积的惩罚（亮起会锁人、降低其他位置期望人头）
const LIT_HOARD_PENALTY: f64 = 60.0;
/// 友人外出「尽早用完」策略的加分
const FRIEND_OUTING_EARLY_BONUS: f64 = 120.0;
/// 治病的保底价值（熬夜 / 懒惰 / 皮肤 / 偏头痛等强负面病位时）
const CLINIC_VALUE: f64 = 400.0;
/// 纯「不擅长练习」解病的满程折算上限（随剩余非 URA 回合线性衰减）
const BAD_TRAINER_CLINIC_MAX: f64 = 120.0;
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
/// 全程参考纯技能点（用于事件获得/失去切者时按剩余回合投影终局技能池收益）
const QIE_PROJ_FULL_GAME_PT: f64 = 9_500.0;
/// 全程参考累计灵感等级（与 `QIE_PROJ_FULL_GAME_PT` 配对投影终局折扣水位）
const QIE_PROJ_FULL_GAME_HINTS: f64 = 360.0;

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

/// 普通出行事件缓存（拆开常规 1..=3 档与 24 回合后条件叠加的抓娃娃事件）
struct NormalOutingCache {
    base: Vec<&'static EventData>,
    doll: Option<&'static EventData>,
    doll_prob: f64,
    base_vital: f64,
    doll_vital: f64,
}

fn event_expected_vital(event: &EventData) -> Option<f64> {
    let group = event.choices.first()?;
    let total_prob: f64 = group
        .iter()
        .map(|row| f64::from(row.prob.max(0)))
        .sum::<f64>();
    (total_prob > 0.0).then(|| {
        group
            .iter()
            .map(|row| f64::from(row.value.vital) * f64::from(row.prob.max(0)))
            .sum::<f64>()
            / total_prob
    })
}

fn normal_outing_cache() -> &'static NormalOutingCache {
    static CACHE: OnceLock<NormalOutingCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let Ok(data) = Data::get() else {
            return NormalOutingCache {
                base: Vec::new(),
                doll: None,
                doll_prob: 0.0,
                base_vital: 10.0,
                doll_vital: 0.0,
            };
        };
        let mut base = Vec::new();
        for idx in 1..=3 {
            let key = format!("normal_outing_{idx}");
            if let Some(ev) = data.events.system_events.get(&key) {
                base.push(ev);
            }
        }
        let doll = data.events.system_events.get("normal_outing_doll");
        let doll_prob = data.event_prob("doll").unwrap_or(0.0);
        let (mut sum, mut count) = (0.0, 0usize);
        for ev in &base {
            if let Some(v) = event_expected_vital(ev) {
                sum += v;
                count += 1;
            }
        }
        let base_vital = if count > 0 { sum / count as f64 } else { 10.0 };
        let doll_vital = doll.and_then(event_expected_vital).unwrap_or(0.0);
        NormalOutingCache {
            base,
            doll,
            doll_prob,
            base_vital,
            doll_vital,
        }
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
    unbonded_cards: [f64; 5],
    native_cards: [f64; 5],
    rem_ratio: [f64; 5],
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
    /// 干劲逐级跃迁的动态边际价值：`[1→2, 2→3, 3→4, 4→5]`（评分点）
    mot_step_values: [f64; 4],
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

mod model;

#[cfg(test)]
mod tests;
