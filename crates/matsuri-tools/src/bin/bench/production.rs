//! 生产训练员固定根与 trace 子命令（拆分自 `bench`）

use super::*;

/// rollout 内决策成本分布：bench trace --turn 32
pub(crate) fn cmd_trace(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let trainer = TimingTrainer::new(MatsuriTrainer::new(config.clone()));
    let mut rng = StdRng::seed_from_u64(seed);
    let mut sim = game.fork_for_rollout(seed);
    sim.apply_root_action(&actions[0], &mut rng)?;
    while sim.next() {
        sim.run_stage(&trainer, &mut rng)?;
    }
    sim.on_simulation_end(&trainer, &mut rng)?;
    let rows = trainer.rows();
    let total: u64 = rows.iter().map(|row| row.2).sum();
    println!(
        "# turn={turn} decision_points={} total_decision_ms={:.3}",
        rows.len(),
        total as f64 / 1e6
    );
    println!("turn,actions,us,advice");
    for (turn, count, ns, advice) in &rows {
        println!("{turn},{count},{:.1},{advice}", *ns as f64 / 1e3);
    }
    Ok(())
}

/// 打印固定根局面的状态摘要（T2 下陷排查用）
pub(crate) fn dump_root_state(game: &MatsuriGame) {
    let view = game.view();
    println!(
        "state turn={} stage={:?} vital={}/{} motivation={} advice_acquired={} slots={:?} fused={:?} kensan={:?}",
        view.turn.turn,
        view.turn.stage,
        view.uma.vital,
        view.uma.max_vital,
        view.uma.motivation,
        view.resources.advice_acquired,
        view.resources.advice_slots,
        view.resources.advice_fused,
        view.resources.kensan_act
    );
    for (train, members) in view.board.distribution.iter().enumerate() {
        let names: Vec<String> = members
            .iter()
            .map(|member| {
                let person = &view.board.persons[member.person];
                let name = person
                    .card_id
                    .map_or_else(|| format!("h{}", person.chara_id), |card| card.to_string());
                if member.shining {
                    format!("{name}*")
                } else {
                    name
                }
            })
            .collect();
        println!("  train{train} n={} [{}]", members.len(), names.join(" "));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RootSurface {
    Train,
    Advice,
    Event,
}

/// 保留现场传入的候选及事件队列游标，不通过在线还原路径重造根局面。
pub(crate) enum ProductionInput {
    Actions(Vec<Action>),
    Event(EventData, Vec<Vec<EventChoice>>),
}

pub(crate) struct ProductionRoot {
    game: MatsuriGame,
    surface: RootSurface,
    input: ProductionInput,
}

pub(crate) struct ProductionCapture {
    inner: MatsuriTrainer,
    turns: std::ops::RangeInclusive<i32>,
    surface: Option<RootSurface>,
    roots: Mutex<Vec<ProductionRoot>>,
}

impl ProductionCapture {
    fn capture(
        &self,
        game: &MatsuriGame,
        surface: RootSurface,
        input: impl FnOnce() -> ProductionInput,
    ) -> Result<()> {
        if self.turns.contains(&game.turn()) && self.surface.is_none_or(|s| s == surface) {
            self.roots
                .lock()
                .map_err(|_| anyhow::anyhow!("根局面捕获锁已中毒"))?
                .push(ProductionRoot {
                    game: game.clone(),
                    surface,
                    input: input(),
                });
        }
        Ok(())
    }
}

impl Trainer<MatsuriGame> for ProductionCapture {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let surface = if actions.iter().all(|a| matches!(a, Action::AssignAdvice(_))) {
            RootSurface::Advice
        } else {
            RootSurface::Train
        };
        self.capture(game, surface, || ProductionInput::Actions(actions.to_vec()))?;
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
        if choices.len() > 1 {
            self.capture(game, RootSurface::Event, || {
                ProductionInput::Event(event.clone(), choices.to_vec())
            })?;
        }
        self.inner.select_event_choice(game, event, choices, rng)
    }
}

/// FNV-1a 对每个槽位编码：1 字节有效标志，Some 再接 f64 位型的小端字节。
pub(crate) fn sample_digest(samples: &[Option<f64>]) -> (usize, u64) {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut empty = 0;
    let mut hash_byte = |byte: u8| {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    };
    for score in samples {
        hash_byte(u8::from(score.is_some()));
        if let Some(value) = score {
            for byte in value.to_bits().to_le_bytes() {
                hash_byte(byte);
            }
        } else {
            empty += 1;
        }
    }
    (empty, hash)
}

pub(crate) fn cmd_production_root(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let through = parse_i32(args, "--through-turn", turn)?;
    let repeat = parse_usize(args, "--repeat", 3)?;
    let seed = parse_u64_opt(args, "--seed")?.unwrap_or(61444);
    let search_seed = parse_u64_opt(args, "--search-seed")?.unwrap_or(61444);
    let dump_actions = args.iter().any(|arg| arg == "--dump-actions");
    let dump_state = args.iter().any(|arg| arg == "--dump-state");
    anyhow::ensure!(repeat > 0, "--repeat 必须大于 0");
    anyhow::ensure!(through >= turn, "--through-turn 必须大于等于 --turn");
    let surface = match parse_arg(args, "--surface").as_deref() {
        Some("train") => Some(RootSurface::Train),
        Some("advice") => Some(RootSurface::Advice),
        Some("event") => Some(RootSurface::Event),
        Some("all") => None,
        None if !args.iter().any(|a| a == "--surface") => Some(RootSurface::Train),
        _ => bail!("--surface 仅支持 train / advice / event / all"),
    };
    let mut config = env.config.clone();
    config.search.search_n = parse_usize(args, "--search-n", 512)?;
    if let Some(raw) = parse_arg(args, "--scheme") {
        config.search.scheme = match raw.as_str() {
            "ucb" => SearchSchemeKind::Ucb,
            "sh" => SearchSchemeKind::Sh,
            "race" => SearchSchemeKind::Race,
            _ => bail!("--scheme 仅支持 ucb / sh / race（当前 {raw}）"),
        };
        if config.search.scheme != SearchSchemeKind::Race {
            config.search.apex = config.search.apex.with_enabled(false);
        }
    } else if args.iter().any(|arg| arg == "--scheme") {
        bail!("--scheme 缺少值（应为 ucb / sh / race）");
    }
    let darc = args.iter().any(|arg| arg == "--darc");
    let no_darc = args.iter().any(|arg| arg == "--no-darc");
    anyhow::ensure!(!(darc && no_darc), "--darc 与 --no-darc 互斥");
    let darc_override = if darc {
        Some(true)
    } else if no_darc {
        Some(false)
    } else {
        None
    };
    // 值语义覆盖：写入由 DarcConfig 自己完成，调用方拿不到字段本身
    config.search.darc = config.search.darc.with_override(darc_override);
    if darc {
        config.search.apex = config.search.apex.with_enabled(false);
    }
    // 探针可选注入权威运气上下文：只改本次进程的决策侧观测，不写回配置
    let luck = parse_external_luck(args)?;
    anyhow::ensure!(
        config.search.search_n > 0,
        "生产根探针要求 --search-n 大于 0"
    );

    let capture = ProductionCapture {
        inner: MatsuriTrainer::new(config.clone()),
        turns: turn..=through,
        surface,
        roots: Mutex::new(Vec::new()),
    };
    let mut game = env.build(&config)?;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&capture, &mut rng)?;
    while game.next() && game.turn() <= through {
        game.run_stage(&capture, &mut rng)?;
    }
    let roots = capture
        .roots
        .into_inner()
        .map_err(|_| anyhow::anyhow!("根局面捕获锁已中毒"))?;
    anyhow::ensure!(
        !roots.is_empty(),
        "T{turn}..={through} 没有捕获到 {surface:?} 根决策"
    );
    println!(
        "# mode=production seed={seed} search_seed={search_seed} scheme={:?} darc={} search_n={} roots={} parallel={} threads={:?}",
        config.search.scheme,
        config.search.darc.is_enabled(),
        config.search.search_n,
        roots.len(),
        umasim::search::parallel_supported(),
        std::env::var("RAYON_NUM_THREADS").ok()
    );
    if config.search.scheme == SearchSchemeKind::Ucb && config.search.darc.is_enabled() {
        println!(
            "# 提示：--scheme ucb 与 D-ARC 同开会按均匀分配执行（use_ucb=false）；跑 UCB 对照请加 --no-darc"
        );
    }
    if let Some((z, sigma_rem)) = luck {
        println!(
            "# external_luck z={z:.4} sigma_rem={}",
            sigma_rem.map_or_else(|| "none".to_string(), |value| format!("{value:.4}"))
        );
    }
    for (id, root) in roots.iter().enumerate() {
        run_production_root(
            env,
            &config,
            root,
            id,
            search_seed,
            repeat,
            dump_actions,
            dump_state,
            luck,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_production_root(
    env: &Env,
    config: &MatsuriConfig,
    root: &ProductionRoot,
    id: usize,
    search_seed: u64,
    repeat: usize,
    dump_actions: bool,
    dump_state: bool,
    luck: Option<(f64, Option<f64>)>,
) -> Result<()> {
    let candidates = match &root.input {
        ProductionInput::Actions(actions) => actions.len(),
        ProductionInput::Event(_, choices) => choices.len(),
    };
    println!(
        "root={id} turn={} surface={:?} candidates={candidates}",
        root.game.turn(),
        root.surface
    );
    if let ProductionInput::Event(event, _) = &root.input {
        println!(
            "  event_id={} pending={} name={:?}",
            event.id,
            root.game.has_pending_event(),
            event.name
        );
    }
    if dump_state {
        dump_root_state(&root.game);
    }
    for round in 0..repeat {
        // 新实例不继承上一个根或重复轮的离线运气状态。
        let trainer = MatsuriSearchTrainer::new(config.clone(), env.engine.search.clone())?;
        // 注入的权威运气会被决策消费，每轮重新注入；不注入时与默认离线路径完全一致
        if let Some((z, sigma_rem)) = luck {
            trainer.set_external_luck(Some(ExternalLuck::Resolved {
                z_luck: Some(z),
                sigma_rem,
            }));
        }
        let mut rng = StdRng::seed_from_u64(search_seed);
        let started = Instant::now();
        let chosen = match &root.input {
            ProductionInput::Actions(actions) => {
                trainer.select_action(&root.game, actions, &mut rng)?
            }
            ProductionInput::Event(event, choices) => {
                trainer.select_event_choice(&root.game, event, choices, &mut rng)?
            }
        };
        let elapsed = started.elapsed();
        anyhow::ensure!(chosen < candidates, "生产训练员返回越界索引 {chosen}");
        let label = match &root.input {
            ProductionInput::Actions(actions) => actions[chosen].decision_label(),
            ProductionInput::Event(_, _) => format!("选项{}", chosen + 1),
        };
        let summary = trainer.last_search();
        println!(
            "round={round} chosen={chosen} label={label:?} searched={} next_rng={:016x}",
            summary.is_some(),
            rng.next_u64()
        );
        if let Some(health) = trainer.last_health() {
            println!(
                "  main_rollouts planned={} succeeded={} failed={}",
                health.planned, health.succeeded, health.failed
            );
        }
        if let Some(summary) = summary {
            anyhow::ensure!(chosen == summary.chosen, "生产选项与搜索摘要不符");
            println!(
                "  decision hand={} baseline={:?} baseline_stdev={:?} expected_score={:?} unbiased_official={:?} display_baseline={:?} darc={:?}",
                summary.hand_index,
                summary.baseline,
                summary.baseline_stdev,
                summary.expected_score,
                summary.chosen_unbiased_official_score,
                summary.display_baseline,
                summary.darc
            );
            let ordered = trainer.last_ordered();
            if let Some(ordered) = &ordered {
                println!(
                    "  ordered root_seed={} rows={}",
                    ordered.root_seed,
                    ordered.per_candidate.len()
                );
            }
            for (position, cand) in summary.candidates.iter().enumerate() {
                let label = if dump_actions {
                    format!(" label={:?}", cand.description)
                } else {
                    String::new()
                };
                println!(
                    "  cand {} n={} score={:?} stdev={:?} official={:?} official_stdev={:?} career_fail={:?} paired_se={:?} eliminated={}{label}",
                    cand.index,
                    cand.n,
                    cand.score,
                    cand.stdev,
                    cand.official_score,
                    cand.official_stdev,
                    cand.career_failed_rate,
                    cand.paired_se,
                    cand.eliminated
                );
                if let Some(samples) = ordered.as_ref().and_then(|o| o.per_candidate.get(position))
                {
                    let (empty, hash) = sample_digest(samples);
                    println!(
                        "  samples {} slots={} empty={empty} hash={hash:016x}",
                        cand.index,
                        samples.len()
                    );
                }
            }
        }
        println!(
            "cost root={id} round={round} elapsed_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
    }
    Ok(())
}

/// 固定根搜索：默认保留底层 FlatSearch 对照。
pub(crate) fn cmd_root(env: &Env, args: &[String]) -> Result<()> {
    if args.iter().any(|arg| arg == "--production") {
        return cmd_production_root(env, args);
    }
    let turn = parse_i32(args, "--turn", 32)?;
    let search_n = parse_usize(args, "--search-n", 512)?;
    let repeat = parse_usize(args, "--repeat", 3)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let search_seed = parse_usize(args, "--search-seed", 61444)? as u64;
    let dump_actions = args.iter().any(|arg| arg == "--dump-actions");
    let dump_state = args.iter().any(|arg| arg == "--dump-state");
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    // 与 MatsuriSearchTrainer::new 同口径：内核参数取引擎配置，搜索 PT 偏好默认 1.0（仅显式覆写生效）
    let mut search_config = env.engine.search.clone().with_search_n(search_n);
    search_config.pt_favor_rate = config.search.pt_favor_rate.unwrap_or(1.0);
    println!(
        "# seed={seed} turn={turn} candidates={} search_n={search_n} ucb={} parallel={} threads={:?}",
        actions.len(),
        search_config.use_ucb,
        umasim::search::parallel_supported(),
        std::env::var("RAYON_NUM_THREADS").ok()
    );

    if dump_state {
        dump_root_state(&game);
    }

    let mut best = Vec::new();
    let mut times = Vec::new();
    for round in 0..repeat {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let search = FlatSearch::<MatsuriGame>::new(search_config.clone())
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true)
            .with_probe(sink.clone());
        let mut rng = StdRng::seed_from_u64(search_seed);
        let started = Instant::now();
        let out = search.search::<NoTerminal, _>(&game, &actions, &mut rng, |_| NoTerminal)?;
        let elapsed = started.elapsed();
        let probes = sink.lock().map(|v| v.clone()).unwrap_or_default();
        let probe = probes.first().context("探针未记录")?;
        let total = probe.total_planned();
        let failed = probe.total_failed();
        println!(
            "round={round} elapsed_ms={:.3} best={} planned={total} failed={failed} mean={:.1} ns_per_rollout={:.0}",
            elapsed.as_secs_f64() * 1000.0,
            out.best_action_idx,
            out.action_results[out.best_action_idx].weighted_mean(out.radical_factor),
            elapsed.as_nanos() as f64 / total.max(1) as f64
        );
        for (i, result) in out.action_results.iter().enumerate() {
            let label = if dump_actions {
                actions.get(i).map_or_else(String::new, |action| {
                    format!(" label={}", action.decision_label())
                })
            } else {
                String::new()
            };
            println!(
                "  cand {i} n={} mean={:.1} wmean={:.1}{label}",
                result.count(),
                result.mean(),
                result.weighted_mean(out.radical_factor)
            );
        }
        best.push(out.best_action_idx);
        times.push(elapsed.as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "# median_ms={:.3} best_indices={best:?}",
        times[times.len() / 2]
    );

    // 单次 rollout 拆分：根克隆 / 完整一次 rollout
    let rollout_seed = search_seed;
    let fork_ns = bench(200, || {
        black_box(black_box(&game).fork_for_rollout(rollout_seed));
    });
    println!("fork_for_rollout       {fork_ns:10.1}");
    let pt = config.search.pt_favor_rate.unwrap_or(1.0);
    let search = FlatSearch::<MatsuriGame>::new(search_config)
        .with_rollout_trainer(MatsuriTrainer::new(config));
    let rollout_ns = bench(50, || {
        black_box(
            search
                .simulate_common(black_box(&game), black_box(&actions[0]), rollout_seed)
                .ok(),
        );
    });
    println!("simulate_common(seq)   {rollout_ns:10.1}  (单次 rollout，含 fork)");
    let noop_ns = bench(50, || {
        black_box(
            rollout_with(
                black_box(&game),
                black_box(&actions[0]),
                rollout_seed,
                &NoOpTrainer,
                pt,
            )
            .ok(),
        );
    });
    println!("rollout_noop(seq)      {noop_ns:10.1}  (机制成本；差值 = 训练员决策)");
    Ok(())
}
