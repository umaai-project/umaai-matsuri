//! 教诲系统：槽效果聚合 / 融合（転成）/ 分配枚举
//!
//! 数量与流程口径见 `docs/mechanism.md` §3.3 / §6.1：
//! 永远 5 槽（一槽一演目）；教え效果等级 = **绑定演目的 Lv**；效果只在该演目担当**参与**
//! 该训练时生效，且**按参与人数叠加**（絆 +3 平摊是例外，不按人数叠加）。
//! 融合（転成）= **新教诲效果（按绑定演目 Lv）+ 被消耗基础教诲的固定升级效果**（`fusion` 资产）。
//!
//! 分配：每窗口把 120 个全排列交给 `Trainer` 择优；默认行为 = 顺序分配、融合就地、401+801 硬约束。

use std::sync::OnceLock;

use anyhow::{Result, bail};
use umasim::game::Game;

use crate::data::{AdviceEffect, FusionEffectKind, MatsuriData};
use crate::deck_config::FusionPair;
use crate::diag;
use crate::game::MatsuriGame;

/// 单槽聚合后的教诲数值（已按绑定演目 Lv 取级；尚未按参与人数加权）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AdviceSlotEffect {
    /// 絆の教え：全编组卡 +N（平摊，不按人数叠加）
    pub relationship_gain: i32,
    /// 得意率 +N
    pub deyilv: i32,
    /// 灵感发生率 +N%
    pub hint_rate: i32,
    /// 助力：非友情训练效果 +N%
    pub non_friend_training_effect: i32,
    /// 助力：是否获得「助力の支え」
    pub support_assist: bool,
    /// 体力：演目稽古体力消耗 -N%
    pub keiko_vital_cost_drop: i32,
    /// 特化：主基础获得量 +N%
    pub main_gain: i32,
    /// 特化：训练上层基础上限 +N
    pub status_limit: i32,
    /// 研鑽：追加稽古发生率 +N%
    pub kensan_rate: i32,
    /// 協力：友情 +N%
    pub cooperate_friendship: i32,
    /// 協力：担当额外登场处数
    pub cooperate_split: i32,
    /// 不屈：体力 ≥N 时失败率 -100%（`None` = 无此教诲）
    pub fail_vital_threshold: Option<i32>,
    /// 演目稽古训练效果 +N%
    pub keiko_training_effect: i32,
    /// 両道：副基础获得量 +N%
    pub dual_sub_gain: i32,
    /// 転成 101：稽古主基础 +N%（参与人数加权）
    pub keiko_main_bonus: i32,
    /// 転成 101：合宿中每个担当额外登场处数
    pub camp_extra_person: i32,
    /// 転成 201：稽古友情 +N%
    pub keiko_friendship: i32,
    /// 転成 301：稽古灵感 Lv +N
    pub keiko_hint_level: i32,
}

/// 预计算的教诲与融合效果查表（建局一次算定，热路径 O(1) 直取）
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdviceLut {
    /// 单教诲效果：`[advice_idx 0..10][level_idx 0..10]`（对应 id 101..=1001）
    base: [[AdviceSlotEffect; 10]; 10],
    /// 融合组合效果：`[fused_idx 0..5][base_idx 0..5][level_idx 0..10]`（fused 601..=1001, base 101..=501）
    fused: [[[AdviceSlotEffect; 10]; 5]; 5],
}

impl AdviceLut {
    pub(crate) fn from_data(data: &MatsuriData) -> Self {
        let mut base = [[AdviceSlotEffect::default(); 10]; 10];
        for advice in &data.advices {
            if let Some(idx) = advice_id_index(advice.id) {
                for level in 1..=10 {
                    let mut eff = AdviceSlotEffect::default();
                    apply_advice(&mut eff, &advice.effect, level);
                    base[idx][level - 1] = eff;
                }
            }
        }
        let mut fusion_only = [AdviceSlotEffect::default(); 5];
        for fusion in &data.fusion {
            if let Some(idx) = base_advice_index(fusion.advice_id) {
                let mut eff = AdviceSlotEffect::default();
                apply_fusion(&mut eff, &fusion.effect);
                fusion_only[idx] = eff;
            }
        }
        let mut fused = [[[AdviceSlotEffect::default(); 10]; 5]; 5];
        for fi in 0..5 {
            for bi in 0..5 {
                for li in 0..10 {
                    let mut eff = base[fi + 5][li];
                    eff.add_assign(&fusion_only[bi]);
                    fused[fi][bi][li] = eff;
                }
            }
        }
        Self { base, fused }
    }
}

#[inline]
fn advice_id_index(id: i32) -> Option<usize> {
    if (101..=1001).contains(&id) && (id - 101) % 100 == 0 {
        Some(((id - 101) / 100) as usize)
    } else {
        None
    }
}

#[inline]
fn base_advice_index(id: i32) -> Option<usize> {
    if (101..=501).contains(&id) && (id - 101) % 100 == 0 {
        Some(((id - 101) / 100) as usize)
    } else {
        None
    }
}

#[inline]
fn fused_advice_index(id: i32) -> Option<usize> {
    if (601..=1001).contains(&id) && (id - 601) % 100 == 0 {
        Some(((id - 601) / 100) as usize)
    } else {
        None
    }
}

fn all_perms_120() -> &'static [AdviceAssignment; 120] {
    static PERMS: OnceLock<[AdviceAssignment; 120]> = OnceLock::new();
    PERMS.get_or_init(|| {
        let mut raw = Vec::with_capacity(120);
        let mut order = [0usize, 1, 2, 3, 4];
        permute(&mut order, 0, &mut raw);
        let mut arr = [AdviceAssignment([0; 5]); 120];
        arr.copy_from_slice(&raw);
        arr
    })
}

impl AdviceSlotEffect {
    /// 按参与人数缩放叠加（与调用 `count` 次 `add_assign` 逐位一致）
    #[inline]
    fn add_scaled(&mut self, other: &Self, count: i32) {
        self.relationship_gain = self.relationship_gain.max(other.relationship_gain);
        self.deyilv += other.deyilv * count;
        self.hint_rate += other.hint_rate * count;
        self.non_friend_training_effect += other.non_friend_training_effect * count;
        self.support_assist |= other.support_assist;
        self.keiko_vital_cost_drop += other.keiko_vital_cost_drop * count;
        self.main_gain += other.main_gain * count;
        self.status_limit += other.status_limit * count;
        self.kensan_rate += other.kensan_rate * count;
        self.cooperate_friendship += other.cooperate_friendship * count;
        self.cooperate_split = self.cooperate_split.max(other.cooperate_split);
        self.fail_vital_threshold = match (self.fail_vital_threshold, other.fail_vital_threshold) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (None, b) => b,
            (a, None) => a,
        };
        self.keiko_training_effect += other.keiko_training_effect * count;
        self.dual_sub_gain += other.dual_sub_gain * count;
        self.keiko_main_bonus += other.keiko_main_bonus * count;
        self.camp_extra_person = self.camp_extra_person.max(other.camp_extra_person);
        self.keiko_friendship += other.keiko_friendship * count;
        self.keiko_hint_level += other.keiko_hint_level * count;
    }

    /// 叠加另一槽的效果（参与人数加权时逐参与者累加）
    fn add_assign(&mut self, other: &Self) {
        self.relationship_gain = self.relationship_gain.max(other.relationship_gain);
        self.deyilv += other.deyilv;
        self.hint_rate += other.hint_rate;
        self.non_friend_training_effect += other.non_friend_training_effect;
        self.support_assist |= other.support_assist;
        self.keiko_vital_cost_drop += other.keiko_vital_cost_drop;
        self.main_gain += other.main_gain;
        self.status_limit += other.status_limit;
        self.kensan_rate += other.kensan_rate;
        self.cooperate_friendship += other.cooperate_friendship;
        self.cooperate_split = self.cooperate_split.max(other.cooperate_split);
        self.fail_vital_threshold = match (self.fail_vital_threshold, other.fail_vital_threshold) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (None, b) => b,
            (a, None) => a,
        };
        self.keiko_training_effect += other.keiko_training_effect;
        self.dual_sub_gain += other.dual_sub_gain;
        self.keiko_main_bonus += other.keiko_main_bonus;
        self.camp_extra_person = self.camp_extra_person.max(other.camp_extra_person);
        self.keiko_friendship += other.keiko_friendship;
        self.keiko_hint_level += other.keiko_hint_level;
    }
}

/// 一次训练参与者的教诲聚合（按参与担当人数加权；絆 +N 平摊只取一次）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ParticipantAdvice {
    /// 已按参与人数累加的效果
    pub effect: AdviceSlotEffect,
    /// 絆の教え +N（平摊；全编组卡，不按人数叠加；无则 0）
    pub relationship_gain: i32,
    /// 参与的担当人数（含分身占位；不含吾妻 / 理事长 / 记者 / NPC 之外的无关人头）
    pub participant_count: i32,
}

/// 教诲分配方案：`assign[act]` = 把「当前第几号教诲槽」分给该演目（0–4 的排列）
///
/// 决策接口：每个窗口把 120 个排列交给 `Trainer` 选（合并 120 候选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdviceAssignment(pub [u8; 5]);

impl AdviceAssignment {
    /// 展开成槽位下标数组（`[u8; 5]` → `[usize; 5]`）
    #[must_use]
    pub fn slots(self) -> [usize; 5] {
        self.0.map(usize::from)
    }

    /// 完整映射：`速←特化 耐←体力 ...`（在线输出用，不带 id）
    #[must_use]
    pub fn describe(&self, slots: &[i32; 5], fused: &[i32; 5]) -> String {
        const ACT_SHORT: [&str; 5] = ["速", "耐", "力", "根", "智"];
        self.0
            .iter()
            .enumerate()
            .map(|(act, slot)| {
                let slot = usize::from(*slot);
                let id = fused.get(slot).copied().unwrap_or(0);
                let id = if id == 0 {
                    slots.get(slot).copied().unwrap_or(0)
                } else {
                    id
                };
                format!(
                    "{}←{}",
                    ACT_SHORT.get(act).copied().unwrap_or("演目"),
                    advice_display_name(id)
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// 教诲展示名（不带 id）
#[must_use]
pub fn advice_display_name(id: i32) -> &'static str {
    const NAMES: [(i32, &str); 10] = [
        (101, "牵绊"),
        (201, "擅长率"),
        (301, "灵感"),
        (401, "助力"),
        (501, "体力"),
        (601, "特化"),
        (701, "研习"),
        (801, "协助"),
        (901, "不屈"),
        (1001, "兼修"),
    ];
    NAMES
        .iter()
        .find(|(known, _)| *known == id)
        .map_or("未分配", |(_, name)| *name)
}

impl MatsuriGame {
    /// 当前槽位的有效教诲布局：`速←特化 耐←体力 ...`
    #[must_use]
    pub fn advice_layout(&self) -> String {
        const AXES: [&str; 5] = ["速", "耐", "力", "根", "智"];
        (0..5)
            .map(|act| {
                let id = if self.advice.fused[act] != 0 {
                    self.advice.fused[act]
                } else {
                    self.advice.slots[act]
                };
                format!("{}←{}", AXES[act], advice_display_name(id))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// 当前窗口的预设落位（`AdvicePreset` 基础 id）映射为**融合后 id**
    ///
    /// `AdvicePreset` 是 act→基础 id；先按当前槽找到该基础 id，再取融合目标（无则基础）。
    #[must_use]
    pub fn preset_advice_ids(&self, window: usize) -> Option<[i32; 5]> {
        let preset = self.config.deck.advice.window(window)?;
        let mut out = [0i32; 5];
        for act in 0..5 {
            let slot = (0..5).find(|slot| self.advice.slots[*slot] == preset[act])?;
            out[act] = if self.advice.fused[slot] != 0 {
                self.advice.fused[slot]
            } else {
                preset[act]
            };
        }
        Some(out)
    }

    /// 候选方案应用后的有效 id（融合后优先，否则基础 id）
    #[must_use]
    pub fn effective_advice_ids(&self, assign: &AdviceAssignment) -> [i32; 5] {
        let mut applied = self.clone();
        if applied.apply_assignment(assign).is_err() {
            return [0; 5];
        }
        std::array::from_fn(|act| {
            if applied.advice.fused[act] != 0 {
                applied.advice.fused[act]
            } else {
                applied.advice.slots[act]
            }
        })
    }

    /// 候选方案应用后的有效布局（包含 401+801 硬约束）；用于在线展示
    #[must_use]
    pub fn effective_advice_layout(&self, assign: &AdviceAssignment) -> String {
        let mut applied = self.clone();
        applied.apply_assignment(assign).map_or_else(
            |_| assign.describe(&self.advice.slots, &self.advice.fused),
            |()| applied.advice_layout(),
        )
    }
}

impl std::fmt::Display for AdviceAssignment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for slot in self.0 {
            write!(f, "{}", char::from(b'0' + slot))?;
        }
        Ok(())
    }
}

/// 单步融合配对（基础教诲 → 転成目标；纯值 `Copy`，供嵌入 [`super::Action::ChooseFusion`]）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FusionStep {
    /// 被消耗的基础教诲 id（101–501）
    pub base: i32,
    /// 生成的転成教诲 id（601–1001）
    pub target: i32,
}

/// 单融合窗口的完整融合方案（T23 含 2 步、T47 含 3 步；纯栈 `Copy`，0 堆分配）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FusionPlan {
    /// 融合配对数组（前 `len` 项有效）
    pub pairs: [FusionStep; 3],
    /// 有效配对数（0–3）
    pub len: u8,
}

impl FusionPlan {
    /// 从配对切片构造融合方案（超过 3 项截断，调用方应保证长度 ≤ 3）
    #[must_use]
    pub fn from_steps(steps: &[FusionStep]) -> Self {
        let mut pairs = [FusionStep::default(); 3];
        let len = steps.len().min(3);
        pairs[..len].copy_from_slice(&steps[..len]);
        Self {
            pairs,
            len: len as u8,
        }
    }

    /// 从配置层的 `FusionPair` 切片构造融合方案
    #[must_use]
    pub fn from_pairs(steps: &[FusionPair]) -> Self {
        let mut pairs = [FusionStep::default(); 3];
        let len = steps.len().min(3);
        for (dst, src) in pairs[..len].iter_mut().zip(steps.iter().take(len)) {
            *dst = FusionStep {
                base: src.base,
                target: src.target,
            };
        }
        Self {
            pairs,
            len: len as u8,
        }
    }

    /// 有效融合配对切片
    #[must_use]
    pub fn as_slice(&self) -> &[FusionStep] {
        &self.pairs[..usize::from(self.len).min(3)]
    }

    /// 可读中文描述：`牵绊→特化 擅长率→研习`
    #[must_use]
    pub fn describe(&self) -> String {
        self.as_slice()
            .iter()
            .map(|step| {
                format!(
                    "{}→{}",
                    advice_display_name(step.base),
                    advice_display_name(step.target)
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl std::fmt::Display for FusionPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (idx, step) in self.as_slice().iter().enumerate() {
            if idx > 0 {
                write!(f, "+")?;
            }
            write!(f, "{}→{}", step.base, step.target)?;
        }
        Ok(())
    }
}

/// 递归枚举从 `bases` 中为 `targets` 选定有序无重复配对的全部单射（$P(|B|, |T|)$）
fn enumerate_fusion_injections(
    bases: &[i32],
    targets: &[i32],
    used: &mut [bool; 5],
    cur: &mut [FusionStep; 3],
    depth: usize,
    out: &mut Vec<FusionPlan>,
) {
    if depth == targets.len() {
        out.push(FusionPlan {
            pairs: *cur,
            len: depth as u8,
        });
        return;
    }
    let target = targets[depth];
    for (i, &base) in bases.iter().enumerate() {
        if used[i] {
            continue;
        }
        used[i] = true;
        cur[depth] = FusionStep { base, target };
        enumerate_fusion_injections(bases, targets, used, cur, depth + 1, out);
        used[i] = false;
    }
}

/// 融合窗口推算结果（只读中间结构，供 `apply_window_fusion` 与 `preset_fusion_plan` 共用）
#[derive(Default)]
struct ResolvedWindowFusion {
    preset: Vec<FusionPair>,
    applied: Vec<FusionPair>,
    substituted: Vec<(i32, i32, i32)>,
}

/// 一次融合窗口的落地结果（在线以帧内 fused 为准时的对账信息）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FusionOutcome {
    /// 本窗口预设目标当前的实际配对（含帧内已经融合、本次未再写入的部分）
    pub effective: Vec<FusionPair>,
    /// 本次实际写入的配对（帧内已融合的目标不在其中）
    pub applied: Vec<FusionPair>,
    /// 预设 base 已被实机抢先融合、改由别的 base 承接：`(预设 base, 实际 base, target)`
    pub substituted: Vec<(i32, i32, i32)>,
}

/// 基础教诲 `base` 当前所在的**未融合**槽位（纯函数：只读槽位与融合位，不吃局面）
fn unfused_act_of(slots: &[i32; 5], fused: &[i32; 5], base: i32) -> Option<usize> {
    (0..5).find(|act| slots[*act] == base && fused[*act] == 0)
}

impl MatsuriGame {
    /// 某演目槽位的聚合效果引用（热路径零拷贝直取预计算表；特殊 id 回退 `None`）
    #[inline]
    pub(crate) fn advice_slot_effect_ref(&self, act: usize) -> Option<&AdviceSlotEffect> {
        if !self.advice.acquired || act >= 5 {
            return None;
        }
        let level = self.acts.level[act].clamp(1, 10) as usize;
        let base = self.advice.slots[act];
        let fused = self.advice.fused[act];
        if fused != 0 {
            let (fi, bi) = (fused_advice_index(fused)?, base_advice_index(base)?);
            Some(&self.advice_lut.fused[fi][bi][level - 1])
        } else if base != 0 {
            let idx = advice_id_index(base)?;
            Some(&self.advice_lut.base[idx][level - 1])
        } else {
            None
        }
    }

    /// 某演目槽位的聚合效果（已按绑定演目 Lv 取级；未融合时 = 基础教诲效果）
    #[inline]
    pub(crate) fn advice_slot_effect(&self, act: usize) -> AdviceSlotEffect {
        if act >= 5 {
            return AdviceSlotEffect::default();
        }
        let level = self.acts.level[act].clamp(1, 10) as usize;
        self.advice_effect_of(act, level)
    }

    /// 任意槽位（`source` = 第几号槽）在指定「绑定演目 Lv」下的聚合效果
    ///
    /// 教诲分配估值用：槽内容与槽目前落在哪个演目无关，只看 `slots/fused` 与目标 Lv。
    #[inline]
    pub(crate) fn advice_effect_of(&self, source: usize, level: usize) -> AdviceSlotEffect {
        if !self.advice.acquired || source >= 5 {
            return AdviceSlotEffect::default();
        }
        let level = level.clamp(1, 10);
        let base = self.advice.slots[source];
        let fused = self.advice.fused[source];
        if fused != 0 {
            if let (Some(fi), Some(bi)) = (fused_advice_index(fused), base_advice_index(base)) {
                return self.advice_lut.fused[fi][bi][level - 1];
            }
            let mut out = AdviceSlotEffect::default();
            if let Some(advice) = self.data.advices.iter().find(|advice| advice.id == fused) {
                apply_advice(&mut out, &advice.effect, level);
            }
            if let Some(fusion) = self
                .data
                .fusion
                .iter()
                .find(|fusion| fusion.advice_id == base)
            {
                apply_fusion(&mut out, &fusion.effect);
            }
            return out;
        }
        if base != 0 {
            if let Some(idx) = advice_id_index(base) {
                return self.advice_lut.base[idx][level - 1];
            }
            let mut out = AdviceSlotEffect::default();
            if let Some(advice) = self.data.advices.iter().find(|advice| advice.id == base) {
                apply_advice(&mut out, &advice.effect, level);
            }
            return out;
        }
        AdviceSlotEffect::default()
    }

    /// 一次训练参与者的教诲聚合（遍历该训练位占位；按担当归集）
    pub(crate) fn participant_advice(&self, train: usize) -> ParticipantAdvice {
        let mut out = ParticipantAdvice::default();
        let Some(slot) = self.base.distribution.get(train) else {
            return out;
        };
        if !self.advice.acquired {
            for &index in slot {
                if index >= 0
                    && let Some(person) = self.persons.get(index as usize)
                    && person.act.is_some()
                {
                    out.participant_count += 1;
                }
            }
            return out;
        }
        let mut counts = [0i32; 5];
        for &index in slot {
            if index < 0 {
                continue;
            }
            let Some(person) = self.persons.get(index as usize) else {
                continue;
            };
            let Some(act) = person.act else {
                continue;
            };
            if act < 5 {
                counts[act] += 1;
            }
            out.participant_count += 1;
        }
        for (act, &count) in counts.iter().enumerate() {
            if count > 0 {
                if let Some(effect) = self.advice_slot_effect_ref(act) {
                    out.effect.add_scaled(effect, count);
                    out.relationship_gain = out.relationship_gain.max(effect.relationship_gain);
                } else {
                    let effect = self.advice_slot_effect(act);
                    out.effect.add_scaled(&effect, count);
                    out.relationship_gain = out.relationship_gain.max(effect.relationship_gain);
                }
            }
        }
        out
    }

    /// 用已统计的各演目参与人数聚合教诲（供单遍扫描复用；单演目 1 人直接零乘法拷贝）
    #[inline]
    pub(crate) fn aggregate_participant_advice(
        &self,
        counts: &[i32; 5],
        participant_count: i32,
    ) -> ParticipantAdvice {
        let mut out = ParticipantAdvice {
            effect: AdviceSlotEffect::default(),
            relationship_gain: 0,
            participant_count,
        };
        if !self.advice.acquired || participant_count == 0 {
            return out;
        }
        let mut first = true;
        for (act, &count) in counts.iter().enumerate() {
            if count <= 0 {
                continue;
            }
            if let Some(effect) = self.advice_slot_effect_ref(act) {
                if first && count == 1 {
                    out.effect = *effect;
                    out.relationship_gain = effect.relationship_gain;
                    first = false;
                } else {
                    out.effect.add_scaled(effect, count);
                    out.relationship_gain = out.relationship_gain.max(effect.relationship_gain);
                    first = false;
                }
            } else {
                let effect = self.advice_slot_effect(act);
                if first && count == 1 {
                    out.effect = effect;
                    out.relationship_gain = effect.relationship_gain;
                    first = false;
                } else {
                    out.effect.add_scaled(&effect, count);
                    out.relationship_gain = out.relationship_gain.max(effect.relationship_gain);
                    first = false;
                }
            }
        }
        out
    }

    /// turn 2：首次获得 5 个基础教诲，默认按「101→act0 … 501→act4」顺序落位
    pub(crate) fn acquire_advice(&mut self) {
        if self.advice.acquired {
            return;
        }
        self.advice.acquired = true;
        self.advice.slots = [101, 201, 301, 401, 501];
        self.advice.fused = [0; 5];
        diag!(
            "【教诲】T{} 首次授予 5 槽初始化 slots={:?}",
            self.turn(),
            self.advice.slots
        );
    }

    /// 融合（転成）就地生效：把 `base` 所在槽的教诲换成 `target`，保留基础 id 供升级效果查表
    ///
    /// 先整批校验再写入：任一配对失败时不留下半套融合状态。
    pub fn apply_fusion_pairs(&mut self, pairs: &[FusionPair]) -> Result<()> {
        if !self.advice.acquired {
            bail!("尚未获得教诲，不能融合");
        }
        let mut plan = Vec::with_capacity(pairs.len());
        let mut used = [false; 5];
        for pair in pairs {
            let Some(act) = (0..5).find(|act| self.advice.slots[*act] == pair.base && !used[*act])
            else {
                bail!("融合失败：基础教诲 {} 不在任何未融合槽位", pair.base);
            };
            if self.advice.fused[act] != 0 {
                bail!("融合失败：演目 {act} 的槽位已融合过");
            }
            used[act] = true;
            plan.push((act, pair.base, pair.target));
        }
        for (act, base, target) in plan {
            self.advice.fused[act] = target;
            diag!(
                "【教诲】T{} 融合 演目{}: {}→{}",
                self.turn(),
                act,
                base,
                target
            );
        }
        self.enforce_advice_constraints();
        Ok(())
    }

    /// 按预设与顶替次序推算指定窗口的待落地配对（纯只读；供 `apply_window_fusion` 与 `preset_fusion_plan` 共用）
    fn resolve_window_fusion(&self, window: usize) -> Result<ResolvedWindowFusion> {
        let fusion = &self.config.deck.fusion;
        let preset = if window == 2 {
            fusion.year2.clone()
        } else if window == 4 {
            fusion.year3.clone()
        } else {
            return Ok(ResolvedWindowFusion::default());
        };
        let order: Vec<i32> = fusion
            .year2
            .iter()
            .chain(fusion.year3.iter())
            .map(|pair| pair.base)
            .collect();
        let pending: Vec<FusionPair> = preset
            .iter()
            .copied()
            .filter(|pair| !self.advice.fused.contains(&pair.target))
            .collect();
        if pending.is_empty() {
            return Ok(ResolvedWindowFusion {
                preset,
                applied: Vec::new(),
                substituted: Vec::new(),
            });
        }
        let mut used: Vec<i32> = Vec::new();
        let mut chosen: Vec<Option<i32>> = vec![None; pending.len()];
        for (index, pair) in pending.iter().enumerate() {
            if unfused_act_of(&self.advice.slots, &self.advice.fused, pair.base).is_some()
                && !used.contains(&pair.base)
            {
                chosen[index] = Some(pair.base);
                used.push(pair.base);
            }
        }
        let mut substituted = Vec::new();
        for (index, pair) in pending.iter().enumerate() {
            if chosen[index].is_some() {
                continue;
            }
            let Some(base) = order.iter().copied().find(|base| {
                unfused_act_of(&self.advice.slots, &self.advice.fused, *base).is_some()
                    && !used.contains(base)
            }) else {
                bail!(
                    "融合窗口 {window} 落地失败：预设剩 {} 个目标，但未融合槽位只有 {} 个（fused={:?}）",
                    pending.len(),
                    self.advice
                        .fused
                        .iter()
                        .filter(|fused| **fused == 0)
                        .count(),
                    self.advice.fused
                );
            };
            chosen[index] = Some(base);
            used.push(base);
            substituted.push((pair.base, base, pair.target));
        }
        let mut applied = Vec::with_capacity(pending.len());
        for (pair, base) in pending.iter().zip(chosen) {
            if let Some(base) = base {
                applied.push(FusionPair {
                    base,
                    target: pair.target,
                });
            }
        }
        Ok(ResolvedWindowFusion {
            preset,
            applied,
            substituted,
        })
    }

    /// 融合窗口落地：以帧内 fused 为准，只补当前档预设里尚未生效的目标
    ///
    /// 在线实机由玩家自选配对：帧内已经融合的槽位既不回滚也不改写；本窗口剩下的目标
    /// 仍按当前档预设的目标顺序落位（实机与预设一致时与 apply_fusion_pairs 等价，
    /// 离线路径零差异）。预设 base 若已被实机抢先融合掉，则由配置里下一个仍未融合的
    /// 基础教诲承接，保证 801 等目标仍然出现（401+801 硬约束与槽效果都依赖它）。
    pub fn apply_window_fusion(&mut self, window: usize) -> Result<FusionOutcome> {
        let resolved = self.resolve_window_fusion(window)?;
        if resolved.preset.is_empty() {
            return Ok(FusionOutcome::default());
        }
        if resolved.applied.is_empty() {
            return Ok(FusionOutcome {
                effective: self.window_fusion_pairs(&resolved.preset),
                ..FusionOutcome::default()
            });
        }
        if !resolved.substituted.is_empty() {
            self.advice.fusion_substituted = true;
        }
        self.apply_fusion_pairs(&resolved.applied)?;
        Ok(FusionOutcome {
            effective: self.window_fusion_pairs(&resolved.preset),
            applied: resolved.applied,
            substituted: resolved.substituted,
        })
    }

    /// 枚举指定融合窗口（T23 窗口 2 / T47 窗口 4）的所有合法融合方案
    ///
    /// 尊重已融合槽位不回滚：以当前尚未融合的基础教诲（按 id 升序规范化）与本窗口尚未生效的
    /// 目标教诲做有序无重复单射（标准离线对局中 T23 为 $P(5,2)=20$、T47 为 $P(3,3)=6$）。
    #[must_use]
    pub fn fusion_candidates(&self, window: usize) -> Vec<FusionPlan> {
        if !self.advice.acquired {
            return Vec::new();
        }
        let preset = if window == 2 {
            &self.config.deck.fusion.year2
        } else if window == 4 {
            &self.config.deck.fusion.year3
        } else {
            return Vec::new();
        };
        let mut targets = [0i32; 3];
        let mut target_len = 0usize;
        for pair in preset {
            if !self.advice.fused.contains(&pair.target) && target_len < 3 {
                targets[target_len] = pair.target;
                target_len += 1;
            }
        }
        if target_len == 0 {
            return Vec::new();
        }
        let mut bases = [0i32; 5];
        let mut base_len = 0usize;
        for act in 0..5 {
            if self.advice.fused[act] == 0 && self.advice.slots[act] != 0 {
                bases[base_len] = self.advice.slots[act];
                base_len += 1;
            }
        }
        if base_len < target_len {
            return Vec::new();
        }
        bases[..base_len].sort_unstable();
        let mut out = Vec::with_capacity(if target_len == 2 { 20 } else { 6 });
        let mut used = [false; 5];
        let mut cur = [FusionStep::default(); 3];
        enumerate_fusion_injections(
            &bases[..base_len],
            &targets[..target_len],
            &mut used,
            &mut cur,
            0,
            &mut out,
        );
        out
    }

    /// 当前融合窗口对应的预设方案（含前置非预设融合后的自动顶替结果，供手写基策与 `hand_index` 匹配）
    #[must_use]
    pub fn preset_fusion_plan(&self, window: usize) -> Option<FusionPlan> {
        let resolved = self.resolve_window_fusion(window).ok()?;
        if resolved.applied.is_empty() || resolved.applied.len() > 3 {
            return None;
        }
        Some(FusionPlan::from_pairs(&resolved.applied))
    }

    /// 应用一条融合方案（纯栈转换，不消耗随机流，并在结束后执行 401+801 硬约束）
    pub fn apply_fusion_plan(&mut self, plan: &FusionPlan) -> Result<()> {
        let steps = plan.as_slice();
        if steps.is_empty() {
            return Ok(());
        }
        let mut pairs = [FusionPair { base: 0, target: 0 }; 3];
        for (dst, src) in pairs[..steps.len()].iter_mut().zip(steps.iter()) {
            *dst = FusionPair {
                base: src.base,
                target: src.target,
            };
        }
        self.apply_fusion_pairs(&pairs[..steps.len()])
    }

    /// 本窗口预设目标当前绑定的基础教诲（含帧内已融合的部分；供展示）
    fn window_fusion_pairs(&self, preset: &[FusionPair]) -> Vec<FusionPair> {
        preset
            .iter()
            .filter_map(|pair| {
                (0..5)
                    .find(|act| self.advice.fused[*act] == pair.target)
                    .map(|act| FusionPair {
                        base: self.advice.slots[act],
                        target: pair.target,
                    })
            })
            .collect()
    }

    /// 本教诲窗口是否融合窗口（`[fusion]` 预设：第 2 年窗口 2 / 第 3 年窗口 4）
    #[must_use]
    pub fn is_fusion_window(&self, window: usize) -> bool {
        matches!(window, 2 | 4)
    }

    /// 当前局面是否偏离当前卡组档的预设教诲路线
    ///
    /// 命中以下任一条件即视为偏离：
    /// 1. 融合偏离：`apply_window_fusion` 发生顶替（`advice.fusion_substituted`），或当前已生效的
    ///    `(base, target)` 転成对不在当前档 `[fusion]` 预设内（含在线帧还原自选融合）；
    /// 2. 卡组构成回落：当前 5 类训练卡构成未命中专属 `[decks.<name>]` 档、回落到 `default`
    ///    且不等于标准默认构成 `[2, 1, 1, 0, 1]`（例如 3 速 `[3,1,0,0,1]` 或 3 智 `[1,0,1,0,3]`）。
    #[must_use]
    pub fn is_route_deviated(&self) -> bool {
        const DEFAULT_DECK_COMP: [usize; 5] = [2, 1, 1, 0, 1];
        if self.advice.fusion_substituted {
            return true;
        }
        let fusion = &self.config.deck.fusion;
        for (&base, &target) in self.advice.slots.iter().zip(self.advice.fused.iter()) {
            if target != 0 {
                let matches_preset = fusion
                    .year2
                    .iter()
                    .chain(fusion.year3.iter())
                    .any(|pair| pair.base == base && pair.target == target);
                if !matches_preset {
                    return true;
                }
            }
        }
        let mut comp = [0usize; 5];
        let mut training = 0usize;
        for card in &self.base.deck {
            if (0..5).contains(&card.card_type) {
                comp[card.card_type as usize] += 1;
                training += 1;
            }
        }
        training == 5 && !self.config.decks.has_dedicated_comp(comp) && comp != DEFAULT_DECK_COMP
    }

    /// 分配硬约束：401+801 必须落在**担当数最多**的演目（并列取先头）
    pub(crate) fn enforce_advice_constraints(&mut self) {
        let Some(source) = (0..5).find(|act| self.advice.fused[*act] == 801) else {
            return;
        };
        let Some(target) = self.advice_constraint_target() else {
            return;
        };
        if target != source {
            self.swap_advice_slots(source, target);
            diag!(
                "【教诲】T{} 401+801 硬约束 交换演目 {source}↔{target}",
                self.turn()
            );
        }
    }

    /// 401+801 硬约束的目标演目：担当人数最多者（并列取下标小者）
    ///
    /// 抽出来给局部模拟复用（[`Self::effective_assignment`]），避免每次重扫人头。
    fn advice_constraint_target(&self) -> Option<usize> {
        let counts: [usize; 5] = std::array::from_fn(|act| {
            self.persons
                .iter()
                .filter(|person| person.act == Some(act))
                .count()
        });
        (0..5).max_by_key(|act| (counts[*act], usize::MAX - *act))
    }

    /// 交换两个演目的教诲槽（槽内容 = base + fused 成对移动）
    fn swap_advice_slots(&mut self, a: usize, b: usize) {
        self.advice.slots.swap(a, b);
        self.advice.fused.swap(a, b);
    }

    /// 枚举 5 个教诲槽在 5 个演目上的全排列，**应用 401+801 硬约束后按有效布局去重**
    ///
    /// 无 801 的窗口（T2/T11/T23/T35）仍为 120；T47/T59 有 801 时，
    /// 120 个原始排列会折叠为 5! / 5 = 24 个有效布局。去重后再交给剪枝 / 搜索。
    pub(crate) fn assignment_candidates(&self) -> Vec<AdviceAssignment> {
        let perms = all_perms_120();
        let fused = self.advice.fused;
        let Some(slot_801) = (0..5).find(|&slot| fused[slot] == 801) else {
            // 无 801 硬约束时 120 个排列全部有效且互异，直接拷贝静态表
            let all_distinct = (0..5).all(|i| {
                ((i + 1)..5).all(|j| {
                    !(self.advice.slots[i] == self.advice.slots[j] && fused[i] == fused[j])
                })
            });
            if all_distinct {
                return perms.to_vec();
            }
            let mut seen = [false; 625];
            let mut out = Vec::with_capacity(120);
            for &assign in perms {
                if let Some(eff) = self.effective_assignment(assign, None) {
                    let key = usize::from(eff.0[0]) * 125
                        + usize::from(eff.0[1]) * 25
                        + usize::from(eff.0[2]) * 5
                        + usize::from(eff.0[3]);
                    if !seen[key] {
                        seen[key] = true;
                        out.push(eff);
                    }
                }
            }
            return out;
        };
        let target = self.advice_constraint_target();
        let all_distinct = (0..5).all(|i| {
            ((i + 1)..5)
                .all(|j| !(self.advice.slots[i] == self.advice.slots[j] && fused[i] == fused[j]))
        });
        let mut seen = [false; 625];
        let mut out = Vec::with_capacity(24);
        if all_distinct {
            for &assign in perms {
                let mut eff = assign.0;
                if let Some(t) = target
                    && usize::from(eff[t]) != slot_801
                    && let Some(pos) = (0..5).find(|&act| usize::from(eff[act]) == slot_801)
                {
                    eff.swap(t, pos);
                }
                let key = usize::from(eff[0]) * 125
                    + usize::from(eff[1]) * 25
                    + usize::from(eff[2]) * 5
                    + usize::from(eff[3]);
                if !seen[key] {
                    seen[key] = true;
                    out.push(AdviceAssignment(eff));
                }
            }
            return out;
        }
        for &assign in perms {
            if let Some(eff) = self.effective_assignment(assign, target) {
                let key = usize::from(eff.0[0]) * 125
                    + usize::from(eff.0[1]) * 25
                    + usize::from(eff.0[2]) * 5
                    + usize::from(eff.0[3]);
                if !seen[key] {
                    seen[key] = true;
                    out.push(eff);
                }
            }
        }
        out
    }

    /// 原始排列应用一次分配（含硬约束）后的有效排列：`有效[act] = 源槽下标`
    ///
    /// 只对教诲两排做**局部模拟**：早期版本每个候选 `self.clone()` 整局，120 个候选
    /// × 数千 rollout 把机制成本抬高十几倍（`bench allocs` 单回合 End 段 600+ 次分配）。
    fn effective_assignment(
        &self,
        assign: AdviceAssignment,
        target: Option<usize>,
    ) -> Option<AdviceAssignment> {
        let mut seen = [false; 5];
        for source in assign.slots() {
            if source >= 5 || std::mem::replace(&mut seen[source], true) {
                return None;
            }
        }
        let slots = self.advice.slots;
        let fused = self.advice.fused;
        let mut placed_slots = [0i32; 5];
        let mut placed_fused = [0i32; 5];
        for (act, source) in assign.slots().into_iter().enumerate() {
            placed_slots[act] = slots[source];
            placed_fused[act] = fused[source];
        }
        // 硬约束同 [`Self::enforce_advice_constraints`]：801 换到担当最多的演目
        if let Some(source) = (0..5).find(|act| placed_fused[*act] == 801)
            && let Some(target) = target
            && target != source
        {
            placed_slots.swap(source, target);
            placed_fused.swap(source, target);
        }
        let mut out = [0u8; 5];
        for act in 0..5 {
            let source = (0..5).find(|source| {
                slots[*source] == placed_slots[act] && fused[*source] == placed_fused[act]
            })?;
            out[act] = source as u8;
        }
        Some(AdviceAssignment(out))
    }

    /// 在线决策接口：当前局面的 120 个分配候选（`Action::AssignAdvice`）
    ///
    /// 与 [`decide_advice_assignment`] 用同一套枚举；调用方负责先补初始槽 / 应用融合。
    #[must_use]
    pub fn advice_actions(&self) -> Vec<super::Action> {
        self.assignment_candidates()
            .into_iter()
            .map(super::Action::AssignAdvice)
            .collect()
    }

    /// 诊断接口：返回全部 5! = 120 个未受 `801` 锁定折叠的分配排列，并标记是否满足 `801` 约束
    ///
    /// 无 `801` 槽位（T2/T11/T23/T35）时第二项恒为 `true`；有 `801` 槽位（T47/T59）时仅当
    /// `801` 落在担当人数最多演目时为 `true`（恰好 24 项）。仅用于离线全 120 漏剪与 801 审计。
    #[must_use]
    pub fn advice_assignments_unconstrained(&self) -> Vec<(AdviceAssignment, bool)> {
        let perms = all_perms_120();
        let slot_801 = (0..5).find(|&slot| self.advice.fused[slot] == 801);
        let target_801 = slot_801.and_then(|_| self.advice_constraint_target());
        perms
            .iter()
            .map(|&perm| {
                let respects_801 = match (slot_801, target_801) {
                    (Some(s), Some(t)) => usize::from(perm.0[t]) == s,
                    _ => true,
                };
                (perm, respects_801)
            })
            .collect()
    }

    /// 诊断接口：直接应用分配排列而不强制触发 `801` 槽位换位（仅用于全 120 离线对照 rollout）
    pub fn apply_assignment_unconstrained(&mut self, assign: &AdviceAssignment) -> Result<()> {
        let mut seen = [false; 5];
        for source in assign.slots() {
            if source >= 5 {
                bail!("分配方案槽位越界: {source}（应为 0–4）");
            }
            if std::mem::replace(&mut seen[source], true) {
                bail!("分配方案槽位重复: {source}");
            }
        }
        let slots = self.advice.slots;
        let fused = self.advice.fused;
        for (act, source) in assign.slots().into_iter().enumerate() {
            self.advice.slots[act] = slots[source];
            self.advice.fused[act] = fused[source];
        }
        Ok(())
    }

    /// 应用一个分配方案（`assign[act]` = 当前第几号教诲槽；必须是 0–4 的排列）
    pub(crate) fn apply_assignment(&mut self, assign: &AdviceAssignment) -> Result<()> {
        let mut seen = [false; 5];
        for source in assign.slots() {
            if source >= 5 {
                bail!("分配方案槽位越界: {source}（应为 0–4）");
            }
            if std::mem::replace(&mut seen[source], true) {
                bail!("分配方案槽位重复: {source}");
            }
        }
        let slots = self.advice.slots;
        let fused = self.advice.fused;
        for (act, source) in assign.slots().into_iter().enumerate() {
            self.advice.slots[act] = slots[source];
            self.advice.fused[act] = fused[source];
        }
        self.enforce_advice_constraints();
        diag!(
            "【教诲】T{} 分配 slots={:?} fused={:?}",
            self.turn(),
            self.advice.slots,
            self.advice.fused
        );
        Ok(())
    }

    /// 教诲分配决策：把 120 个候选交给 `Trainer`，应用选中方案
    ///
    /// 决策只走决策流（`decision`），不消耗结算随机；`Trainer` 确定性选择时回放可复现。
    pub(crate) fn decide_advice_assignment<T: umasim::game::Trainer<Self>>(
        &mut self,
        trainer: &T,
        decision: &mut rand::rngs::StdRng,
    ) -> Result<()> {
        let candidates = self.assignment_candidates();
        let actions: Vec<super::Action> = candidates
            .iter()
            .map(|assign| super::Action::AssignAdvice(*assign))
            .collect();
        let index = trainer.select_action(self, &actions, decision)?;
        let Some(super::Action::AssignAdvice(assign)) = actions.get(index) else {
            bail!("教诲分配决策返回了下标 {index}，但候选不是分配方案");
        };
        diag!(
            "【教诲】T{} 分配决策 方案 {}",
            self.turn(),
            assign.slots().map(|slot| slot.to_string()).join("")
        );
        self.apply_assignment(assign)
    }

    /// 找「研鑽（701）」当前所在演目（至多一个）
    pub(crate) fn kensan_act(&self) -> Option<usize> {
        if !self.advice.acquired {
            return None;
        }
        (0..5).find(|act| self.advice.fused[*act] == 701)
    }

    /// 本回合研鑽追加稽古是否掷中（`Begin` 用策略流预掷；掷中后未点对应训练即作废）
    pub(crate) fn roll_kensan(&mut self, rng: &mut impl rand::Rng) {
        self.kensan_pending = false;
        let Some(act) = self.kensan_act() else {
            return;
        };
        let rate = self.advice_slot_effect_ref(act).map_or_else(
            || self.advice_slot_effect(act).kensan_rate,
            |e| e.kensan_rate,
        );
        if rate > 0 {
            self.kensan_pending = rng.random_bool(rate as f64 / 100.0);
            // 只记掷中（未中是每回合例行判定，记了反而埋没关键变化）
            if self.kensan_pending {
                diag!("【追加稽古】T{} 演目{} 掷中（{}%）", self.turn(), act, rate);
            }
        }
    }
}

/// 把一档教诲效果并入槽聚合
fn apply_advice(out: &mut AdviceSlotEffect, effect: &AdviceEffect, level: usize) {
    let index = level.saturating_sub(1);
    match effect {
        AdviceEffect::Friendship { levels } => {
            let row = &levels[index];
            out.relationship_gain = out.relationship_gain.max(row.gauge);
            out.keiko_main_bonus += row.keiko_main_bonus;
        }
        AdviceEffect::Deyilv { levels } => out.deyilv += levels[index].deyilv,
        AdviceEffect::Hint { levels } => out.hint_rate += levels[index].hint_rate,
        AdviceEffect::Assist { levels } => {
            let row = &levels[index];
            out.non_friend_training_effect += row.training_effect;
            out.support_assist |= row.support_assist;
        }
        AdviceEffect::Vital { levels } => {
            out.keiko_vital_cost_drop += levels[index].keiko_vital_cost_drop;
        }
        AdviceEffect::Special { levels } => {
            let row = &levels[index];
            out.main_gain += row.main_gain;
            out.status_limit += row.status_limit;
        }
        AdviceEffect::Kensan { levels } => out.kensan_rate += levels[index].rate,
        AdviceEffect::Cooperate { levels } => {
            let row = &levels[index];
            out.cooperate_friendship += row.friendship;
            out.cooperate_split = out.cooperate_split.max(row.split);
        }
        AdviceEffect::Unyielding { levels } => {
            let row = &levels[index];
            out.fail_vital_threshold = match out.fail_vital_threshold {
                Some(threshold) => Some(threshold.min(row.fail_vital_threshold)),
                None => Some(row.fail_vital_threshold),
            };
            out.keiko_training_effect += row.keiko_training_effect;
        }
        AdviceEffect::Dual { levels } => {
            let row = &levels[index];
            out.dual_sub_gain += row.sub_gain;
            out.keiko_training_effect += row.keiko_training_effect;
        }
    }
}

/// 把被消耗基础教诲的固定転成升级效果并入槽聚合
fn apply_fusion(out: &mut AdviceSlotEffect, effect: &FusionEffectKind) {
    match effect {
        FusionEffectKind::Friendship {
            keiko_main_bonus,
            camp_extra_person,
        } => {
            out.keiko_main_bonus += keiko_main_bonus;
            out.camp_extra_person = out.camp_extra_person.max(*camp_extra_person);
        }
        FusionEffectKind::Deyilv {
            deyilv,
            keiko_friendship,
        } => {
            out.deyilv += deyilv;
            out.keiko_friendship += keiko_friendship;
        }
        FusionEffectKind::Hint {
            hint_rate,
            hint_level,
        } => {
            out.hint_rate += hint_rate;
            out.keiko_hint_level += hint_level;
        }
        FusionEffectKind::Assist {
            training_effect,
            support_assist,
        } => {
            out.non_friend_training_effect += training_effect;
            out.support_assist |= support_assist;
        }
        FusionEffectKind::Vital {
            keiko_vital_cost_drop,
        } => out.keiko_vital_cost_drop += keiko_vital_cost_drop,
    }
}

/// 生成 `order` 从 `k` 起的全排列（5! = 120；由 `assignment_candidates` 使用）
fn permute(order: &mut [usize; 5], k: usize, out: &mut Vec<AdviceAssignment>) {
    if k == order.len() {
        out.push(AdviceAssignment(order.map(|slot| slot as u8)));
        return;
    }
    for i in k..order.len() {
        order.swap(k, i);
        permute(order, k + 1, out);
        order.swap(k, i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permutation_count_and_uniqueness() {
        let mut order = [0usize, 1, 2, 3, 4];
        let mut out = Vec::new();
        permute(&mut order, 0, &mut out);
        assert_eq!(out.len(), 120, "5 槽全排列应为 120");
        let mut sorted = out.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 120, "120 个排列应互不相同");
        assert!(out.contains(&AdviceAssignment([0, 1, 2, 3, 4])));
        assert!(out.contains(&AdviceAssignment([4, 3, 2, 1, 0])));
    }

    /// 找一个人头下标（按担当演目 + 来源过滤）
    fn person_of_act(game: &MatsuriGame, act: usize, nth: usize) -> usize {
        game.persons
            .iter()
            .enumerate()
            .filter(|(_, person)| person.act == Some(act))
            .map(|(index, _)| index)
            .nth(nth)
            .expect("该演目的担当人数不足")
    }

    #[test]
    fn slot_effect_uses_bound_act_level() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.acts.level = [1, 3, 5, 7, 10];
        let slot0 = game.advice_slot_effect(0);
        assert_eq!(slot0.relationship_gain, 3, "絆の教え Lv1 的 +3");
        assert_eq!(slot0.keiko_main_bonus, 3);
        let expect_deyilv = match &game.data.advices[1].effect {
            AdviceEffect::Deyilv { levels } => levels[2].deyilv,
            other => panic!("201 应为得意率教诲: {other:?}"),
        };
        assert_eq!(
            game.advice_slot_effect(1).deyilv,
            expect_deyilv,
            "得意率效果按绑定演目 Lv 取级"
        );
        let slot4 = game.advice_slot_effect(4);
        assert!(
            slot4.keiko_vital_cost_drop > 0,
            "体力教え Lv10 应有稽古体力下降"
        );
    }

    #[test]
    fn fusion_adds_new_and_upgraded_effects() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [601, 0, 0, 0, 0];
        game.acts.level = [1; 5];
        let slot0 = game.advice_slot_effect(0);
        let expect_main = match &game.data.advices[5].effect {
            AdviceEffect::Special { levels } => levels[0].main_gain,
            other => panic!("601 应为特化教诲: {other:?}"),
        };
        assert_eq!(slot0.main_gain, expect_main, "転成后新教诲（特化 Lv1）");
        assert_eq!(slot0.keiko_main_bonus, 15, "転成 101 的固定升级效果");
        assert_eq!(slot0.camp_extra_person, 1, "転成 101 的合宿额外人数");
        assert_eq!(
            slot0.relationship_gain, 0,
            "基础教诲 101 已被消耗，不再给 +3"
        );
    }

    #[test]
    fn participant_advice_stacks_by_count() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.acts.level = [1; 5];
        let first = person_of_act(&game, 0, 0);
        let second = person_of_act(&game, 0, 1);
        let other = person_of_act(&game, 1, 0);
        game.base.distribution = vec![
            vec![first as i32, second as i32, other as i32],
            vec![],
            vec![],
            vec![],
            vec![],
        ];
        let advice = game.participant_advice(0);
        assert_eq!(advice.participant_count, 3);
        assert_eq!(advice.relationship_gain, 3, "絆 +3 平摊、不按人数叠加");
        assert_eq!(
            advice.effect.keiko_main_bonus, 6,
            "絆的稽古主基础按参与人数叠加（2 名 act0 担当 × 3）"
        );
        assert_eq!(
            advice.effect.non_friend_training_effect, 0,
            "参与的训练非友情时才有助力"
        );
    }

    #[test]
    fn assignment_candidates_enumerate_and_apply() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0; 5];
        let candidates = game.assignment_candidates();
        assert_eq!(candidates.len(), 120, "5 槽全排列 120");
        assert_eq!(
            candidates[0],
            AdviceAssignment([0, 1, 2, 3, 4]),
            "首个排列 = 保持现状"
        );
        game.apply_assignment(&AdviceAssignment([4, 3, 2, 1, 0]))
            .expect("合法排列");
        assert!(
            game.apply_assignment(&AdviceAssignment([0, 0, 1, 2, 3]))
                .is_err(),
            "重复槽位应报错"
        );
        assert_eq!(game.advice.slots, [501, 401, 301, 201, 101]);
    }

    #[test]
    fn enforce_801_on_most_assigned_act() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0, 0, 801, 0, 0];
        game.enforce_advice_constraints();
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
            .unwrap();
        let slot = (0..5).find(|act| game.advice.fused[*act] == 801).unwrap();
        assert_eq!(
            slot, target,
            "401+801 必须落在担当数最多的演目（{counts:?}）"
        );
    }

    #[test]
    fn kensan_act_found_after_fusion() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0, 701, 0, 0, 0];
        assert_eq!(game.kensan_act(), Some(1));
    }

    #[test]
    fn advice_effect_aggregation() {
        let levels = vec![
            crate::data::FriendshipLevel {
                gauge: 3,
                keiko_main_bonus: 3
            };
            10
        ];
        let mut out = AdviceSlotEffect::default();
        apply_advice(&mut out, &AdviceEffect::Friendship { levels }, 1);
        assert_eq!(out.relationship_gain, 3);
        assert_eq!(out.keiko_main_bonus, 3);
        // 参与人数加权：两槽叠加
        let mut total = AdviceSlotEffect::default();
        total.add_assign(&out);
        total.add_assign(&out);
        assert_eq!(total.relationship_gain, 3, "絆 +3 不按人数叠加");
        assert_eq!(total.keiko_main_bonus, 6, "稽古主基础按参与人数叠加");
    }

    #[test]
    fn fusion_failure_leaves_slots_untouched() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0; 5];
        // 第二组重复使用已被占用的基础教诲：整批校验应失败且不写入
        let pairs = vec![
            FusionPair {
                base: 101,
                target: 601,
            },
            FusionPair {
                base: 101,
                target: 701,
            },
        ];
        assert!(game.apply_fusion_pairs(&pairs).is_err());
        assert_eq!(game.advice.fused, [0; 5], "融合失败不应留下半态");
    }

    /// 实机按预设融合时，窗口落地与预设逐位一致且没有对账提示
    #[test]
    fn window_fusion_matches_preset() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 501, 301, 401];
        game.advice.fused = [0; 5];
        let outcome = game.apply_window_fusion(2).expect("融合");
        assert_eq!(
            outcome.applied,
            vec![
                FusionPair {
                    base: 101,
                    target: 601
                },
                FusionPair {
                    base: 201,
                    target: 701
                },
            ]
        );
        assert!(
            outcome.substituted.is_empty(),
            "预设与实机一致时不应有对账提示"
        );
        assert_eq!(outcome.effective.len(), 2, "实际配对应覆盖本窗口两个目标");
    }

    /// 同一窗口重复落地不再写入（帧内已融合的目标直接跳过）
    #[test]
    fn window_fusion_is_idempotent() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 501, 301, 401];
        game.advice.fused = [0; 5];
        game.apply_window_fusion(2).expect("首次融合");
        let second = game.apply_window_fusion(2).expect("重复融合不应报错");
        assert!(second.applied.is_empty(), "已融合的目标不应再写一次");
        assert_eq!(second.effective.len(), 2, "已融合目标仍应出现在实际配对里");
    }

    /// 实机抢先融合了预设留给第 3 年的基础教诲：剩余目标由未融合槽位顶替，不报错
    #[test]
    fn window_fusion_substitutes_base_taken_by_frame() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        // 实机 T23 自选了 101→601 / 201→701，而档预设第 3 年要 201→801
        game.advice.slots = [101, 201, 501, 301, 401];
        game.advice.fused = [601, 701, 0, 0, 0];
        let mut params = (*game.config.deck).clone();
        params.fusion.year2 = vec![
            FusionPair {
                base: 501,
                target: 601,
            },
            FusionPair {
                base: 101,
                target: 701,
            },
        ];
        params.fusion.year3 = vec![
            FusionPair {
                base: 201,
                target: 801,
            },
            FusionPair {
                base: 301,
                target: 901,
            },
            FusionPair {
                base: 401,
                target: 1001,
            },
        ];
        game.config.deck = std::sync::Arc::new(params);
        let outcome = game.apply_window_fusion(4).expect("应容忍实机配对");
        assert_eq!(
            outcome.substituted,
            vec![(201, 501, 801)],
            "被实机抢先融合的 base 应由下一个未融合槽位顶替"
        );
        assert_eq!(
            outcome
                .applied
                .iter()
                .map(|pair| pair.target)
                .collect::<Vec<_>>(),
            vec![801, 901, 1001]
        );
        assert!(
            game.advice.fused.contains(&801),
            "801 必须仍在场：401+801 硬约束依赖它"
        );
    }

    #[test]
    fn fusion_candidates_enumerate_t23_20_and_t47_6_and_partial() {
        let mut game = crate::testing::sample_game();
        game.acquire_advice();
        // 打乱槽序以验证规范化顺序不依赖 slots 排列
        game.advice.slots = [301, 501, 101, 401, 201];
        let t23 = game.fusion_candidates(2);
        assert_eq!(t23.len(), 20, "T23 应枚举 P(5,2)=20 个融合方案");
        let unique: std::collections::HashSet<_> = t23.iter().copied().collect();
        assert_eq!(unique.len(), 20, "T23 方案应全部互异");
        let preset_t23 = game.preset_fusion_plan(2).expect("T23 预设方案");
        assert!(t23.contains(&preset_t23), "T23 候选应包含预设方案");

        // 选取一个非预设 T23 方案（如 301→601, 401→701）落地后，T47 仍应合法枚举 6 个方案且预设顶替在候选中
        let alt_t23 = t23
            .iter()
            .copied()
            .find(|p| *p != preset_t23)
            .expect("非预设方案");
        game.apply_fusion_plan(&alt_t23).expect("应用非预设 T23");
        assert!(game.is_route_deviated(), "非预设融合应标记路线偏离");
        let t47 = game.fusion_candidates(4);
        assert_eq!(t47.len(), 6, "T47 应枚举 P(3,3)=6 个融合方案");
        let preset_t47 = game.preset_fusion_plan(4).expect("T47 顶替预设方案");
        assert!(
            t47.contains(&preset_t47),
            "T47 候选应包含自动顶替后的预设方案"
        );
        game.apply_fusion_plan(&preset_t47).expect("应用 T47 方案");
        assert!(
            game.advice.fused.iter().all(|&f| f != 0),
            "T47 后全部 5 槽已融合"
        );
        assert!(
            game.fusion_candidates(4).is_empty(),
            "全部已融合后再枚举为空"
        );

        // 部分融合：仅预融 601 时，T23 仅剩 1 个目标 (701) × 4 个未融基础 = 4 候选
        let mut partial = crate::testing::sample_game();
        partial.acquire_advice();
        partial.advice.fused[0] = 601;
        let partial_cands = partial.fusion_candidates(2);
        assert_eq!(
            partial_cands.len(),
            4,
            "已融 601 时 T23 应枚举 4 个补齐方案"
        );
        assert!(
            partial_cands
                .iter()
                .all(|p| p.as_slice().len() == 1 && p.as_slice()[0].target == 701)
        );
    }
}

#[cfg(test)]
mod label_tests {
    use super::AdviceAssignment;

    #[test]
    fn assignment_candidates_dedupe_after_801() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0, 0, 0, 0, 801];
        let candidates = game.assignment_candidates();
        assert_eq!(
            candidates.len(),
            24,
            "801 固定在担当最多的演目，其余 4! 排列"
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
            .unwrap();
        for assign in &candidates {
            assert_eq!(
                assign.slots()[target],
                4,
                "801 的源槽必须固定在担当最多的演目（target={target}）"
            );
        }
    }

    #[test]
    fn effective_layout_applies_801_constraint() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0, 0, 0, 0, 801];
        let raw = AdviceAssignment([0, 1, 2, 3, 4]);
        let raw_text = raw.describe(&game.advice.slots, &game.advice.fused);
        assert!(raw_text.contains("智←协助"), "{raw_text}");
        let effective = game.effective_advice_layout(&raw);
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
            .unwrap();
        let axes = ["速", "耐", "力", "根", "智"];
        assert!(
            effective.contains(&format!("{}←协助", axes[target])),
            "{effective}（target={target}）"
        );
        if target != 4 {
            assert_ne!(effective, raw_text, "硬约束应改变 801 落位");
        }
    }

    #[test]
    fn advice_actions_are_120_assignments() {
        let mut game = crate::testing::sample_game();
        game.advice.acquired = true;
        game.advice.slots = [101, 201, 301, 401, 501];
        game.advice.fused = [0; 5];
        let actions = game.advice_actions();
        assert_eq!(actions.len(), 120);
        assert!(
            actions
                .iter()
                .all(|action| matches!(action, crate::game::Action::AssignAdvice(_)))
        );
    }

    #[test]
    fn describe_maps_slots_and_fusion() {
        let assign = AdviceAssignment([0, 1, 2, 3, 4]);
        let slots = [101, 201, 301, 401, 501];
        let fused = [601, 0, 0, 0, 901];
        let text = assign.describe(&slots, &fused);
        assert_eq!(text, "速←特化 耐←擅长率 力←灵感 根←助力 智←不屈");
    }
}
