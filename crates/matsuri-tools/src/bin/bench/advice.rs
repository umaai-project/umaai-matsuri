//! 教诲窗口诊断子命令（拆分自 `bench`）

use super::*;

/// 捕获整局 6 个教诲窗口状态的驱动训练员（搜索驱动以覆盖真实高水平局面）
pub(crate) struct AdviceWindowCapture {
    driver: MatsuriSearchTrainer,
    captured: Mutex<Vec<(usize, i32, MatsuriGame)>>,
}

impl AdviceWindowCapture {
    fn new(config: MatsuriConfig, search_cfg: umasim::search::SearchConfig) -> Result<Self> {
        Ok(Self {
            driver: MatsuriSearchTrainer::new(config, search_cfg)?,
            captured: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<(usize, i32, MatsuriGame)> {
        self.captured
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
}

impl Trainer<MatsuriGame> for AdviceWindowCapture {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_)));
        if is_advice
            && let Some(window) = game.plan.advice_window
            && let Ok(mut buf) = self.captured.lock()
        {
            buf.push((window, game.turn(), game.clone()));
        }
        self.driver.select_action(game, actions, rng)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.driver.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.driver.select_event_choice(game, event, choices, rng)
    }
}

/// 评估单个教诲排列在给定 CRN 种子池上的 `(mean, ucvar15, apex_ce)`
pub(crate) fn eval_advice_candidate_rollouts(
    game: &MatsuriGame,
    assign: matsuri_core::game::advice::AdviceAssignment,
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    apex_temp: f64,
) -> Result<(f64, f64, f64)> {
    let mut scores = Vec::with_capacity(rollout_seeds.len());
    let root_action = Action::AssignAdvice(assign);
    for &seed in rollout_seeds {
        let mut sim = game.fork_for_rollout(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        sim.apply_assignment_unconstrained(&assign)?;
        sim.finish_root_stage(&root_action, trainer, &mut rng)?;
        while sim.next() {
            sim.run_stage(trainer, &mut rng)?;
        }
        sim.on_simulation_end(trainer, &mut rng)?;
        scores.push(sim.search_score(pt_favor_rate)?);
    }
    let mean = umaai_core::stats::mean(&scores);
    let max_s = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let ce = if !scores.is_empty() && max_s.is_finite() && apex_temp > 0.0 {
        let sum_exp: f64 = scores
            .iter()
            .map(|&s| ((s - max_s) / apex_temp).clamp(-50.0, 50.0).exp())
            .sum();
        max_s + apex_temp * (sum_exp / scores.len() as f64).ln()
    } else {
        mean
    };
    scores.sort_by(f64::total_cmp);
    let tail_k = ((scores.len() as f64) * 0.15).ceil().max(1.0) as usize;
    let ucvar15 = umaai_core::stats::mean(&scores[scores.len().saturating_sub(tail_k)..]);
    Ok((mean, ucvar15, ce))
}

pub(crate) fn eval_candidates_parallel(
    game: &MatsuriGame,
    cands: &[matsuri_core::game::advice::AdviceAssignment],
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    apex_temp: f64,
    threads: usize,
) -> Result<Vec<(f64, f64, f64)>> {
    let n = cands.len();
    let workers = threads.clamp(1, n.max(1));
    let chunk = n.div_ceil(workers);
    let mut out = vec![(f64::NEG_INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY); n];
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for (start, slice) in out.chunks_mut(chunk).enumerate() {
            let offset = start * chunk;
            let cand_slice = &cands[offset..offset + slice.len()];
            handles.push(scope.spawn(move || -> Result<()> {
                for (i, &assign) in cand_slice.iter().enumerate() {
                    slice[i] = eval_advice_candidate_rollouts(
                        game,
                        assign,
                        rollout_seeds,
                        trainer,
                        pt_favor_rate,
                        apex_temp,
                    )?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join()
                .map_err(|_| anyhow::anyhow!("advice-diag 工作线程 panic"))??;
        }
        Ok(())
    })?;
    Ok(out)
}

/// `bench advice-diag`：全 120 教诲漏剪诊断与 T47/T59 `801` 锁定抽检
pub(crate) fn cmd_advice_diag(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 10)?;
    let seed0 = parse_usize(args, "--seed", 42_000_000)? as u64;
    let driver_n = parse_usize(args, "--driver-n", 128)?;
    let coarse_n = parse_usize(args, "--coarse-n", 64)?;
    let fine_n = parse_usize(args, "--fine-n", 256)?;
    let threads = parse_usize(
        args,
        "--threads",
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(8),
    )?;
    let out_dir =
        parse_arg(args, "--out").unwrap_or_else(|| "logs/advice_diag/default".to_string());
    let export_train = args.iter().any(|arg| arg == "--export-train");
    let apex_flag = args.iter().any(|arg| arg == "--apex");
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    let distilled_path = parse_arg(args, "--distilled-policy");
    let no_advice_head = args.iter().any(|arg| arg == "--no-advice-head");
    let advice_head_path = parse_arg(args, "--advice-head");
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(
        coarse_n > 0 && fine_n >= coarse_n,
        "需满足 0 < coarse_n <= fine_n"
    );

    let mut base_cfg = env.config.clone();
    if apex_flag {
        base_cfg.search.darc = base_cfg.search.darc.with_override(Some(false));
        base_cfg.search.sau = base_cfg.search.sau.with_enabled(false);
        base_cfg.search.apex = base_cfg.search.apex.with_enabled(true);
    }
    if no_distilled {
        base_cfg.distilled = None;
    } else if let Some(ref path) = distilled_path {
        base_cfg.distilled = Some(Arc::new(matsuri_core::DistilledPolicy::load_file(
            Path::new(path),
        )?));
    } else if apex_flag {
        let p = env
            .root
            .join(DATA_ROOT)
            .join(base_cfg.distilled_file_name());
        if p.exists() {
            base_cfg.distilled = Some(Arc::new(matsuri_core::DistilledPolicy::load_file(&p)?));
        }
    }
    if no_advice_head {
        base_cfg.advice_head = None;
    } else if let Some(ref path) = advice_head_path {
        base_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            path,
        ))?));
    } else if apex_flag {
        let p = env
            .root
            .join(DATA_ROOT)
            .join(base_cfg.advice_head_file_name());
        if p.exists() {
            base_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(&p)?));
        }
    }
    let use_apex_ce = base_cfg.search.apex.is_enabled();
    let apex_temp = base_cfg.search.apex.temperature;
    let mut driver_cfg = base_cfg.clone();
    driver_cfg.search.search_n = driver_n;
    let rollout_trainer = MatsuriTrainer::new(base_cfg.clone());
    let no_route_trainer = MatsuriTrainer::new(base_cfg.clone()).with_ignore_route_prior(true);
    let pt_favor = base_cfg.search.pt_favor_rate.unwrap_or(1.0);

    let out_path = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out_path)
        .with_context(|| format!("创建输出目录失败: {}", out_path.display()))?;
    let mut w_out = BufWriter::new(
        File::create(out_path.join("windows.csv")).context("创建 windows.csv 失败")?,
    );
    let mut train_out = if export_train {
        Some(BufWriter::new(
            File::create(out_path.join("train_data.jsonl"))
                .context("创建 train_data.jsonl 失败")?,
        ))
    } else {
        None
    };
    writeln!(
        w_out,
        "seed,deck_tag,window,turn,best120_mean,best120_ucvar,best801_mean,regret_801_lock,regret_top32_route,regret_top16_route,regret_top1_route,rank_best_route,hit32_route,regret_top32_noroute,regret_top16_noroute,regret_top1_noroute,rank_best_noroute,hit32_noroute"
    )?;

    let started = Instant::now();
    let template = env.build(&driver_cfg)?;
    let mut total_windows = 0usize;

    for idx in 0..games {
        let seed = seed0 + idx as u64;
        let capture = AdviceWindowCapture::new(
            driver_cfg.clone(),
            env.engine.search.clone().with_search_n(driver_n),
        )?;
        let mut game = template.clone();
        game.record_events = false;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_stage(&capture, &mut rng)?;
        while game.next() {
            game.run_stage(&capture, &mut rng)?;
        }
        game.on_simulation_end(&capture, &mut rng)?;

        for (window, turn, wgame) in capture.take() {
            let all = wgame.advice_assignments_unconstrained();
            let cands: Vec<_> = all.iter().map(|&(a, _)| a).collect();
            let respects_801: Vec<bool> = all.iter().map(|&(_, ok)| ok).collect();
            let actions: Vec<Action> = cands.iter().copied().map(Action::AssignAdvice).collect();

            // 用现行 assignment_value 分别按「有 route」和「无 route」排序全部 120 排列
            let exp_route = rollout_trainer.explain_action(&wgame, &actions)?;
            let exp_noroute = no_route_trainer.explain_action(&wgame, &actions)?;
            let rank_order = |cands_scores: &[(usize, f64)]| -> Vec<usize> {
                let mut ord: Vec<(usize, f64)> = cands_scores.to_vec();
                ord.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                ord.into_iter().map(|(i, _)| i).collect()
            };
            let order_route = rank_order(&exp_route.candidates);
            let order_noroute = rank_order(&exp_noroute.candidates);

            // 生成共享 CRN 种子池：先全 120 跑 coarse_n，再对联合候选集精评至 fine_n
            let base_seed = seed
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add((window as u64 + 1) * 0xBF58_476D_1CE4_E5B9);
            let fine_seeds: Vec<u64> = (0..fine_n)
                .map(|k| base_seed.wrapping_add((k as u64).wrapping_mul(0x94D0_49BB_1331_11EB)))
                .collect();
            let coarse_res = eval_candidates_parallel(
                &wgame,
                &cands,
                &fine_seeds[..coarse_n],
                &rollout_trainer,
                pt_favor,
                apex_temp,
                threads,
            )?;

            // 精评集合：主目标（APEX 下为 CE，否则为均值）Top-20 ∪ ucvar Top-8 ∪ 801 锁定 Top-8
            //           ∪ with-route Top-4 & top32 最佳 ∪ no-route Top-4 & top32 最佳
            let primary_of = |row: (f64, f64, f64)| if use_apex_ce { row.2 } else { row.0 };
            let mut fine_set = vec![false; cands.len()];
            let mut by_primary: Vec<usize> = (0..cands.len()).collect();
            by_primary
                .sort_by(|&a, &b| primary_of(coarse_res[b]).total_cmp(&primary_of(coarse_res[a])));
            for &i in by_primary.iter().take(20) {
                fine_set[i] = true;
            }
            let mut by_cucvar: Vec<usize> = (0..cands.len()).collect();
            by_cucvar.sort_by(|&a, &b| coarse_res[b].1.total_cmp(&coarse_res[a].1));
            for &i in by_cucvar.iter().take(8) {
                fine_set[i] = true;
            }
            for &i in by_primary.iter().filter(|&&i| respects_801[i]).take(8) {
                fine_set[i] = true;
            }
            for ord in [&order_route, &order_noroute] {
                for &i in ord.iter().take(4) {
                    fine_set[i] = true;
                }
                if let Some(&best_in_32) = ord.iter().take(32).max_by(|&&a, &&b| {
                    primary_of(coarse_res[a]).total_cmp(&primary_of(coarse_res[b]))
                }) {
                    fine_set[best_in_32] = true;
                }
                if let Some(&best_in_16) = ord.iter().take(16).max_by(|&&a, &&b| {
                    primary_of(coarse_res[a]).total_cmp(&primary_of(coarse_res[b]))
                }) {
                    fine_set[best_in_16] = true;
                }
            }

            let fine_indices: Vec<usize> = (0..cands.len()).filter(|&i| fine_set[i]).collect();
            let fine_cands: Vec<_> = fine_indices.iter().map(|&i| cands[i]).collect();
            let fine_res = eval_candidates_parallel(
                &wgame,
                &fine_cands,
                &fine_seeds,
                &rollout_trainer,
                pt_favor,
                apex_temp,
                threads,
            )?;
            let mut mean_map = vec![f64::NEG_INFINITY; cands.len()];
            let mut ucvar_map = vec![f64::NEG_INFINITY; cands.len()];
            let mut ce_map = vec![f64::NEG_INFINITY; cands.len()];
            for (pos, &idx_cand) in fine_indices.iter().enumerate() {
                mean_map[idx_cand] = fine_res[pos].0;
                ucvar_map[idx_cand] = fine_res[pos].1;
                ce_map[idx_cand] = fine_res[pos].2;
            }

            let best120_idx = fine_indices
                .iter()
                .copied()
                .max_by(|&a, &b| mean_map[a].total_cmp(&mean_map[b]))
                .unwrap_or(0);
            let best120_mean = mean_map[best120_idx];
            let best120_ucvar = ucvar_map[best120_idx];
            let best801_mean = fine_indices
                .iter()
                .copied()
                .filter(|&i| respects_801[i])
                .map(|i| mean_map[i])
                .fold(f64::NEG_INFINITY, f64::max);
            let regret_801_lock = (best120_mean - best801_mean).max(0.0);

            let eval_subset = |ord: &[usize], k: usize| -> f64 {
                let best_k = ord
                    .iter()
                    .take(k)
                    .map(|&i| mean_map[i])
                    .fold(f64::NEG_INFINITY, f64::max);
                (best120_mean - best_k).max(0.0)
            };
            let rank_of = |ord: &[usize], target: usize| -> usize {
                ord.iter().position(|&i| i == target).map_or(120, |p| p + 1)
            };

            let r32_r = eval_subset(&order_route, 32);
            let r16_r = eval_subset(&order_route, 16);
            let r1_r = (best120_mean - mean_map[order_route[0]]).max(0.0);
            let rk_r = rank_of(&order_route, best120_idx);
            let hit32_r = u8::from(rk_r <= 32);

            let r32_n = eval_subset(&order_noroute, 32);
            let r16_n = eval_subset(&order_noroute, 16);
            let r1_n = (best120_mean - mean_map[order_noroute[0]]).max(0.0);
            let rk_n = rank_of(&order_noroute, best120_idx);
            let hit32_n = u8::from(rk_n <= 32);

            writeln!(
                w_out,
                "{seed},{deck_tag},{window},{turn},{best120_mean:.2},{best120_ucvar:.2},{best801_mean:.2},{regret_801_lock:.2},{r32_r:.2},{r16_r:.2},{r1_r:.2},{rk_r},{hit32_r},{r32_n:.2},{r16_n:.2},{r1_n:.2},{rk_n},{hit32_n}"
            )?;
            if let Some(tout) = train_out.as_mut() {
                let feats = rollout_trainer.extract_advice_slot_features(&wgame)?;
                let q_all: Vec<f64> = (0..cands.len())
                    .map(|i| {
                        if mean_map[i].is_finite() {
                            mean_map[i]
                        } else {
                            coarse_res[i].0
                        }
                    })
                    .collect();
                let q_ce_all: Vec<f64> = (0..cands.len())
                    .map(|i| {
                        if ce_map[i].is_finite() {
                            ce_map[i]
                        } else {
                            coarse_res[i].2
                        }
                    })
                    .collect();
                let perms: Vec<[u8; 5]> = cands.iter().map(|a| a.0).collect();
                let feats_ser: [[&[f32]; 5]; 5] =
                    std::array::from_fn(|a| std::array::from_fn(|s| feats[a][s].as_slice()));
                let rec = serde_json::json!({
                    "seed": seed,
                    "deck_tag": deck_tag,
                    "window": window,
                    "turn": turn,
                    "feats": feats_ser,
                    "perms": perms,
                    "respects_801": respects_801,
                    "q_mean": q_all,
                    "q_ce": q_ce_all,
                });
                writeln!(tout, "{rec}")?;
            }
            total_windows += 1;
        }
        w_out.flush()?;
        if let Some(tout) = train_out.as_mut() {
            tout.flush()?;
        }
    }
    eprintln!(
        "# advice-diag done: deck_tag={deck_tag} games={games} windows={total_windows} elapsed={:.1}s out={}",
        started.elapsed().as_secs_f64(),
        out_path.display()
    );
    Ok(())
}

/// `bench advice-coarse-audit` 运行参数
struct CoarseAuditOpts {
    games: usize,
    seed0: u64,
    driver_n: usize,
    truth_n: usize,
    min_turn: i32,
    alpha: f64,
    lambda: f64,
    prefilter_topk: usize,
    coarse_n: usize,
    keep_topk: usize,
    ucb_z: f64,
    old_coarse_n: usize,
    threads: usize,
    unconstrained: bool,
    out_dir: Option<PathBuf>,
}

/// 单窗口上某个粗筛过滤器的召回率与遗憾统计
#[derive(Default, Clone, Copy)]
struct FilterMetrics {
    j_hit1: f64,
    j_rec3: f64,
    j_regret: f64,
    m_hit1: f64,
    m_rec3: f64,
    m_regret: f64,
}

/// 跨窗口聚合器
#[derive(Default)]
struct FilterAgg {
    count: usize,
    j_hit1_sum: f64,
    j_rec3_sum: f64,
    j_regret_sum: f64,
    j_regret_max: f64,
    m_hit1_sum: f64,
    m_rec3_sum: f64,
    m_regret_sum: f64,
    m_regret_max: f64,
}

impl FilterAgg {
    fn push(&mut self, m: FilterMetrics) {
        self.count += 1;
        self.j_hit1_sum += m.j_hit1;
        self.j_rec3_sum += m.j_rec3;
        self.j_regret_sum += m.j_regret;
        if m.j_regret > self.j_regret_max {
            self.j_regret_max = m.j_regret;
        }
        self.m_hit1_sum += m.m_hit1;
        self.m_rec3_sum += m.m_rec3;
        self.m_regret_sum += m.m_regret;
        if m.m_regret > self.m_regret_max {
            self.m_regret_max = m.m_regret;
        }
    }

    fn print_row(&self, label: &str, stage1_rollouts: usize) {
        let n = self.count.max(1) as f64;
        println!(
            "| {label:<28} | {:6.1}% | {:6.1}% | {:7.1} | {:7.1} | {:6.1}% | {:6.1}% | {:7.1} | {:6} |",
            100.0 * self.j_hit1_sum / n,
            100.0 * self.j_rec3_sum / n,
            self.j_regret_sum / n,
            self.j_regret_max,
            100.0 * self.m_hit1_sum / n,
            100.0 * self.m_rec3_sum / n,
            self.m_regret_sum / n,
            stage1_rollouts,
        );
    }
}

fn eval_action_rollout_scores(
    game: &MatsuriGame,
    action: &Action,
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    unconstrained: bool,
) -> Result<Vec<f64>> {
    let mut scores = Vec::with_capacity(rollout_seeds.len());
    for &seed in rollout_seeds {
        let mut sim = game.fork_for_rollout(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        if unconstrained {
            if let Action::AssignAdvice(assign) = action {
                sim.apply_assignment_unconstrained(assign)?;
                sim.finish_root_stage(action, trainer, &mut rng)?;
            } else {
                sim.apply_root_action(action, &mut rng)?;
            }
        } else {
            sim.apply_root_action(action, &mut rng)?;
        }
        while sim.next() {
            sim.run_stage(trainer, &mut rng)?;
        }
        sim.on_simulation_end(trainer, &mut rng)?;
        scores.push(sim.search_score(pt_favor_rate)?);
    }
    Ok(scores)
}

fn eval_actions_scores_parallel(
    game: &MatsuriGame,
    actions: &[Action],
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    opts: &CoarseAuditOpts,
) -> Result<Vec<Vec<f64>>> {
    let n = actions.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let workers = opts.threads.clamp(1, n);
    let chunk = n.div_ceil(workers);
    let unconstrained = opts.unconstrained;
    let mut out = vec![Vec::new(); n];
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for (start, slice) in out.chunks_mut(chunk).enumerate() {
            let offset = start * chunk;
            let action_slice = &actions[offset..offset + slice.len()];
            handles.push(scope.spawn(move || -> Result<()> {
                for (i, action) in action_slice.iter().enumerate() {
                    slice[i] = eval_action_rollout_scores(
                        game,
                        action,
                        rollout_seeds,
                        trainer,
                        pt_favor_rate,
                        unconstrained,
                    )?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join()
                .map_err(|_| anyhow::anyhow!("advice-coarse-audit 工作线程 panic"))??;
        }
        Ok(())
    })?;
    Ok(out)
}

/// 复刻 `MatsuriSearchTrainer::prune`：按打分降序取有限值前 `topk`，并保底并入手写 argmax
fn select_advice_head_prefilter(scored: &[(usize, f64)], topk: usize) -> (Vec<usize>, usize) {
    let mut ord = scored.to_vec();
    ord.sort_by(|a, b| b.1.total_cmp(&a.1));
    let hand = ord.first().map_or(0, |(index, _)| *index);
    let mut keep: Vec<usize> = ord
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
    (keep, hand)
}

fn eval_filter_metrics(
    selected: &[usize],
    truth_mean: &[f64],
    truth_j: &[f64],
    mean_top3: &[usize],
    j_top3: &[usize],
) -> FilterMetrics {
    let mean_top1 = mean_top3.first().copied().unwrap_or(0);
    let j_top1 = j_top3.first().copied().unwrap_or(0);
    let best_mean = selected
        .iter()
        .map(|&i| truth_mean[i])
        .fold(f64::NEG_INFINITY, f64::max);
    let best_j = selected
        .iter()
        .map(|&i| truth_j[i])
        .fold(f64::NEG_INFINITY, f64::max);
    let j_hits3 = j_top3.iter().filter(|i| selected.contains(i)).count();
    let m_hits3 = mean_top3.iter().filter(|i| selected.contains(i)).count();
    FilterMetrics {
        j_hit1: if selected.contains(&j_top1) { 1.0 } else { 0.0 },
        j_rec3: j_hits3 as f64 / j_top3.len().max(1) as f64,
        j_regret: (truth_j[j_top1] - best_j).max(0.0),
        m_hit1: if selected.contains(&mean_top1) {
            1.0
        } else {
            0.0
        },
        m_rec3: m_hits3 as f64 / mean_top3.len().max(1) as f64,
        m_regret: (truth_mean[mean_top1] - best_mean).max(0.0),
    }
}

fn parse_coarse_audit_opts(args: &[String]) -> Result<CoarseAuditOpts> {
    let opts = CoarseAuditOpts {
        games: parse_usize(args, "--games", 4)?,
        seed0: parse_usize(args, "--seed", 42_000_000)? as u64,
        driver_n: parse_usize(args, "--driver-n", 128)?,
        truth_n: parse_usize(args, "--truth-n", 512)?,
        min_turn: parse_i32(args, "--min-turn", 12)?,
        alpha: parse_f64_opt(args, "--alpha")?.unwrap_or(0.15),
        lambda: parse_f64_opt(args, "--lambda")?.unwrap_or(0.25),
        prefilter_topk: parse_usize(args, "--prefilter-topk", 48)?,
        coarse_n: parse_usize(args, "--coarse-n", 40)?,
        keep_topk: parse_usize(args, "--keep-topk", 24)?,
        ucb_z: parse_f64_opt(args, "--ucb-z")?.unwrap_or(1.0),
        old_coarse_n: parse_usize(args, "--old-coarse-n", 16)?,
        threads: parse_usize(
            args,
            "--threads",
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(8),
        )?,
        unconstrained: args.iter().any(|arg| arg == "--unconstrained"),
        out_dir: parse_arg(args, "--out").map(PathBuf::from),
    };
    anyhow::ensure!(opts.games > 0, "--games 必须大于 0");
    anyhow::ensure!(opts.truth_n >= 4, "--truth-n 必须 >= 4");
    anyhow::ensure!(
        opts.alpha.is_finite() && opts.alpha > 0.0 && opts.alpha <= 1.0,
        "--alpha 必须在 (0, 1] 内"
    );
    anyhow::ensure!(
        opts.lambda.is_finite() && opts.lambda >= 0.0 && opts.lambda <= 1.0,
        "--lambda 必须在 [0, 1] 内"
    );
    anyhow::ensure!(opts.keep_topk >= 2, "--keep-topk 必须 >= 2");
    anyhow::ensure!(
        opts.prefilter_topk >= opts.keep_topk && opts.prefilter_topk <= 120,
        "--prefilter-topk 需在 [keep_topk, 120] 内"
    );
    anyhow::ensure!(opts.coarse_n >= 4, "--coarse-n 必须 >= 4");
    anyhow::ensure!(opts.old_coarse_n >= 2, "--old-coarse-n 必须 >= 2");
    anyhow::ensure!(
        opts.ucb_z.is_finite() && opts.ucb_z >= 0.0,
        "--ucb-z 必须是非负有限数"
    );
    Ok(opts)
}

fn audit_single_window(
    wgame: &MatsuriGame,
    actions: &[Action],
    seed: u64,
    window: usize,
    rollout_trainer: &MatsuriTrainer,
    pt_favor: f64,
    opts: &CoarseAuditOpts,
) -> Result<(FilterMetrics, FilterMetrics, FilterMetrics)> {
    // 1. 高预算 CRN 真值池（与粗筛种子池完全不相交，避免样本内乐观偏差）
    let truth_base = seed
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((window as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let truth_seeds: Vec<u64> = (0..opts.truth_n)
        .map(|k| truth_base.wrapping_add((k as u64).wrapping_mul(0x94D0_49BB_1331_11EB)))
        .collect();
    let truth_scores = eval_actions_scores_parallel(
        wgame,
        actions,
        &truth_seeds,
        rollout_trainer,
        pt_favor,
        opts,
    )?;

    let truth_mean: Vec<f64> = truth_scores
        .iter()
        .map(|s| umaai_core::stats::mean(s))
        .collect();
    let truth_j: Vec<f64> = truth_scores
        .iter()
        .map(|s| {
            umasim::search::objective::risk::objective_estimate_with_se(s, opts.alpha, opts.lambda)
                .map_or(f64::NEG_INFINITY, |(_, j_hat, _)| j_hat)
        })
        .collect();

    let mut mean_ord: Vec<usize> = (0..actions.len()).collect();
    mean_ord.sort_by(|&a, &b| {
        truth_mean[b]
            .total_cmp(&truth_mean[a])
            .then_with(|| a.cmp(&b))
    });
    let mean_top3: Vec<usize> = mean_ord.into_iter().take(3).collect();

    let mut j_ord: Vec<usize> = (0..actions.len()).collect();
    j_ord.sort_by(|&a, &b| truth_j[b].total_cmp(&truth_j[a]).then_with(|| a.cmp(&b)));
    let j_top3: Vec<usize> = j_ord.into_iter().take(3).collect();

    // 2. Filter (a): AdviceHead Top-prefilter_topk + hand_index
    let exp = rollout_trainer.explain_action(wgame, actions)?;
    let (pre_keep, hand_index) = select_advice_head_prefilter(&exp.candidates, opts.prefilter_topk);

    // 3. 独立粗筛 CRN 种子池（与真值池不相交；旧/新粗筛共享前缀公平对比）
    let coarse_max = opts.old_coarse_n.max(opts.coarse_n);
    let coarse_base = seed
        .wrapping_mul(0xD1B5_4A32_D192_ED03)
        .wrapping_add((window as u64 + 1).wrapping_mul(0x517C_C1B7_2722_0A95));
    let coarse_seeds: Vec<u64> = (0..coarse_max)
        .map(|k| coarse_base.wrapping_add((k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)))
        .collect();

    // Filter (b): Old 120 × old_coarse_n mean -> Top-keep_topk + hand_index
    let old_scores = eval_actions_scores_parallel(
        wgame,
        actions,
        &coarse_seeds[..opts.old_coarse_n],
        rollout_trainer,
        pt_favor,
        opts,
    )?;
    let mut old_ord: Vec<(usize, f64)> = old_scores
        .iter()
        .enumerate()
        .map(|(i, s)| (i, umaai_core::stats::mean(s)))
        .collect();
    old_ord.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut old_keep: Vec<usize> = old_ord
        .into_iter()
        .take(opts.keep_topk)
        .map(|(i, _)| i)
        .collect();
    if !old_keep.contains(&hand_index) {
        old_keep.push(hand_index);
    }
    old_keep.sort_unstable();

    // Filter (c): New P0-2 AdviceHead Top-48 -> 48 × coarse_n (J_hat + ucb_z*se_if) -> Top-24
    let pre_actions: Vec<Action> = pre_keep.iter().map(|&i| actions[i].clone()).collect();
    let extra_scores = if opts.coarse_n > opts.old_coarse_n {
        eval_actions_scores_parallel(
            wgame,
            &pre_actions,
            &coarse_seeds[opts.old_coarse_n..opts.coarse_n],
            rollout_trainer,
            pt_favor,
            opts,
        )?
    } else {
        vec![Vec::new(); pre_keep.len()]
    };
    let mut new_ord: Vec<(usize, f64)> = Vec::with_capacity(pre_keep.len());
    for (pos, &cand_idx) in pre_keep.iter().enumerate() {
        let mut combined = Vec::with_capacity(opts.coarse_n);
        let take_old = opts.old_coarse_n.min(opts.coarse_n);
        combined.extend_from_slice(&old_scores[cand_idx][..take_old]);
        combined.extend_from_slice(&extra_scores[pos]);
        let score = umasim::search::objective::risk::objective_estimate_with_se(
            &combined,
            opts.alpha,
            opts.lambda,
        )
        .map_or(f64::NEG_INFINITY, |(_, j_hat, se_if)| {
            j_hat + opts.ucb_z * se_if
        });
        new_ord.push((cand_idx, score));
    }
    new_ord.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut new_keep: Vec<usize> = new_ord
        .into_iter()
        .take(opts.keep_topk)
        .map(|(i, _)| i)
        .collect();
    if !new_keep.contains(&hand_index) {
        new_keep.push(hand_index);
    }
    new_keep.sort_unstable();

    Ok((
        eval_filter_metrics(&pre_keep, &truth_mean, &truth_j, &mean_top3, &j_top3),
        eval_filter_metrics(&old_keep, &truth_mean, &truth_j, &mean_top3, &j_top3),
        eval_filter_metrics(&new_keep, &truth_mean, &truth_j, &mean_top3, &j_top3),
    ))
}

/// `bench advice-coarse-audit`：离线审计 P0-2 两段教诲粗筛在 D-ARC `J` 与纯均值下的 Top-1/Top-3 召回与遗憾
pub(crate) fn cmd_advice_coarse_audit(env: &Env, args: &[String]) -> Result<()> {
    let opts = parse_coarse_audit_opts(args)?;
    let no_advice_head = args.iter().any(|arg| arg == "--no-advice-head");
    let advice_head_path = parse_arg(args, "--advice-head");
    let mut base_cfg = env.config.clone();
    if no_advice_head {
        base_cfg.advice_head = None;
    } else if let Some(ref path) = advice_head_path {
        base_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            path,
        ))?));
    }
    let mut driver_cfg = base_cfg.clone();
    driver_cfg.search.search_n = opts.driver_n;
    let rollout_trainer = MatsuriTrainer::new(base_cfg.clone());
    let pt_favor = base_cfg.search.pt_favor_rate.unwrap_or(1.0);

    let mut csv_out = match &opts.out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("创建输出目录失败: {}", dir.display()))?;
            let mut w = BufWriter::new(
                File::create(dir.join("coarse_audit.csv")).context("创建 coarse_audit.csv 失败")?,
            );
            writeln!(
                w,
                "seed,window,turn,n_cands,head_j_hit1,head_j_rec3,head_j_regret,head_m_regret,old_j_hit1,old_j_rec3,old_j_regret,old_m_regret,new_j_hit1,new_j_rec3,new_j_regret,new_m_regret"
            )?;
            Some(w)
        }
        None => None,
    };

    let started = Instant::now();
    let template = env.build(&driver_cfg)?;
    let mut head_agg = FilterAgg::default();
    let mut old_agg = FilterAgg::default();
    let mut new_agg = FilterAgg::default();
    let mut by_window: BTreeMap<(usize, i32), (FilterAgg, FilterAgg, FilterAgg)> = BTreeMap::new();
    let mut skipped_low_turn = 0usize;
    let mut skipped_small_cands = 0usize;

    for idx in 0..opts.games {
        let seed = opts.seed0 + idx as u64;
        let capture = AdviceWindowCapture::new(
            driver_cfg.clone(),
            env.engine.search.clone().with_search_n(opts.driver_n),
        )?;
        let mut game = template.clone();
        game.record_events = false;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_stage(&capture, &mut rng)?;
        while game.next() {
            game.run_stage(&capture, &mut rng)?;
        }
        game.on_simulation_end(&capture, &mut rng)?;

        for (window, turn, wgame) in capture.take() {
            if turn < opts.min_turn {
                skipped_low_turn += 1;
                continue;
            }
            let actions: Vec<Action> = if opts.unconstrained {
                wgame
                    .advice_assignments_unconstrained()
                    .into_iter()
                    .map(|(assign, _)| Action::AssignAdvice(assign))
                    .collect()
            } else {
                wgame.advice_actions()
            };
            if actions.len() <= opts.keep_topk {
                skipped_small_cands += 1;
                continue;
            }
            let (m_head, m_old, m_new) = audit_single_window(
                &wgame,
                &actions,
                seed,
                window,
                &rollout_trainer,
                pt_favor,
                &opts,
            )?;
            head_agg.push(m_head);
            old_agg.push(m_old);
            new_agg.push(m_new);
            let entry = by_window.entry((window, turn)).or_default();
            entry.0.push(m_head);
            entry.1.push(m_old);
            entry.2.push(m_new);

            if let Some(w) = csv_out.as_mut() {
                writeln!(
                    w,
                    "{seed},{window},{turn},{},{:.0},{:.4},{:.2},{:.2},{:.0},{:.4},{:.2},{:.2},{:.0},{:.4},{:.2},{:.2}",
                    actions.len(),
                    m_head.j_hit1,
                    m_head.j_rec3,
                    m_head.j_regret,
                    m_head.m_regret,
                    m_old.j_hit1,
                    m_old.j_rec3,
                    m_old.j_regret,
                    m_old.m_regret,
                    m_new.j_hit1,
                    m_new.j_rec3,
                    m_new.j_regret,
                    m_new.m_regret,
                )?;
            }
        }
        if let Some(w) = csv_out.as_mut() {
            w.flush()?;
        }
    }

    println!(
        "# advice-coarse-audit games={} audited_windows={} skipped_low_turn={} skipped_small_cands={} truth_n={} alpha={:.2} lambda={:.2} prefilter={} coarse_n={} keep={} ucb_z={:.2} old_n={} head={} unconstrained={} elapsed={:.1}s",
        opts.games,
        head_agg.count,
        skipped_low_turn,
        skipped_small_cands,
        opts.truth_n,
        opts.alpha,
        opts.lambda,
        opts.prefilter_topk,
        opts.coarse_n,
        opts.keep_topk,
        opts.ucb_z,
        opts.old_coarse_n,
        base_cfg.advice_head.is_some(),
        opts.unconstrained,
        started.elapsed().as_secs_f64(),
    );
    if head_agg.count == 0 {
        bail!(
            "未捕获到符合条件（turn >= {} 且候选数 > {}）的教诲窗口",
            opts.min_turn,
            opts.keep_topk
        );
    }
    println!(
        "| Filter                       | J Top-1 | J Top-3 | J Regret | J MaxReg | M Top-1 | M Top-3 | M Regret | Stg1 N |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
    head_agg.print_row(&format!("AdviceHead Top-{}", opts.prefilter_topk), 0);
    old_agg.print_row(
        &format!(
            "Old 120x{} Mean -> Top-{}",
            opts.old_coarse_n, opts.keep_topk
        ),
        120 * opts.old_coarse_n,
    );
    new_agg.print_row(
        &format!(
            "P0-2 {}x{} J+zSE -> Top-{}",
            opts.prefilter_topk, opts.coarse_n, opts.keep_topk
        ),
        opts.prefilter_topk * opts.coarse_n,
    );

    println!();
    println!("### Per-Window Breakdown");
    println!(
        "| Window | Turn | N | Head J-Top1/Top3 | Old J-Top1/Top3 (Reg) | P0-2 J-Top1/Top3 (Reg) |"
    );
    println!("|---|---:|---:|---:|---:|---:|");
    for ((window, turn), (ha, oa, na)) in &by_window {
        let n = ha.count.max(1) as f64;
        println!(
            "| W{window} | T{turn} | {} | {:.1}% / {:.1}% | {:.1}% / {:.1}% ({:.1}) | {:.1}% / {:.1}% ({:.1}) |",
            ha.count,
            100.0 * ha.j_hit1_sum / n,
            100.0 * ha.j_rec3_sum / n,
            100.0 * oa.j_hit1_sum / n,
            100.0 * oa.j_rec3_sum / n,
            oa.j_regret_sum / n,
            100.0 * na.j_hit1_sum / n,
            100.0 * na.j_rec3_sum / n,
            na.j_regret_sum / n,
        );
    }
    Ok(())
}
