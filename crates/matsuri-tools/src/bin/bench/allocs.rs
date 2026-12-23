//! 分配 / 阶段 / 门禁子命令（拆分自 `bench`）

use super::*;

/// 平铺并行（std::thread）rollout：bench flat --turn 32 --rollouts 2048 --threads 24
///
/// 与 `root` 的引擎嵌套 rayon 路径对照：同样从固定根跑 total 次 rollout，只把并行
/// 组织换成「一层线程池 × 每线程串行 rollout」，用来判断瓶颈是搜索调度还是工作负载本身。
pub(crate) fn cmd_flat(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let total = parse_usize(args, "--rollouts", 2048)?;
    let threads = parse_usize(args, "--threads", 8)?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let game = Arc::new(game);
    let actions = Arc::new(actions);
    let pt = config.search.pt_favor_rate.unwrap_or(1.0);
    let trainer = Arc::new(MatsuriTrainer::new(config));
    let per = total.div_ceil(threads);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for thread in 0..threads {
        let game = game.clone();
        let actions = actions.clone();
        let trainer = trainer.clone();
        handles.push(std::thread::spawn(move || -> f64 {
            let mut sum = 0.0;
            for k in 0..per {
                let index = (thread * per + k) % actions.len().max(1);
                let rollout_seed = seed.wrapping_add((thread * per + k) as u64);
                if let Ok(score) = rollout_with(&game, &actions[index], rollout_seed, &*trainer, pt)
                {
                    sum += score;
                }
            }
            sum
        }));
    }
    let mut sum = 0.0;
    for handle in handles {
        sum += handle
            .join()
            .map_err(|_| anyhow::anyhow!("rollout 线程 panic"))?;
    }
    let elapsed = started.elapsed();
    println!(
        "# turn={turn} threads={threads} rollouts={} elapsed_ms={:.1} ns_per_rollout={:.0} checksum={sum:.1}",
        per * threads,
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_nanos() as f64 / (per * threads) as f64
    );
    Ok(())
}

/// 统计训练员内部分配的包装训练员（`bench allocs` 用）
pub(crate) struct AllocCountTrainer {
    inner: MatsuriTrainer,
    action: AtomicU64,
    action_n: AtomicU64,
    event: AtomicU64,
    event_n: AtomicU64,
}

impl Trainer<MatsuriGame> for AllocCountTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        let chosen = self.inner.select_action(game, actions, rng)?;
        self.action.fetch_add(
            ALLOC_COUNT.load(Ordering::Relaxed) - before,
            Ordering::Relaxed,
        );
        self.action_n.fetch_add(1, Ordering::Relaxed);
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
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        self.event.fetch_add(
            ALLOC_COUNT.load(Ordering::Relaxed) - before,
            Ordering::Relaxed,
        );
        self.event_n.fetch_add(1, Ordering::Relaxed);
        Ok(chosen)
    }
}

/// 单次 rollout 的分段成本：耗时 / 分配次数 / 申请字节
#[derive(Clone, Copy, Default)]
pub(crate) struct StageCost {
    us: f64,
    allocs: u64,
    bytes: u64,
}

impl StageCost {
    fn since(before: (u64, u64), started: Instant) -> Self {
        Self {
            us: started.elapsed().as_secs_f64() * 1e6,
            allocs: ALLOC_COUNT.load(Ordering::Relaxed) - before.0,
            bytes: ALLOC_BYTES.load(Ordering::Relaxed) - before.1,
        }
    }
}

/// 分配计数快照（配合 StageCost 取差）
pub(crate) fn alloc_marks() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

/// 单次 rollout 的分配计数：bench allocs --turn 32
pub(crate) fn cmd_allocs(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let action_index = parse_usize(args, "--action", 0)?;
    let max_per_stage = parse_f64_opt(args, "--max-per-stage")?;
    let max_trainer_allocs = parse_u64_opt(args, "--max-trainer-allocs")?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let action = actions.get(action_index).context("动作下标越界")?;
    let trainer = AllocCountTrainer {
        inner: MatsuriTrainer::new(config),
        action: AtomicU64::new(0),
        action_n: AtomicU64::new(0),
        event: AtomicU64::new(0),
        event_n: AtomicU64::new(0),
    };
    let mut rng = StdRng::seed_from_u64(seed);
    // 全程开窗：状态 fork 与根动作也属于单次 rollout 的真实成本，分段单独回报
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    COUNT_ALLOCS.store(true, Ordering::Relaxed);

    let fork_from = alloc_marks();
    let fork_started = Instant::now();
    let mut sim = game.fork_for_rollout(seed);
    let fork = StageCost::since(fork_from, fork_started);

    let root_from = alloc_marks();
    let root_started = Instant::now();
    sim.apply_root_action(action, &mut rng)?;
    let root = StageCost::since(root_from, root_started);

    // 与引擎 simulate_common_extract 同序：根动作后补完阶段（Train 根为空实现）
    let finish_from = alloc_marks();
    let finish_started = Instant::now();
    sim.finish_root_stage(action, &trainer.inner, &mut rng)?;
    let finish = StageCost::since(finish_from, finish_started);

    let sim_from = alloc_marks();
    let started = Instant::now();
    let mut turns = 0usize;
    let mut stage_allocs = [0u64; 5];
    let mut stage_counts = [0u64; 5];
    while sim.next() {
        let index = usize::try_from(sim.stage().get()).unwrap_or(4).min(4);
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        sim.run_stage(&trainer, &mut rng)?;
        stage_allocs[index] += ALLOC_COUNT.load(Ordering::Relaxed) - before;
        stage_counts[index] += 1;
        turns += 1;
    }
    let end_before = ALLOC_COUNT.load(Ordering::Relaxed);
    sim.on_simulation_end(&trainer, &mut rng)?;
    let end_allocs = ALLOC_COUNT.load(Ordering::Relaxed) - end_before;
    let sim_cost = StageCost::since(sim_from, started);
    COUNT_ALLOCS.store(false, Ordering::Relaxed);
    println!(
        "# per_stage_allocs Begin={} Train={} End={} Distribute={} AfterTrain={} on_end={}",
        stage_allocs[0],
        stage_allocs[1],
        stage_allocs[2],
        stage_allocs[3],
        stage_allocs[4],
        end_allocs
    );
    println!(
        "# per_stage_calls Begin={} Train={} End={} Distribute={} AfterTrain={}",
        stage_counts[0], stage_counts[1], stage_counts[2], stage_counts[3], stage_counts[4]
    );
    let counts = sim_cost.allocs;
    let bytes = sim_cost.bytes;
    let per_stage = counts as f64 / turns.max(1) as f64;
    println!(
        "# split fork_us={:.1} fork_allocs={} fork_bytes={} root_us={:.1} root_allocs={} root_bytes={} finish_us={:.1} finish_allocs={} finish_bytes={} sim_us={:.1} sim_allocs={} sim_bytes={}",
        fork.us,
        fork.allocs,
        fork.bytes,
        root.us,
        root.allocs,
        root.bytes,
        finish.us,
        finish.allocs,
        finish.bytes,
        sim_cost.us,
        sim_cost.allocs,
        sim_cost.bytes
    );
    println!(
        "# turn={turn} stages={turns} elapsed_us={:.1} allocs={counts} bytes={bytes} per_stage_allocs={per_stage:.1}",
        sim_cost.us
    );
    println!(
        "# avg_alloc_bytes={:.1} total_kib={:.1}",
        bytes as f64 / counts.max(1) as f64,
        bytes as f64 / 1024.0
    );
    let trainer_action = trainer.action.load(Ordering::Relaxed);
    let trainer_event = trainer.event.load(Ordering::Relaxed);
    println!(
        "# trainer_allocs action={trainer_action} n={} event={trainer_event} n={}",
        trainer.action_n.load(Ordering::Relaxed),
        trainer.event_n.load(Ordering::Relaxed)
    );
    if let Some(limit) = max_per_stage {
        anyhow::ensure!(
            per_stage <= limit,
            "allocs 门禁失败: per_stage_allocs={per_stage:.2} > 上限 {limit:.2}"
        );
    }
    if let Some(limit) = max_trainer_allocs {
        let total_trainer = trainer_action + trainer_event;
        anyhow::ensure!(
            total_trainer <= limit,
            "allocs 门禁失败: trainer_allocs={total_trainer} > 上限 {limit}"
        );
    }
    Ok(())
}

/// 高收益快门禁：`bench gate [--games 64] [--seed 30000000] [--search-n 128]`
///
/// 校验 3 项确定性/单调性不变量（任一失败非零退出）：
/// 1. 蒸馏正向收益：CRN 配对断言 `distilled > plain`（95% CI 下界 > 0）；
/// 2. 切状态单调性：CRN 配对断言 `qiezhe > xiaoqie > none`（95% CI 下界 > 0）；
/// 3. 生产搜索确定性：默认 `Race + APEX` 固定根同种子两跑零 rollout 失败且逐位一致。
pub(crate) fn cmd_gate(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 64)?;
    let seed0 = parse_usize(args, "--seed", 30_000_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 128)?;
    anyhow::ensure!(games >= 16, "--games 至少 16（当前 {games}）");
    anyhow::ensure!(search_n > 0, "--search-n 必须大于 0");

    let run_hand = |cfg: &MatsuriConfig, n: usize| -> Result<Vec<f64>> {
        let tpl = env.build(cfg)?;
        let trainer = MatsuriTrainer::new(cfg.clone());
        (0..n)
            .map(|i| {
                play_from_template(&tpl, seed0 + i as u64, &trainer).map(|out| f64::from(out.score))
            })
            .collect()
    };

    // 1. 蒸馏正向收益（CRN 配对）
    let cfg_distilled = env.config.clone();
    anyhow::ensure!(
        cfg_distilled.distilled.is_some(),
        "当前配置未载入蒸馏权重，无法验证蒸馏正向收益"
    );
    let mut cfg_plain = cfg_distilled.clone();
    cfg_plain.distilled = None;
    let plain_scores = run_hand(&cfg_plain, games)?;
    let distilled_scores = run_hand(&cfg_distilled, games)?;
    let lift = umaai_core::stats::paired(&plain_scores, &distilled_scores)?;
    println!(
        "[gate] distilled_lift: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        lift.n, lift.mean, lift.ci95, lift.t, lift.wins, lift.losses, lift.ties
    );
    anyhow::ensure!(
        lift.mean - lift.ci95 > 0.0,
        "蒸馏正向收益门禁失败: delta={:+.1} ci95=±{:.1}",
        lift.mean,
        lift.ci95
    );

    // 2. 切状态单调性：none < xiaoqie < qiezhe（CRN 配对）
    let qie_games = (games / 2).max(16);
    let mut cfg_none = env.config.clone();
    cfg_none.pre.qie = Qie::None;
    let mut cfg_xiao = env.config.clone();
    cfg_xiao.pre.qie = Qie::Xiaoqie;
    let mut cfg_qie = env.config.clone();
    cfg_qie.pre.qie = Qie::Qiezhe;
    let s_none = run_hand(&cfg_none, qie_games)?;
    let s_xiao = run_hand(&cfg_xiao, qie_games)?;
    let s_qie = run_hand(&cfg_qie, qie_games)?;
    let d_xn = umaai_core::stats::paired(&s_none, &s_xiao)?;
    let d_qx = umaai_core::stats::paired(&s_xiao, &s_qie)?;
    println!(
        "[gate] qie_xiao_vs_none: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        d_xn.n, d_xn.mean, d_xn.ci95, d_xn.t, d_xn.wins, d_xn.losses, d_xn.ties
    );
    println!(
        "[gate] qie_qiezhe_vs_xiao: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        d_qx.n, d_qx.mean, d_qx.ci95, d_qx.t, d_qx.wins, d_qx.losses, d_qx.ties
    );
    anyhow::ensure!(
        d_xn.mean - d_xn.ci95 > 0.0,
        "小切单调性门禁失败: xiaoqie-none={:+.1} ±{:.1}",
        d_xn.mean,
        d_xn.ci95
    );
    anyhow::ensure!(
        d_qx.mean - d_qx.ci95 > 0.0,
        "切者单调性门禁失败: qiezhe-xiaoqie={:+.1} ±{:.1}",
        d_qx.mean,
        d_qx.ci95
    );

    // 3. 生产搜索 Race + APEX 固定根确定性与零 rollout 失败
    let mut search_cfg = env.config.clone();
    search_cfg.search.scheme = SearchSchemeKind::Race;
    search_cfg.search.darc = matsuri_core::DarcConfig::OFF;
    search_cfg.search.sau = search_cfg.search.sau.with_enabled(false);
    search_cfg.search.apex = search_cfg.search.apex.with_enabled(true);
    search_cfg.search.search_n = search_n;
    let (root_game, actions) = capture_root(env, &search_cfg, seed0, 32)?;
    let eng_search = env.engine.search.clone().with_search_n(search_n);
    let t1 = MatsuriSearchTrainer::new(search_cfg.clone(), eng_search.clone())?;
    let t2 = MatsuriSearchTrainer::new(search_cfg, eng_search)?;
    let mut rng1 = StdRng::seed_from_u64(seed0);
    let mut rng2 = StdRng::seed_from_u64(seed0);
    let c1 = t1.select_action(&root_game, &actions, &mut rng1)?;
    let c2 = t2.select_action(&root_game, &actions, &mut rng2)?;
    let h1 = t1.last_health().context("缺少首次搜索健康统计")?;
    let h2 = t2.last_health().context("缺少复跑搜索健康统计")?;
    println!(
        "[gate] race_apex_determinism: turn=32 search_n={search_n} chosen={c1} planned={} failed={}",
        h1.planned, h1.failed
    );
    anyhow::ensure!(
        h1.failed == 0 && h2.failed == 0,
        "Race+APEX 搜索出现 rollout 失败: run1={} run2={}",
        h1.failed,
        h2.failed
    );
    anyhow::ensure!(c1 == c2, "Race+APEX 同种子决策不一致: {c1} != {c2}");
    anyhow::ensure!(
        t1.last_search() == t2.last_search(),
        "Race+APEX 同种子搜索摘要不一致"
    );
    println!("# gate: ALL PASS");
    Ok(())
}

/// rollout 内按阶段拆分：bench stages --turn 32
pub(crate) fn cmd_stages(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let action_index = parse_usize(args, "--action", 0)?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let action = actions.get(action_index).context("动作下标越界")?;
    let trainer = SumTrainer::new(MatsuriTrainer::new(config.clone()));

    let mut rng = StdRng::seed_from_u64(seed);
    let fork_started = Instant::now();
    let mut sim = game.fork_for_rollout(seed);
    let fork_ns = fork_started.elapsed().as_nanos() as u64;
    let root_started = Instant::now();
    sim.apply_root_action(action, &mut rng)?;
    let root_ns = root_started.elapsed().as_nanos() as u64;
    // 与引擎 simulate_common_extract 同序：根动作后补完阶段（Train 根为空实现）
    let finish_started = Instant::now();
    sim.finish_root_stage(action, &trainer.inner, &mut rng)?;
    let finish_ns = finish_started.elapsed().as_nanos() as u64;

    let mut sums = [0u64; 5];
    let mut counts = [0u64; 5];
    let mut wait_ns = 0u64;
    let mut wait_n = 0u64;
    while {
        let started = Instant::now();
        let more = sim.next();
        wait_ns += started.elapsed().as_nanos() as u64;
        if more {
            wait_n += 1;
        }
        more
    } {
        let id = sim.stage().get();
        let index = usize::try_from(id).unwrap_or(4).min(4);
        let started = Instant::now();
        sim.run_stage(&trainer, &mut rng)?;
        let elapsed = started.elapsed().as_nanos() as u64;
        sums[index] += elapsed;
        counts[index] += 1;
    }
    let end_started = Instant::now();
    sim.on_simulation_end(&trainer, &mut rng)?;
    let end_ns = end_started.elapsed().as_nanos() as u64;

    let total: u64 = sums.iter().sum::<u64>() + fork_ns + root_ns + finish_ns + end_ns;
    let select_ns = trainer.select_ns.load(Ordering::Relaxed);
    let select_n = trainer.select_n.load(Ordering::Relaxed);
    let event_ns = trainer.event_ns.load(Ordering::Relaxed);
    let event_n = trainer.event_n.load(Ordering::Relaxed);
    println!(
        "# turn={turn} seed={seed} action={action} stage_calls={} total_us={:.1}",
        counts.iter().sum::<u64>(),
        total as f64 / 1e3
    );
    println!("stage,Begin,Train,End,Distribute,AfterTrain,next,root,finish,fork,on_end,total");
    let row = |values: &[f64]| {
        values
            .iter()
            .map(|v| format!("{v:.1}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let us = |ns: u64| ns as f64 / 1e3;
    println!(
        "us,{}",
        row(&[
            us(sums[0]),
            us(sums[1]),
            us(sums[2]),
            us(sums[3]),
            us(sums[4]),
            us(wait_ns),
            us(root_ns),
            us(finish_ns),
            us(fork_ns),
            us(end_ns),
            us(total),
        ])
    );
    println!(
        "share%,{}",
        row(&[
            shares(sums[0], total),
            shares(sums[1], total),
            shares(sums[2], total),
            shares(sums[3], total),
            shares(sums[4], total),
            shares(wait_ns, total),
            shares(root_ns, total),
            shares(finish_ns, total),
            shares(fork_ns, total),
            shares(end_ns, total),
            100.0,
        ])
    );
    println!(
        "calls,{},{},{},{},{},{},{},{},{},{},{}",
        counts[0], counts[1], counts[2], counts[3], counts[4], wait_n, 1, 1, 1, 1, 1
    );
    println!(
        "# trainer.action_us={:.1} n={select_n} trainer.event_us={:.1} n={event_n}",
        select_ns as f64 / 1e3,
        event_ns as f64 / 1e3
    );
    Ok(())
}

/// 百分比（分母 0 时返回 0）
pub(crate) fn shares(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

/// 阶段内单点 ns/op：bench parts --turn 32 --iters 2000
pub(crate) fn cmd_parts(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let iters = parse_usize(args, "--iters", 2000)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    println!("# turn={turn} actions={} iters={iters}", actions.len());

    let mut rng = StdRng::seed_from_u64(seed);
    let events_ns = bench(iters, || {
        black_box(black_box(&game).generate_events(&mut rng));
    });
    println!("generate_events        {events_ns:10.1}");

    let mut mutable = game.clone();
    let distribute_ns = bench(iters, || {
        black_box(black_box(&mut mutable).distribute_all(&mut rng).ok());
    });
    println!("distribute_all         {distribute_ns:10.1}");
    let hint_ns = bench(iters, || {
        black_box(black_box(&mut mutable).distribute_hint(&mut rng).ok());
    });
    println!("distribute_hint        {hint_ns:10.1}");
    let list_ns = bench(iters.max(200), || {
        black_box(black_box(&game).list_actions().ok());
    });
    println!("list_actions           {list_ns:10.1}");
    let dist_clone_ns = bench(iters, || {
        let mut copy = black_box(&game).clone();
        black_box(black_box(&mut copy).distribute_all(&mut rng).ok());
    });
    println!(
        "distribute+clone       {dist_clone_ns:10.1}  (clone 参考 {} )",
        bench(iters, || {
            black_box(black_box(&game).clone());
        })
    );
    Ok(())
}
