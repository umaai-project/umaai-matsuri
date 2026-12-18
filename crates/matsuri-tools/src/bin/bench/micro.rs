//! 微基准与 flat 子命令（拆分自 `bench`）

use super::*;

/// 决策链分段：bench micro --turn 32 --iters 2000
pub(crate) fn cmd_micro(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let iters = parse_usize(args, "--iters", 2000)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let trainer = MatsuriTrainer::new(config.clone());
    let train_actions: Vec<usize> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Train(train) => Some(usize::from(*train)),
            _ => None,
        })
        .collect();

    println!(
        "# turn={turn} actions={} train_actions={train_actions:?} iters={iters}",
        actions.len()
    );
    let clone_ns = bench(iters, || {
        black_box(black_box(&game).clone());
    });
    println!("clone_whole_game       {clone_ns:10.1}");
    let mut no_log = game.clone();
    no_log.event_log.clear();
    no_log.reset_event_queue();
    let clone_nolog = bench(iters, || {
        black_box(black_box(&no_log).clone());
    });
    println!("clone_no_evlog         {clone_nolog:10.1}");
    let mut no_cfg = game.clone();
    no_cfg.config = MatsuriConfig::default();
    let clone_nocfg = bench(iters, || {
        black_box(black_box(&no_cfg).clone());
    });
    println!("clone_cfg_default      {clone_nocfg:10.1}");
    let mut slim = game.clone();
    slim.event_log.clear();
    slim.reset_event_queue();
    slim.config = MatsuriConfig::default();
    let clone_slim = bench(iters, || {
        black_box(black_box(&slim).clone());
    });
    println!("clone_slim             {clone_slim:10.1}");
    let preview_ns = bench(iters.max(200), || {
        for &train in &train_actions {
            black_box(black_box(&game).preview_training(train, false).ok());
        }
    });
    println!(
        "preview_train_x{}      {preview_ns:10.1}  per_call={:.1}",
        train_actions.len(),
        preview_ns / train_actions.len() as f64
    );
    let keiko_ns = bench(iters.max(200), || {
        for &train in &train_actions {
            black_box(black_box(&game).preview_training(train, true).ok());
        }
    });
    println!(
        "preview_keiko_x{}      {keiko_ns:10.1}  per_call={:.1}",
        train_actions.len(),
        keiko_ns / train_actions.len() as f64
    );
    let resource_ns = bench(iters.max(200), || {
        for action in &actions {
            black_box(black_box(&game).preview_action_resources(action));
        }
    });
    println!(
        "resource_preview_x{}   {resource_ns:10.1}  per_call={:.1}",
        actions.len(),
        resource_ns / actions.len() as f64
    );
    let mut rng = StdRng::seed_from_u64(seed);
    let select_ns = bench(iters.max(200), || {
        black_box(
            trainer
                .select_action(black_box(&game), black_box(&actions), &mut rng)
                .ok(),
        );
    });
    println!("select_action          {select_ns:10.1}");
    let explain_ns = bench(iters.max(200), || {
        black_box(
            trainer
                .explain_action(black_box(&game), black_box(&actions))
                .ok(),
        );
    });
    println!("explain_action         {explain_ns:10.1}  (choose + 全量打分)");
    let pt_favor = game.config.search.pt_favor_rate.unwrap_or(1.0);
    let score_ns = bench(iters, || {
        black_box(game.search_score(pt_favor).ok());
    });
    println!("search_score           {score_ns:10.1}");
    let list_ns = bench(iters.max(200), || {
        black_box(black_box(&game).list_actions().ok());
    });
    println!("list_actions           {list_ns:10.1}");
    if let Some((adv_game, adv_actions)) = capture_advice_root(env, &config, seed, 23)? {
        let adv_iters = (iters / 10).clamp(20, 200);
        let adv_ns = bench(adv_iters, || {
            black_box(
                trainer
                    .select_action(black_box(&adv_game), black_box(&adv_actions), &mut rng)
                    .ok(),
            );
        });
        println!(
            "advice_select_x{:<3}     {adv_ns:10.1}  per_cand={:.1}  (T{})",
            adv_actions.len(),
            adv_ns / adv_actions.len() as f64,
            adv_game.turn()
        );
    }
    Ok(())
}

/// 捕获首个 `turn >= min_turn` 的教诲分配决策点（通过公开 `Trainer` 契约，不泄漏内部方法）
pub(crate) fn capture_advice_root(
    env: &Env,
    config: &MatsuriConfig,
    seed: u64,
    min_turn: i32,
) -> Result<Option<(MatsuriGame, Vec<Action>)>> {
    struct AdviceCapture {
        inner: MatsuriTrainer,
        min_turn: i32,
        slot: Mutex<Option<(MatsuriGame, Vec<Action>)>>,
    }
    impl Trainer<MatsuriGame> for AdviceCapture {
        fn select_action(
            &self,
            game: &MatsuriGame,
            actions: &[Action],
            rng: &mut StdRng,
        ) -> Result<usize> {
            if game.turn() >= self.min_turn
                && actions
                    .iter()
                    .any(|action| matches!(action, Action::AssignAdvice(_)))
                && let Ok(mut slot) = self.slot.lock()
                && slot.is_none()
            {
                *slot = Some((game.clone(), actions.to_vec()));
            }
            self.inner.select_action(game, actions, rng)
        }
        fn select_choice(
            &self,
            game: &MatsuriGame,
            choices: &[Vec<EventChoice>],
            rng: &mut StdRng,
        ) -> Result<usize> {
            self.inner.select_choice(game, choices, rng)
        }
        fn select_event_choice(
            &self,
            game: &MatsuriGame,
            event: &EventData,
            choices: &[Vec<EventChoice>],
            rng: &mut StdRng,
        ) -> Result<usize> {
            self.inner.select_event_choice(game, event, choices, rng)
        }
    }
    let capture = AdviceCapture {
        inner: MatsuriTrainer::new(config.clone()),
        min_turn,
        slot: Mutex::new(None),
    };
    let mut game = env.build(config)?;
    game.record_events = false;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&capture, &mut rng)?;
    while game.next() {
        game.run_stage(&capture, &mut rng)?;
        if capture.slot.lock().ok().is_some_and(|slot| slot.is_some()) {
            break;
        }
    }
    Ok(capture.slot.lock().ok().and_then(|mut slot| slot.take()))
}

/// 只累计决策耗时的包装训练员（原子累加，不逐条记录，热路径开销最小）
pub(crate) struct SumTrainer {
    pub(crate) inner: MatsuriTrainer,
    pub(crate) select_ns: AtomicU64,
    pub(crate) select_n: AtomicU64,
    pub(crate) event_ns: AtomicU64,
    pub(crate) event_n: AtomicU64,
}

impl SumTrainer {
    pub(crate) fn new(inner: MatsuriTrainer) -> Self {
        Self {
            inner,
            select_ns: AtomicU64::new(0),
            select_n: AtomicU64::new(0),
            event_ns: AtomicU64::new(0),
            event_n: AtomicU64::new(0),
        }
    }

    fn add(counter: &AtomicU64, n: &AtomicU64, started: Instant) {
        counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        n.fetch_add(1, Ordering::Relaxed);
    }
}

impl Trainer<MatsuriGame> for SumTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let started = Instant::now();
        let chosen = self.inner.select_action(game, actions, rng)?;
        Self::add(&self.select_ns, &self.select_n, started);
        Ok(chosen)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.inner.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let started = Instant::now();
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        Self::add(&self.event_ns, &self.event_n, started);
        Ok(chosen)
    }
}
