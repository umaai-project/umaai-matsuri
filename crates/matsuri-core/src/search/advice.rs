//! 教诲候选剪枝与两阶段粗筛（拆分自 `search::trainer`）
//!
//! 负责手写预剪（`prune`）、全 120 教诲阶段 1 粗筛（原 120×16 路径与 P0-2 48×40 UCB/IF-UCB 路径）
//! 以及供离线评测审计粗筛召回率的公开入口 `filter_advice_coarse_indices`。

use super::*;

/// 教诲两阶段粗筛结果：候选子集、原下标映射、SAU 审计用 Top-48 影子集合（非 SAU 为 `None`）
pub(crate) type AdviceCoarseFilter = (Vec<Action>, Vec<usize>, Option<Vec<usize>>);

impl MatsuriSearchTrainer {
    /// 候选剪枝：手写分排序取前 K，并强制并入手写 argmax；返回 `(子集动作, 原下标表, 手写 argmax 原下标)`
    pub(crate) fn prune(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        topk: usize,
    ) -> Result<(Vec<Action>, Vec<usize>, usize)> {
        let mut scored = self.fallback.score_actions(game, actions)?;
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        // 保证搜索空间不劣于「本点走纯手写」：手写 argmax 必须在子集里。
        // 本函数只用于教诲分配（候选全是分配方案），手写分支就是同一批方案分取最大，
        // 直接复用排序首项，省掉第二次 Model 与 120 次方案打分。
        // 先取 hand 再滤非有限值，与 choose_action 在未过滤表上取首项的语义一致。
        let hand = scored.first().map_or(0, |(index, _)| *index);
        let mut keep: Vec<usize> = scored
            .into_iter()
            .filter(|(_, value)| value.is_finite())
            .take(topk)
            .map(|(i, _)| i)
            .collect();
        if !keep.contains(&hand) {
            if let Some(last) = keep.last_mut() {
                *last = hand;
            } else {
                keep.push(hand);
            }
        }
        keep.sort_unstable();
        keep.dedup();
        let subset = keep.iter().map(|&index| actions[index].clone()).collect();
        Ok((subset, keep, hand))
    }

    /// 全 120 教诲两阶段引擎 Race 阶段 1：
    /// - 关闭 `[search.advice_coarse]` 时沿用全 120 × `n=16` 均匀粗筛 → Top-24 + 保送 `hand_index`；
    /// - 启用 `[search.advice_coarse]` 时先手写预剪至 `prefilter_topk`，再以 `coarse_n` 次 CRN rollout
    ///   按 UCB（效用/均值）或 IF-UCB（D-ARC）筛出 `keep_topk` 并保送 `hand_index`。
    pub(crate) fn coarse_filter_advice_full(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<AdviceCoarseFilter> {
        if self.scope.advice_coarse.is_enabled() {
            return self.coarse_filter_advice_ucb(coarse, game, actions, hand_index, rng);
        }
        let mut alive: Vec<usize>;
        let shadow: Option<Vec<usize>>;
        let hand_ok: bool;
        if self.is_utility_mode() {
            let out = coarse.search_with_terminal(game, actions, rng, |g, a, seed| {
                let out = coarse.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)?;
                Ok(self.with_utility_score(out))
            })?;
            alive = (0..actions.len())
                .filter(|&idx| out.action_results[idx].count() > 0)
                .collect();
            if alive.is_empty() {
                bail!("全 120 粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
            }
            sort_alive_by_score(&out, &mut alive);
            shadow = self.scope.sau.is_enabled().then(|| {
                alive
                    .iter()
                    .take(ADVICE_RACE_COARSE_SHADOW)
                    .copied()
                    .collect()
            });
            hand_ok = out
                .action_results
                .get(hand_index)
                .is_some_and(|result| result.count() > 0);
        } else {
            let out = coarse.search_with(game, actions, rng, |g, a, seed| {
                coarse.simulate_common(g, a, seed)
            })?;
            alive = (0..actions.len())
                .filter(|&idx| out.action_results[idx].count() > 0)
                .collect();
            if alive.is_empty() {
                bail!("全 120 粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
            }
            sort_alive_by_score(&out, &mut alive);
            shadow = None;
            hand_ok = out
                .action_results
                .get(hand_index)
                .is_some_and(|result| result.count() > 0);
        }
        alive.truncate(ADVICE_RACE_COARSE_KEEP);
        if hand_ok && !alive.contains(&hand_index) {
            alive.push(hand_index);
        }
        alive.sort_unstable();
        let subset = alive.iter().map(|&idx| actions[idx].clone()).collect();
        Ok((subset, alive, shadow))
    }

    /// 增强两阶段教诲粗筛（P0-2）：手写预剪 `prefilter_topk` → `coarse_n` CRN rollout → UCB / IF-UCB 保留 `keep_topk`
    fn coarse_filter_advice_ucb(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<AdviceCoarseFilter> {
        let cfg = &self.scope.advice_coarse;
        let (mut pre_subset, mut pre_map, _) = self.prune(game, actions, cfg.prefilter_topk)?;
        if hand_index < actions.len() && !pre_map.contains(&hand_index) {
            let pos = pre_map.partition_point(|&orig| orig < hand_index);
            pre_map.insert(pos, hand_index);
            pre_subset.insert(pos, actions[hand_index].clone());
        }
        let out = coarse.search_with_terminal(game, &pre_subset, rng, |g, a, seed| {
            let out = coarse.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)?;
            Ok(self.with_utility_score(out))
        })?;
        let use_darc = !self.is_utility_mode() && self.scope.darc.is_enabled();
        let lambda = if use_darc {
            let z_luck = self.peek_current_z_luck(game.turn());
            risk::effective_lambda(&self.scope.darc.risk(), z_luck, self.build_gate(game))
        } else {
            0.0
        };
        let ordered = out
            .ordered_rollouts
            .as_ref()
            .map(|o| o.per_candidate.as_slice());
        let mut scored: Vec<(usize, f64)> = (0..pre_subset.len())
            .filter(|&local| out.action_results[local].count() > 0)
            .map(|local| {
                let rank_score = if use_darc
                    && let Some(row) = ordered.and_then(|rows| rows.get(local))
                {
                    let finite: Vec<f64> = row
                        .iter()
                        .filter_map(|v| (*v).filter(|x| x.is_finite()))
                        .collect();
                    risk::objective_estimate_with_se(&finite, self.scope.darc.alpha, lambda)
                        .filter(|(_, j_hat, _)| j_hat.is_finite())
                        .map_or_else(
                            || mean_ucb(&out.action_results[local], out.radical_factor, cfg.ucb_z),
                            |(_, j_hat, se_if)| {
                                j_hat + cfg.ucb_z * if se_if.is_finite() { se_if } else { 0.0 }
                            },
                        )
                } else {
                    mean_ucb(&out.action_results[local], out.radical_factor, cfg.ucb_z)
                };
                (pre_map[local], rank_score)
            })
            .collect();
        if scored.is_empty() {
            bail!("教诲粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut alive: Vec<usize> = scored.into_iter().map(|(orig, _)| orig).collect();
        let shadow = self.scope.sau.is_enabled().then(|| {
            alive
                .iter()
                .take(ADVICE_RACE_COARSE_SHADOW)
                .copied()
                .collect()
        });
        let hand_ok = pre_map
            .iter()
            .position(|&orig| orig == hand_index)
            .is_some_and(|local| out.action_results[local].count() > 0);
        alive.truncate(cfg.keep_topk);
        if hand_ok && !alive.contains(&hand_index) {
            alive.push(hand_index);
        }
        alive.sort_unstable();
        let subset = alive.iter().map(|&idx| actions[idx].clone()).collect();
        Ok((subset, alive, shadow))
    }

    /// 对教诲候选执行当前配置的粗筛阶段，返回晋级候选在 `actions` 中的原始下标（供评测工具审计召回率）
    ///
    /// 在 `Race + advice_full_race` 且 `search_n` 大于粗筛样本数时运行阶段 1 粗筛；
    /// 否则按当前方案返回全量下标或手写预剪下标。
    pub fn filter_advice_coarse_indices(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<Vec<usize>> {
        if self.scope.scheme == SearchSchemeKind::Race
            && self.scope.advice_full_race
            && actions.len() > ADVICE_COARSE_TOPK
        {
            if let Some(coarse) = &self.advice_full_coarse {
                let scored = self.fallback.score_actions(game, actions)?;
                let hand = scored
                    .iter()
                    .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                    .map_or(0, |(idx, _)| *idx);
                let (_, map, _) =
                    self.coarse_filter_advice_full(coarse, game, actions, hand, rng)?;
                return Ok(map);
            }
            return Ok((0..actions.len()).collect());
        }
        let topk = match self.scope.scheme {
            SearchSchemeKind::Sh | SearchSchemeKind::Race => ADVICE_COARSE_TOPK,
            SearchSchemeKind::Ucb => ADVICE_FINE_TOPK,
        };
        let (_, map, _) = self.prune(game, actions, topk)?;
        Ok(map)
    }

    /// 将教诲动作格式化为展示描述（其余动作回落 `decision_label`）
    pub(crate) fn describe_advice_action(game: &MatsuriGame, action: &Action) -> String {
        match action {
            Action::AssignAdvice(assign) => {
                assign.describe(&game.advice_slots(), &game.advice_fused())
            }
            other => other.decision_label(),
        }
    }
}

/// 计算单候选的均值上置信界 `mean + ucb_z * se`（样本不足或标准差非有限时 SE 记 0）
fn mean_ucb(res: &ActionResult, radical_factor: f64, ucb_z: f64) -> f64 {
    let mean = res.weighted_mean(radical_factor);
    let n = res.count();
    let se = if n > 1 {
        let sd = res.stdev();
        if sd.is_finite() {
            sd / (n as f64).sqrt()
        } else {
            0.0
        }
    } else {
        0.0
    };
    mean + ucb_z * se
}

/// 按搜索分（SAU / APEX 下即效用值）降序排列存活候选；同分按原下标升序
fn sort_alive_by_score<S>(out: &SearchOutput<Action, S>, alive: &mut [usize]) {
    alive.sort_by(|&a, &b| {
        out.action_results[b]
            .weighted_mean(out.radical_factor)
            .total_cmp(&out.action_results[a].weighted_mean(out.radical_factor))
            .then_with(|| a.cmp(&b))
    });
}
