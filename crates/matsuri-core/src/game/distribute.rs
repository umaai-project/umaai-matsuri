//! 人头分布：亮起锁担当 / 不在率 / 吾妻补位 / 分身
//!
//! 口径见 `docs/mechanism.md` §2.1 / §5.3：
//! - **所有亮起（槽满）演目**的担当卡与担当神驹锁定在担当训练位、**不判不在**；
//!   合宿期全部演目按排练处理 → 全员锁位；
//! - 普通卡按训练类型 + 得意率权重落位；神驹等权随机、只计人头；每位置 ≤5 人；
//!   同一人同一位置不重复、每个位置至多 1 名友人；
//! - 吾妻：普通回合按通用规则（不在率 100）；**排练回合必补 1 个未满排练位**（U16 不可分身）；
//! - 分身（協力 801 / 転成 101 合宿 / URA 本番演出）：同一担当在**另一个训练位**再加一处登场
//!   （不叠在排练位），逐占位计人数与槽。
//!
//! 随机走 `Distribute` 阶段的回合固定流（与引擎基础局同轴）；演目满槽锁位时按
//! 「未锁位时 distribute_person 会抽多少」补消费，避免后续人头抽取游标整体错位。

use anyhow::Result;
use rand::Rng;
use umasim::game::{Game, Person, PersonType};

use super::MatsuriGame;
use super::person::PersonOrigin;
use umasim::game::{bucket_of, resolve_training_slot, sample_bucket_once};

use crate::diag;

/// 每个训练位的人数上限（引擎通用口径）
const TRAIN_CAP: usize = 5;

/// 等权选一个下标，**恒定消费 1 个随机字**（`len == 0` 时也消费并返回 `None`）
///
/// 剧本侧不能直接用 `random_range(0..len)`：它的字数随 `len` 与拒绝采样变化，
/// 而 `len` 依赖板（锁位预放会占掉候选），会让后续人头整体错位。
fn pick_index(len: usize, rng: &mut impl Rng) -> Option<usize> {
    let word = rng.next_u64();
    if len == 0 || len > TRAIN_CAP {
        return None;
    }
    bucket_of(word, &[1i32; TRAIN_CAP][..len])
}

impl MatsuriGame {
    /// 本回合是否需要分布（比赛 / 强制休息回合不训练，不分布）
    pub(crate) fn needs_distribution(&self) -> bool {
        !self.plan.race && !self.forced_rest
    }

    /// 锁位分支补消费：按引擎同一口径推进共享随机流（不在判定 1 次 + 落位固定 10 次）
    ///
    /// 只推进随机流、不改分布，且**不读分布板**：引擎落位已改为「可行槽单次采样」，
    /// 每人恒定 1 个字，所以锁位与否不再改变后面人头的随机位置。
    fn burn_locked_person(&mut self, person_index: usize, rng: &mut impl Rng) -> Result<()> {
        let train_type = self.persons[person_index].train_type() as usize;
        let absent_rate = self.absent_weight(person_index);
        if absent_rate > 0 && rng.random_bool(absent_rate as f64 / (500 + absent_rate) as f64) {
            return Ok(());
        }
        // 权重与引擎同口径（保留 `deyilv` 的副作用），落位只消费 **1 个字**；
        // **不读分布板**——锁位与否不再改变后续人头的随机位置。
        let mut weights = [100i32; 5];
        if train_type <= 4 {
            weights[train_type] += self.deyilv(person_index as i32) as i32;
        }
        let _ = sample_bucket_once(&weights, rng);
        Ok(())
    }

    /// 本回合分布入口（`Distribute` 阶段调用）
    ///
    /// 顺序：锁位 →（有排练时）吾妻补位 → 其余人头 →（无排练时）吾妻通用落位 →
    /// 分身。吾妻先于其余人头补位，保证「有稽古就必定登场」；理事长 / 记者只落非稽古位。
    pub(crate) fn distribute_round(&mut self, rng: &mut impl Rng) -> Result<()> {
        self.reset_distribution();
        if !self.needs_distribution() {
            return Ok(());
        }
        let practice = self.practice_acts();
        let practice_train = self.practice_train_mask(&practice);
        self.place_locked(&practice);
        let practice_any = practice_train.iter().any(|lit| *lit);
        if practice_any {
            self.place_friend_filler(&practice_train, rng)?;
        }
        self.distribute_others(&practice, &practice_train, rng)?;
        if !practice_any {
            self.place_friend_filler(&practice_train, rng)?;
        }
        self.place_splits(&practice, rng)?;
        // 人数 / 闪数只在诊断打开时求值：`diag!` 的参数是惰性的
        diag!(
            "【分布】T{} 人数 {:?} 闪{:?}",
            self.turn(),
            std::array::from_fn::<usize, 5, _>(|train| self.base.distribution[train].len()),
            std::array::from_fn::<usize, 5, _>(|train| self.shining_count(train))
        );
        Ok(())
    }

    /// 本回合按稽古处理的训练位（由练习演目反查训练位；合宿 / URA 全真）
    fn practice_train_mask(&self, practice: &[bool; 5]) -> [bool; 5] {
        std::array::from_fn(|train| practice[self.act_of_train(train)])
    }

    /// 该训练位是否已有「友人 / 团队 / 理事长 / 记者」人头
    ///
    /// 通用规则：**同一训练位最多 1 名**友人 / 团队 / 理事长 / 记者。
    /// 引擎 `Person::is_friend()` 的口径 = `train_type() > 4 || Yayoi || Reporter`，与之一致；
    /// 引擎 `distribute_person` 自带该校验，剧本侧自定义放位（理事长 / 记者 / 吾妻补位）须自己补上。
    fn has_social_person(&self, train: usize) -> bool {
        self.base.distribution[train].iter().any(|index| {
            *index >= 0
                && self
                    .persons
                    .get(*index as usize)
                    .is_some_and(|person| person.is_friend())
        })
    }

    /// 亮起演目的担当（卡 / 神驹）强制锁位（不判不在；单遍扫描，各演目对应不同训练位故顺序不变）
    fn place_locked(&mut self, practice: &[bool; 5]) {
        if !practice.iter().any(|&lit| lit) {
            return;
        }
        let mut locked = 0;
        for person_index in 0..self.persons.len() {
            let Some(act) = self.persons[person_index].act else {
                continue;
            };
            if act >= 5 || !practice[act] || !self.person_is_available(person_index) {
                continue;
            }
            let train = self.train_of_act(act);
            if self.push_to_train(train, person_index) {
                locked += 1;
            }
        }
        if locked > 0 {
            diag!(
                "【分布】T{} 锁定担当 {locked} 人（排练演目 {:?}）",
                self.turn(),
                (0..5).filter(|act| practice[*act]).collect::<Vec<_>>()
            );
        }
    }

    /// 预计算各演目本回合剧本得意率（发布会 + 教诲），供 `distribute_others` 复用
    #[inline]
    fn turn_act_deyilv(&self) -> (i32, [i32; 5]) {
        let base_dy = self.presentation_bonus().deyilv;
        let act_dy = std::array::from_fn(|act| {
            base_dy
                + self
                    .advice_slot_effect_ref(act)
                    .map_or_else(|| self.advice_slot_effect(act).deyilv, |e| e.deyilv)
        });
        (base_dy, act_dy)
    }

    /// 卡/NPC 人头快速落位（与 `Game::distribute_person` 逐位一致；预计算不在概率 + 闭式分桶）
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn distribute_card_or_npc_fast(
        &mut self,
        person_index: usize,
        locked: bool,
        base_dy: i32,
        act_dy: &[i32; 5],
        p_card: f64,
        p_npc: f64,
        rng: &mut impl Rng,
    ) {
        let person = &self.persons[person_index];
        let pt = person.base.person_type;
        let train_type = person.base.train_type as usize;
        let absent_prob = match pt {
            PersonType::Card => p_card,
            PersonType::Npc => p_npc,
            _ => {
                let r = self.absent_weight(person_index);
                if r > 0 {
                    r as f64 / (500 + r) as f64
                } else {
                    0.0
                }
            }
        };
        if absent_prob > 0.0 && rng.random_bool(absent_prob) {
            return;
        }
        let word = rng.next_u64();
        if locked {
            return;
        }
        let p_i32 = person_index as i32;
        let dy = if train_type <= 4 && person_index < self.base.deck.len() {
            let card = &self.base.deck[person_index];
            let card_dy = if let Some(cache) = self.card_effects.get(person_index) {
                if let Some((k, v)) = cache.shining_extra
                    && self.shining_count(0) > 0
                {
                    let mut eff = cache.threshold_effect(card.friendship);
                    eff.add_effect_line(k, v);
                    eff.deyilv
                } else {
                    cache.threshold_effect_ref(card.friendship).deyilv
                }
            } else {
                card.calc_training_effect(self, 0).deyilv
            };
            let scen_dy = person.act.map_or(base_dy, |act| act_dy[act]);
            (card_dy + scen_dy as f32) as i32
        } else {
            0
        };
        let weights = || {
            let mut weights = [100i32; 5];
            if train_type <= 4 {
                weights[train_type] += dy;
            }
            weights
        };
        let intended = if train_type > 4 {
            // 均匀 [100; 5]：与 bucket_of(word, &[100; 5]) 逐位一致。
            (((u128::from(word) * 500) >> 64) / 100) as usize
        } else {
            let total = 500i64 + i64::from(dy);
            if dy >= -100 {
                let pick = ((u128::from(word) * total as u128) >> 64) as i64;
                let before = (train_type as i64) * 100;
                if pick < before {
                    (pick / 100) as usize
                } else if pick < before + 100 + i64::from(dy) {
                    train_type
                } else {
                    ((pick - i64::from(dy)) / 100) as usize
                }
            } else {
                bucket_of(word, &weights()).unwrap_or(0)
            }
        };
        let d = &self.base.distribution;
        let chosen = resolve_training_slot(word, intended, weights, |train| {
            d[train].len() >= TRAIN_CAP || d[train].contains(&p_i32)
        });
        if let Some(train) = chosen {
            self.base.distribution[train].push(p_i32);
        }
    }

    /// 其余人头按引擎分配顺序落位（理事长 → 记者 → 支援卡 → 神驹；友人另走补位）
    ///
    /// 理事长 / 记者：**只落非稽古训练位**；全稽古回合（合宿 / URA /
    /// 全槽满）无普通位 → 本回合完全不出现。
    fn distribute_others(
        &mut self,
        practice: &[bool; 5],
        practice_train: &[bool; 5],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let friend_index = self.friend_person_index();
        let (base_dy, act_dy) = self.turn_act_deyilv();
        let absent_card = 50 - self.base.absent_rate_drop;
        let p_card = if absent_card > 0 {
            absent_card as f64 / (500 + absent_card) as f64
        } else {
            0.0
        };
        let p_npc = 50.0 / 550.0;
        // 单遍分桶收集 4 类人头下标（紧凑 u8 栈数组 96B，零分配，严格保持 Yayoi → Reporter → Card → Npc 顺序）
        let mut buckets = [[0u8; 24]; 4];
        let mut lens = [0usize; 4];
        for person_index in 0..self.persons.len() {
            if Some(person_index) == friend_index || !self.person_is_available(person_index) {
                continue;
            }
            let b = match self.persons[person_index].base.person_type {
                PersonType::Yayoi => 0,
                PersonType::Reporter => 1,
                PersonType::Card => 2,
                PersonType::Npc => 3,
                _ => continue,
            };
            if lens[b] < 24 && person_index < 256 {
                buckets[b][lens[b]] = person_index as u8;
                lens[b] += 1;
            }
        }
        let mut guests_hidden = 0;
        for b in 0..4 {
            for &raw in &buckets[b][..lens[b]] {
                let person_index = usize::from(raw);
                let locked = self.persons[person_index]
                    .act
                    .is_some_and(|act| practice[act]);
                if b < 2 {
                    if locked {
                        self.burn_locked_person(person_index, rng)?;
                    } else if !self.place_guest_outside_practice(person_index, practice_train, rng)
                    {
                        guests_hidden += 1;
                    }
                } else {
                    self.distribute_card_or_npc_fast(
                        person_index,
                        locked,
                        base_dy,
                        &act_dy,
                        p_card,
                        p_npc,
                        rng,
                    );
                }
            }
        }
        if guests_hidden > 0 {
            diag!(
                "【分布】T{} 全稽古回合：理事长 / 记者不出现（{} 人）",
                self.turn(),
                guests_hidden
            );
        }
        Ok(())
    }

    /// 理事长 / 记者落位：只在非稽古训练位里按引擎同型规则（先判不在、再均匀随机）落位
    ///
    /// 返回 `false` = 本回合没有非稽古空位（全稽古回合），该人头不出现、不消耗随机。
    fn place_guest_outside_practice(
        &mut self,
        person_index: usize,
        practice_train: &[bool; 5],
        rng: &mut impl Rng,
    ) -> bool {
        let mut allowed = [0usize; 5];
        let mut len = 0;
        for (train, lit) in practice_train.iter().enumerate() {
            if !*lit
                && self.base.distribution[train].len() < TRAIN_CAP
                && !self.base.distribution[train].contains(&(person_index as i32))
                && !self.has_social_person(train)
            {
                allowed[len] = train;
                len += 1;
            }
        }
        // 与引擎 `distribute_person` 同口径：先判不在（理事长 / 记者 absent_weight = 200）；
        // 无论有无可用位都消费固定字数，保证消费量与板无关。
        let absent = self.absent_weight(person_index);
        let absent_hit = absent > 0 && rng.random_bool(f64::from(absent) / f64::from(500 + absent));
        let Some(pick) = pick_index(len, rng) else {
            return false;
        };
        if absent_hit {
            return true;
        }
        self.base.distribution[allowed[pick]].push(person_index as i32);
        true
    }

    /// 吾妻：有稽古训练时必补一个未满 5 人的稽古位（不判不在、不去普通位）；
    /// 无稽古的普通回合走通用不在判定。
    ///
    /// 唯一稽古位且未满 5 人时必定落在该位（候选只有 1 个）；有多个候选时随机取一。
    fn place_friend_filler(
        &mut self,
        practice_train: &[bool; 5],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let Some(friend_index) = self.friend_person_index() else {
            return Ok(());
        };
        if !self.person_is_available(friend_index) {
            return Ok(());
        }
        if practice_train.iter().any(|lit| *lit) {
            let mut empty = [0usize; 5];
            let mut len = 0;
            for (train, lit) in practice_train.iter().enumerate() {
                if *lit
                    && self.base.distribution[train].len() < TRAIN_CAP
                    && !self.base.distribution[train].contains(&(friend_index as i32))
                    && !self.has_social_person(train)
                {
                    empty[len] = train;
                    len += 1;
                }
            }
            let Some(pick) = pick_index(len, rng) else {
                return Ok(());
            };
            let train = empty[pick];
            self.base.distribution[train].push(friend_index as i32);
            diag!("【分布】T{} 吾妻补位 → 训练位{}", self.turn(), train);
        } else {
            Game::distribute_person(self, friend_index as i32, true, rng)?;
        }
        Ok(())
    }

    /// 分身落位：協力 801 / 転成 101 合宿 / URA 本番演出
    ///
    /// 分身占**另一种训练种类**、不叠在排练位；每处占位参与人数 / 槽 / 面板。
    fn place_splits(&mut self, practice: &[bool; 5], rng: &mut impl Rng) -> Result<()> {
        // URA 本番演出的「+1 人」只在 URA 训练（72–77）生效；68–71 空窗期不生效
        let finals =
            self.finals_done && (crate::URA_START_TURN..=crate::MAX_TURN).contains(&self.turn);
        let camp = self.plan.camp_train(self.forced_rest);
        for (act, lit) in practice.iter().enumerate() {
            let (cooperate_split, camp_extra_person) =
                self.advice_slot_effect_ref(act).map_or_else(
                    || {
                        let e = self.advice_slot_effect(act);
                        (e.cooperate_split, e.camp_extra_person)
                    },
                    |e| (e.cooperate_split, e.camp_extra_person),
                );
            // 協力 801：该演目每个担当（卡 + 神驹）各 +1 处
            let mut count = cooperate_split;
            // 転成 101：合宿中该演目每个担当各 +1 处
            if *lit && camp {
                count += camp_extra_person;
            }
            // URA 本番演出：该演目稽古的**编成卡**各 +1 人（不含友人 / 团体 / 神驹）
            let finals_extra = if finals && *lit {
                self.data.finals_act.extra_member
            } else {
                0
            };
            if count <= 0 && finals_extra <= 0 {
                continue;
            }
            // 顺序与原「先收集再逐项落位」一致：演目 0→4、同一演目内人头 0→n
            for person_index in 0..self.persons.len() {
                let person = &self.persons[person_index];
                if person.act != Some(act) || !self.person_is_available(person_index) {
                    continue;
                }
                let mut person_extra = count;
                if finals_extra > 0 && person.origin == PersonOrigin::Card {
                    person_extra += finals_extra;
                }
                for _ in 0..person_extra {
                    self.place_split_once(person_index, rng);
                }
            }
        }
        Ok(())
    }

    /// 把一个人头再放到一个「非本担当训练位」的空位上（放不下则跳过）
    fn place_split_once(&mut self, person_index: usize, rng: &mut impl Rng) {
        let Some(act) = self.persons[person_index].act else {
            return;
        };
        let own_train = self.train_of_act(act);
        let mut candidates = [0usize; 5];
        let mut len = 0;
        for (train, slot) in self.base.distribution.iter().enumerate().take(5) {
            if train != own_train
                && slot.len() < TRAIN_CAP
                && !slot.contains(&(person_index as i32))
            {
                candidates[len] = train;
                len += 1;
            }
        }
        let Some(pick) = pick_index(len, rng) else {
            return;
        };
        let train = candidates[pick];
        self.base.distribution[train].push(person_index as i32);
        diag!(
            "【分布】T{} 分身 人头{} → 训练位{}",
            self.turn(),
            person_index,
            train
        );
    }

    /// 往训练位追加一个人头（容量 / 同位置去重）；放不下返回 false
    fn push_to_train(&mut self, train: usize, person_index: usize) -> bool {
        if self.base.distribution[train].len() >= TRAIN_CAP
            || self.base.distribution[train].contains(&(person_index as i32))
        {
            return false;
        }
        self.base.distribution[train].push(person_index as i32);
        true
    }

    /// 灵感（Hint）分配：基础公式 + 卡面加成 + 剧本加成；排练 5 种卡时全灵感图标
    pub(crate) fn distribute_hints(&mut self, rng: &mut impl Rng) -> Result<()> {
        let base_hint_rate = super::event::cached_event_data()?.base_hint_rate;
        let presentation = self.presentation_bonus();
        let practice = self.practice_acts();
        let five_types = self.deck_has_five_types();
        let mut on_practice_mask = 0u64;
        if five_types {
            for (train, on_practice_slot) in practice.iter().enumerate() {
                if !*on_practice_slot {
                    continue;
                }
                for &index in &self.base.distribution[train] {
                    if index >= 0 && (index as usize) < 64 {
                        on_practice_mask |= 1u64 << (index as usize);
                    }
                }
            }
        }
        let deck_len = self.base.deck.len();
        for person_index in 0..self.persons.len() {
            if self.persons[person_index].base.person_type != PersonType::Card {
                continue;
            }
            let Some(card_id) = self.persons[person_index].base.card_id else {
                continue;
            };
            let bonus =
                if person_index < deck_len && self.base.deck[person_index].card_id == card_id {
                    if person_index < self.card_hint_prob_increase.len() {
                        self.card_hint_prob_increase[person_index]
                    } else {
                        self.base.deck[person_index].card_value().hint_prob_increase
                    }
                } else {
                    let Some(b) = self
                        .base
                        .deck
                        .iter()
                        .find(|card| card.card_id == card_id)
                        .map(|card| card.card_value().hint_prob_increase)
                    else {
                        continue;
                    };
                    b
                };
            let scenario = presentation.hint_rate
                + self.persons[person_index].act.map_or(0, |act| {
                    self.advice_slot_effect_ref(act)
                        .map_or_else(|| self.advice_slot_effect(act).hint_rate, |e| e.hint_rate)
                });
            let hint_prob = (base_hint_rate * ((100 + bonus + scenario) as f64 / 100.0)).min(1.0);
            // 全亮：该人头在排练位 + 编成 5 种卡（不含友人）；不要求该演目 Lv≥4。
            // 「该演目 all_hint(Lv≥4) → 该位红点依次结算」在 after_train 判定。
            let is_on_practice = person_index < 64 && ((on_practice_mask >> person_index) & 1 != 0);
            let full = five_types
                && is_on_practice
                && self.persons[person_index].origin != PersonOrigin::Friend;
            let hit = full || rng.random_bool(hint_prob);
            self.persons[person_index].set_hint(hit);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rand::RngCore;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use umasim::game::{Game, Person, PersonType, bucket_of};

    use super::*;

    /// 找指定引擎类型的人头下标
    fn person_of_type(game: &MatsuriGame, ty: PersonType) -> usize {
        game.persons()
            .iter()
            .position(|person| person.person_type() == ty)
            .expect("缺少指定类型的人头")
    }

    /// 吾妻：只要有稽古位就必补该位（不判不在、不去普通位）；唯一稽古位必定命中
    #[test]
    fn friend_fills_practice_position_when_any() {
        let mut game = crate::testing::sample_game();
        game.turn = 20;
        game.acts.gauge[2] = game.act_gauge_max();
        let friend = game.friend_person_index().expect("带友人卡");
        let practice_train = game.train_of_act(2);
        for seed in 0..50u64 {
            let mut probe = game.clone();
            probe.acts.gauge[2] = probe.act_gauge_max();
            let mut rng = StdRng::seed_from_u64(seed);
            probe.distribute_round(&mut rng).expect("分布失败");
            let positions: Vec<usize> = probe
                .distribution()
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.contains(&(friend as i32)))
                .map(|(train, _)| train)
                .collect();
            assert_eq!(
                positions,
                vec![practice_train],
                "seed {seed}: 吾妻只应出现在唯一稽古位"
            );
        }
        // 合宿全稽古：吾妻恰好出现 1 处（不可分身），且在某稽古位
        let mut camp = crate::testing::sample_game();
        camp.turn = 12;
        camp.plan = crate::TurnPlan {
            camp_zone: true,
            camp_year: Some(0),
            camp_regular: true,
            ..crate::TurnPlan::default()
        };
        let friend = camp.friend_person_index().expect("带友人卡");
        let mut rng = StdRng::seed_from_u64(9);
        camp.distribute_round(&mut rng).expect("分布失败");
        let positions: Vec<usize> = camp
            .distribution()
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.contains(&(friend as i32)))
            .map(|(train, _)| train)
            .collect();
        assert_eq!(positions.len(), 1, "合宿中吾妻应恰好出现 1 处（不可分身）");
    }

    /// 通用规则：同一训练位最多 1 名「友人 / 团队 / 理事长 / 记者」
    #[test]
    fn at_most_one_social_person_per_position() {
        for seed in 0..40u64 {
            let mut game = crate::testing::sample_game();
            game.turn = 20;
            game.acts.gauge[2] = game.act_gauge_max();
            let mut rng = StdRng::seed_from_u64(seed);
            game.distribute_round(&mut rng).expect("分布失败");
            for (train, slot) in game.distribution().iter().enumerate() {
                let social = slot
                    .iter()
                    .filter(|index| {
                        **index >= 0
                            && game
                                .persons
                                .get(**index as usize)
                                .is_some_and(|person| person.is_friend())
                    })
                    .count();
                assert!(
                    social <= 1,
                    "seed {seed}: 训练位 {train} 有多名友人/理事长/记者: {slot:?}"
                );
            }
        }
    }

    #[test]
    fn practice_five_types_lights_all_card_hints() {
        let mut game = crate::testing::sample_game();
        game.turn = 20;
        game.acts.gauge[0] = game.act_gauge_max();
        let mut rng = StdRng::seed_from_u64(3);
        game.distribute_round(&mut rng).expect("分布失败");
        game.distribute_hints(&mut rng).expect("灵感分配失败");
        // 全亮只作用于「排练位上的编成卡」，不再给其他训练位的卡点亮
        let practice = game.practice_acts();
        let distribution = game.distribution().to_vec();
        for (index, person) in game.persons().iter().enumerate() {
            if person.person_type() != PersonType::Card {
                continue;
            }
            let on_practice = distribution
                .iter()
                .enumerate()
                .any(|(train, list)| practice[train] && list.contains(&(index as i32)));
            if on_practice {
                assert!(person.hint(), "排练位上的编成卡应带灵感图标");
            }
        }
        let friend = person_of_type(&game, PersonType::ScenarioCard);
        assert!(!game.persons()[friend].hint(), "友人不产生灵感图标");
        let npc = person_of_type(&game, PersonType::Npc);
        assert!(!game.persons()[npc].hint(), "神驹不产生灵感图标");
    }

    use umaai_core::rng::TurnFixedRng;

    #[derive(Debug)]
    struct Draws {
        absent: bool,
        /// 实际落入的槽（`None` = 没有可行槽，本回合不出现）
        slot: Option<usize>,
        end: u64,
    }

    impl Draws {
        fn accepted(&self) -> Option<usize> {
            self.slot
        }
    }

    // 在随机流的副本上重建语义：与生产同口径（不在 1 字 + 可行槽采样 1 字）。
    // 计数器差值与“抽签次数”不一定相等，所以这里逐步重放并核对 end。
    fn probe_draws(g: &mut MatsuriGame, i: usize, mut rng: TurnFixedRng) -> Result<Draws> {
        let w = g.absent_weight(i);
        let absent = w > 0 && rng.random_bool(f64::from(w) / f64::from(500 + w));
        let mut slot = None;
        if !absent {
            let mut weights = [100i32; 5];
            if let Some(w) = weights.get_mut(g.persons[i].train_type() as usize) {
                *w += g.deyilv(i as i32) as i32;
            }
            let mut feasible = weights;
            for (train, weight) in feasible.iter_mut().enumerate() {
                let row = &g.distribution()[train];
                let blocked = row.len() >= TRAIN_CAP
                    || row.contains(&(i as i32))
                    || (g.persons[i].is_friend() && g.has_social_person(train));
                if blocked {
                    *weight = 0;
                }
            }
            // 与生产同口径：先按固定权重定「意向槽」，不可行才用同一个字回退
            let word = rng.next_u64();
            slot = match bucket_of(word, &weights) {
                Some(train) if feasible[train] > 0 => Some(train),
                _ => bucket_of(word, &feasible),
            };
        }
        Ok(Draws {
            absent,
            slot,
            end: rng.counter(),
        })
    }

    #[test]
    fn crn_same_board_burn_matches_engine() -> Result<()> {
        let mut base = crate::testing::sample_game();
        base.reset_distribution();
        let card = person_of_type(&base, PersonType::Card);
        let friend = base.friend_person_index().unwrap();
        let guest = person_of_type(&base, PersonType::Yayoi);
        let mut absent = 0;
        let mut exhausted = 0;
        for (case, i) in [
            ("empty", card),
            ("full", card),
            ("duplicate", card),
            ("social", friend),
        ] {
            let mut g = base.clone();
            for row in g.distribution_mut().iter_mut().take(5) {
                match case {
                    "full" => row.extend(
                        (0..base.persons.len() as i32)
                            .filter(|p| *p != i as i32)
                            .take(TRAIN_CAP),
                    ),
                    "duplicate" => row.push(i as i32),
                    "social" => row.push(guest as i32),
                    _ => (),
                }
            }
            for seed in 0..256 {
                let start = TurnFixedRng::new(seed);
                let trace = probe_draws(&mut g, i, start)?;
                let (mut burn, mut engine) = (start, start);
                let mut ordinary = g.clone();
                let before = g.distribution().clone();
                g.burn_locked_person(i, &mut burn)?;
                let result = Game::distribute_person(&mut ordinary, i as i32, true, &mut engine)?;
                assert_eq!(g.distribution(), &before);
                assert_eq!(burn, engine);
                assert_eq!(trace.end, engine.counter());
                assert_eq!(trace.accepted(), usize::try_from(result).ok());
                if trace.absent {
                    assert!(trace.slot.is_none());
                    absent += 1;
                } else if case == "empty" {
                    assert!(
                        trace.accepted().is_some(),
                        "空板必定落位（不再有手气差不出现）"
                    );
                } else {
                    assert!(trace.accepted().is_none(), "全部槽不可行时不出现");
                    exhausted += 1;
                }
            }
        }
        assert!(absent > 0 && exhausted > 0);
        Ok(())
    }
}
