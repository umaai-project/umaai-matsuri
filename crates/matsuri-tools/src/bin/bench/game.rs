//! 整局观测子命令（拆分自 `bench`）

use super::*;

/// 整局：bench game --games 20 --seed 61444 [--search-n 0] [--warmup 1]
pub(crate) fn cmd_game(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 10)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let warmup = parse_usize(args, "--warmup", 1)?;
    let policy_file = parse_arg(args, "--distilled-policy");
    if args.iter().any(|arg| arg == "--distilled-policy") && policy_file.is_none() {
        bail!("--distilled-policy 需要权重文件路径");
    }
    let rollout_policy_file = parse_arg(args, "--rollout-distilled");
    if args.iter().any(|arg| arg == "--rollout-distilled") && rollout_policy_file.is_none() {
        bail!("--rollout-distilled 需要权重文件路径");
    }
    let advice_head_file = parse_arg(args, "--advice-head");
    if args.iter().any(|arg| arg == "--advice-head") && advice_head_file.is_none() {
        bail!("--advice-head 需要权重文件路径");
    }
    let rollout_advice_head_file = parse_arg(args, "--rollout-advice-head");
    if args.iter().any(|arg| arg == "--rollout-advice-head") && rollout_advice_head_file.is_none() {
        bail!("--rollout-advice-head 需要权重文件路径");
    }
    let no_advice_head = args.iter().any(|arg| arg == "--no-advice-head");
    if advice_head_file.is_some() && no_advice_head {
        bail!("--advice-head 与 --no-advice-head 互斥");
    }
    if rollout_advice_head_file.is_some() && no_advice_head {
        bail!("--rollout-advice-head 与 --no-advice-head 互斥");
    }
    if advice_head_file.is_some() && rollout_advice_head_file.is_some() {
        bail!("--advice-head 与 --rollout-advice-head 互斥");
    }
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    if policy_file.is_some() && no_distilled {
        bail!("--distilled-policy 与 --no-distilled 互斥");
    }
    if rollout_policy_file.is_some() && no_distilled {
        bail!("--rollout-distilled 与 --no-distilled 互斥");
    }
    if policy_file.is_some() && rollout_policy_file.is_some() {
        bail!("--distilled-policy 与 --rollout-distilled 互斥");
    }
    let default_n = if policy_file.is_some() {
        0
    } else {
        env.config.search.search_n
    };
    let search_n = parse_usize(args, "--search-n", default_n)?;
    if policy_file.is_some() && search_n > 0 {
        bail!("--distilled-policy 仅用于无搜索策略；搜索 rollout 覆盖请改用 --rollout-distilled");
    }
    if rollout_policy_file.is_some() && search_n == 0 {
        bail!("--rollout-distilled 仅用于 --search-n > 0；无搜索自检请改用 --distilled-policy");
    }
    if rollout_advice_head_file.is_some() && search_n == 0 {
        bail!("--rollout-advice-head 仅用于 --search-n > 0；无搜索自检请改用 --advice-head");
    }

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    if let Some(raw_scheme) = parse_arg(args, "--scheme") {
        config.search.scheme = match raw_scheme.as_str() {
            "ucb" => SearchSchemeKind::Ucb,
            "sh" => SearchSchemeKind::Sh,
            "race" => SearchSchemeKind::Race,
            other => bail!("--scheme 仅支持 ucb / sh / race（当前 {other}）"),
        };
        if config.search.scheme != SearchSchemeKind::Race {
            config.search.apex = config.search.apex.with_enabled(false);
        }
    } else if args.iter().any(|arg| arg == "--scheme") {
        bail!("--scheme 缺少值（应为 ucb / sh / race）");
    }
    if args.iter().any(|arg| arg == "--darc") {
        config.search.darc = matsuri_core::DarcConfig::default();
        config.search.apex = config.search.apex.with_enabled(false);
    } else if args.iter().any(|arg| arg == "--no-darc") {
        config.search.darc = matsuri_core::DarcConfig::OFF;
    }
    if args.iter().any(|arg| arg == "--advice-full-race") {
        config.search.advice_full_race = true;
    } else if args.iter().any(|arg| arg == "--no-advice-full-race") {
        config.search.advice_full_race = false;
    }
    if args.iter().any(|arg| arg == "--dynamic-fusion") {
        config.search.dynamic_fusion = true;
    } else if args.iter().any(|arg| arg == "--no-dynamic-fusion") {
        config.search.dynamic_fusion = false;
    }
    if no_advice_head {
        config.advice_head = None;
        config.rollout_advice_head = None;
    } else if let Some(path) = advice_head_file {
        config.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            &path,
        ))?));
    }
    if let Some(path) = rollout_advice_head_file {
        let head = matsuri_core::AdviceHead::load_file(Path::new(&path))?;
        config.rollout_advice_head = Some(Arc::new(head));
    }
    if no_distilled {
        config.distilled = None;
        config.rollout_distilled = None;
    }
    if let Some(path) = rollout_policy_file {
        let policy = matsuri_core::DistilledPolicy::load_file(Path::new(&path))?;
        config.rollout_distilled = Some(Arc::new(policy));
    }
    if search_n > 0 {
        let trainer = MatsuriSearchTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
        )?;
        let counted = SearchRolloutCounter::new(trainer, config.search.scheme, search_n);
        run_batch(env, &config, &counted, games, seed, warmup, search_n)?;
        counted.print_summary(games + warmup);
        Ok(())
    } else {
        let mut trainer = MatsuriTrainer::new(config.clone());
        if let Some(path) = policy_file {
            let policy = matsuri_core::DistilledPolicy::load_file(Path::new(&path))?;
            trainer = trainer.with_distilled_policy(policy);
        }
        run_batch(env, &config, &trainer, games, seed, warmup, search_n)
    }
}

/// 批量跑局并打印 CSV + 汇总
pub(crate) fn play_from_template(
    template: &MatsuriGame,
    seed: u64,
    trainer: &impl Trainer<MatsuriGame>,
) -> Result<Outcome> {
    let mut game = template.clone();
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_full_game(trainer, &mut rng)?;
    Ok(Outcome {
        score: game.calc_score()?,
        pt: game.uma().skill_pt,
        skill_pt: game.uma().skill_pt,
        turn: game.turn(),
    })
}

pub(crate) fn run_batch<T: Trainer<MatsuriGame>>(
    env: &Env,
    config: &MatsuriConfig,
    trainer: &T,
    games: usize,
    seed: u64,
    warmup: usize,
    search_n: usize,
) -> Result<()> {
    let mut template = build_game_with_aptitude(&env.engine, config, env.data.clone())?;
    template.record_events = false;
    for index in 0..warmup {
        let _ = play_from_template(&template, seed + index as u64, trainer)?;
    }
    let mut total = std::time::Duration::ZERO;
    let mut scores = Vec::with_capacity(games);
    let mut pts = Vec::with_capacity(games);
    let mut rows = Vec::with_capacity(games);
    for index in 0..games {
        let run_seed = seed + index as u64;
        let started = Instant::now();
        let outcome = play_from_template(&template, run_seed, trainer)?;
        let elapsed = started.elapsed();
        total += elapsed;
        scores.push(outcome.score);
        pts.push(outcome.pt);
        rows.push(format!(
            "{run_seed},{},{},{},{}",
            outcome.score,
            outcome.pt,
            outcome.turn,
            elapsed.as_micros()
        ));
    }
    let mean_ms = total.as_secs_f64() * 1000.0 / games as f64;
    println!(
        "# search_n={search_n} games={games} seed={seed} uma={} qie={} shield={} root={}",
        env.engine.sim.uma,
        qie_name(config.pre.qie),
        config.pre.positive_thinking,
        env.root.display()
    );
    println!("seed,score,pt,turn,elapsed_us");
    for row in &rows {
        println!("{row}");
    }
    println!(
        "# mean_ms={mean_ms:.4} total_s={:.4} score_mean={:.1} pt_mean={:.1}",
        total.as_secs_f64(),
        scores.iter().sum::<i32>() as f64 / games as f64,
        pts.iter().sum::<i32>() as f64 / games as f64
    );
    Ok(())
}
