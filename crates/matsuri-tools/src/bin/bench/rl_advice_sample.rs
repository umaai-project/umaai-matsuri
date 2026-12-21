//! 教诲宏观头离线 RL 自博弈轨迹采样子命令（`bench rl-advice-sample`）
//!
//! 在 6 个教诲分配窗口对合法排列（W0–W3 共 120 项，W4–W5 在 801 锁定下为 24 项）按
//! `AdviceHead` 槽位矩阵求和后执行温度 Softmax 随机探索；其余普通动作、守门、融合与事件决策
//! 均沿用确定性 `MatsuriTrainer`（支持经 `--distilled-policy` 叠加冲顶普通动作头）。
//! 以 `std::thread::scope` 并行跑局，按 `game_idx` 升序写出紧凑小端二进制 `.rladv` v1。

use super::*;

/// `.rladv` 二进制魔数（v1）
const RLADV_MAGIC: &[u8; 8] = b"MRLADV01";
/// `.rladv` 格式版本
const RLADV_VERSION: u32 = 1;
/// 教诲槽位与演目固定维度
const RLADV_SLOTS: usize = 5;

/// 单教诲窗口采样记录
struct SampleAdviceWindow {
    turn: i32,
    chosen_local: u16,
    beh_logp: f32,
    feats: [[[f32; matsuri_core::ADVICE_FEAT_DIM]; RLADV_SLOTS]; RLADV_SLOTS],
    perms: Vec<[u8; RLADV_SLOTS]>,
}

/// 单局教诲采样结果
struct SampleAdviceGame {
    seed: u64,
    score: i32,
    pt: i32,
    turn: i32,
    career_failed: u32,
    windows: Vec<SampleAdviceWindow>,
}

/// 教诲低温 Softmax 探索训练员：教诲分配窗口随机采样并记录轨迹，其余委托确定性手写训练员
struct StochasticAdviceTrainer {
    hand: MatsuriTrainer,
    head: Arc<matsuri_core::AdviceHead>,
    temp: f64,
    windows: Mutex<Vec<SampleAdviceWindow>>,
}

impl StochasticAdviceTrainer {
    fn new(hand: MatsuriTrainer, head: Arc<matsuri_core::AdviceHead>, temp: f64) -> Self {
        Self {
            hand,
            head,
            temp,
            windows: Mutex::new(Vec::with_capacity(6)),
        }
    }

    fn take_windows(&self) -> Result<Vec<SampleAdviceWindow>> {
        let mut guard = self
            .windows
            .lock()
            .map_err(|_| anyhow::anyhow!("rl-advice-sample 窗口缓冲锁异常"))?;
        Ok(std::mem::take(&mut *guard))
    }

    /// 用 `AdviceHead::eval_slot` 计算 5×5 槽位打分矩阵（与写入 `.rladv` 的特征同源）
    fn eval_slot_matrix(
        head: &matsuri_core::AdviceHead,
        feats: &[[[f32; matsuri_core::ADVICE_FEAT_DIM]; RLADV_SLOTS]; RLADV_SLOTS],
    ) -> [[f64; RLADV_SLOTS]; RLADV_SLOTS] {
        let mut mat = [[0.0_f64; RLADV_SLOTS]; RLADV_SLOTS];
        for (act, (feat_row, out_row)) in feats.iter().zip(mat.iter_mut()).enumerate() {
            let _ = act;
            for (feat, cell) in feat_row.iter().zip(out_row.iter_mut()) {
                *cell = head.eval_slot(feat);
            }
        }
        mat
    }
}

/// 从 `StdRng` 生成 `[0.0, 1.0)` 均匀分布浮点数（不依赖额外 rand trait）
fn next_unit_f64(rng: &mut StdRng) -> f64 {
    ((rng.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

impl Trainer<MatsuriGame> for StochasticAdviceTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice_assign = actions.len() >= 2
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_)));
        if !is_advice_assign {
            return self.hand.select_action(game, actions, rng);
        }

        let feats = self.hand.extract_advice_slot_features(game)?;
        let slot_scores = Self::eval_slot_matrix(&self.head, &feats);

        let mut perms = Vec::with_capacity(actions.len());
        let mut logits = Vec::with_capacity(actions.len());
        for action in actions {
            let Action::AssignAdvice(assign) = action else {
                bail!("教诲分配窗口混入非 AssignAdvice 动作");
            };
            let mut sum = 0.0_f64;
            for (act, &slot) in assign.0.iter().enumerate() {
                let s = usize::from(slot);
                anyhow::ensure!(s < RLADV_SLOTS, "教诲槽位下标越界: {s}");
                sum += slot_scores[act][s];
            }
            let logit = sum / self.temp;
            anyhow::ensure!(logit.is_finite(), "教诲窗口 logit 非有限值: {logit}");
            perms.push(assign.0);
            logits.push(logit);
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
            "rl-advice-sample softmax 归一化分母非法: {sum_exp}"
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

        {
            let mut guard = self
                .windows
                .lock()
                .map_err(|_| anyhow::anyhow!("rl-advice-sample 窗口缓冲锁异常"))?;
            guard.push(SampleAdviceWindow {
                turn: game.turn(),
                chosen_local: chosen_local_u16,
                beh_logp,
                feats,
                perms,
            });
        }

        Ok(chosen_local)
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

/// 写出 `.rladv` v1 紧凑小端二进制文件
fn write_rladv(path: &Path, temp: f64, games: &[SampleAdviceGame]) -> Result<(u64, u64)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
    }
    let file = File::create(path)
        .with_context(|| format!("创建 .rladv 输出文件失败: {}", path.display()))?;
    let mut out = BufWriter::with_capacity(1 << 20, file);

    let n_games = games.len() as u64;
    let n_windows: u64 = games.iter().map(|g| g.windows.len() as u64).sum();
    let n_perms: u64 = games
        .iter()
        .flat_map(|g| g.windows.iter())
        .map(|w| w.perms.len() as u64)
        .sum();
    anyhow::ensure!(
        n_games <= u64::from(u32::MAX),
        "游戏局数超出 u32 索引上限: {n_games}"
    );
    anyhow::ensure!(
        n_perms <= u64::from(u32::MAX),
        "排列总行数超出 u32 索引上限: {n_perms}"
    );

    // Header (48 bytes): <8sIIIfQQQ
    out.write_all(RLADV_MAGIC)?;
    out.write_all(&RLADV_VERSION.to_le_bytes())?;
    out.write_all(&(matsuri_core::ADVICE_FEAT_DIM as u32).to_le_bytes())?;
    out.write_all(&(RLADV_SLOTS as u32).to_le_bytes())?;
    out.write_all(&(temp as f32).to_le_bytes())?;
    out.write_all(&n_games.to_le_bytes())?;
    out.write_all(&n_windows.to_le_bytes())?;
    out.write_all(&n_perms.to_le_bytes())?;

    // Game table (24 bytes / game)
    for g in games {
        out.write_all(&g.seed.to_le_bytes())?;
        out.write_all(&g.score.to_le_bytes())?;
        out.write_all(&g.pt.to_le_bytes())?;
        out.write_all(&g.turn.to_le_bytes())?;
        out.write_all(&g.career_failed.to_le_bytes())?;
    }

    // Window table (3,020 bytes / window)
    let mut perm_cursor: u32 = 0;
    for (game_idx, g) in games.iter().enumerate() {
        let game_idx_u32 = u32::try_from(game_idx).context("game_idx 超出 u32 范围")?;
        for win in &g.windows {
            let n_perms_u16 = u16::try_from(win.perms.len()).context("n_perms 超出 u16 范围")?;
            out.write_all(&game_idx_u32.to_le_bytes())?;
            out.write_all(&perm_cursor.to_le_bytes())?;
            out.write_all(&n_perms_u16.to_le_bytes())?;
            out.write_all(&win.chosen_local.to_le_bytes())?;
            out.write_all(&win.turn.to_le_bytes())?;
            out.write_all(&win.beh_logp.to_le_bytes())?;
            for act_row in &win.feats {
                for slot_feat in act_row {
                    for &v in slot_feat {
                        out.write_all(&v.to_le_bytes())?;
                    }
                }
            }
            perm_cursor = perm_cursor
                .checked_add(u32::from(n_perms_u16))
                .context("perm_cursor 溢出")?;
        }
    }

    // Perm table (5 bytes / perm)
    for g in games {
        for win in &g.windows {
            for perm in &win.perms {
                out.write_all(perm)?;
            }
        }
    }

    out.flush()?;
    Ok((n_windows, n_perms))
}

/// `bench rl-advice-sample`：多线程并行采样教诲 Softmax 探索轨迹并输出紧凑 `.rladv` 二进制
pub(crate) fn cmd_rl_advice_sample(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 2048)?;
    anyhow::ensure!(games > 0, "--games 必须大于 0");
    let seed0 = parse_u64_opt(args, "--seed")?.unwrap_or(40_200_000);
    let temp = parse_f64_opt(args, "--temp")?.unwrap_or(150.0);
    anyhow::ensure!(
        temp.is_finite() && temp > 0.0,
        "--temp 必须为正有限数（当前 {temp}）"
    );
    let out_path =
        parse_arg(args, "--out").context("bench rl-advice-sample 必须指定 --out <path>")?;

    let advice_head_path = parse_arg(args, "--advice-head");
    if args.iter().any(|arg| arg == "--advice-head") && advice_head_path.is_none() {
        bail!("--advice-head 需要权重文件路径");
    }
    let distilled_path = parse_arg(args, "--distilled-policy");
    if args.iter().any(|arg| arg == "--distilled-policy") && distilled_path.is_none() {
        bail!("--distilled-policy 需要权重文件路径");
    }
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    if distilled_path.is_some() && no_distilled {
        bail!("--distilled-policy 与 --no-distilled 互斥");
    }

    let default_threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4);
    let threads = parse_usize(args, "--threads", default_threads)?.clamp(1, games);

    let behavior_head: Arc<matsuri_core::AdviceHead> = if let Some(path) = advice_head_path {
        Arc::new(matsuri_core::AdviceHead::load_file(Path::new(&path))?)
    } else {
        env.config
            .advice_head
            .clone()
            .context("未找到默认 advice_head.toml，请显式传入 --advice-head <path>")?
    };

    let mut base_cfg = env.config.clone();
    base_cfg.rollout_distilled = None;
    base_cfg.rollout_advice_head = None;
    base_cfg.advice_head = Some(Arc::clone(&behavior_head));
    if no_distilled {
        base_cfg.distilled = None;
    } else if let Some(path) = distilled_path {
        base_cfg.distilled = Some(Arc::new(matsuri_core::DistilledPolicy::load_file(
            Path::new(&path),
        )?));
    }

    let mut template = build_game_with_aptitude(&env.engine, &base_cfg, env.data.clone())?;
    template.record_events = false;

    let started = Instant::now();
    let chunk_size = games.div_ceil(threads);
    let mut chunk_results: Vec<Result<Vec<SampleAdviceGame>>> = Vec::with_capacity(threads);

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(threads);
        for worker_id in 0..threads {
            let start = worker_id * chunk_size;
            if start >= games {
                break;
            }
            let end = (start + chunk_size).min(games);
            let template_ref = &template;
            let cfg_ref = &base_cfg;
            let head_ref = &behavior_head;
            handles.push(scope.spawn(move || -> Result<Vec<SampleAdviceGame>> {
                let mut local = Vec::with_capacity(end - start);
                for idx in start..end {
                    let run_seed = seed0 + idx as u64;
                    let trainer = StochasticAdviceTrainer::new(
                        MatsuriTrainer::new(cfg_ref.clone()),
                        Arc::clone(head_ref),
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
                    let windows = trainer.take_windows()?;
                    local.push(SampleAdviceGame {
                        seed: run_seed,
                        score,
                        pt,
                        turn,
                        career_failed,
                        windows,
                    });
                }
                Ok(local)
            }));
        }
        for handle in handles {
            let res = handle
                .join()
                .map_err(|_| anyhow::anyhow!("rl-advice-sample 工作线程异常中止"))?;
            chunk_results.push(res);
        }
        Ok(())
    })?;

    let mut all_games = Vec::with_capacity(games);
    for chunk in chunk_results {
        all_games.extend(chunk?);
    }

    let (n_windows, n_perms) = write_rladv(Path::new(&out_path), temp, &all_games)?;

    let mut scores: Vec<i32> = all_games.iter().map(|g| g.score).collect();
    scores.sort_unstable();
    let score_mean = scores.iter().map(|&s| f64::from(s)).sum::<f64>() / games as f64;
    let p90 = scores[((games - 1) * 90) / 100];
    let p95 = scores[((games - 1) * 95) / 100];
    let early_end = all_games.iter().filter(|g| g.career_failed != 0).count();

    println!(
        "# rl-advice-sample games={games} windows={n_windows} perms={n_perms} temp={temp:.1} \
         score_mean={score_mean:.1} p90={p90} p95={p95} early_end={early_end} \
         elapsed_ms={:.1}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 教诲采样器的 5×5 槽位求和打分在 W0（120 排列）与 W4（801 锁定 24 排列）均与生产 `MatsuriTrainer` 一致
    #[test]
    fn advice_sampler_slot_sum_matches_trainer_scores_w0_and_w4() {
        let data_dir = matsuri_core::testing::data_dir();
        let head = Arc::new(
            matsuri_core::AdviceHead::load_file(
                &data_dir.join(matsuri_core::ADVICE_HEAD_DARC_FILE),
            )
            .expect("加载仓内 advice_head_darc.toml"),
        );
        let mut cfg = MatsuriConfig::load(
            data_dir.join(matsuri_core::config::MATSURI_CONFIG_FILE),
            None,
        )
        .expect("加载仓内配置");
        cfg.advice_head = Some(Arc::clone(&head));
        let trainer = MatsuriTrainer::new(cfg);

        // W0（T2，无 801，120 排列）
        let mut game_w0 = matsuri_core::testing::sample_game();
        game_w0.base.turn = 2;
        game_w0.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        let actions_w0 = game_w0.advice_actions();
        assert_eq!(actions_w0.len(), 120);
        let feats_w0 = trainer
            .extract_advice_slot_features(&game_w0)
            .expect("提取 W0 特征");
        let mat_w0 = StochasticAdviceTrainer::eval_slot_matrix(&head, &feats_w0);
        let exp_w0 = trainer
            .explain_action(&game_w0, &actions_w0)
            .expect("生产 W0 解释");
        for ((_, prod_score), action) in exp_w0.candidates.iter().zip(&actions_w0) {
            let Action::AssignAdvice(assign) = action else {
                panic!("应为 AssignAdvice");
            };
            let samp_score: f64 = assign
                .0
                .iter()
                .enumerate()
                .map(|(act, &s)| mat_w0[act][usize::from(s)])
                .sum();
            assert!(
                (samp_score - prod_score).abs() < 1e-3,
                "W0 采样器打分应与生产一致: samp={samp_score}, prod={prod_score}"
            );
        }

        // W4（T47，含 801 硬锁定，24 排列）
        let mut game_w4 = matsuri_core::testing::sample_game();
        game_w4.base.turn = 47;
        game_w4.set_advice(true, [101, 201, 301, 401, 501], [601, 701, 901, 1001, 801]);
        let actions_w4 = game_w4.advice_actions();
        assert_eq!(actions_w4.len(), 24);
        let feats_w4 = trainer
            .extract_advice_slot_features(&game_w4)
            .expect("提取 W4 特征");
        let mat_w4 = StochasticAdviceTrainer::eval_slot_matrix(&head, &feats_w4);
        let exp_w4 = trainer
            .explain_action(&game_w4, &actions_w4)
            .expect("生产 W4 解释");
        for ((_, prod_score), action) in exp_w4.candidates.iter().zip(&actions_w4) {
            let Action::AssignAdvice(assign) = action else {
                panic!("应为 AssignAdvice");
            };
            let samp_score: f64 = assign
                .0
                .iter()
                .enumerate()
                .map(|(act, &s)| mat_w4[act][usize::from(s)])
                .sum();
            assert!(
                (samp_score - prod_score).abs() < 1e-3,
                "W4 采样器打分应与生产一致: samp={samp_score}, prod={prod_score}"
            );
        }
    }
}
