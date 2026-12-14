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

pub(crate) fn eval_advice_candidate_rollouts(
    game: &MatsuriGame,
    assign: matsuri_core::game::advice::AdviceAssignment,
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
) -> Result<(f64, f64)> {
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
    scores.sort_by(f64::total_cmp);
    let tail_k = ((scores.len() as f64) * 0.15).ceil().max(1.0) as usize;
    let ucvar15 = umaai_core::stats::mean(&scores[scores.len().saturating_sub(tail_k)..]);
    Ok((mean, ucvar15))
}

pub(crate) fn eval_candidates_parallel(
    game: &MatsuriGame,
    cands: &[matsuri_core::game::advice::AdviceAssignment],
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    threads: usize,
) -> Result<Vec<(f64, f64)>> {
    let n = cands.len();
    let workers = threads.clamp(1, n.max(1));
    let chunk = n.div_ceil(workers);
    let mut out = vec![(f64::NEG_INFINITY, f64::NEG_INFINITY); n];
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
    if no_advice_head {
        base_cfg.advice_head = None;
    } else if let Some(ref path) = advice_head_path {
        base_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            path,
        ))?));
    }
    let mut driver_cfg = base_cfg.clone();
    driver_cfg.search.search_n = driver_n;
    let rollout_trainer = MatsuriTrainer::new(base_cfg.clone());
    let no_route_trainer = MatsuriTrainer::new(base_cfg.clone()).with_ignore_route_prior(true);
    let pt_favor = base_cfg
        .search
        .pt_favor_rate
        .unwrap_or(base_cfg.deck.trainer.pt_favor_rate);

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
                threads,
            )?;

            // 精评集合：coarse mean Top-20 ∪ coarse ucvar Top-8 ∪ 801 锁定 coarse Top-8
            //           ∪ with-route Top-4 & top32 最佳 ∪ no-route Top-4 & top32 最佳
            let mut fine_set = vec![false; cands.len()];
            let mut by_cmean: Vec<usize> = (0..cands.len()).collect();
            by_cmean.sort_by(|&a, &b| coarse_res[b].0.total_cmp(&coarse_res[a].0));
            for &i in by_cmean.iter().take(20) {
                fine_set[i] = true;
            }
            let mut by_cucvar: Vec<usize> = (0..cands.len()).collect();
            by_cucvar.sort_by(|&a, &b| coarse_res[b].1.total_cmp(&coarse_res[a].1));
            for &i in by_cucvar.iter().take(8) {
                fine_set[i] = true;
            }
            for &i in by_cmean.iter().filter(|&&i| respects_801[i]).take(8) {
                fine_set[i] = true;
            }
            for ord in [&order_route, &order_noroute] {
                for &i in ord.iter().take(4) {
                    fine_set[i] = true;
                }
                if let Some(&best_in_32) = ord
                    .iter()
                    .take(32)
                    .max_by(|&&a, &&b| coarse_res[a].0.total_cmp(&coarse_res[b].0))
                {
                    fine_set[best_in_32] = true;
                }
                if let Some(&best_in_16) = ord
                    .iter()
                    .take(16)
                    .max_by(|&&a, &&b| coarse_res[a].0.total_cmp(&coarse_res[b].0))
                {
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
                threads,
            )?;
            let mut mean_map = vec![f64::NEG_INFINITY; cands.len()];
            let mut ucvar_map = vec![f64::NEG_INFINITY; cands.len()];
            for (pos, &idx_cand) in fine_indices.iter().enumerate() {
                mean_map[idx_cand] = fine_res[pos].0;
                ucvar_map[idx_cand] = fine_res[pos].1;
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
                let perms: Vec<[u8; 5]> = cands.iter().map(|a| a.0).collect();
                let rec = serde_json::json!({
                    "seed": seed,
                    "deck_tag": deck_tag,
                    "window": window,
                    "turn": turn,
                    "feats": feats,
                    "perms": perms,
                    "respects_801": respects_801,
                    "q_mean": q_all,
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
