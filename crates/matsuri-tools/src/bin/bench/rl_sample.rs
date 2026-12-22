//! 离线 RL 自博弈轨迹采样子命令（`bench rl-sample`）
//!
//! 在普通非守门决策点对 `hand_base_score + residual` 执行温度 Softmax 随机探索，
//! 其余守门、教诲与事件决策沿用确定性手写基策；以 `std::thread::scope` 并行跑局，
//! 按 `game_idx` 升序写出紧凑小端二进制 `.rlsamp`（零外部 crate 依赖，供纯 NumPy 训练脚本加载）。

use super::*;

/// `.rlsamp` 二进制魔数（v1）
const RLSAMP_MAGIC: &[u8; 8] = b"MRLSAMP1";
/// `.rlsamp` 格式版本
const RLSAMP_VERSION: u32 = 1;

/// 单候选紧凑采样记录
struct SampleCand {
    group: u32,
    hand_base: f32,
    cand: [f32; matsuri_core::DISTILLED_CAND_DIM],
}

/// 单普通决策点采样记录
struct SampleDecision {
    chosen_local: u16,
    beh_logp: f32,
    state: [f32; matsuri_core::DISTILLED_STATE_DIM],
    cands: Vec<SampleCand>,
}

/// 单局采样结果
struct SampleGame {
    seed: u64,
    score: i32,
    pt: i32,
    turn: i32,
    career_failed: u32,
    decisions: Vec<SampleDecision>,
}

/// 低温 Softmax 探索训练员：非守门普通决策采样并记录轨迹，其余委托手写训练员
struct StochasticRolloutTrainer {
    hand: MatsuriTrainer,
    policy: Option<Arc<matsuri_core::DistilledPolicy>>,
    temp: f64,
    decisions: Mutex<Vec<SampleDecision>>,
}

impl StochasticRolloutTrainer {
    fn new(
        hand: MatsuriTrainer,
        policy: Option<Arc<matsuri_core::DistilledPolicy>>,
        temp: f64,
    ) -> Self {
        Self {
            hand,
            policy,
            temp,
            decisions: Mutex::new(Vec::new()),
        }
    }

    fn take_decisions(&self) -> Result<Vec<SampleDecision>> {
        let mut guard = self
            .decisions
            .lock()
            .map_err(|_| anyhow::anyhow!("rl-sample 决策缓冲锁异常"))?;
        Ok(std::mem::take(&mut *guard))
    }
}

/// 从 `StdRng` 生成 `[0.0, 1.0)` 均匀分布浮点数（不依赖额外 rand trait）
fn next_unit_f64(rng: &mut StdRng) -> f64 {
    ((rng.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

impl Trainer<MatsuriGame> for StochasticRolloutTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        if !self.hand.is_ordinary_decision(game, actions) {
            return self.hand.select_action(game, actions, rng);
        }

        let feats = self.hand.extract_v3_features(game, actions)?;
        let h_state = self
            .policy
            .as_deref()
            .map(|p| p.precompute_state(&feats.state));

        let mut action_indices = Vec::with_capacity(feats.len);
        let mut logits = Vec::with_capacity(feats.len);
        let mut cands = Vec::with_capacity(feats.len);

        for item in feats.as_slice() {
            if !item.hand_base_score.is_finite() {
                continue;
            }
            let residual = match (self.policy.as_deref(), h_state.as_ref()) {
                (Some(policy), Some(hs)) => {
                    policy.eval_candidate(hs, item.action_group, &item.cand)
                }
                _ => 0.0,
            };
            let logit = (item.hand_base_score + residual) / self.temp;
            if !logit.is_finite() {
                continue;
            }
            let group = u32::try_from(item.action_group).context("action_group 超出 u32 范围")?;
            action_indices.push(item.action_index);
            logits.push(logit);
            cands.push(SampleCand {
                group,
                hand_base: item.hand_base_score as f32,
                cand: item.cand,
            });
        }

        if logits.len() < 2 {
            return self.hand.select_action(game, actions, rng);
        }

        let max_logit = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mut exps = Vec::with_capacity(logits.len());
        let mut sum_exp = 0.0_f64;
        for &z in &logits {
            let e = (z - max_logit).exp();
            exps.push(e);
            sum_exp += e;
        }
        anyhow::ensure!(
            sum_exp.is_finite() && sum_exp > 0.0,
            "rl-sample softmax 归一化分母非法: {sum_exp}"
        );
        let log_z = max_logit + sum_exp.ln();

        let u = next_unit_f64(rng);
        let mut cdf = 0.0_f64;
        let mut chosen_local = logits.len() - 1;
        for (i, &e) in exps.iter().enumerate() {
            cdf += e / sum_exp;
            if u < cdf {
                chosen_local = i;
                break;
            }
        }

        let beh_logp = (logits[chosen_local] - log_z) as f32;
        let chosen_local_u16 = u16::try_from(chosen_local).context("chosen_local 超出 u16 范围")?;
        let chosen_action = action_indices[chosen_local];

        {
            let mut guard = self
                .decisions
                .lock()
                .map_err(|_| anyhow::anyhow!("rl-sample 决策缓冲锁异常"))?;
            guard.push(SampleDecision {
                chosen_local: chosen_local_u16,
                beh_logp,
                state: feats.state,
                cands,
            });
        }

        Ok(chosen_action)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.hand.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.hand.select_event_choice(game, event, choices, rng)
    }
}

/// 写出 `.rlsamp` v1 紧凑小端二进制文件
fn write_rlsamp(path: &Path, temp: f64, games: &[SampleGame]) -> Result<(u64, u64)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
    }
    let file = File::create(path)
        .with_context(|| format!("创建 .rlsamp 输出文件失败: {}", path.display()))?;
    let mut out = BufWriter::with_capacity(1 << 20, file);

    let n_games = games.len() as u64;
    let n_decs: u64 = games.iter().map(|g| g.decisions.len() as u64).sum();
    let n_rows: u64 = games
        .iter()
        .flat_map(|g| g.decisions.iter())
        .map(|d| d.cands.len() as u64)
        .sum();
    anyhow::ensure!(
        n_games <= u64::from(u32::MAX),
        "游戏局数超出 u32 索引上限: {n_games}"
    );
    anyhow::ensure!(
        n_rows <= u64::from(u32::MAX),
        "候选总行数超出 u32 索引上限: {n_rows}"
    );

    // Header (48 bytes)
    out.write_all(RLSAMP_MAGIC)?;
    out.write_all(&RLSAMP_VERSION.to_le_bytes())?;
    out.write_all(&(matsuri_core::DISTILLED_STATE_DIM as u32).to_le_bytes())?;
    out.write_all(&(matsuri_core::DISTILLED_CAND_DIM as u32).to_le_bytes())?;
    out.write_all(&(temp as f32).to_le_bytes())?;
    out.write_all(&n_games.to_le_bytes())?;
    out.write_all(&n_decs.to_le_bytes())?;
    out.write_all(&n_rows.to_le_bytes())?;

    // Game table (24 bytes / game)
    for g in games {
        out.write_all(&g.seed.to_le_bytes())?;
        out.write_all(&g.score.to_le_bytes())?;
        out.write_all(&g.pt.to_le_bytes())?;
        out.write_all(&g.turn.to_le_bytes())?;
        out.write_all(&g.career_failed.to_le_bytes())?;
    }

    // Decision table (64 bytes / decision)
    let mut row_cursor: u32 = 0;
    for (game_idx, g) in games.iter().enumerate() {
        let game_idx_u32 = u32::try_from(game_idx).context("game_idx 超出 u32 范围")?;
        for dec in &g.decisions {
            let n_cands_u16 = u16::try_from(dec.cands.len()).context("n_cands 超出 u16 范围")?;
            out.write_all(&game_idx_u32.to_le_bytes())?;
            out.write_all(&row_cursor.to_le_bytes())?;
            out.write_all(&n_cands_u16.to_le_bytes())?;
            out.write_all(&dec.chosen_local.to_le_bytes())?;
            out.write_all(&dec.beh_logp.to_le_bytes())?;
            for &v in &dec.state {
                out.write_all(&v.to_le_bytes())?;
            }
            row_cursor = row_cursor
                .checked_add(u32::from(n_cands_u16))
                .context("row_cursor 溢出")?;
        }
    }

    // Candidate table (60 bytes / candidate)
    for g in games {
        for dec in &g.decisions {
            for cand in &dec.cands {
                out.write_all(&cand.group.to_le_bytes())?;
                out.write_all(&cand.hand_base.to_le_bytes())?;
                for &v in &cand.cand {
                    out.write_all(&v.to_le_bytes())?;
                }
            }
        }
    }

    out.flush()?;
    Ok((n_decs, n_rows))
}

/// `bench rl-sample`：多线程并行采样 Softmax 探索轨迹并输出紧凑 `.rlsamp` 二进制
pub(crate) fn cmd_rl_sample(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 1024)?;
    anyhow::ensure!(games > 0, "--games 必须大于 0");
    let seed0 = parse_u64_opt(args, "--seed")?.unwrap_or(40_000_000);
    let temp = parse_f64_opt(args, "--temp")?.unwrap_or(200.0);
    anyhow::ensure!(
        temp.is_finite() && temp > 0.0,
        "--temp 必须为正有限数（当前 {temp}）"
    );
    let out_path = parse_arg(args, "--out").context("bench rl-sample 必须指定 --out <path>")?;
    let policy_path = parse_arg(args, "--policy");
    if args.iter().any(|arg| arg == "--policy") && policy_path.is_none() {
        bail!("--policy 需要权重文件路径");
    }
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    if policy_path.is_some() && no_distilled {
        bail!("--policy 与 --no-distilled 互斥");
    }
    let advice_head_path = parse_arg(args, "--advice-head");
    if args.iter().any(|arg| arg == "--advice-head") && advice_head_path.is_none() {
        bail!("--advice-head 需要教诲宏观头权重文件路径");
    }
    let no_advice_head = args.iter().any(|arg| arg == "--no-advice-head");
    if advice_head_path.is_some() && no_advice_head {
        bail!("--advice-head 与 --no-advice-head 互斥");
    }

    let default_threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4);
    let threads = parse_usize(args, "--threads", default_threads)?.clamp(1, games);

    let mut plain_cfg = env.config.clone();
    plain_cfg.distilled = None;
    plain_cfg.rollout_distilled = None;
    if no_advice_head {
        plain_cfg.advice_head = None;
        plain_cfg.rollout_advice_head = None;
    } else if let Some(ref path) = advice_head_path {
        plain_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            path,
        ))?));
        plain_cfg.rollout_advice_head = None;
    }

    let behavior_policy: Option<Arc<matsuri_core::DistilledPolicy>> = if no_distilled {
        None
    } else if let Some(path) = policy_path {
        Some(Arc::new(matsuri_core::DistilledPolicy::load_file(
            Path::new(&path),
        )?))
    } else {
        env.config.distilled.clone()
    };

    let mut template = build_game_with_aptitude(&env.engine, &plain_cfg, env.data.clone())?;
    template.record_events = false;

    let started = Instant::now();
    let chunk_size = games.div_ceil(threads);
    let mut chunk_results: Vec<Result<Vec<SampleGame>>> = Vec::with_capacity(threads);

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(threads);
        for worker_id in 0..threads {
            let start = worker_id * chunk_size;
            if start >= games {
                break;
            }
            let end = (start + chunk_size).min(games);
            let template_ref = &template;
            let cfg_ref = &plain_cfg;
            let policy_ref = &behavior_policy;
            handles.push(scope.spawn(move || -> Result<Vec<SampleGame>> {
                let mut local = Vec::with_capacity(end - start);
                for idx in start..end {
                    let run_seed = seed0 + idx as u64;
                    let trainer = StochasticRolloutTrainer::new(
                        MatsuriTrainer::new(cfg_ref.clone()),
                        policy_ref.clone(),
                        temp,
                    );
                    let mut game = template_ref.clone();
                    game.set_rule_master(run_seed);
                    let mut rng = StdRng::seed_from_u64(run_seed);
                    game.run_full_game(&trainer, &mut rng)?;
                    let score = game.calc_score()?;
                    let pt = game.uma().skill_pt;
                    let turn = game.turn();
                    let career_failed = u32::from(turn < matsuri_core::MAX_TURN);
                    let decisions = trainer.take_decisions()?;
                    local.push(SampleGame {
                        seed: run_seed,
                        score,
                        pt,
                        turn,
                        career_failed,
                        decisions,
                    });
                }
                Ok(local)
            }));
        }
        for handle in handles {
            let res = handle
                .join()
                .map_err(|_| anyhow::anyhow!("rl-sample 工作线程异常中止"))?;
            chunk_results.push(res);
        }
        Ok(())
    })?;

    let mut all_games = Vec::with_capacity(games);
    for chunk in chunk_results {
        all_games.extend(chunk?);
    }

    let (n_decs, n_rows) = write_rlsamp(Path::new(&out_path), temp, &all_games)?;

    let mut scores: Vec<i32> = all_games.iter().map(|g| g.score).collect();
    scores.sort_unstable();
    let score_mean = scores.iter().map(|&s| f64::from(s)).sum::<f64>() / games as f64;
    let p90 = scores[((games - 1) * 90) / 100];
    let p95 = scores[((games - 1) * 95) / 100];
    let early_end = all_games.iter().filter(|g| g.career_failed != 0).count();

    println!(
        "# rl-sample games={games} decisions={n_decs} rows={n_rows} temp={temp:.1} \
         score_mean={score_mean:.1} p90={p90} p95={p95} early_end={early_end} \
         elapsed_ms={:.1}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}
