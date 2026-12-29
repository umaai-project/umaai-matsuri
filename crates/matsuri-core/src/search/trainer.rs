//! 搜索训练员的 inherent 方法与 `Trainer` 契约实现（拆分自 `search`）
//!
//! 公共类型、常量与该结构体定义在父模块。

use super::*;

/// 单次反事实状态 CRN rollout 终局观测（官方评分口径）
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CrnStateSample {
    /// 官方终局评分（`Game::calc_score`）
    pub(crate) official_score: f64,
    /// 终局纯技能点（`uma.skill_pt`）
    pub(crate) terminal_pt: f64,
    /// 从起点到终局的新增灵感等级（`(terminal.total_hints - root.total_hints).max(0)`）
    pub(crate) future_hints_delta: f64,
}

impl MatsuriSearchTrainer {
    /// 用剧本配置 + 引擎搜索参数构造；`[search].search_n = 0` / `max_depth > 0` 直接拒绝
    ///
    /// `search_n` 以剧本配置为准（每候选 rollout 次数），入口层只需用 env / 覆盖层
    /// 改写 `matsuri_config.search.search_n`；引擎 `SearchConfig` 只提供内核参数。
    pub fn new(config: MatsuriConfig, mut search: SearchConfig) -> Result<Self> {
        if config.search.search_n == 0 {
            bail!("search.search_n 必须大于 0（0 = 手写档，不应构造搜索训练员）");
        }
        if search.max_depth != 0 {
            bail!("叶子估值器接口已预留，截断搜索未接；max_depth 必须为 0");
        }
        let sau_enabled = config.search.sau.is_enabled();
        let apex_enabled = config.search.apex.is_enabled();
        if sau_enabled {
            if config.search.scheme != SearchSchemeKind::Race {
                bail!(
                    "search.sau 仅支持 scheme = race（当前 {:?}）",
                    config.search.scheme
                );
            }
            if config.search.darc.is_enabled() {
                bail!("search.sau 要求关闭 D-ARC（[search.darc] enabled = false）");
            }
        }
        if apex_enabled {
            if let Err(msg) = config.search.apex.validate() {
                bail!("search.apex 配置非法: {msg}");
            }
            if config.search.scheme != SearchSchemeKind::Race {
                bail!(
                    "search.apex 仅支持 scheme = race（当前 {:?}）",
                    config.search.scheme
                );
            }
            if config.search.darc.is_enabled() {
                bail!("search.apex 要求关闭 D-ARC（[search.darc] enabled = false）");
            }
            if sau_enabled {
                bail!("search.apex 与 search.sau 互斥，不可同时启用");
            }
        }
        let advice_coarse_enabled = config.search.advice_coarse.is_enabled();
        if advice_coarse_enabled {
            if let Err(msg) = config.search.advice_coarse.validate() {
                bail!("search.advice_coarse 配置非法: {msg}");
            }
            if !config.search.advice_full_race {
                bail!("search.advice_coarse 要求开启 search.advice_full_race = true");
            }
        }
        search.search_n = config.search.search_n;
        // 搜索层 PT 偏好与手写档脱钩：缺省固定 1.0（官方评分口径），SAU 强制 1.0，其余允许显式覆写
        search.pt_favor_rate = if sau_enabled {
            1.0
        } else {
            config.search.pt_favor_rate.unwrap_or(1.0)
        };
        let darc_enabled = config.search.darc.is_enabled();
        let radical_forced = darc_enabled || sau_enabled || apex_enabled;
        match config.search.scheme {
            SearchSchemeKind::Ucb => {
                // 引擎分发必须与剧本配置一致；未编入 audit-arms 时引擎会明确报错
                search.scheme = SearchScheme::Ucb;
                if radical_forced {
                    search.radical_factor_max = 0.0;
                    search.use_ucb = false;
                    search.record_ordered_rollouts = true;
                } else if config.search.event {
                    search.record_ordered_rollouts = true;
                }
            }
            SearchSchemeKind::Sh => {
                search.scheme = SearchScheme::sh(config.search.search_n);
                search.search_group_size = SH_GROUP_ALIGN;
                search.record_ordered_rollouts = true;
                if radical_forced {
                    search.radical_factor_max = 0.0;
                }
            }
            SearchSchemeKind::Race => {
                search.scheme = SearchScheme::Race;
                search.record_ordered_rollouts = true;
                if radical_forced {
                    search.radical_factor_max = 0.0;
                }
            }
        }
        // 对照臂只在 audit-arms 构建可用：构造期就拒绝，避免跑到第一次搜索才报错
        if !umasim::search::audit_arms_supported() {
            match &search.scheme {
                SearchScheme::Ucb if search.use_ucb => {
                    bail!("UCB 分配需要 audit-arms 构建（--features audit-arms）");
                }
                SearchScheme::Sh { .. } => {
                    bail!("SH 分配需要 audit-arms 构建（--features audit-arms）");
                }
                _ => {}
            }
        }
        let pt_favor_rate = search.pt_favor_rate;
        let apex_ref_score = config.search.apex.effective_ref_score(pt_favor_rate);
        let mut scope = config.search.clone();
        if sau_enabled {
            scope.pt_favor_rate = Some(1.0);
        }
        let fallback = MatsuriTrainer::new(config.clone());
        let rollout_trainer = MatsuriTrainer::for_rollout(config.clone());
        let probe = Arc::new(Mutex::new(Vec::new()));
        let searcher = FlatSearch::<MatsuriGame>::new(search.clone())
            .with_rollout_trainer(MatsuriTrainer::for_rollout(config.clone()))
            .with_parallel(true)
            .with_probe(Arc::clone(&probe));
        let advice_coarse_n = if advice_coarse_enabled {
            config.search.advice_coarse.coarse_n
        } else {
            ADVICE_RACE_COARSE_N
        };
        let advice_full_coarse = (config.search.scheme == SearchSchemeKind::Race
            && config.search.advice_full_race
            && config.search.search_n > advice_coarse_n)
            .then(|| {
                let mut full_cfg = search.clone();
                full_cfg.scheme = SearchScheme::Race;
                full_cfg.search_n = advice_coarse_n;
                full_cfg.record_ordered_rollouts = advice_coarse_enabled;
                FlatSearch::<MatsuriGame>::new(full_cfg)
                    .with_rollout_trainer(MatsuriTrainer::for_rollout(config.clone()))
                    .with_parallel(true)
            });
        let fusion_search = config.search.dynamic_fusion.then(|| {
            FlatSearch::<MatsuriGame>::new(search.clone())
                .with_rollout_trainer(
                    MatsuriTrainer::for_rollout(config.clone()).with_ignore_route_prior(true),
                )
                .with_parallel(true)
                .with_probe(Arc::clone(&probe))
        });
        let mut coarse_cfg = search;
        coarse_cfg.scheme = SearchScheme::Ucb;
        coarse_cfg.search_n = coarse_cfg.search_n.clamp(1, ADVICE_COARSE_N);
        coarse_cfg.use_ucb = false;
        coarse_cfg.radical_factor_max = 0.0;
        coarse_cfg.record_ordered_rollouts = darc_enabled;
        let coarse_advice = FlatSearch::<MatsuriGame>::new(coarse_cfg)
            .with_rollout_trainer(MatsuriTrainer::for_rollout(config.clone()))
            .with_parallel(true);
        let offline_luck = OfflineLuckState::new(config.p90.clone())?;
        let trainer = Self {
            search: searcher,
            coarse_advice,
            advice_full_coarse,
            fusion_search,
            unbiased_eval: None,
            rollout_config: config,
            fallback,
            rollout_trainer,
            scope,
            pt_favor_rate,
            apex_ref_score,
            last: Mutex::new(None),
            probe,
            last_ordered: Mutex::new(None),
            last_health: Mutex::new(None),
            offline_luck: Mutex::new(offline_luck),
            external_luck: Mutex::new(None),
        };
        if darc_enabled {
            let eval_n = DARC_DEFAULT_UNBIASED_EVAL_N.min(trainer.scope.search_n);
            Ok(trainer.with_unbiased_eval_n(eval_n))
        } else {
            Ok(trainer)
        }
    }

    /// 注入或清空在线会话的权威运气上下文（单次决策消费后自动清空，避免串帧泄漏）
    pub fn set_external_luck(&self, ctx: Option<ExternalLuck>) {
        *self
            .external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ctx;
    }

    /// 取出并清空外部运气上下文（供最终决策消费）
    pub(crate) fn take_external_luck(&self) -> Option<ExternalLuck> {
        self.external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// 用首轮归约结果和剧本运气信号冻结本次决策的风险上下文。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn freeze_risk(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        index_map: &[usize],
        hand_index: usize,
        external: Option<&ExternalLuck>,
        r0_best: usize,
        action_results: &[ActionResult],
        terminal_results: &[MatsuriTerminalStats],
    ) -> FrozenDarcContext {
        let hand_pos = index_map.iter().position(|&orig| orig == hand_index);
        let r0_best_official = terminal_results
            .get(r0_best)
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let hand_official = hand_pos
            .and_then(|pos| terminal_results.get(pos))
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(r0_best_official);
        let mut best_official = terminal_results
            .iter()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .fold(f64::NEG_INFINITY, f64::max);
        if !best_official.is_finite() {
            best_official = hand_official;
        }
        let rollout_stdev = hand_pos
            .and_then(|pos| terminal_results.get(pos))
            .map(|t| t.official_score.stdev())
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .or_else(|| {
                terminal_results
                    .get(r0_best)
                    .map(|t| t.official_score.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .or_else(|| {
                action_results
                    .get(r0_best)
                    .map(|r| r.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .unwrap_or(0.0);
        let career_failed_rate = terminal_results
            .get(r0_best)
            .map(|t| t.career_failed.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let preview_input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered: false,
        };
        let (z_luck, sigma_rem) = self.preview_luck(external, preview_input);
        let gate = self.build_gate(game);
        let lambda = risk::effective_lambda(&self.scope.darc.risk(), z_luck, gate);
        FrozenDarcContext {
            lambda,
            z_luck,
            sigma_rem,
            gate,
        }
    }

    /// 在只读上下文上试算本回合实时 `(z_luck, sigma_rem)`（绝不修改任何追踪器）
    pub(crate) fn preview_luck(
        &self,
        external: Option<&ExternalLuck>,
        input: DecisionInput,
    ) -> (Option<f64>, Option<f64>) {
        match external {
            Some(ExternalLuck::Resolved { z_luck, sigma_rem }) => (*z_luck, *sigma_rem),
            Some(ExternalLuck::Preview(tracker)) => preview_on_tracker(tracker.clone(), input),
            None => {
                let cloned = self
                    .offline_luck
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .preview_clone(input.turn);
                preview_on_tracker(cloned, input)
            }
        }
    }

    /// 执行 D-ARC 零滞后排序（消费外部上下文；关闭时直接走引擎首选）
    pub(crate) fn resolve_darc_decision(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        index_map: &[usize],
        hand_index: usize,
        fallback_hand: Option<&SearchCandidate>,
    ) -> DarcDecision {
        let external = self.take_external_luck();
        let engine_pick = out.best_action_idx;
        if !self.scope.darc.is_enabled() {
            return DarcDecision {
                picked: engine_pick,
                trace: None,
                hand_official: 0.0,
                best_official: 0.0,
                is_external: external.is_some(),
            };
        }
        let (hand_official, best_official, rollout_stdev, career_failed_rate) =
            extract_luck_stats(out, index_map, hand_index, fallback_hand);
        let preview_input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered: false,
        };
        let (z_luck, sigma_rem) = self.preview_luck(external.as_ref(), preview_input);
        let gate = self.build_gate(game);
        let picked_darc = out.ordered_rollouts.as_ref().and_then(|ordered| {
            risk::pick(
                &ordered.per_candidate,
                engine_pick,
                &self.scope.darc.risk(),
                &RiskContext {
                    z_luck,
                    sigma_rem,
                    gate,
                },
            )
        });
        let (picked, trace) = match picked_darc {
            Some(best) => {
                let chosen_orig = index_map[best.index];
                let engine_orig = index_map[engine_pick];
                (
                    best.index,
                    Some(DarcTrace {
                        lambda: best.lambda,
                        z_luck,
                        sigma_rem,
                        delta: best.delta,
                        gate,
                        engine_pick: engine_orig,
                        flipped: chosen_orig != engine_orig,
                        chosen_ucvar: best.ucvar,
                        chosen_objective: best.objective,
                        chosen_penalty: best.penalty,
                    }),
                )
            }
            None => (engine_pick, None),
        };
        DarcDecision {
            picked,
            trace,
            hand_official,
            best_official,
            is_external: external.is_some(),
        }
    }

    /// 离线模式下向内部 `LuckTracker` 提交本回合观测与实际动作（含无偏重估）
    pub(crate) fn commit_offline_darc_luck<A>(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        out: &SearchOutput<A, MatsuriTerminalStats>,
        decision: &DarcDecision,
        unbiased_official: Option<f64>,
    ) {
        if !self.scope.darc.is_enabled() || decision.is_external {
            return;
        }
        let chosen_official = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(decision.hand_official);
        let rollout_stdev = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.official_score.stdev())
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .or_else(|| {
                out.action_results
                    .get(decision.picked)
                    .map(|r| r.stdev())
                    .filter(|sd| sd.is_finite() && *sd > 0.0)
            })
            .unwrap_or(0.0);
        let career_failed_rate = out
            .terminal_results
            .get(decision.picked)
            .map(|t| t.career_failed.mean())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: decision.hand_official,
            best_official_score: decision.best_official,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered: false,
        };
        let actual = ActualChoiceInput {
            hand_official_score: decision.hand_official,
            best_official_score: chosen_official,
            actual_official_score: chosen_official,
            unbiased_actual_official_score: unbiased_official,
        };
        self.offline_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commit_selfplay(input, actual);
    }

    /// 启用中选动作的独立单动作无偏重估（默认 `0` = 关闭，零额外开销）
    ///
    /// 当 `n > 0` 时，每次搜索选出 `chosen` 后，使用由当前决策 RNG 克隆并加盐派生的独立种子
    /// （绝不修改主 `rng`），仅对 `chosen` 单独跑 `n` 次均匀 rollout 并取官方评分均值写入
    /// [`SearchSummary::chosen_unbiased_official_score`]，以消除 argmax 赢家诅咒偏差。
    #[must_use]
    pub fn with_unbiased_eval_n(mut self, n: usize) -> Self {
        if n == 0 {
            self.unbiased_eval = None;
            return self;
        }
        let mut cfg = self.search.config().clone();
        cfg.scheme = SearchScheme::Ucb;
        cfg.search_n = n;
        cfg.use_ucb = false;
        cfg.record_ordered_rollouts = false;
        self.unbiased_eval = Some(
            FlatSearch::<MatsuriGame>::new(cfg)
                .with_rollout_trainer(MatsuriTrainer::for_rollout(self.rollout_config.clone()))
                .with_parallel(true),
        );
        self
    }

    /// 由主决策 RNG 的只读快照派生独立无偏重估 RNG（不消耗主 `rng`）
    pub(crate) fn derive_unbiased_rng(rng_snapshot: &StdRng, turn: i32, chosen: usize) -> StdRng {
        let mut cloned = rng_snapshot.clone();
        let seed = cloned.next_u64()
            ^ 0x9E37_79B9_7F4A_7C15
            ^ (turn as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
            ^ (chosen as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
        StdRng::seed_from_u64(seed)
    }

    /// 对单个动作（Train / Advice）执行独立无偏重估，返回官方评分均值；
    /// 当 `chosen == hand_index`（AI 与手写一致）时直接跳过，避免无意义的跨种子噪声与开销。
    pub(crate) fn eval_action_unbiased(
        &self,
        game: &MatsuriGame,
        action: &Action,
        chosen: usize,
        hand_index: usize,
        rng_snapshot: &StdRng,
    ) -> Result<Option<f64>> {
        if chosen == hand_index {
            return Ok(None);
        }
        let Some(eval) = &self.unbiased_eval else {
            return Ok(None);
        };
        let mut eval_rng = Self::derive_unbiased_rng(rng_snapshot, game.turn(), chosen);
        let out = eval.search::<MatsuriTerminal, _>(
            game,
            std::slice::from_ref(action),
            &mut eval_rng,
            MatsuriTerminal::of,
        )?;
        Ok(out
            .terminal_results
            .first()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite()))
    }

    /// 事件单次 rollout 执行体（供 `search_event` 与独立无偏重估共享）
    pub(crate) fn run_event_rollout(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choice: usize,
        seed: u64,
    ) -> Result<RolloutOutcome<MatsuriTerminal>> {
        let mut sim = game.fork_for_rollout(seed);
        if !sim.has_pending_event() {
            bail!("事件搜索缺少事件队列游标");
        }
        let mut streams = sim.base.take_rule_streams()?;
        sim.apply_event(event, choice, &mut streams.event)?;
        sim.event_cursor += 1;
        let mut sim_rng = StdRng::seed_from_u64(seed);
        while sim.has_pending_event() {
            let next = sim
                .take_event_at_cursor()
                .ok_or_else(|| anyhow::anyhow!("事件队列游标越界"))?;
            sim.run_event(
                &next,
                &self.rollout_trainer,
                &mut sim_rng,
                &mut streams.event,
            )?;
            sim.event_cursor += 1;
        }
        sim.reset_event_queue();
        sim.base.put_rule_streams(streams);
        // 事件面已应用选项；阶段补完只需一个非 `AssignAdvice` 的占位动作（原 dummy token 同理）
        sim.finish_root_stage(&Action::Train(0), &self.rollout_trainer, &mut sim_rng)?;
        while sim.next() {
            sim.run_stage(&self.rollout_trainer, &mut sim_rng)?;
        }
        sim.on_simulation_end(&self.rollout_trainer, &mut sim_rng)?;
        let score = sim.search_score(self.pt_favor_rate)?;
        Ok(RolloutOutcome {
            score,
            terminal: MatsuriTerminal::of(&sim),
        })
    }

    /// 单次反事实状态 rollout：从当前 `Stage::Train` 直接推进至终局并返回官方评分、终局 PT 与未来灵感增量
    pub(crate) fn run_state_rollout(
        &self,
        game: &MatsuriGame,
        seed: u64,
    ) -> Result<CrnStateSample> {
        let mut sim = game.fork_for_rollout(seed);
        let root_hints = sim.uma().total_hints;
        let mut sim_rng = StdRng::seed_from_u64(seed);
        sim.run_stage(&self.rollout_trainer, &mut sim_rng)?;
        while sim.next() {
            sim.run_stage(&self.rollout_trainer, &mut sim_rng)?;
        }
        sim.on_simulation_end(&self.rollout_trainer, &mut sim_rng)?;
        let official_score = f64::from(sim.calc_score()?);
        let terminal_pt = f64::from(sim.uma().skill_pt);
        let future_hints_delta = f64::from((sim.uma().total_hints - root_hints).max(0));
        Ok(CrnStateSample {
            official_score,
            terminal_pt,
            future_hints_delta,
        })
    }

    /// 在固定 CRN 种子序列上并行推演 `n` 局（官方评分口径，静默 `diag!`，不消费外部决策 RNG）
    pub(crate) fn eval_state_crn_samples(
        &self,
        game: &MatsuriGame,
        seeds: &RolloutSeeds,
        n: usize,
    ) -> Vec<Option<CrnStateSample>> {
        let _diag_guard = DiagGuard::suppress();
        (0..n)
            .into_par_iter()
            .map(|k| {
                self.run_state_rollout(game, seeds.seed_at(k))
                    .ok()
                    .filter(|s| {
                        s.official_score.is_finite()
                            && s.terminal_pt.is_finite()
                            && s.future_hints_delta.is_finite()
                    })
            })
            .collect()
    }

    /// 无事件（no-op）单次 rollout：跳过当前事件的 `apply_event`，推进剩余队列与后续舞台至终局
    pub(crate) fn run_event_noop_rollout(&self, game: &MatsuriGame, seed: u64) -> Result<f64> {
        let mut sim = game.fork_for_rollout(seed);
        if !sim.has_pending_event() {
            bail!("事件搜索缺少事件队列游标");
        }
        let mut streams = sim.base.take_rule_streams()?;
        sim.event_cursor += 1;
        let mut sim_rng = StdRng::seed_from_u64(seed);
        while sim.has_pending_event() {
            let next = sim
                .take_event_at_cursor()
                .ok_or_else(|| anyhow::anyhow!("事件队列游标越界"))?;
            sim.run_event(
                &next,
                &self.rollout_trainer,
                &mut sim_rng,
                &mut streams.event,
            )?;
            sim.event_cursor += 1;
        }
        sim.reset_event_queue();
        sim.base.put_rule_streams(streams);
        sim.finish_root_stage(&Action::Train(0), &self.rollout_trainer, &mut sim_rng)?;
        while sim.next() {
            sim.run_stage(&self.rollout_trainer, &mut sim_rng)?;
        }
        sim.on_simulation_end(&self.rollout_trainer, &mut sim_rng)?;
        sim.search_score(self.pt_favor_rate)
    }

    /// 计算事件搜索的无事件（no-op）CRN 展示基线
    ///
    /// 使用与选项搜索完全相同的 `RolloutSeeds::from_root(root_seed)` 前 `n_noop` 颗种子（零主 RNG 消费），
    /// 在双方均有限的配对槽位上计算首选相对无事件的低方差净收益 `delta_chosen`，
    /// 返回 `chosen_mean - delta_chosen` 供展示层渲染。
    pub(crate) fn compute_event_noop_baseline(
        &self,
        game: &MatsuriGame,
        root_seed: u64,
        chosen_scores: &[Option<f64>],
        chosen_mean: f64,
    ) -> Option<f64> {
        if !chosen_mean.is_finite() || chosen_scores.is_empty() {
            return None;
        }
        let n_noop = chosen_scores.len().min(EVENT_NOOP_MAX_N);
        let seeds = RolloutSeeds::from_root(root_seed);
        let _diag_guard = DiagGuard::suppress();
        let noop_scores: Vec<Option<f64>> = (0..n_noop)
            .into_par_iter()
            .map(|k| {
                self.run_event_noop_rollout(game, seeds.seed_at(k))
                    .ok()
                    .filter(|v| v.is_finite())
            })
            .collect();
        let mut pair_count = 0usize;
        let mut delta_sum = 0.0;
        for (chosen_v, noop_v) in chosen_scores[..n_noop].iter().zip(noop_scores.iter()) {
            if let (Some(c), Some(n)) = (*chosen_v, *noop_v)
                && c.is_finite()
                && n.is_finite()
            {
                delta_sum += c - n;
                pair_count += 1;
            }
        }
        if pair_count == 0 {
            return None;
        }
        let delta_chosen = delta_sum / pair_count as f64;
        let baseline = chosen_mean - delta_chosen;
        baseline.is_finite().then_some(baseline)
    }

    /// 对单个事件选项执行独立无偏重估，返回官方评分均值；`chosen == hand_index` 时跳过
    pub(crate) fn eval_event_unbiased(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        chosen: usize,
        hand_index: usize,
        rng_snapshot: &StdRng,
    ) -> Result<Option<f64>> {
        if chosen == hand_index {
            return Ok(None);
        }
        let Some(eval) = &self.unbiased_eval else {
            return Ok(None);
        };
        let mut eval_rng = Self::derive_unbiased_rng(rng_snapshot, game.turn(), chosen);
        let out =
            eval.search_indices_with_terminal(game, 1, &mut eval_rng, |g, _index, seed| {
                self.run_event_rollout(g, event, chosen, seed)
            })?;
        Ok(out
            .terminal_results
            .first()
            .map(|t| t.official_score.mean())
            .filter(|v| v.is_finite()))
    }

    /// 最近一次搜索摘要（在线档在 `select_action` / `select_event_choice` 之后取）
    ///
    /// 走手写 fallback 时返回 `None`（不构造伪分数，保持「0 = 无搜索分」口径）。
    #[must_use]
    pub fn last_search(&self) -> Option<SearchSummary> {
        self.last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 最近一次搜索的 rollout 健康度（`None` = 走了手写 fallback 或尚未搜索）
    #[must_use]
    pub fn last_health(&self) -> Option<RolloutHealth> {
        self.last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 最近一次搜索的按序号原始分（配对差用；需要 `record_ordered_rollouts`）
    #[must_use]
    pub fn last_ordered(&self) -> Option<OrderedRollouts> {
        self.last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 最近一次搜索的展示口径按序号样本（与 [`SearchSummary::display_score`] 同量纲）
    ///
    /// - 非效用模式：直接返回原始有序样本；
    /// - APEX 且 `pt_favor_rate == 1.0`：按 [`crate::config::ApexConfig::invert_score`] 无损还原回官方分；
    /// - 其余不可逆效用模式（SAU 或 APEX 显式覆写 `pt_favor_rate != 1.0`）：返回 `None`。
    #[must_use]
    pub fn last_ordered_display(&self) -> Option<OrderedRollouts> {
        let ordered = self.last_ordered()?;
        if !self.is_utility_mode() {
            return Some(ordered);
        }
        if !self.can_invert_ordered_to_official() {
            return None;
        }
        let per_candidate = ordered
            .per_candidate
            .iter()
            .map(|row| self.map_ordered_row_for_display(row))
            .collect();
        Some(OrderedRollouts {
            root_seed: ordered.root_seed,
            per_candidate,
        })
    }

    /// 写入最近一次搜索摘要
    pub(crate) fn set_last(&self, summary: SearchSummary) {
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(summary);
    }

    /// 清空上一次摘要（本次走 fallback 时必须调用，避免把旧候选分贴到新决策上）
    pub(crate) fn clear_last(&self) {
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// 搜索结束后统一收口：单次取出最新探针，构建并保存摘要、有序样本与 rollout 健康度
    pub(crate) fn finish_search<A>(
        &self,
        out: &SearchOutput<A, MatsuriTerminalStats>,
        index_map: impl Fn(usize) -> usize,
        describe: impl Fn(usize) -> String,
        meta: ChoiceMeta,
    ) {
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        let alive = probe
            .as_ref()
            .and_then(|p| p.sh_rounds.last())
            .map(Vec::as_slice);
        let summary = self.summary_of(out, index_map, describe, alive, meta);
        self.set_last(summary);
        self.record_rollout(out, probe);
    }

    /// 搜索结束后收集有序样本与健康度（复用 `finish_search` 取出的探针）
    pub(crate) fn record_rollout<A>(
        &self,
        out: &SearchOutput<A, MatsuriTerminalStats>,
        probe: Option<SearchProbe>,
    ) {
        *self
            .last_ordered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = out.ordered_rollouts.clone();
        let career_failed_rate = out
            .terminal_results
            .iter()
            .map(|stats| stats.career_failed.mean())
            .collect();
        let health = match probe {
            Some(probe) => RolloutHealth {
                planned: probe.total_planned(),
                succeeded: probe.total_succeeded(),
                failed: probe.total_failed(),
                career_failed_rate,
            },
            None => RolloutHealth {
                career_failed_rate,
                ..RolloutHealth::default()
            },
        };
        *self
            .last_health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(health);
    }

    /// 从 `SearchOutput` 的第 `position` 个候选构造 [`SearchCandidate`]
    pub(crate) fn candidate_of<A>(
        out: &SearchOutput<A, MatsuriTerminalStats>,
        position: usize,
        index: usize,
        description: String,
        paired_se: Option<f64>,
        ce_delta_vs_hand: Option<f64>,
        eliminated: bool,
    ) -> Option<SearchCandidate> {
        let result = out.action_results.get(position)?;
        let terminal = out
            .terminal_results
            .get(position)
            .copied()
            .unwrap_or_default();
        let official_score = terminal.official_score.mean();
        let official_stdev = terminal.official_score.stdev();
        let career_failed_rate = terminal.career_failed.mean();
        Some(SearchCandidate {
            index,
            description,
            score: result.weighted_mean(out.radical_factor),
            stdev: result.stdev(),
            n: result.count(),
            five: [
                terminal.speed.mean(),
                terminal.stamina.mean(),
                terminal.power.mean(),
                terminal.guts.mean(),
                terminal.wisdom.mean(),
            ],
            pt: terminal.pt.mean(),
            official_score: if official_score.is_finite() {
                official_score
            } else {
                0.0
            },
            official_stdev: if official_stdev.is_finite() {
                official_stdev
            } else {
                0.0
            },
            career_failed_rate: if career_failed_rate.is_finite() {
                career_failed_rate
            } else {
                0.0
            },
            paired_se,
            ce_delta_vs_hand,
            eliminated,
        })
    }

    /// 搜索结果 → 摘要（`index_map` 把搜索输入下标映射回完整候选空间）
    ///
    /// `baseline` 留在搜索口径，`expected_score` 直接取候选 `official_score` 的样本数加权均值
    /// （对任意非线性估值曲线与 `pt_favor_rate` 均零反推漂移），供呈现与档次判定。
    pub(crate) fn summary_of<A>(
        &self,
        out: &SearchOutput<A, MatsuriTerminalStats>,
        index_map: impl Fn(usize) -> usize,
        describe: impl Fn(usize) -> String,
        alive: Option<&[usize]>,
        meta: ChoiceMeta,
    ) -> SearchSummary {
        let num_cands = out.action_results.len();
        let chosen_pos = (0..num_cands).find(|&pos| index_map(pos) == meta.chosen);
        let hand_pos = (0..num_cands).find(|&pos| index_map(pos) == meta.hand_index);
        let per_candidate = out
            .ordered_rollouts
            .as_ref()
            .map(|ordered| ordered.per_candidate.as_slice());
        let chosen_row = chosen_pos.and_then(|pos| per_candidate.and_then(|rows| rows.get(pos)));
        let hand_row = hand_pos.and_then(|pos| per_candidate.and_then(|rows| rows.get(pos)));
        let utility_mode = self.is_utility_mode();
        let invert_for_paired = self.can_invert_ordered_to_official();
        let official_ordered = self.has_official_ordered_scale();
        let ce_temp = self.scope.apex.temperature;
        let chosen_inverted = invert_for_paired
            .then(|| chosen_row.map(|row| self.map_ordered_row_for_display(row)))
            .flatten();
        let hand_inverted = invert_for_paired
            .then(|| hand_row.map(|row| self.map_ordered_row_for_display(row)))
            .flatten();
        let hand_official_scores: Option<&[Option<f64>]> = if !official_ordered {
            None
        } else if invert_for_paired {
            hand_inverted.as_deref()
        } else {
            hand_row.map(Vec::as_slice)
        };
        let paired_ctx = apex::PairedMetricContext {
            utility_mode,
            invert_for_paired,
            ce_temp,
            chosen_raw: chosen_row.map(Vec::as_slice),
            chosen_inverted: chosen_inverted.as_deref(),
            hand_official: hand_official_scores,
        };
        let alive_set = alive.filter(|set| !set.is_empty() && num_cands > 1);
        let mut candidates: Vec<SearchCandidate> = (0..num_cands)
            .filter_map(|position| {
                let index = index_map(position);
                let is_chosen = Some(position) == chosen_pos;
                let is_hand = index == meta.hand_index;
                let eliminated = if let Some(survivors) = alive_set {
                    !is_chosen && !survivors.contains(&position)
                } else {
                    false
                };
                let cand_raw = per_candidate.and_then(|rows| rows.get(position));
                let cand_inverted = if invert_for_paired && (!is_chosen || !is_hand) {
                    cand_raw.map(|row| self.map_ordered_row_for_display(row))
                } else {
                    None
                };
                let (paired_se, ce_delta_vs_hand) = paired_ctx.compute(
                    is_chosen,
                    is_hand,
                    cand_raw.map(Vec::as_slice),
                    cand_inverted.as_deref(),
                );
                Self::candidate_of(
                    out,
                    position,
                    index,
                    describe(index),
                    paired_se,
                    ce_delta_vs_hand,
                    eliminated,
                )
            })
            .collect();
        let baseline = umaai::decision::weighted_baseline(
            &candidates
                .iter()
                .map(|c| (c.score, c.n))
                .collect::<Vec<_>>(),
        );
        // SAU / APEX 下候选分存的是效用值：`baseline` 留在效用口径（与候选分差同空间），
        // `baseline_stdev` 与 `expected_score` 保持官方口径，避免下游 P90 / 面板把效用值当评分点。
        let baseline_stdev = if utility_mode {
            pooled_official_stdev(&candidates)
        } else {
            pooled_stdev(&candidates)
        };
        let data = Data::get().ok();
        let expected_score = umaai::decision::weighted_baseline(
            &candidates
                .iter()
                .map(|c| (c.official_score, c.n))
                .collect::<Vec<_>>(),
        );
        // 期望分 → 评价档次（呈现用；`rank_names` 空表时 `get_rank_name` 会给兜底名）
        let expected_rank = data
            .map(|data| {
                data.consts
                    .get_rank_name(expected_score.round() as i32)
                    .to_string()
            })
            .unwrap_or_default();
        if let Some(extra) = meta.extra_candidate {
            candidates.push(extra);
        }
        SearchSummary {
            candidates,
            chosen: meta.chosen,
            hand_index: meta.hand_index,
            chosen_unbiased_official_score: meta.unbiased_official_score,
            baseline,
            baseline_stdev,
            expected_score,
            expected_rank,
            darc: meta.darc,
            display_baseline: meta.display_baseline,
            score_is_utility: utility_mode,
        }
    }

    /// 首轮归约后由剧本冻结 D-ARC 信号，再由引擎完成同一次 Race。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_race_with_darc<F>(
        &self,
        searcher: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        num_candidates: usize,
        rng: &mut StdRng,
        surface: DecisionSurface,
        index_map: &[usize],
        hand_index: usize,
        rollout: F,
    ) -> Result<(SearchOutput<usize, MatsuriTerminalStats>, DarcDecision)>
    where
        F: Fn(&MatsuriGame, usize, u64) -> Result<RolloutOutcome<MatsuriTerminal>> + Sync,
    {
        let external_peek = self.peek_external_luck();
        let primed = searcher.sample_race_first(game, num_candidates, rng, rollout)?;
        let first = primed.first_round();
        let frozen = self.freeze_risk(
            game,
            surface,
            index_map,
            hand_index,
            external_peek.as_ref(),
            first.leader_idx,
            first.action_results,
            first.terminal_results,
        );
        let config = self.scope.darc.risk();
        let result = primed.finish(Some((
            &config,
            RiskContext {
                z_luck: frozen.z_luck,
                sigma_rem: frozen.sigma_rem,
                gate: frozen.gate,
            },
        )))?;
        let external = self.take_external_luck();
        let out = result.output;
        let picked = out.best_action_idx;
        let engine_sub = result.mean_best_action_idx;
        let trace = result.risk_pick.map(|best| {
            let chosen_orig = index_map[picked];
            let engine_orig = index_map[engine_sub];
            DarcTrace {
                lambda: frozen.lambda,
                z_luck: frozen.z_luck,
                sigma_rem: frozen.sigma_rem,
                delta: best.delta,
                gate: frozen.gate,
                engine_pick: engine_orig,
                flipped: chosen_orig != engine_orig,
                chosen_ucvar: best.ucvar,
                chosen_objective: best.objective,
                chosen_penalty: best.penalty,
            }
        });
        let (hand_official, best_official, _, _) = luck_stats_for_pick(
            &out.action_results,
            &out.terminal_results,
            engine_sub,
            index_map,
            hand_index,
            None,
        );
        Ok((
            out,
            DarcDecision {
                picked,
                trace,
                hand_official,
                best_official,
                is_external: external.is_some(),
            },
        ))
    }

    /// 自适应 CRN 配对 Racing 搜索内核（无 D-ARC，供 Event 与固定根评测复用）
    pub(crate) fn run_race_search<F>(
        &self,
        searcher: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<Action, MatsuriTerminalStats>>
    where
        F: Fn(&MatsuriGame, &Action, u64) -> Result<RolloutOutcome<MatsuriTerminal>> + Sync,
    {
        let out =
            searcher.search_indices_with_terminal(game, actions.len(), rng, |g, index, seed| {
                let out = rollout(g, &actions[index], seed)?;
                Ok(self.with_utility_score(out))
            })?;
        Ok(with_actions(out, actions.to_vec()))
    }

    /// SAU / APEX 诊断后缀：打印效用参数、确定性等价 / 效用均值与官方终局均分，便于日志复算
    pub(crate) fn utility_diag_suffix<A>(
        &self,
        out: &SearchOutput<A, MatsuriTerminalStats>,
        picked: usize,
    ) -> String {
        if self.scope.sau.is_enabled() {
            let mean = out
                .action_results
                .get(picked)
                .map_or(f64::NAN, |r| r.weighted_mean(out.radical_factor));
            let official = out
                .terminal_results
                .get(picked)
                .map_or(f64::NAN, |t| t.official_score.mean());
            return format!(
                " sau[τ={:.0} U={:.2} R={:.1}]",
                self.scope.sau.target_score, mean, official
            );
        }
        if self.scope.apex.is_enabled() {
            let mean = out
                .action_results
                .get(picked)
                .map_or(f64::NAN, |r| r.weighted_mean(out.radical_factor));
            let official = out
                .terminal_results
                .get(picked)
                .map_or(f64::NAN, |t| t.official_score.mean());
            let ess = out
                .ordered_rollouts
                .as_ref()
                .and_then(|ordered| ordered.per_candidate.get(picked))
                .and_then(|samples| apex::ess_ratio(samples));
            return apex::format_apex_diag(
                &self.scope.apex,
                mean,
                official,
                self.apex_ref_score,
                ess,
            );
        }
        String::new()
    }

    /// 对给定根局面与候选动作执行单次底层搜索并返回输出与成本探针（供评测工具复用）
    pub fn search_root_with_probe(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<(
        SearchOutput<Action, MatsuriTerminalStats>,
        Option<SearchProbe>,
    )> {
        let out = match self.scope.scheme {
            SearchSchemeKind::Race => {
                self.run_race_search(&self.search, game, actions, rng, |g, a, seed| {
                    self.search
                        .simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)
                })?
            }
            SearchSchemeKind::Ucb | SearchSchemeKind::Sh => self
                .search
                .search::<MatsuriTerminal, _>(game, actions, rng, MatsuriTerminal::of)?,
        };
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        Ok((out, probe))
    }

    /// 执行一次动作搜索（Train / Advice / Fusion 共用）：`Sh + D-ARC` 走 `PairedQuantileSh` 回调，`Race` 走自适应配对早停（含 D-ARC 存活集与右尾保护），其余走原生搜索
    pub(crate) fn run_action_search(
        &self,
        game: &MatsuriGame,
        surface: DecisionSurface,
        subset: &[Action],
        index_map: &[usize],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<(SearchOutput<Action, MatsuriTerminalStats>, DarcDecision)> {
        self.run_action_search_with(
            &self.search,
            game,
            surface,
            subset,
            index_map,
            hand_index,
            rng,
        )
    }

    /// 指定底层 `FlatSearch` 实例执行一次动作搜索（允许动态融合使用无静态先验偏置的对称 rollout 搜索器）
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_action_search_with(
        &self,
        searcher: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        surface: DecisionSurface,
        subset: &[Action],
        index_map: &[usize],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<(SearchOutput<Action, MatsuriTerminalStats>, DarcDecision)> {
        if self.scope.scheme == SearchSchemeKind::Race {
            if self.scope.darc.is_enabled() {
                let (out, decision) = self.run_race_with_darc(
                    searcher,
                    game,
                    subset.len(),
                    rng,
                    surface,
                    index_map,
                    hand_index,
                    |g, index, seed| {
                        searcher.simulate_common_extract(
                            g,
                            &subset[index],
                            seed,
                            seed,
                            MatsuriTerminal::of,
                        )
                    },
                )?;
                return Ok((with_actions(out, subset.to_vec()), decision));
            }
            let out = self.run_race_search(searcher, game, subset, rng, |g, a, seed| {
                searcher.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)
            })?;
            let decision =
                self.resolve_darc_decision(game, surface, &out, index_map, hand_index, None);
            return Ok((out, decision));
        }
        if self.scope.scheme == SearchSchemeKind::Sh && self.scope.darc.is_enabled() {
            let mut ranker = PairedQuantileSh::new(
                &self.scope,
                &self.offline_luck,
                &self.external_luck,
                game,
                surface,
                index_map,
                hand_index,
            );
            let out = searcher.search_with_ranker::<MatsuriTerminal, _, _>(
                game,
                subset,
                rng,
                MatsuriTerminal::of,
                |view| ranker.rank_round(view),
            )?;
            let decision = ranker.finalize(&out);
            return Ok((out, decision));
        }
        let out = searcher.search::<MatsuriTerminal, _>(game, subset, rng, MatsuriTerminal::of)?;
        let decision = self.resolve_darc_decision(game, surface, &out, index_map, hand_index, None);
        Ok((out, decision))
    }

    /// Train 主动作搜索
    pub(crate) fn search_train(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self.fallback.select_action(game, actions, &mut dummy_rng)?;
        // Train 全候选（ramen 口径）；唯一例外是自选比赛最后期限：其余动作必然育成失败，
        // 只搜比赛——必败候选不占预算、不进期望基线（否则该回合期望 / 运气被拉低、下回合弹回）
        let keep: Vec<usize> = match game.forced_race(actions) {
            Some(index) => vec![index],
            None => (0..actions.len()).collect(),
        };
        let subset: Vec<Action> = keep.iter().map(|&index| actions[index].clone()).collect();
        let started = Instant::now();
        // 与 ramen 一致：搜索从调用方决策流取种子；局面规则流由 `fork_for_rollout`
        // 独立派生，搜索不读 / 不改真实局面的规则流。
        let (out, darc_decision) = self.run_action_search(
            game,
            DecisionSurface::Train,
            &subset,
            &keep,
            hand_index,
            rng,
        )?;
        let picked = darc_decision.picked;
        let chosen = keep[picked];
        let unbiased =
            self.eval_action_unbiased(game, &actions[chosen], chosen, hand_index, rng)?;
        self.commit_offline_darc_luck(game, DecisionSurface::Train, &out, &darc_decision, unbiased);
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let diag_suffix = format!(
            "{}{}",
            darc_diag_suffix(darc_decision.trace),
            self.utility_diag_suffix(&out, picked)
        );
        self.finish_search(
            &out,
            |position| keep[position],
            |index| actions[index].decision_label(),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} Train 候选 {} × {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                subset.len(),
                self.search.config().search_n,
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} Train SH target={} 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                subset.len(),
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} Train Race target={} 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                subset.len(),
                chosen,
                actions[chosen],
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
        }
        Ok(chosen)
    }

    /// 教诲分配搜索：`Race` 且启用 `advice_full_race` 时两阶段调引擎（`n=16` 全扫 → Top-24 → 引擎 Race）；
    /// `Sh` 与关闭 `advice_full_race` 时走 Top-32 直入引擎；`Ucb` 保留 32→8..10 两段兼容路径
    pub(crate) fn search_advice(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        if self.scope.scheme == SearchSchemeKind::Ucb && actions.len() > ADVICE_FINE_TOPK {
            return self.search_advice_two_stage(&self.coarse_advice, game, actions, rng);
        }
        let started = Instant::now();
        let ((subset, map, hand_index, shadow), (out, darc_decision)) = if self.scope.scheme
            == SearchSchemeKind::Race
            && self.scope.advice_full_race
            && actions.len() > ADVICE_COARSE_TOPK
        {
            let scored = self.fallback.score_actions(game, actions)?;
            let hand = scored
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map_or(0, |(idx, _)| *idx);
            if let Some(coarse) = &self.advice_full_coarse {
                // 保持契约「每次搜索恰好消费决策流 1 次 next_u64」：由单字派生两段互不相交的子流
                let base_seed = rng.next_u64();
                let mut coarse_rng = StdRng::seed_from_u64(base_seed ^ 0x517C_C1B7_2722_0A95);
                let mut fine_rng = StdRng::seed_from_u64(base_seed ^ 0x94D0_49BB_1331_11EB);
                let (subset, map, shadow) =
                    self.coarse_filter_advice_full(coarse, game, actions, hand, &mut coarse_rng)?;
                if subset.len() < 2 {
                    self.set_external_luck(None);
                    return self.fallback.select_action(game, actions, rng);
                }
                let res = self.run_action_search(
                    game,
                    DecisionSurface::Auxiliary,
                    &subset,
                    &map,
                    hand,
                    &mut fine_rng,
                )?;
                ((subset, map, hand, shadow), res)
            } else {
                let subset = actions.to_vec();
                let map: Vec<usize> = (0..actions.len()).collect();
                if subset.len() < 2 {
                    self.set_external_luck(None);
                    return self.fallback.select_action(game, actions, rng);
                }
                let res = self.run_action_search(
                    game,
                    DecisionSurface::Auxiliary,
                    &subset,
                    &map,
                    hand,
                    rng,
                )?;
                ((subset, map, hand, None), res)
            }
        } else {
            let topk = match self.scope.scheme {
                SearchSchemeKind::Sh | SearchSchemeKind::Race => ADVICE_COARSE_TOPK,
                SearchSchemeKind::Ucb => ADVICE_FINE_TOPK,
            };
            let (subset, map, hand) = self.prune(game, actions, topk)?;
            if subset.len() < 2 {
                self.set_external_luck(None);
                return self.fallback.select_action(game, actions, rng);
            }
            let res =
                self.run_action_search(game, DecisionSurface::Auxiliary, &subset, &map, hand, rng)?;
            ((subset, map, hand, None), res)
        };
        let picked = darc_decision.picked;
        let chosen = map[picked];
        let unbiased =
            self.eval_action_unbiased(game, &actions[chosen], chosen, hand_index, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Auxiliary,
            &out,
            &darc_decision,
            unbiased,
        );
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        if let Some(shadow) = &shadow {
            diag!(
                "【搜索】T{} 教诲粗筛 SAU Top48 影子集合={:?}，最终中选 {} 命中={}",
                game.turn(),
                shadow,
                chosen,
                shadow.contains(&chosen)
            );
        }
        let diag_suffix = format!(
            "{}{}{}",
            darc_suffix,
            self.utility_diag_suffix(&out, picked),
            shadow.map_or_else(String::new, |shadow| format!(
                " 影子Top48命中={}",
                shadow.contains(&chosen)
            ))
        );
        self.finish_search(
            &out,
            |position| map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} 教诲 候选 {}→{} × {} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                actions.len(),
                subset.len(),
                self.search.config().search_n,
                chosen,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} 教诲 SH target={} 候选 {}→{} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                actions.len(),
                subset.len(),
                chosen,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} 教诲 Race target={} 候选 {}→{} → 方案{} 均值={:.0} 耗时={}ms{}",
                game.turn(),
                self.search.config().search_n,
                actions.len(),
                subset.len(),
                chosen,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
        }
        Ok(chosen)
    }

    /// 教诲动态融合搜索（T23 20 候选 / T47 6 候选）：全量入模并用对称 rollout 评估，消除静态 `route` 偏置
    pub(crate) fn search_fusion(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self.fallback.select_action(game, actions, &mut dummy_rng)?;
        let map: Vec<usize> = (0..actions.len()).collect();
        let started = Instant::now();
        let searcher = self.fusion_search.as_ref().unwrap_or(&self.search);
        let (out, darc_decision) = self.run_action_search_with(
            searcher,
            game,
            DecisionSurface::Auxiliary,
            actions,
            &map,
            hand_index,
            rng,
        )?;
        let picked = darc_decision.picked;
        let chosen = map[picked];
        let unbiased =
            self.eval_action_unbiased(game, &actions[chosen], chosen, hand_index, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Auxiliary,
            &out,
            &darc_decision,
            unbiased,
        );
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let diag_suffix = format!(
            "{}{}",
            darc_diag_suffix(darc_decision.trace),
            self.utility_diag_suffix(&out, picked)
        );
        self.finish_search(
            &out,
            |position| map[position],
            |index| actions[index].decision_label(),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        diag!(
            "【搜索】T{} 动态融合 候选 {} → #{} {} 均值={:.0} 耗时={}ms{}",
            game.turn(),
            actions.len(),
            chosen,
            actions[chosen].decision_label(),
            mean,
            started.elapsed().as_millis(),
            diag_suffix
        );
        Ok(chosen)
    }

    /// 两段教诲 Successive Halving：Stage 1 粗筛 top-32（均匀配对 `<=256`）→ 置信保留 8..=10 → Stage 2 精筛
    ///
    /// 若手写 `hand_index` 未晋级 Stage 2，仍将其 Stage 1 的无偏 [`SearchCandidate`] 追加进最终
    /// [`SearchSummary::candidates`]，保证 `LuckTracker` 始终可解析 `hand_index`，同时 `chosen`
    /// 严格仅从 Stage 2 晋级候选中产生。
    pub(crate) fn search_advice_two_stage(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let (coarse_subset, coarse_map, hand_index) =
            self.prune(game, actions, ADVICE_COARSE_TOPK)?;
        if coarse_subset.len() < 2 {
            self.set_external_luck(None);
            return self.fallback.select_action(game, actions, rng);
        }
        let started = Instant::now();
        // 保持契约「每次搜索恰好消费决策流 1 次 next_u64」：由单字派生两段互不相交的子流
        let base_seed = rng.next_u64();
        let mut coarse_rng = StdRng::seed_from_u64(base_seed ^ 0x517C_C1B7_2722_0A95);
        let mut fine_rng = StdRng::seed_from_u64(base_seed ^ 0x94D0_49BB_1331_11EB);
        let coarse_out = coarse.search::<MatsuriTerminal, _>(
            game,
            &coarse_subset,
            &mut coarse_rng,
            MatsuriTerminal::of,
        )?;

        let se_of = |pos: usize| -> f64 {
            let res = &coarse_out.action_results[pos];
            let n = res.count();
            if n > 0 {
                res.stdev() / (n as f64).sqrt()
            } else {
                0.0
            }
        };
        let ranked: Vec<(usize, usize, f64, f64)> = if self.scope.darc.is_enabled() {
            let external_peek = self.peek_external_luck();
            let (hand_official, best_official, rollout_stdev, career_failed_rate) =
                extract_luck_stats(&coarse_out, &coarse_map, hand_index, None);
            let preview_input = DecisionInput {
                turn: game.turn(),
                surface: DecisionSurface::Auxiliary,
                hand_official_score: hand_official,
                best_official_score: best_official,
                rollout_stdev,
                career_failed_rate,
                hard_quit_triggered: false,
            };
            let (z_luck, sigma_rem) = self.preview_luck(external_peek.as_ref(), preview_input);
            let gate = self.build_gate(game);
            let darc_picks = coarse_out.ordered_rollouts.as_ref().and_then(|ordered| {
                risk::rank(
                    &ordered.per_candidate,
                    coarse_out.best_action_idx,
                    &self.scope.darc.risk(),
                    &RiskContext {
                        z_luck,
                        sigma_rem,
                        gate,
                    },
                )
            });
            if let Some(picks) = darc_picks {
                picks
                    .into_iter()
                    .map(|p| (p.index, coarse_map[p.index], p.objective, se_of(p.index)))
                    .collect()
            } else {
                let mut fallback_ranked: Vec<(usize, usize, f64, f64)> = coarse_out
                    .action_results
                    .iter()
                    .enumerate()
                    .map(|(pos, res)| {
                        (
                            pos,
                            coarse_map[pos],
                            res.weighted_mean(coarse_out.radical_factor),
                            se_of(pos),
                        )
                    })
                    .collect();
                fallback_ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
                fallback_ranked
            }
        } else {
            let mut mean_ranked: Vec<(usize, usize, f64, f64)> = coarse_out
                .action_results
                .iter()
                .enumerate()
                .map(|(pos, res)| {
                    (
                        pos,
                        coarse_map[pos],
                        res.weighted_mean(coarse_out.radical_factor),
                        se_of(pos),
                    )
                })
                .collect();
            mean_ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
            mean_ranked
        };

        let n_coarse = ranked.len();
        let mut keep = ADVICE_FINE_TOPK.min(n_coarse);
        let max_keep = ADVICE_FINE_MAX.min(n_coarse);
        while keep < max_keep {
            let prev = ranked[keep - 1];
            let next = ranked[keep];
            let gap = (prev.2 - next.2).abs();
            let bound = ADVICE_ELIMINATE_Z * prev.3.hypot(next.3);
            if gap < bound {
                keep += 1;
            } else {
                break;
            }
        }

        let mut fine_map: Vec<usize> = ranked[..keep].iter().map(|&(_, orig, _, _)| orig).collect();
        fine_map.sort_unstable();

        // 若 hand 未进 Stage 2，保留 Stage 1 的候选观测供 LuckTracker 解析 hand_official_score
        // （与 Stage 2 不共享 CRN 种子，显式标 paired_se: None, eliminated: true）
        let extra_hand_candidate = if fine_map.contains(&hand_index) {
            None
        } else {
            coarse_map
                .iter()
                .position(|&orig| orig == hand_index)
                .and_then(|pos| {
                    Self::candidate_of(
                        &coarse_out,
                        pos,
                        hand_index,
                        Self::describe_advice_action(game, &actions[hand_index]),
                        None,
                        Some(0.0),
                        true,
                    )
                })
        };

        let fine_subset: Vec<Action> = fine_map.iter().map(|&idx| actions[idx].clone()).collect();
        let fine_out = self.search.search::<MatsuriTerminal, _>(
            game,
            &fine_subset,
            &mut fine_rng,
            MatsuriTerminal::of,
        )?;
        let darc_decision = self.resolve_darc_decision(
            game,
            DecisionSurface::Auxiliary,
            &fine_out,
            &fine_map,
            hand_index,
            extra_hand_candidate.as_ref(),
        );
        let picked = darc_decision.picked;
        let chosen = fine_map[picked];
        let unbiased =
            self.eval_action_unbiased(game, &actions[chosen], chosen, hand_index, rng)?;
        self.commit_offline_darc_luck(
            game,
            DecisionSurface::Auxiliary,
            &fine_out,
            &darc_decision,
            unbiased,
        );
        let mean = fine_out.action_results[picked].weighted_mean(fine_out.radical_factor);
        let darc_suffix = darc_diag_suffix(darc_decision.trace);
        self.finish_search(
            &fine_out,
            |position| fine_map[position],
            |index| Self::describe_advice_action(game, &actions[index]),
            ChoiceMeta {
                chosen,
                hand_index,
                unbiased_official_score: unbiased,
                darc: darc_decision.trace,
                display_baseline: None,
                extra_candidate: extra_hand_candidate,
            },
        );
        diag!(
            "【搜索】T{} 教诲SH 候选 {}→{}→{} × {} → 方案{} 均值={:.0} 耗时={}ms{}",
            game.turn(),
            actions.len(),
            coarse_subset.len(),
            fine_subset.len(),
            self.search.config().search_n,
            chosen,
            mean,
            started.elapsed().as_millis(),
            darc_suffix
        );
        Ok(chosen)
    }

    /// 事件选项搜索
    ///
    /// 按选项索引搜索；rollout 应用当前选项后从事件队列的下一项继续。
    pub(crate) fn search_event(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let mut dummy_rng = StdRng::seed_from_u64(0);
        let hand_index = self
            .fallback
            .select_event_choice(game, event, choices, &mut dummy_rng)?;
        let started = Instant::now();
        let out = self.search.search_indices_with_terminal(
            game,
            choices.len(),
            rng,
            |g, index, seed| {
                let out = self.run_event_rollout(g, event, index, seed)?;
                Ok(self.with_utility_score(out))
            },
        )?;
        let picked = out.best_action_idx;
        let unbiased = self.eval_event_unbiased(game, event, picked, hand_index, rng)?;
        if self.scope.darc.is_enabled() && self.peek_external_luck().is_none() {
            let index_map: Vec<usize> = (0..choices.len()).collect();
            let (hand_official, best_official, _, _) =
                extract_luck_stats(&out, &index_map, hand_index, None);
            let event_decision = DarcDecision {
                picked,
                trace: None,
                hand_official,
                best_official,
                is_external: false,
            };
            self.commit_offline_darc_luck(
                game,
                DecisionSurface::Event,
                &out,
                &event_decision,
                unbiased,
            );
        }
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        let display_baseline = if !self.is_utility_mode() {
            out.ordered_rollouts.as_ref().and_then(|ordered| {
                let chosen_scores = ordered.per_candidate.get(picked)?;
                self.compute_event_noop_baseline(game, ordered.root_seed, chosen_scores, mean)
            })
        } else if self.can_invert_ordered_to_official() {
            let chosen_official = out
                .terminal_results
                .get(picked)
                .map_or(f64::NAN, |t| t.official_score.mean());
            out.ordered_rollouts.as_ref().and_then(|ordered| {
                let chosen_raw = ordered.per_candidate.get(picked)?;
                let chosen_scores = self.map_ordered_row_for_display(chosen_raw);
                self.compute_event_noop_baseline(
                    game,
                    ordered.root_seed,
                    &chosen_scores,
                    chosen_official,
                )
            })
        } else {
            None
        };
        self.finish_search(
            &out,
            |position| position,
            |index| format!("选项{}", index + 1),
            ChoiceMeta {
                chosen: picked,
                hand_index,
                unbiased_official_score: unbiased,
                darc: None,
                display_baseline,
                extra_candidate: None,
            },
        );
        let diag_suffix = self.utility_diag_suffix(&out, picked);
        match self.scope.scheme {
            SearchSchemeKind::Ucb => diag!(
                "【搜索】T{} 事件#{} {} 选项{} × {} → 第{}项 均值={:.0} 耗时={}ms{}",
                game.turn(),
                event.id,
                event.name,
                choices.len(),
                self.search.config().search_n,
                picked,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Sh => diag!(
                "【搜索】T{} 事件#{} {} SH target={} 选项{} → 第{}项 均值={:.0} 耗时={}ms{}",
                game.turn(),
                event.id,
                event.name,
                self.search.config().search_n,
                choices.len(),
                picked,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
            SearchSchemeKind::Race => diag!(
                "【搜索】T{} 事件#{} {} Race target={} 选项{} → 第{}项 均值={:.0} 耗时={}ms{}",
                game.turn(),
                event.id,
                event.name,
                self.search.config().search_n,
                choices.len(),
                picked,
                mean,
                started.elapsed().as_millis(),
                diag_suffix
            ),
        }
        Ok(picked)
    }
}

impl Trainer<MatsuriGame> for MatsuriSearchTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        // 本次若走 fallback（单候选 / 关闭作用面），在线档不应看到上一次搜索的旧摘要
        self.clear_last();
        if actions.is_empty() {
            bail!("候选动作为空，无法选择");
        }
        if actions.len() == 1 {
            self.set_external_luck(None);
            return self.fallback.select_action(game, actions, rng);
        }
        if actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)))
        {
            return if self.scope.advice {
                self.search_advice(game, actions, rng)
            } else {
                self.set_external_luck(None);
                self.fallback.select_action(game, actions, rng)
            };
        }
        if actions
            .iter()
            .all(|action| matches!(action, Action::ChooseFusion(_)))
        {
            return if self.scope.advice {
                self.search_fusion(game, actions, rng)
            } else {
                self.set_external_luck(None);
                self.fallback.select_action(game, actions, rng)
            };
        }
        if self.scope.train {
            self.search_train(game, actions, rng)
        } else {
            self.set_external_luck(None);
            self.fallback.select_action(game, actions, rng)
        }
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.fallback.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.clear_last();
        if !self.scope.event || choices.len() <= 1 || !game.has_pending_event() {
            return self.fallback.select_event_choice(game, event, choices, rng);
        }
        match self.search_event(game, event, choices, rng) {
            Ok(index) => Ok(index),
            Err(err) => {
                // 在线单帧决策不能因一次搜索失败而中断：回落手写并留下诊断
                diag!(
                    "【搜索】T{} 事件#{} 搜索失败，回退手写：{err:#}",
                    game.turn(),
                    event.id
                );
                self.clear_last();
                self.fallback.select_event_choice(game, event, choices, rng)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use umasim::game::Trainer;
    use umasim::search::SearchConfig;

    use super::*;

    /// 单候选不搜：动作集只有一项时直接返回该项
    #[test]
    fn single_candidate_returns_only_action() {
        let trainer = MatsuriSearchTrainer::new(
            crate::MatsuriConfig::default(),
            SearchConfig::default().with_search_n(1).with_ucb(false),
        )
        .expect("搜索训练员");
        let game = crate::testing::sample_game();
        let actions = vec![Action::Race];
        let mut rng = StdRng::seed_from_u64(1);
        let index = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("单候选动作选择");
        assert_eq!(index, 0);
    }
}
