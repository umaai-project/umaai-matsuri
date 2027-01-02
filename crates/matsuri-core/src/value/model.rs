//! 估值模型的 inherent 方法与单测（拆分自 `value`）
//!
//! 类型、常量与上下文结构在父模块；本文件只放 [`Model`](super::Model) 的实现与测试。

use super::*;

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

        // `Stage::End` 已完成当前回合発表会结算，教诲窗口须瞄准下一检查点（修复 W2/W4 读到旧检查点）
        let in_end_stage = matches!(game.stage, Stage::End);
        let checkpoint = game
            .data
            .schedule
            .iter()
            .find(|schedule| {
                if in_end_stage {
                    schedule.turn > turn
                } else {
                    schedule.turn >= turn
                }
            })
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
        let mot_step_values = Self::compute_mot_step_values(game, cfg);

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
                mot_step_values,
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
        let mot_step_values = Self::compute_mot_step_values(game, cfg);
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
                mot_step_values,
                kensan_act: None,
            },
        })
    }

    /// 预计算当前局面下干劲逐级跃迁 `[1→2, 2→3, 3→4, 4→5]` 的动态边际价值（评分点）
    ///
    /// 按「剩余非 URA 有效训练回合（受固定 +1 节点 T11/T35/T59/T72、剩余友人段数与自然事件折减）
    /// × 阶段单训干劲边际（前期羁绊未满低、彩圈成型后高）」折算；URA 期（`turn >= 72`）训练自带
    /// 干劲 +1，退化回基础权重 `weights.motivation`。
    fn compute_mot_step_values(game: &MatsuriGame, cfg: &TrainerConfig) -> [f64; 4] {
        let base_w = cfg.weights.motivation.max(0.0);
        if base_w <= 0.0 {
            return [0.0; 4];
        }
        let turn = game.turn();
        if turn >= 72 {
            return [base_w; 4];
        }
        let rem_pre_ura = f64::from((72 - turn).max(0));
        let rem_train = rem_pre_ura * 0.72;
        let (mut card_total, mut card_bonded) = (0u32, 0u32);
        for person in &game.persons {
            if person.origin == PersonOrigin::Card {
                card_total += 1;
                if person.friendship() >= 80 {
                    card_bonded += 1;
                }
            }
        }
        let bonded_ratio = if card_total > 0 {
            f64::from(card_bonded) / f64::from(card_total)
        } else {
            0.0
        };
        let phase = (f64::from(turn.max(0)) / 72.0).clamp(0.0, 1.0);
        // 羁绊与演目槽不吃干劲乘区：前期无彩圈时 +1 级干劲每训仅增 ~6-10 分，
        // 中后期彩圈与稽古成型后增至 ~40-65 分。
        let mot_scale = base_w / DEFAULT_MOTIVATION_WEIGHT;
        let per_turn_gain = (6.0 + 36.0 * bonded_ratio * bonded_ratio + 22.0 * phase) * mot_scale;

        let friend_rem = game.friend.out_used.iter().filter(|used| !**used).count() as f64;
        // 随机事件期望净回心情 (~0.06/回合) + 剩余友人出行摊薄
        let natural_rate = 0.06 + 0.65 * (friend_rem / rem_pre_ura.max(8.0));

        let mut future_fixed = [72i32; 4];
        let mut fixed_len = 0usize;
        for &node in &FREE_MOTIVATION_TURNS {
            if node > turn && fixed_len < future_fixed.len() {
                future_fixed[fixed_len] = node;
                fixed_len += 1;
            }
        }

        std::array::from_fn(|step| {
            // 距绝好调(5)的级差：4→5 为 1（碰到任意一次免费 +1 即追平），1→2 为 4
            let gap = 4 - step;
            let fixed_target = if gap <= fixed_len {
                future_fixed[gap - 1]
            } else {
                72
            };
            let fixed_train = f64::from((fixed_target - turn).max(0)) * 0.72;
            let natural_train = (gap as f64 / natural_rate) * 0.72;
            let horizon = fixed_train
                .min(natural_train)
                .min(rem_train)
                .min(MOTIVATION_HORIZON_CAP);
            (per_turn_gain * horizon).max(base_w)
        })
    }

    /// 当前亮起演目数（供 v4 特征提取复用，零额外循环）
    #[inline]
    pub(crate) fn lit_count(&self) -> usize {
        self.ctx.lit_count
    }

    /// 末段满槽超额压力（供 v4 特征提取复用，零额外循环）
    #[inline]
    pub(crate) fn endgame_pressure(&self) -> f64 {
        self.ctx.endgame_pressure
    }

    /// 单动作估值（评分点）
    pub(crate) fn action_value(&self, action: &Action) -> f64 {
        self.action_with_board(action, |_, _| 0.0)
    }

    pub(crate) fn action_with_board(
        &self,
        action: &Action,
        correction: impl FnOnce(&crate::TrainingPreview, &crate::game::train::TrainSlotEval) -> f64,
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

    /// 单遍同时求动作纯手写基线分、预期体力变化与预期 PT 增益（v4 特征热路径用，零重复遍历）
    pub(crate) fn action_eval_v4(
        &self,
        action: &Action,
        mut on_train: impl FnMut(&crate::TrainingPreview, &crate::game::train::TrainSlotEval),
    ) -> (f64, f64, f64) {
        match action {
            Action::Train(train) => {
                let mut vital_delta = 0.0;
                let mut pt_gain = 0.0;
                let score = self.train_value(usize::from(*train), false, action, |p, scan| {
                    vital_delta = f64::from(p.value.vital);
                    pt_gain = f64::from(p.value.status_pt[5]);
                    on_train(p, scan);
                    0.0
                });
                (score, vital_delta, pt_gain)
            }
            Action::ActTrain(act) => {
                let act = usize::from(*act);
                let Some(row) = self.game.data.acts.get(act) else {
                    return (f64::NEG_INFINITY, 0.0, 0.0);
                };
                let mut vital_delta = 0.0;
                let mut pt_gain = 0.0;
                let score = self.train_value(row.train, true, action, |p, scan| {
                    vital_delta = f64::from(p.value.vital);
                    pt_gain = f64::from(p.value.status_pt[5]);
                    on_train(p, scan);
                    0.0
                });
                (score, vital_delta, pt_gain)
            }
            Action::Race => {
                let (val, pt) = self.race_value_and_pt();
                let vital = if self.game.plan.race { 0.0 } else { -15.0 };
                (val, vital, pt)
            }
            Action::Rest => {
                let (val, vital) = self.rest_value_and_vital();
                (val, vital, 0.0)
            }
            Action::NormalOuting => (
                self.normal_outing_value(),
                self.normal_outing_expected_vital(),
                0.0,
            ),
            Action::FriendOuting => self.friend_outing_eval(),
            Action::Clinic => (self.clinic_value(), 20.0, 0.0),
            Action::AssignAdvice(_) | Action::ChooseFusion(_) => (f64::NEG_INFINITY, 0.0, 0.0),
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
            // 上档：最低演目槽 +1（三则、满槽跳过）+ 按概率解一个 debuff
            total += self.weights.gauge;
            let clear_prob = self
                .game
                .data
                .event_extras
                .iter()
                .find(|extra| extra.event_id == KENSAN_EVENT_ID && extra.choice == 0)
                .map_or(0.0, |extra| extra.clear_debuff_prob);
            total += clear_prob * self.debuff_clear_value();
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

    /// 构造 v2 教诲窗口全局特征与 5 演目上下文特征（供采样导出与三级预计算推理共享）
    fn build_advice_v2_inputs(
        &self,
        actx: &AdviceCtx,
    ) -> (AdviceGlobalInputs, [AdviceActInputs; 5]) {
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
        let (pt_sat, hint_sat, qie_norm) = self.game.skill_pool_economy();
        let global = AdviceGlobalInputs {
            turn,
            horizon: actx.horizon,
            camp_turns: actx.camp_turns,
            ura_flag,
            pt_sat,
            hint_sat,
            qie_norm,
        };
        let cp_need = self.ctx.checkpoint.as_ref().map_or(0, |cp| cp.required);
        let min_level = self
            .game
            .acts
            .level
            .iter()
            .map(|&lv| lv.clamp(1, 10))
            .min()
            .unwrap_or(1);
        let mean_rem_ratio = actx.rem_ratio.iter().sum::<f64>() / 5.0;
        let uma = self.game.uma();
        let acts = std::array::from_fn(|act| {
            let level = self.game.acts.level[act].clamp(1, 10);
            AdviceActInputs {
                act_level: level,
                act_gauge: self.game.acts.gauge[act],
                persons: actx.persons[act],
                cards: actx.cards[act],
                avg_friend: actx.avg_friend[act],
                rem_ratio: actx.rem_ratio[act],
                act_cp_gap: (cp_need - level).max(0),
                is_wit: act == 4,
                persons_share: actx.share[act],
                unbonded_cards: actx.unbonded_cards[act],
                native_cards: actx.native_cards[act],
                act_level_rel: f64::from(level - min_level) / 5.0,
                headroom_rel: actx.rem_ratio[act] - mean_rem_ratio,
                status_norm: f64::from(uma.five_status[act].max(0)) / 3200.0,
            }
        });
        (global, acts)
    }

    /// 提取当前教诲窗口全部 5×5 槽位对的 36 维无量纲特征（供离线采样与宏观头推理共用）
    pub(crate) fn advice_slot_features(&self) -> [[[f32; ADVICE_FEAT_DIM]; 5]; 5] {
        let actx = self.build_advice_ctx();
        let camp_active = actx.camp_turns > 0.0;
        let (global_in, acts_in) = self.build_advice_v2_inputs(&actx);
        let global_feats = extract_global_features(&global_in);
        let mut out = [[[0.0f32; ADVICE_FEAT_DIM]; 5]; 5];
        for (act, row) in out.iter_mut().enumerate() {
            let level = acts_in[act].act_level as usize;
            let act_feats = extract_act_features(&acts_in[act]);
            for (source, cell) in row.iter_mut().enumerate() {
                let effect = self.game.advice_effect_of(source, level);
                let eff_feats = extract_effect_features(&effect, camp_active);
                *cell = concat_slot_features(&eff_feats, &act_feats, &global_feats);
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
    pub(super) fn build_advice_ctx(&self) -> AdviceCtx {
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
        // `Stage::End` 教诲窗口支配下一回合起的新周期：T47 End 按 T48 判定，正确纳入第 2 批 5 名神驹
        let effective_turn = if matches!(self.game.stage, Stage::End) {
            turn + 1
        } else {
            turn
        };
        let mut persons = [0.0f64; 5];
        let mut cards = [0.0f64; 5];
        let mut unbonded_cards = [0.0f64; 5];
        let mut native_cards = [0.0f64; 5];
        let mut friend_sum = [0.0f64; 5];
        let deck_len = self.game.base.deck.len();
        for (index, person) in self.game.persons.iter().enumerate() {
            let Some(act) = person.act else { continue };
            if act >= 5 || !self.game.person_is_available_at(index, effective_turn) {
                continue;
            }
            persons[act] += 1.0;
            if person.origin == PersonOrigin::Card {
                cards[act] += 1.0;
                let fs = person.friendship();
                friend_sum[act] += f64::from(fs);
                if fs < 80 {
                    unbonded_cards[act] += 1.0;
                }
                if index < deck_len && self.game.base.deck[index].card_type == act as i32 {
                    native_cards[act] += 1.0;
                }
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
        let rem_ratio = std::array::from_fn(|act| {
            let limit = uma.five_status_limit[act].max(1);
            let rem = (limit - uma.five_status[act]).max(0);
            f64::from(rem) / f64::from(limit)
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
            unbonded_cards,
            native_cards,
            rem_ratio,
        }
    }

    /// 建立教诲分配查表（槽位价值 5×5 + 801 目标演目）
    fn build_advice_cache(&self) -> AdviceCache {
        let mut slot = [[0.0f64; 5]; 5];
        let actx = self.build_advice_ctx();
        if let Some(head) = self.advice_head {
            let camp_active = actx.camp_turns > 0.0;
            let (global_in, acts_in) = self.build_advice_v2_inputs(&actx);
            let global_feats = extract_global_features(&global_in);
            let global_bias = head.precompute_global_bias(&global_feats);
            for (act, row) in slot.iter_mut().enumerate() {
                let level = acts_in[act].act_level as usize;
                let act_feats = extract_act_features(&acts_in[act]);
                let act_bias = head.precompute_act_bias(&global_bias, &act_feats);
                for (source, cell) in row.iter_mut().enumerate() {
                    let effect = self.game.advice_effect_of(source, level);
                    let eff_feats = extract_effect_features(&effect, camp_active);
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
        correction: impl FnOnce(&crate::TrainingPreview, &crate::game::train::TrainSlotEval) -> f64,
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
        let all_hint = keiko
            && self.game.deck_has_five_types()
            && self.game.act_effect(self.game.act_of_train(train)).all_hint;
        let effective_hints = if all_hint {
            scan.hint_count
        } else {
            scan.hint_count.min(1)
        };
        let friendship_val = (scan.fs_base_weighted
            + if lesson > 0 {
                f64::from(lesson) * scan.fs_lesson_weight
            } else {
                0.0
            })
            * self.weights.friendship
            + f64::from(effective_hints) * self.weights.hint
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
        // 智力训练（train == 4）失败无任何效果：失败端为 0；成功端已含本次体力消耗，
        // 随 (1 - p) 加权。其余训练失败端按真实失败事件结构算动态期望损失。
        let fail = if train == 4 {
            0.0
        } else {
            -self.train_fail_penalty(fail_prob)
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
        expected + correction(&preview, &scan)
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
    pub(super) fn endgame_keiko_bonus(&self, action: &Action) -> f64 {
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

    /// 非智训练失败的动态期望损失（正值，评分点）
    ///
    /// 与 `game/train.rs::apply_training_failure` 及 `events.json` (`training_fail` / `training_fail_low`)
    /// 同口径：以 `fail_prob` 二次触发大失败，综合五维扣分、动态干劲损失（联动心情盾）与
    /// `bad_trainer` 染病损失（联动幸运盾与剩余非 URA 回合）。
    fn train_fail_penalty(&self, fail_prob: f64) -> f64 {
        let big_p = fail_prob.clamp(0.0, 1.0);
        let small_p = 1.0 - big_p;
        let uma = self.game.uma();
        let cur_mot = uma.motivation;

        // 1. 五维扣分（普通：-10 速；大失败：-10 速/耐/力）
        let small_stat = -self.status_gain(&[-10, 0, 0, 0, 0]);
        let big_stat = -self.status_gain(&[-10, -10, -10, 0, 0]);

        // 2. 干劲损失（心情盾挡掉整次下降，仅计 1 层盾折算成本）
        let (small_mot, big_mot) = if uma.flags.positive_thinking_count > 0 {
            let step_idx = (cur_mot - 2).clamp(0, 3) as usize;
            let shield_cost = self.ctx.mot_step_values[step_idx];
            (shield_cost, shield_cost)
        } else {
            (
                -self.motivation_gain(cur_mot, -1),
                -self.motivation_gain(cur_mot, -3),
            )
        };

        // 3. 不擅长练习染病损失（普通 33% / 大失败 100%；已染病为 0；有幸运盾按消耗 1 层盾折算）
        let already_bad = uma.flags.bad_trainer || uma.flags.ill.contains(Ill::BAD_TRAINER);
        let (small_ill, big_ill) = if already_bad {
            (0.0, 0.0)
        } else {
            let rem_frac = (72 - self.game.turn()).clamp(0, 72) as f64 / 72.0;
            let base_harm = BAD_TRAINER_CLINIC_MAX * rem_frac;
            let unit_harm = if uma.flags.lucky_count > 0 {
                base_harm.max(OTHER_ILL_PENALTY) * 0.6
            } else {
                base_harm
            };
            (0.33 * unit_harm, unit_harm)
        };

        small_p * (small_stat + small_mot + small_ill) + big_p * (big_stat + big_mot + big_ill)
    }

    /// 休息估值（普通 / 合宿版；含演目槽 +1）
    fn rest_value(&self) -> f64 {
        self.rest_value_and_vital().0
    }

    /// 休息估值与预期回体（单遍共享计算）
    fn rest_value_and_vital(&self) -> (f64, f64) {
        let vital = self.game.uma().vital;
        let (mut value, expected_vital) = if self.game.plan.camp_rest {
            let cur_mot = self.game.uma().motivation;
            let mot_gain = self.motivation_gain(cur_mot, 1);
            let fat_gain = if self.is_fat() { self.weights.fat } else { 0.0 };
            (self.vital_gain(vital, 40) + mot_gain + fat_gain, 40.0)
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

    /// 普通出行是否具备抓娃娃触发条件（`turn >= 24 && !uma.flags.doll`）
    fn can_trigger_doll(&self) -> bool {
        self.game.turn() >= 24 && !self.game.uma().flags.doll
    }

    /// 普通出行预期体力变化（按当前能否触发抓娃娃动态计算）
    fn normal_outing_expected_vital(&self) -> f64 {
        let cache = normal_outing_cache();
        cache.base_vital
            + if self.can_trigger_doll() {
                cache.doll_prob * cache.doll_vital
            } else {
                0.0
            }
    }

    /// 普通出行估值（常规 1–3 等权期望 + 条件叠加抓娃娃期望 + 演目槽 +1）
    fn normal_outing_value(&self) -> f64 {
        let cache = normal_outing_cache();
        let mut expected = if cache.base.is_empty() {
            60.0
        } else {
            let mut sum = 0.0;
            for event in &cache.base {
                if let Some(group) = event.choices.first() {
                    sum += self.event_choice_value(0, 0, group);
                }
            }
            sum / cache.base.len() as f64
        };
        if self.can_trigger_doll()
            && cache.doll_prob > 0.0
            && let Some(doll) = cache.doll
            && let Some(group) = doll.choices.first()
        {
            expected += cache.doll_prob * self.event_choice_value(0, 0, group);
        }
        let mut value = expected + self.resource_value(&Action::NormalOuting);
        // 满体力闲逛惩罚（GA 验证：vital ≥ 70 时普通出行是浪费）
        value -= self.idle_penalty(self.game.uma().vital);
        value
    }

    /// 友人出行估值（段事件最优期望 + 最低演目 Lv+1 + 槽 +1 − 满体满心情闲置惩罚）
    fn friend_outing_value(&self) -> f64 {
        self.friend_outing_eval().0
    }

    /// 友人出行估值、最优选项预期回体与预期 PT 增益（单遍共享，避免热路径重复遍历事件选项）
    fn friend_outing_eval(&self) -> (f64, f64, f64) {
        if self.game.friend_outing_add_level().is_none() {
            return (f64::NEG_INFINITY, 0.0, 0.0);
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
        let (expected, expected_vital, expected_pt) = match event {
            None => (50.0, 20.0, 0.0),
            Some(event) if event.choices.is_empty() => (0.0, 0.0, 0.0),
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
                let (raw_vital, raw_pt) = if total_prob > 0.0 {
                    let v = group
                        .iter()
                        .map(|row| f64::from(row.value.vital) * f64::from(row.prob.max(0)))
                        .sum::<f64>()
                        / total_prob;
                    let p = group
                        .iter()
                        .map(|row| f64::from(row.value.status_pt[5]) * f64::from(row.prob.max(0)))
                        .sum::<f64>()
                        / total_prob;
                    (v, p)
                } else {
                    (0.0, 0.0)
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
                (best_val, adj_vital, raw_pt)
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
        (value, expected_vital, expected_pt)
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
        self.race_value_and_pt().0
    }

    fn race_value_and_pt(&self) -> (f64, f64) {
        let forced = self.game.plan.race;
        let urgency = if forced {
            0.0
        } else {
            self.free_race_urgency()
        };
        if !forced && !self.cfg.self_race && urgency <= 0.0 {
            return (f64::NEG_INFINITY, 0.0);
        }
        let (reward, expected_pt) = self.estimated_race_reward_and_pt();
        let mut value = reward + self.resource_value(&Action::Race);
        if forced {
            value += FORCED_RACE_BASE;
        }
        value += self.cfg.free_race_urgency * urgency * FORCED_RACE_BASE;
        (value, expected_pt)
    }

    /// 治病估值（强负面病位给保底高分；纯变胖 / 纯不擅长练习按回体 − 闲置惩罚 + 对应解病价值折算）
    fn clinic_value(&self) -> f64 {
        const HARD_ILL_MASK: u8 = !(Ill::FAT.bits() | Ill::BAD_TRAINER.bits());
        let flags = &self.game.uma().flags;
        if flags.ill.is_empty() && !flags.bad_trainer {
            return 0.0;
        }
        let hard_ill = flags.ill.bits() & HARD_ILL_MASK != 0;
        let mut value = if hard_ill {
            CLINIC_VALUE
        } else {
            let vital = self.game.uma().vital;
            self.vital_gain(vital, 20) - self.idle_penalty(vital)
        };
        if flags.ill.contains(Ill::FAT) {
            value += self.weights.fat;
        }
        if !hard_ill && (flags.bad_trainer || flags.ill.contains(Ill::BAD_TRAINER)) {
            // URA 期（turn >= 72）午式骏大祭演出免失败率，不擅长练习影响趋近 0；按剩余非 URA 回合线性衰减
            let remaining = (72 - self.game.turn()).clamp(0, 72) as f64;
            value += BAD_TRAINER_CLINIC_MAX * (remaining / 72.0);
        }
        value
    }

    /// 比赛奖励期望与期望 PT 增益（目标赛 / URA 决赛 / 自选赛按等级取事件；五维与 PT 分别吃倍率）
    fn estimated_race_reward_and_pt(&self) -> (f64, f64) {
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
            return (80.0, 0.0);
        };
        let Some(group) = event.choices.first() else {
            return (0.0, 0.0);
        };
        if group.is_empty() {
            return (0.0, 0.0);
        }
        // 五维与 PT 倍率不同（铁心 PT ×0.46）：直接在栈上缩放面板，避免深拷贝 EventData
        let stats_scale = self.game.race_scale();
        let pt_scale = stats_scale * self.game.race_pt_rate();
        let total_prob: i32 = group.iter().map(|row| row.prob.max(0)).sum();
        let mut total = 0.0;
        let mut pt_total = 0.0;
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
            pt_total += weight * f64::from(scaled.status_pt[5]);
        }
        (total, pt_total)
    }

    // ------------------------------------------------------------------
    // 基础折算
    // ------------------------------------------------------------------

    /// 五维增量评分（含策略权重 `status_weights`）
    #[inline]
    pub(super) fn status_gain(&self, gains: &[i32; 5]) -> f64 {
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

    /// 干劲增量价值（按 `[1..=5]` 边界夹取并累加逐级动态边际；负增量返回负值）
    #[inline]
    pub(super) fn motivation_gain(&self, current: i32, delta: i32) -> f64 {
        if delta == 0 {
            return 0.0;
        }
        let from = current.clamp(1, 5);
        let to = (from + delta).clamp(1, 5);
        if to == from {
            return 0.0;
        }
        let (lo, hi, sign) = if to > from {
            (from, to, 1.0)
        } else {
            (to, from, -1.0)
        };
        let mut sum = 0.0;
        for level in lo..hi {
            sum += self.ctx.mot_step_values[(level - 1) as usize];
        }
        sum * sign
    }

    /// 一次 `ActionValue` 的评分折算（属性 + PT + 体力 + 干劲 + 羁绊 + 灵感）
    pub(super) fn value_of(&self, value: &ActionValue) -> f64 {
        self.value_of_with(value, false)
    }

    /// `ActionValue` 折算；`training` = 是否套用溢出层的非近顶轴放大
    fn value_of_with(&self, value: &ActionValue, training: bool) -> f64 {
        let gains: [i32; 5] = std::array::from_fn(|axis| value.status_pt[axis]);
        let cur_mot = self.game.uma().motivation;
        self.status_gain_with(&gains, training)
            + self.pt_gain(value.status_pt[5])
            + self.vital_gain(self.game.uma().vital, value.vital)
            + self.motivation_gain(cur_mot, value.motivation)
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

    /// 动作的演目资源价值（槽 / Lv / 达标急迫 / 亮起囤积惩罚；跳过 DiagGuard 原子操作与重复计算）
    pub(super) fn resource_value(&self, action: &Action) -> f64 {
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

    /// 状态增删的估值（`sign`：+1 = 添加，-1 = 移除）
    pub(super) fn flags_value(&self, flags: Option<&UmaFlags>, sign: f64) -> f64 {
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
        (benefit - harm) * sign + self.qie_transition_value(flags, sign >= 0.0)
    }

    /// 切者 / 小切状态转移带来的终局技能估值差（同源两段凹函数，单位 = 官方评分点）
    ///
    /// 按剩余回合比例线性投影终局 PT 与累计灵感，再比较当前折扣 `q_before` 与转移后折扣
    /// `q_after` 的技能评分差；已持切者再得切者 / 小切时边际为 `0`。
    fn qie_transition_value(&self, flags: &UmaFlags, is_add: bool) -> f64 {
        if !flags.qiezhe && !flags.xiaoqie {
            return 0.0;
        }
        let cur = &self.game.uma().flags;
        let q_before = crate::skill_eval::qie_discount_of(cur);
        let mut next = cur.clone();
        if is_add {
            if flags.qiezhe {
                next.gain_qiezhe();
            } else if flags.xiaoqie && !next.qiezhe {
                next.xiaoqie = true;
            }
        } else {
            if flags.qiezhe {
                next.qiezhe = false;
            }
            if flags.xiaoqie {
                next.xiaoqie = false;
            }
        }
        let q_after = crate::skill_eval::qie_discount_of(&next);
        if (q_after - q_before).abs() < 1e-12 {
            return 0.0;
        }
        let uma = self.game.uma();
        let max_turn = f64::from(self.game.max_turn().max(1));
        let rem = (f64::from((self.game.max_turn() - self.game.turn()).max(0)) / max_turn)
            .clamp(0.0, 1.0);
        let proj_pt = f64::from(uma.skill_pt.max(0)) + QIE_PROJ_FULL_GAME_PT * rem;
        let proj_hints = uma.total_hints.max(0) + (QIE_PROJ_FULL_GAME_HINTS * rem).round() as i32;
        self.game
            .eval_skill_score_with(proj_pt, proj_hints, q_after)
            - self
                .game
                .eval_skill_score_with(proj_pt, proj_hints, q_before)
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
    pub(super) fn slot_value(
        &self,
        effect: &AdviceSlotEffect,
        act: usize,
        actx: &AdviceCtx,
    ) -> f64 {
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
        // 体力打折只对负消耗生效（结算 `if keiko && vital < 0`）：乘该演目稽古
        // 体力消耗因子，智力稽古回体 +5 时直接归零，不再给零效果槽正分。
        keiko_value += f64::from(effect.keiko_vital_cost_drop)
            * 0.4
            * keiko
            * staff
            * self.keiko_vital_cost_factor(act);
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

    /// 该演目稽古体力消耗因子 `max(0, -keiko_vital) / 25`
    ///
    /// 数据源 `data.training.keiko`（行序 = 训练位，末列体力；两档体力现同值，
    /// 智力 +5、其余 -25）。时期切换点 turn 23 与稽古基础表同口径。
    fn keiko_vital_cost_factor(&self, act: usize) -> f64 {
        let train = self.game.data.acts.get(act).map_or(act, |row| row.train);
        let rows = if self.game.turn() < 23 {
            &self.game.data.training.keiko.junior
        } else {
            &self.game.data.training.keiko.classic
        };
        let vital = rows.get(train).map_or(0, |row| row[6]);
        f64::from(-vital).max(0.0) / 25.0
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
