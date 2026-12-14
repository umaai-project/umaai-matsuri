//! D-ARC 排序中间结构（拆分自 `search`）
//!
//! `PairedQuantileSh` 的排序实现在父模块的 `trainer` 子模块；本文件只放数据结构。

use super::*;

/// 搜索结果收口所需的动作元信息
pub(crate) struct ChoiceMeta {
    pub(crate) chosen: usize,
    pub(crate) hand_index: usize,
    pub(crate) unbiased_official_score: Option<f64>,
    pub(crate) darc: Option<DarcTrace>,
    pub(crate) display_baseline: Option<f64>,
    pub(crate) extra_candidate: Option<SearchCandidate>,
}

/// D-ARC 单次决策排序的中间结果（供后续无偏重估与离线 tracker 提交）
pub(crate) struct DarcDecision {
    pub(crate) picked: usize,
    pub(crate) trace: Option<DarcTrace>,
    pub(crate) hand_official: f64,
    pub(crate) best_official: f64,
    pub(crate) is_external: bool,
}

/// SH 首轮冻结的 D-ARC 风险上下文（本决策后续轮次全程复用，绝不漂移）
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrozenDarcContext {
    pub(crate) lambda: f64,
    pub(crate) z_luck: Option<f64>,
    pub(crate) sigma_rem: Option<f64>,
    pub(crate) gate: RiskGate,
}

/// SH × D-ARC 配对分位排名器：首轮冻结风险预算，后续轮次在存活集上零漂移排序
///
/// 只持搜索配置与运气状态（不持 `MatsuriSearchTrainer`），避免与训练员形成项级 tangle。
pub(crate) struct PairedQuantileSh<'a> {
    pub(crate) scope: &'a SearchScopeConfig,
    pub(crate) offline_luck: &'a Mutex<OfflineLuckState>,
    pub(crate) external_luck: &'a Mutex<Option<ExternalLuck>>,
    pub(crate) game: &'a MatsuriGame,
    pub(crate) surface: DecisionSurface,
    pub(crate) index_map: &'a [usize],
    pub(crate) hand_index: usize,
    pub(crate) external_peek: Option<ExternalLuck>,
    pub(crate) frozen: Option<FrozenDarcContext>,
    /// 末轮 `(chosen_sub, engine_sub, top_pick)`；供 `finalize` 校验 `chosen_sub == out.best_action_idx`
    pub(crate) last_top_pick: Option<(usize, usize, RiskPick)>,
}

impl<'a> PairedQuantileSh<'a> {
    pub(crate) fn new(
        scope: &'a SearchScopeConfig,
        offline_luck: &'a Mutex<OfflineLuckState>,
        external_luck: &'a Mutex<Option<ExternalLuck>>,
        game: &'a MatsuriGame,
        surface: DecisionSurface,
        index_map: &'a [usize],
        hand_index: usize,
    ) -> Self {
        let external_peek = external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Self {
            scope,
            offline_luck,
            external_luck,
            game,
            surface,
            index_map,
            hand_index,
            external_peek,
            frozen: None,
            last_top_pick: None,
        }
    }

    fn take_external(&self) -> Option<ExternalLuck> {
        self.external_luck
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn gate(&self, game: &MatsuriGame) -> RiskGate {
        RiskGate {
            early_turn: game.turn() < self.scope.darc.min_turn,
            obligation_pending: game.is_obligation_pending(DARC_OBLIGATION_SLACK),
            scenario_blocked: game.is_checkpoint_tight(DARC_GATE_HORIZON),
            ill: !game.uma().flags.ill.is_empty(),
        }
    }

    fn preview(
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

    #[allow(clippy::too_many_arguments)]
    fn freeze(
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
        let (z_luck, sigma_rem) = self.preview(external, preview_input);
        let gate = self.gate(game);
        let lambda = risk::effective_lambda(&self.scope.darc.risk(), z_luck, gate);
        FrozenDarcContext {
            lambda,
            z_luck,
            sigma_rem,
            gate,
        }
    }

    pub(crate) fn mean_ordered(view: &ShRoundView<'_, MatsuriTerminalStats>) -> Vec<usize> {
        let mut ordered_alive = view.alive.to_vec();
        ordered_alive.sort_by(|&a, &b| {
            view.action_results[b]
                .weighted_mean(view.radical_factor)
                .total_cmp(&view.action_results[a].weighted_mean(view.radical_factor))
        });
        ordered_alive
    }

    pub(crate) fn freeze_round_zero(
        &self,
        view: &ShRoundView<'_, MatsuriTerminalStats>,
    ) -> FrozenDarcContext {
        let r0_best = view
            .alive
            .iter()
            .copied()
            .max_by(|&a, &b| {
                view.action_results[a]
                    .weighted_mean(view.radical_factor)
                    .total_cmp(&view.action_results[b].weighted_mean(view.radical_factor))
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or(0);
        self.freeze(
            self.game,
            self.surface,
            self.index_map,
            self.hand_index,
            self.external_peek.as_ref(),
            r0_best,
            view.action_results,
            view.terminal_results,
        )
    }

    pub(crate) fn rank_round(
        &mut self,
        view: &ShRoundView<'_, MatsuriTerminalStats>,
    ) -> Result<ShRanking> {
        let frozen = match self.frozen {
            Some(ctx) => ctx,
            None => {
                let ctx = self.freeze_round_zero(view);
                self.frozen = Some(ctx);
                ctx
            }
        };
        if frozen.lambda == 0.0 {
            self.last_top_pick = None;
            return Ok(ShRanking {
                ordered_alive: Self::mean_ordered(view),
                apply_mean_racing_guards: true,
            });
        }
        let mut engine_pick_local = 0usize;
        let mut best_mean = f64::NEG_INFINITY;
        for (local, &idx) in view.alive.iter().enumerate() {
            let m = view.action_results[idx].weighted_mean(view.radical_factor);
            if m > best_mean {
                best_mean = m;
                engine_pick_local = local;
            }
        }
        // 只借样本行：风险排序不会改有序分，克隆整份存活集是多余拷贝
        let alive_rows: Vec<&[Option<f64>]> = view
            .alive
            .iter()
            .map(|&idx| view.ordered_scores[idx].as_slice())
            .collect();
        if let Some(picks) = risk::rank(
            &alive_rows,
            engine_pick_local,
            &self.scope.darc.risk(),
            &RiskContext {
                z_luck: frozen.z_luck,
                sigma_rem: frozen.sigma_rem,
                gate: frozen.gate,
            },
        ) {
            let ordered_alive = picks.iter().map(|p| view.alive[p.index]).collect();
            if let Some(top) = picks.first() {
                self.last_top_pick =
                    Some((view.alive[top.index], view.alive[engine_pick_local], *top));
            }
            Ok(ShRanking {
                ordered_alive,
                apply_mean_racing_guards: false,
            })
        } else {
            self.last_top_pick = None;
            Ok(ShRanking {
                ordered_alive: Self::mean_ordered(view),
                apply_mean_racing_guards: true,
            })
        }
    }

    pub(crate) fn finalize(self, out: &SearchOutput<Action, MatsuriTerminalStats>) -> DarcDecision {
        let external = self.take_external();
        let picked = out.best_action_idx;
        let (hand_official, best_official, rollout_stdev, career_failed_rate) =
            extract_luck_stats(out, self.index_map, self.hand_index, None);
        let frozen = self.frozen.unwrap_or_else(|| {
            let preview_input = DecisionInput {
                turn: self.game.turn(),
                surface: self.surface,
                hand_official_score: hand_official,
                best_official_score: best_official,
                rollout_stdev,
                career_failed_rate,
                hard_quit_triggered: false,
            };
            let (z_luck, sigma_rem) = self.preview(external.as_ref(), preview_input);
            let gate = self.gate(self.game);
            let lambda = risk::effective_lambda(&self.scope.darc.risk(), z_luck, gate);
            FrozenDarcContext {
                lambda,
                z_luck,
                sigma_rem,
                gate,
            }
        });
        let trace = if frozen.lambda > 0.0
            && let Some((chosen_sub, engine_sub, top)) = self.last_top_pick
            && chosen_sub == picked
        {
            let chosen_orig = self.index_map[picked];
            let engine_orig = self.index_map[engine_sub];
            Some(DarcTrace {
                lambda: frozen.lambda,
                z_luck: frozen.z_luck,
                sigma_rem: frozen.sigma_rem,
                delta: top.delta,
                gate: frozen.gate,
                engine_pick: engine_orig,
                flipped: chosen_orig != engine_orig,
                chosen_ucvar: top.ucvar,
                chosen_objective: top.objective,
                chosen_penalty: top.penalty,
            })
        } else {
            out.ordered_rollouts
                .as_ref()
                .and_then(|ordered| ordered.per_candidate.get(picked))
                .and_then(|row| {
                    risk::pick(
                        std::slice::from_ref(row),
                        0,
                        &self.scope.darc.risk(),
                        &RiskContext {
                            z_luck: frozen.z_luck,
                            sigma_rem: frozen.sigma_rem,
                            gate: frozen.gate,
                        },
                    )
                })
                .map(|pick| {
                    let orig = self.index_map[picked];
                    DarcTrace {
                        lambda: frozen.lambda,
                        z_luck: frozen.z_luck,
                        sigma_rem: frozen.sigma_rem,
                        delta: pick.delta,
                        gate: frozen.gate,
                        engine_pick: orig,
                        flipped: false,
                        chosen_ucvar: pick.ucvar,
                        chosen_objective: pick.objective,
                        chosen_penalty: pick.penalty,
                    }
                })
        };
        DarcDecision {
            picked,
            trace,
            hand_official,
            best_official,
            is_external: external.is_some(),
        }
    }
}
