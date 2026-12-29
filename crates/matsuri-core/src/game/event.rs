//! 事件管线：回合开始事件链 / 合宿抑制 / 随机分布 / 友人链 / 事件扩展
//!
//! 事件来源分四层：① 引擎通用固定事件（`data/events.json` `story_events`）；② 剧本固定事件
//! （`scenario_matsuri.json` `scenario_events`）；③ 随机分布（支援卡连续事件 / 马娘事件 /
//! 掉心情，分布与数值按引擎 `constants.json` + `events.json` 原始值）；④ 友人链（首次点击 /
//! 训练后点击 / 出行解锁 / 正月 / 结局，数据为吾妻 `809052xxx`）。
//!
//! 纪律：事件随机走事件流（`RuleStreams.event`）、选项走决策流、结算走事件流；本模块只做
//! **生成与剧本侧结算**，通用数值入账仍走引擎 `BaseGame::apply_base_event`。
//! 事件抑制 = 合宿规则层（剧本自持）+ 引擎 `no_event_turns` 基线层，合并为单一判定。

use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use rand::Rng;
use rand::seq::IndexedRandom;
use umaai_core::gamedata::{ActionValue, EventData, TriggerType};
use umaai_core::{Data, Ill};
use umasim::game::{FriendOutState, Game, sample_bucket};

use super::{MatsuriGame, PersonOrigin};
use crate::diag;

/// 研鑽「追加の稽古」事件 ID（`scenario_events` 内定义）
pub(crate) const KENSAN_EVENT_ID: u32 = 400015106;
/// 「追加訓練」事件 ID（引擎系统事件，`events.json` `system_events.extra_train`）
pub(crate) const EXTRA_TRAIN_EVENT_ID: u32 = 102;
/// 友人（吾妻）出行解锁事件 ID（`809052004` 求むるは、新たな書）
pub(crate) const FRIEND_OUT_EVENT_ID: u32 = 809052004;

/// 全局只读事件概率与固定事件索引缓存（首次初始化，热路径零 HashMap 查找与全表扫描）
pub(crate) struct CachedEventData {
    pub(crate) event_dist: [f64; 4],
    pub(crate) extra_train: f64,
    pub(crate) hint_attr: f64,
    pub(crate) friend_click: f64,
    pub(crate) friend_unlock_low: f64,
    pub(crate) friend_unlock_high: f64,
    pub(crate) base_hint_rate: f64,
    pub(crate) no_event_mask: u128,
    pub(crate) story_by_turn: Vec<Vec<&'static EventData>>,
    pub(crate) story_random: Vec<&'static EventData>,
}

pub(crate) fn cached_event_data() -> Result<&'static CachedEventData> {
    static CACHE: OnceLock<CachedEventData> = OnceLock::new();
    if let Some(c) = CACHE.get() {
        return Ok(c);
    }
    let data = Data::get()?;
    let mut no_event_mask = 0u128;
    for &t in &data.consts.no_event_turns {
        if (0..128).contains(&t) {
            no_event_mask |= 1u128 << (t as u32);
        }
    }
    let mut story_by_turn: Vec<Vec<&'static EventData>> = vec![Vec::new(); 80];
    let mut story_random: Vec<&'static EventData> = Vec::new();
    for ev in &data.events.story_events {
        match &ev.trigger {
            TriggerType::Random { .. } => story_random.push(ev),
            TriggerType::Code => {}
            TriggerType::Fixed { turns } => {
                for &t in turns {
                    if (0..80).contains(&t) {
                        story_by_turn[t as usize].push(ev);
                    }
                }
            }
        }
    }
    let built = CachedEventData {
        event_dist: data.consts.get_event_distribution(),
        extra_train: data.event_prob("extra_train").unwrap_or(0.0),
        hint_attr: data.event_prob("hint_attr").unwrap_or(0.0),
        friend_click: data.event_prob("friend_click").unwrap_or(0.0),
        friend_unlock_low: data.event_prob("friend_unlock_low").unwrap_or(0.0),
        friend_unlock_high: data.event_prob("friend_unlock_high").unwrap_or(0.0),
        base_hint_rate: data.consts.base_hint_rate / 100.0,
        no_event_mask,
        story_by_turn,
        story_random,
    };
    let _ = CACHE.set(built);
    CACHE.get().ok_or_else(|| anyhow!("事件缓存初始化失败"))
}

impl MatsuriGame {
    /// 回合开始事件链（引擎契约 `Game::generate_events` 的剧本实现）
    ///
    /// 顺序：固定事件（引擎通用 + 剧本）→ 合宿抑制判定 → 友人出行解锁判定 → 随机分布。
    /// 固定事件存在时不抽随机事件（引擎基础局口径）。
    pub(crate) fn begin_events(&self, rng: &mut impl Rng) -> Vec<EventData> {
        let Ok(data) = Data::get() else {
            return vec![];
        };
        let Ok(ev_cache) = cached_event_data() else {
            return vec![];
        };
        let turn = self.turn();
        // ① 固定回合事件：引擎通用（O(1) 查表）+ 剧本自有
        let mut fixed = Vec::new();
        if ev_cache.story_random.is_empty() && (0..80).contains(&turn) {
            for &ev in &ev_cache.story_by_turn[turn as usize] {
                fixed.push(ev.clone());
            }
        } else {
            fixed = self.list_turn_events(&data.events.story_events);
        }
        for ev in &self.data.scenario_events {
            match &ev.trigger {
                TriggerType::Random { .. } => fixed.push(ev.clone()),
                TriggerType::Code => {}
                TriggerType::Fixed { turns } => {
                    if turns.contains(&turn) {
                        fixed.push(ev.clone());
                    }
                }
            }
        }
        if !fixed.is_empty() {
            diag!("【事件链】T{} 固定事件 {} 件", turn, fixed.len());
            return fixed;
        }
        // ② 抑制判定（合宿规则 + 引擎基线位掩码）
        if self.random_events_suppressed() {
            diag!("【事件链】T{} 随机事件抑制（合宿 / 引擎禁事件回合）", turn);
            return vec![];
        }
        // ③ 友人出行解锁：首次点击后（BeforeUnlock）按羁绊高低取概率，命中后本回合只发生这一件
        if self.base.friend.out_state == FriendOutState::BeforeUnlock {
            let friendship = self
                .friend_person_index()
                .map_or(0, |index| self.persons[index].friendship());
            let prob = if friendship < 60 {
                ev_cache.friend_unlock_low
            } else {
                ev_cache.friend_unlock_high
            };
            if rng.random_bool(prob)
                && let Some(event) = data.events.friend_events.get("out")
            {
                diag!("【事件链】T{} 友人出行解锁 #{}", turn, event.id);
                return vec![event.clone()];
            }
        }
        // ④ 一般随机事件分布（支援卡连续 / 马娘 / 掉心情）
        let Ok(bucket) = sample_bucket(&ev_cache.event_dist, rng) else {
            return vec![];
        };
        diag!("【事件链】T{} 随机事件桶 {bucket}", turn);
        match bucket {
            0 => {
                // 支援卡连续事件：栈上收集可用支援卡人头，零 Vec 分配
                let mut buf = [0usize; 16];
                let mut len = 0usize;
                for index in 0..self.persons.len() {
                    if self.persons[index].origin == PersonOrigin::Card
                        && self.person_is_available(index)
                        && len < buf.len()
                    {
                        buf[len] = index;
                        len += 1;
                    }
                }
                let Some(&person_index) = buf[..len].choose(rng) else {
                    return vec![];
                };
                self.base
                    .generate_card_event(person_index as i32, rng)
                    .ok()
                    .flatten()
                    .into_iter()
                    .collect()
            }
            1 => self
                .base
                .random_select_event(&data.events.uma_events, rng)
                .into_iter()
                .collect(),
            2 => {
                // 掉心情只在第 12 回合之后进入分布
                if turn >= 12 {
                    data.system_event("drop_motivation")
                        .ok()
                        .cloned()
                        .into_iter()
                        .collect()
                } else {
                    vec![]
                }
            }
            _ => vec![],
        }
    }

    /// 随机事件是否抑制：合宿规则层优先，其次引擎 `no_event_turns` 基线层
    pub(crate) fn random_events_suppressed(&self) -> bool {
        if self.plan.camp_zone
            && self.plan.camp_regular
            && self.plan.camp_year.is_some_and(|year| year >= 1)
        {
            return true;
        }
        let turn = self.turn();
        if (0..128).contains(&turn)
            && let Ok(c) = cached_event_data()
        {
            return (c.no_event_mask >> (turn as u32)) & 1 != 0;
        }
        Data::get()
            .map(|data| data.consts.no_event_turns.contains(&turn))
            .unwrap_or(true)
    }

    /// 回合开始的友人固定事件：正月（turn 24，已解锁时）加入本回合事件队列
    pub(crate) fn append_begin_friend_event(&mut self, events: &mut Vec<EventData>) {
        if self.base.friend.out_state != FriendOutState::AfterUnlock {
            return;
        }
        if self.turn() == 24
            && let Ok(data) = Data::get()
            && let Some(event) = data.events.friend_events.get("newyear")
        {
            diag!("【事件链】T{} 友人正月 #{}", self.turn(), event.id);
            events.push(event.clone());
        }
    }

    /// 回合开始的「回合后结算」事件入队（友人结局 / 育成结束 / 抽签；引擎基础局同型）
    pub(crate) fn queue_after_train_events(&mut self) {
        let Ok(data) = Data::get() else {
            return;
        };
        let turn = self.turn();
        let queued_before = self.unresolved_events.len();
        if turn == 77 {
            if self.base.friend.out_state == FriendOutState::AfterUnlock
                && let Some(event) = data.events.friend_events.get("end")
            {
                self.unresolved_events.push(event.clone());
            }
            if let Ok(event) = data.system_event("ending") {
                self.unresolved_events.push(event.clone());
            }
        }
        if turn == 48
            && let Ok(event) = data.system_event("ticket")
        {
            self.unresolved_events.push(event.clone());
        }
        let queued = self.unresolved_events.len() - queued_before;
        if queued > 0 {
            diag!("【事件链】T{turn} 回合后事件入队 {queued} 件");
        }
    }

    /// 疲劳回复（剧本自持 flag）：体力 ≤49 时一次性 +15
    pub(crate) fn recover_fatigue(&mut self) {
        if !self.fatigue_recovery || self.uma().vital > 49 {
            return;
        }
        self.fatigue_recovery = false;
        self.uma_mut().add_value(&ActionValue {
            vital: 15,
            ..Default::default()
        });
        diag!("【状态】T{} 疲劳回复 体力+15", self.turn());
    }

    /// 【变胖】回合开始判定：按剧本规则概率解除
    pub(crate) fn roll_fat_recovery(&mut self, rng: &mut impl Rng) {
        if !self.is_fat() {
            return;
        }
        let prob = self.data.rules.fat_recovery_prob;
        if prob > 0 && rng.random_bool(f64::from(prob) / 100.0) {
            self.uma_mut().flags.ill.remove(Ill::FAT);
            diag!("【状态】T{} 变胖解除（{}% 判定命中）", self.turn(), prob);
        }
    }

    /// 【变胖】是否处于变胖状态（训练 / 排练的速度增量归零）
    pub(crate) fn is_fat(&self) -> bool {
        self.uma().flags.ill.contains(Ill::FAT)
    }

    /// 事件额外效果结算（引擎 `ActionValue` 之外的部分）
    ///
    /// 两类来源：① 「追加訓練」（引擎系统事件 `102`）选项 1 定点治疗变胖 —— 真机口径，
    /// 不走数据表（`event_extras` 只登记剧本事件）；② `event_extras` 按 `(event_id, choice)`
    /// 定位的剧本效果（最低演目槽 / 解一个 debuff）。
    pub(crate) fn apply_event_extra(&mut self, event_id: u32, choice: usize, rng: &mut impl Rng) {
        let diag_on = umaai_core::diag::enabled();
        let mut parts: Vec<String> = Vec::new();
        // ① 追加訓練上档（体力 −5、训练轴 +5）：附带治疗变胖
        if event_id == EXTRA_TRAIN_EVENT_ID && choice == 0 && self.is_fat() {
            self.uma_mut().flags.ill.remove(Ill::FAT);
            if diag_on {
                parts.push("解除变胖".to_owned());
            }
        }
        // ② 剧本事件额外效果
        if let Some(extra) = self
            .data
            .event_extras
            .iter()
            .find(|extra| extra.event_id == event_id && extra.choice == choice)
            .cloned()
        {
            let gauge_before = self.acts.gauge;
            if extra.act_gauge_lowest > 0 {
                self.gain_lowest_act_gauge(extra.act_gauge_lowest);
                if diag_on {
                    for (act, (before, after)) in
                        gauge_before.iter().zip(self.acts.gauge.iter()).enumerate()
                    {
                        if before != after {
                            parts.push(format!("演目{act}槽{before}→{after}"));
                        }
                    }
                }
            }
            // STUB: 追加排练上档解 debuff 概率由 data/scenario_matsuri.json 暂定 0.3，见 docs/stubs.md
            if extra.clear_debuff_prob > 0.0 && self.has_clearable_debuff() {
                let cleared =
                    extra.clear_debuff_prob >= 1.0 || rng.random_bool(extra.clear_debuff_prob);
                if cleared
                    && let Some(name) = self.clear_one_debuff()
                    && diag_on
                {
                    parts.push(format!("解除{name}"));
                }
            }
        }
        if diag_on && !parts.is_empty() {
            diag!(
                "【事件附加】T{} 事件#{} 选项{} {}",
                self.turn(),
                event_id,
                choice,
                parts.join(" ")
            );
        }
    }

    /// 是否存在可由追加排练上档解除的具名不良状态或「不擅长练习」
    fn has_clearable_debuff(&self) -> bool {
        const CLEARABLE: Ill = Ill::from_bits(
            Ill::BAD_TRAINER.bits()
                | Ill::FAT.bits()
                | Ill::SKIN.bits()
                | Ill::HEADACHE.bits()
                | Ill::LAZY.bits()
                | Ill::NIGHT.bits(),
        );
        let flags = &self.uma().flags;
        flags.bad_trainer || flags.ill.bits() & CLEARABLE.bits() != 0
    }

    /// 解除一个 debuff（优先不擅长训练，其次具名生病位）；返回被解除的状态名
    fn clear_one_debuff(&mut self) -> Option<&'static str> {
        let flags = &mut self.uma_mut().flags;
        if flags.bad_trainer {
            flags.bad_trainer = false;
            flags.ill.remove(Ill::BAD_TRAINER);
            return Some("不擅长训练");
        }
        for (kind, name) in [
            (Ill::FAT, "变胖"),
            (Ill::SKIN, "皮肤差"),
            (Ill::HEADACHE, "偏头痛"),
            (Ill::LAZY, "摸鱼"),
            (Ill::NIGHT, "熬夜"),
        ] {
            if flags.ill.contains(kind) {
                flags.ill.remove(kind);
                return Some(name);
            }
        }
        None
    }

    /// 研鑽「追加の稽古」：推入剧本事件（`400015106`，训练员选择上 / 下档）
    pub(crate) fn trigger_kensan_event(&mut self, train: usize) -> Result<()> {
        let event = self
            .data
            .scenario_events
            .iter()
            .find(|event| event.id == KENSAN_EVENT_ID)
            .cloned()
            .ok_or_else(|| anyhow!("剧本事件缺行: 追加の稽古 {KENSAN_EVENT_ID}"))?;
        let mut event = event;
        // 上档的理事长羁绊 +5 归到理事长人头（引擎按 `person_index` 定位事件归属）
        event.person_index = self
            .person_index_of_type(umasim::game::PersonType::Yayoi)
            .map(|index| index as i32);
        diag!(
            "【追加稽古】T{} 训练#{} 推入事件 #{}",
            self.turn(),
            train,
            event.id
        );
        self.unresolved_events.push(event);
        Ok(())
    }

    /// turn 66（Senior 10 月前半行动后）进化技能记账：只记 `hint_level + 1`
    pub(crate) fn apply_evolution_hint(&mut self) {
        if self.turn() != 66 {
            return;
        }
        self.uma_mut().add_value(&ActionValue {
            hint_level: 1,
            ..Default::default()
        });
        diag!("【状态】T{} 进化技能 hint_level+1", self.turn());
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use umaai_core::gamedata::EventData;
    use umaai_core::rng::EventRng;
    use umaai_core::{Data, Ill, UmaFlags};
    use umasim::game::{FriendOutState, Game};

    use super::*;
    use crate::testing::sample_game;

    /// 合宿抑制：第 1 年允许；第 2/3 年**常规**抑制；**延长段等同正常回合**；非合宿按引擎基线
    #[test]
    fn camp_rule_suppresses_random_events() {
        let mut game = sample_game();
        game.plan.camp_zone = true;
        game.plan.camp_regular = true;
        game.plan.camp_year = Some(0);
        // turn 13：第 1 年合宿窗口 12–15 内、且不在 no_event_turns（12 已按 49 局标定补入）
        game.base.turn = 13;
        assert!(
            !game.random_events_suppressed(),
            "第 1 年合宿应允许随机事件"
        );

        game.plan.camp_year = Some(1);
        game.base.turn = 36;
        assert!(
            game.random_events_suppressed(),
            "第 2 年常规合宿应抑制随机事件"
        );

        game.plan.camp_year = Some(2);
        game.plan.camp_regular = false;
        game.plan.camp_extended = true;
        game.base.turn = 64;
        assert!(
            !game.random_events_suppressed(),
            "第 3 年延长段按正常回合（不抑制随机事件）"
        );

        game.plan.camp_zone = false;
        game.plan.camp_year = None;
        game.plan.camp_extended = false;
        game.base.turn = 40;
        assert!(
            !game.random_events_suppressed(),
            "非合宿回合按引擎基线（turn 40 不在 no_event_turns）"
        );
    }

    /// 出行解锁事件：`AfterUnlock` + 疲劳回复 flag；疲劳回复只触发一次
    #[test]
    fn friend_out_unlock_and_fatigue_recovery() {
        let mut game = sample_game();
        assert_eq!(game.base.friend.out_state, FriendOutState::UnClicked);
        let event = Data::get().expect("数据已初始化").events.friend_events["out"].clone();
        let mut rng = StdRng::seed_from_u64(2);
        game.apply_event(&event, 0, &mut rng)
            .expect("结算出行解锁事件");
        assert_eq!(game.base.friend.out_state, FriendOutState::AfterUnlock);
        assert!(game.fatigue_recovery, "解锁出行应获得疲劳回复 flag");
        assert_eq!(game.uma().vital, game.uma().max_vital, "上档 +25 体");

        game.uma_mut().vital = 40;
        game.recover_fatigue();
        assert_eq!(game.uma().vital, 55, "疲劳回复 +15");
        assert!(!game.fatigue_recovery);
        game.recover_fatigue();
        assert_eq!(game.uma().vital, 55, "疲劳回复只回一次");
    }

    /// 【追加訓練】上档（体力 −5）定点治变胖；下档（体力 +5）不治
    #[test]
    fn extra_train_upper_clears_fat() {
        let mut game = sample_game();
        game.uma_mut().flags.ill.insert(Ill::FAT);
        let mut rng = StdRng::seed_from_u64(1);
        game.apply_event_extra(EXTRA_TRAIN_EVENT_ID, 1, &mut rng);
        assert!(game.is_fat(), "下档不治变胖");
        game.apply_event_extra(EXTRA_TRAIN_EVENT_ID, 0, &mut rng);
        assert!(!game.is_fat(), "上档应治变胖");
    }

    /// 追加稽古上档事件完整结算：SP+20 / 直前训练 +20 / 体力-5 / 理事长羁绊 +5 / gauge+1 / 概率解 debuff
    #[test]
    fn kensan_upper_event_applies_all_effects() {
        let mut game = sample_game();
        game.base.turn = 20;
        game.advice.acquired = true;
        game.advice.slots = [201, 101, 301, 401, 501];
        game.advice.fused = [701, 0, 0, 0, 0];
        game.acts.level = [4; 5];
        game.acts.gauge = [0; 5];
        let person = game
            .persons
            .iter()
            .position(|person| person.act == Some(0))
            .expect("act0 担当");
        game.base.distribution = vec![vec![person as i32], vec![], vec![], vec![], vec![]];
        game.kensan_pending = true;
        game.try_kensan(0).expect("推入追加稽古事件");
        let event = game.unresolved_events.pop().expect("事件应已入队");
        assert_eq!(event.id, KENSAN_EVENT_ID);
        game.base.set_last_train(0);
        game.uma_mut().flags.bad_trainer = true;
        game.uma_mut().flags.ill.insert(Ill::BAD_TRAINER);
        let yayoi = game
            .person_index_of_type(umasim::game::PersonType::Yayoi)
            .expect("理事长人头");
        let yayoi_friendship = game.persons[yayoi].friendship();
        let sp = game.uma().skill_pt;
        let vital = game.uma().vital;
        let speed = game.uma().five_status[0];

        let trainer = crate::MatsuriTrainer::new(crate::MatsuriConfig::default());
        let mut cleared_cnt = 0usize;
        let mut kept_cnt = 0usize;
        for seed in 0..64u64 {
            let mut probe = game.clone();
            let mut decision = StdRng::seed_from_u64(4);
            let mut event_rng = EventRng::new(seed);
            probe
                .run_event(&event, &trainer, &mut decision, &mut event_rng)
                .expect("结算追加稽古事件");
            assert_eq!(probe.uma().skill_pt, sp + 20, "上档 SP+20");
            assert_eq!(probe.uma().vital, vital - 5, "上档体力 -5");
            assert_eq!(probe.uma().five_status[0], speed + 20, "直前训练属性 +20");
            assert_eq!(
                probe.persons[yayoi].friendship(),
                yayoi_friendship + 5,
                "理事长羁绊 +5"
            );
            assert_eq!(probe.acts.gauge.iter().sum::<i32>(), 1, "最低演目 gauge +1");
            if probe.uma().flags.bad_trainer {
                kept_cnt += 1;
            } else {
                cleared_cnt += 1;
            }
        }
        assert!(cleared_cnt > 0, "64 个种子内应出现解 debuff 命中");
        assert!(kept_cnt > 0, "概率解 debuff 不应 100% 必解");
    }

    /// 幸运体质（生病盾）：事件 `add_flags` 的生病位（含变胖）被挡下且盾扣一层；非生病状态照常生效
    #[test]
    fn lucky_body_blocks_event_illness_including_fat() {
        let mut game = sample_game();
        game.uma_mut().flags.lucky_count = 1;
        let mut event = EventData::from_action_value(9902, "测试-生病事件", &Default::default());
        event.choices[0][0].add_flags = Some(UmaFlags {
            ill: Ill::FAT,
            good_trainer: true,
            ..Default::default()
        });
        let mut rng = StdRng::seed_from_u64(3);
        game.apply_event(&event, 0, &mut rng).expect("结算事件");
        assert_eq!(game.uma().flags.lucky_count, 0, "盾应扣一层");
        assert!(
            !game.uma().flags.ill.contains(Ill::FAT),
            "变胖也是生病，应被盾挡下"
        );
        assert!(game.uma().flags.good_trainer, "非生病状态照常生效");
    }

    /// 幸运体质：`bad_trainer` 与 `Ill::BAD_TRAINER` 同置同清 → 盾一起拦（都不生效）
    #[test]
    fn lucky_body_blocks_bad_trainer_atomically() {
        let mut game = sample_game();
        game.uma_mut().flags.lucky_count = 1;
        let mut event = EventData::from_action_value(9903, "测试-不擅长事件", &Default::default());
        event.choices[0][0].add_flags = Some(UmaFlags {
            bad_trainer: true,
            ill: Ill::BAD_TRAINER,
            ..Default::default()
        });
        let mut rng = StdRng::seed_from_u64(3);
        game.apply_event(&event, 0, &mut rng).expect("结算事件");
        assert!(!game.uma().flags.bad_trainer, "盾应挡下 bad_trainer");
        assert!(
            !game.uma().flags.ill.contains(Ill::BAD_TRAINER),
            "盾应挡下 Ill::BAD_TRAINER"
        );
        assert_eq!(game.uma().flags.lucky_count, 0, "一次生病只扣一层");
    }
}
