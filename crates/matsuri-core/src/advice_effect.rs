//! 教诲槽效果纯值（已按绑定演目 Lv 取级；尚未按参与人数加权）
//!
//! 由 `game/advice` 计算、教诲特征头（`heads/advice_head`）提取特征、`value` 估值共用；
//! 不依赖任何局面类型，放在 `game` 之外作为叶子值模块。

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

impl AdviceSlotEffect {
    /// 按参与人数缩放叠加（与调用 `count` 次 `add_assign` 逐位一致）
    #[inline]
    pub(crate) fn add_scaled(&mut self, other: &Self, count: i32) {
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
    pub(crate) fn add_assign(&mut self, other: &Self) {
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
