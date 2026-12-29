//! 运气分 / 零漂移统计子命令（拆分自 `bench`）

use super::*;

/// 单次搜索决策的估分与零漂移运气快照
#[derive(Clone)]
pub(crate) struct LuckRow {
    turn: i32,
    surface: &'static str,
    expected: f64,
    /// 实际选中动作的官方评分均值（`SearchCandidate::official_score`）
    selected: f64,
    /// 手写基策动作的官方评分均值（`SearchSummary::hand_index` 对应候选）
    hand: f64,
    /// 本点最优候选的官方评分均值
    best: f64,
    /// 搜索口径的加权基线分（`SearchSummary::baseline`，未扣 PT 项）
    baseline: f64,
    /// 终局官方评分标准差（优先取中选候选 `official_stdev`，否则回落 `baseline_stdev`）
    stdev: f64,
    /// 参与本次搜索的候选数
    candidates: usize,
    /// 累计零漂移运气
    pure_luck_total: f64,
    /// 本步运气增量（首步为 0.0）
    pure_luck_delta: f64,
    /// 累计技术增益
    skill_total: f64,
    /// 标准化运气 Z 值
    luck_z: f64,
    /// P90 可达概率
    p90_prob: f64,
    /// 经解析上界钳制后的剩余不确定度标准差
    sigma_rem: f64,
    /// 三档重开状态标签（`ok` / `warn` / `quit`）
    quit_status: &'static str,
    /// 本次搜索生效的 D-ARC 风险预算（关闭或不可用时为 `0.0`）
    darc_lambda: f64,
    /// D-ARC 决策时点实际冻结的运气 Z 值（供死区门禁与决策同口径校验；无 D-ARC trace 时为 `None`）
    darc_z_luck: Option<f64>,
    /// 本次搜索 D-ARC 安全门控是否放行（关闭时为 `true`）
    darc_gate_safe: bool,
    /// 本次搜索 D-ARC 是否改变了引擎首选（关闭时为 `false`）
    darc_flipped: bool,
}

pub(crate) fn quit_status_label(status: QuitStatus) -> &'static str {
    match status {
        QuitStatus::Ok => "ok",
        QuitStatus::Warn { .. } => "warn",
        QuitStatus::Quit { .. } => "quit",
    }
}

/// 采集 MCTS 自博弈估分与零漂移运气轨迹的训练员包装（覆盖 Train 与 Advice 决策面）
pub(crate) struct LuckTrainer {
    inner: MatsuriSearchTrainer,
    tracker: Mutex<LuckTracker>,
    ce_skill_total: Mutex<f64>,
    rows: Mutex<Vec<LuckRow>>,
    /// 教诲决策（回合, 搜索选中的排列标签）
    advice: Mutex<Vec<(i32, String)>>,
}

impl LuckTrainer {
    fn new(inner: MatsuriSearchTrainer, p90: P90Config) -> Result<Self> {
        let tracker = LuckTracker::new(p90, matsuri_core::MAX_TURN)
            .map_err(|msg| anyhow::anyhow!("初始化 LuckTracker 失败: {msg}"))?;
        Ok(Self {
            inner,
            tracker: Mutex::new(tracker),
            ce_skill_total: Mutex::new(0.0),
            rows: Mutex::new(Vec::new()),
            advice: Mutex::new(Vec::new()),
        })
    }

    fn rows(&self) -> Vec<LuckRow> {
        self.rows
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default()
    }

    /// 教诲决策记录（回合, 搜索选中的排列标签）
    fn advice_rows(&self) -> Vec<(i32, String)> {
        self.advice
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default()
    }

    /// 将最近一次搜索（Train / Advice / Event）喂入 `LuckTracker` 并记录明细行
    fn record_search_step(&self, game: &MatsuriGame, surface: DecisionSurface) -> Result<()> {
        let Some(summary) = self.inner.last_search() else {
            return Ok(());
        };
        let chosen_pos = summary
            .candidates
            .iter()
            .position(|candidate| candidate.index == summary.chosen);
        let chosen_cand = chosen_pos.and_then(|pos| summary.candidates.get(pos));
        let hand_cand = summary
            .candidates
            .iter()
            .find(|candidate| candidate.index == summary.hand_index);
        let chosen_official =
            chosen_cand.map_or(summary.expected_score, |candidate| candidate.official_score);
        let actual_official = summary
            .chosen_unbiased_official_score
            .unwrap_or(chosen_official);
        let hand_official = hand_cand.map_or(chosen_official, |candidate| candidate.official_score);
        let best_official = if chosen_official.is_finite() {
            chosen_official
        } else {
            summary.expected_score
        };
        let rollout_stdev = chosen_cand
            .map(|candidate| candidate.official_stdev)
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .unwrap_or(summary.baseline_stdev);
        let career_failed_rate = self
            .inner
            .last_health()
            .and_then(|health| {
                chosen_pos.and_then(|pos| health.career_failed_rate.get(pos).copied())
            })
            .unwrap_or(0.0);
        let input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered: false,
        };
        let snap = {
            let mut tracker = self
                .tracker
                .lock()
                .map_err(|_| anyhow::anyhow!("LuckTracker 锁异常"))?;
            tracker
                .step_selfplay(input, actual_official)
                .map_err(|msg| anyhow::anyhow!("LuckTracker 步进失败: {msg}"))?
        };
        let delta_ce = chosen_cand
            .and_then(|candidate| candidate.ce_delta_vs_hand)
            .filter(|v| v.is_finite())
            .unwrap_or(actual_official - hand_official);
        let skill_total = {
            let mut total = self
                .ce_skill_total
                .lock()
                .map_err(|_| anyhow::anyhow!("ce_skill_total 锁异常"))?;
            *total += delta_ce;
            *total
        };
        let surface_label = match surface {
            DecisionSurface::Train => "train",
            DecisionSurface::Auxiliary => "advice",
            DecisionSurface::Event => "event",
        };
        let (darc_lambda, darc_z_luck, darc_gate_safe, darc_flipped) = match summary.darc {
            Some(trace) => (
                trace.lambda,
                trace.z_luck,
                trace.gate.is_safe(),
                trace.flipped,
            ),
            None => (0.0, None, true, false),
        };
        if let Ok(mut rows) = self.rows.lock() {
            rows.push(LuckRow {
                turn: game.turn(),
                surface: surface_label,
                expected: summary.expected_score,
                selected: actual_official,
                hand: hand_official,
                best: best_official,
                baseline: summary.baseline,
                stdev: rollout_stdev,
                candidates: summary.candidates.len(),
                pure_luck_total: snap.total_luck,
                pure_luck_delta: snap.delta_luck.unwrap_or(0.0),
                skill_total,
                luck_z: snap.luck_z,
                p90_prob: snap.p90_prob,
                sigma_rem: snap.sigma_rem,
                quit_status: quit_status_label(snap.quit_status),
                darc_lambda,
                darc_z_luck,
                darc_gate_safe,
                darc_flipped,
            });
        }
        Ok(())
    }
}

impl Trainer<MatsuriGame> for LuckTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let advice = actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)));
        let chosen = self.inner.select_action(game, actions, rng)?;
        if advice && let Ok(mut list) = self.advice.lock() {
            let label = actions
                .get(chosen)
                .map_or_else(String::new, |action| action.decision_label());
            // 应用后的槽内容（基础 id），可直接写进 [decks.*.advice] 的对应窗口
            let ids = match actions.get(chosen) {
                Some(Action::AssignAdvice(assign)) => {
                    assign.0.map(|src| game.advice_slots()[usize::from(src)])
                }
                _ => [0; 5],
            };
            list.push((
                game.turn(),
                format!(
                    "{label}|{}-{}-{}-{}-{}",
                    ids[0], ids[1], ids[2], ids[3], ids[4]
                ),
            ));
        }
        let surface = if advice {
            DecisionSurface::Auxiliary
        } else {
            DecisionSurface::Train
        };
        self.record_search_step(game, surface)?;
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
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        self.record_search_step(game, DecisionSurface::Event)?;
        Ok(chosen)
    }
}

/// 最小二乘斜率（x = turn，y = expected）
pub(crate) fn ols_slope(rows: &[LuckRow]) -> Option<f64> {
    if rows.len() < 2 {
        return None;
    }
    let n = rows.len() as f64;
    let mean_x = rows.iter().map(|row| f64::from(row.turn)).sum::<f64>() / n;
    let mean_y = rows.iter().map(|row| row.expected).sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for row in rows {
        let dx = f64::from(row.turn) - mean_x;
        sxy += dx * (row.expected - mean_y);
        sxx += dx * dx;
    }
    (sxx > 0.0).then_some(sxy / sxx)
}

/// 独立逐局零漂移门禁统计：基于每局独立 `final_L` 与 `final_L / span`（避免自相关累积和 OLS 低估 SE）
pub(crate) struct ZeroDriftSummary {
    games: usize,
    final_luck_mean: f64,
    final_luck_se: f64,
    final_luck_t: f64,
    slope_mean: f64,
    slope_ci95: f64,
    max_abs_mean: f64,
    max_abs_z: f64,
    worst_turn: i32,
}

pub(crate) fn summarize_zero_drift(
    final_lucks: &[f64],
    game_slopes: &[f64],
    by_turn: &BTreeMap<i32, Vec<f64>>,
) -> Option<ZeroDriftSummary> {
    if final_lucks.len() < 2 || game_slopes.len() < 2 {
        return None;
    }
    let n = final_lucks.len() as f64;
    let final_luck_mean = umaai_core::stats::mean(final_lucks);
    let final_luck_se = umaai_core::stats::stdev(final_lucks) / n.sqrt();
    let final_luck_t = if final_luck_se > 0.0 {
        final_luck_mean / final_luck_se
    } else {
        0.0
    };
    let slope_mean = umaai_core::stats::mean(game_slopes);
    let slope_se = umaai_core::stats::stdev(game_slopes) / (game_slopes.len() as f64).sqrt();
    // 双侧 95% Student-t：自由度按局数−1；单局无法估计斜率方差，退化为正态极限（仅展示）
    let slope_df = game_slopes.len().saturating_sub(1);
    let slope_t = if slope_df == 0 {
        1.96
    } else {
        umaai_core::stats::t_quantile(0.975, slope_df as u32)
    };
    let slope_ci95 = slope_t * slope_se;
    let mut max_abs_mean = 0.0f64;
    let mut max_abs_z = 0.0f64;
    let mut worst_turn = 0i32;
    for (&turn, vals) in by_turn {
        if vals.len() < 2 {
            continue;
        }
        let mean = umaai_core::stats::mean(vals);
        let se = umaai_core::stats::stdev(vals) / (vals.len() as f64).sqrt();
        if mean.abs() > max_abs_mean {
            max_abs_mean = mean.abs();
        }
        if se > 0.0 {
            let z = mean.abs() / se;
            if z > max_abs_z {
                max_abs_z = z;
                worst_turn = turn;
            }
        }
    }
    Some(ZeroDriftSummary {
        games: final_lucks.len(),
        final_luck_mean,
        final_luck_se,
        final_luck_t,
        slope_mean,
        slope_ci95,
        max_abs_mean,
        max_abs_z,
        worst_turn,
    })
}

/// 估分与零漂移运气验证：`bench luck --games 20 --seed 73200 --search-n 2048 [--apex] [--per-turn] [--time-limit-secs 600] [--out path]`
///
/// 整局用搜索训练员推进，同时记录 Train 与 Advice 决策面的零漂移 TD 运气与 P90 快照；
/// 每完成一局立刻 `flush`，`--time-limit-secs > 0` 时按软截断停开新局并收尾当前局。
pub(crate) fn cmd_luck(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 20)?;
    let seed0 = parse_usize(args, "--seed", 73200)? as u64;
    let search_n = parse_usize(args, "--search-n", env.config.search.search_n)?;
    let time_limit_secs = parse_usize(args, "--time-limit-secs", 0)? as u64;
    let out_path = parse_arg(args, "--out");
    let apex_flag = args.iter().any(|arg| arg == "--apex");
    let darc_flag = args.iter().any(|arg| arg == "--darc");
    anyhow::ensure!(!(apex_flag && darc_flag), "--apex 与 --darc 互斥");
    anyhow::ensure!(
        search_n > 0,
        "--search-n 必须大于 0（0 = 手写档，无搜索估分）"
    );
    let mut config = env.config.clone();
    config.search.search_n = search_n;
    if apex_flag || darc_flag {
        config.search.darc = config.search.darc.with_override(Some(darc_flag));
        config.search.sau = config.search.sau.with_enabled(false);
        config.search.apex = config.search.apex.with_enabled(apex_flag);
        let data_root = env.root.join(DATA_ROOT);
        let dist_path = data_root.join(config.distilled_file_name());
        if dist_path.exists() {
            let policy = matsuri_core::DistilledPolicy::load_file(&dist_path)
                .with_context(|| format!("载入蒸馏权重失败: {}", dist_path.display()))?;
            config.distilled = Some(Arc::new(policy));
        }
        let adv_path = data_root.join(config.advice_head_file_name());
        if adv_path.exists() {
            let head = matsuri_core::AdviceHead::load_file(&adv_path)
                .with_context(|| format!("载入教诲宏观头失败: {}", adv_path.display()))?;
            config.advice_head = Some(Arc::new(head));
        }
    }
    let mode = if config.search.apex.is_enabled() {
        "apex"
    } else if config.search.sau.is_enabled() {
        "sau"
    } else if config.search.darc.is_enabled() {
        "darc"
    } else {
        "plain"
    };

    let mut out: Box<dyn Write> = match out_path {
        Some(ref path) => {
            let file_path = Path::new(path);
            if let Some(parent) = file_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
            }
            let file = File::create(file_path)
                .with_context(|| format!("创建输出文件失败: {}", file_path.display()))?;
            Box::new(BufWriter::new(file))
        }
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };

    writeln!(
        out,
        "# mode={mode} games={games} seed0={seed0} search_n={search_n} max_turn={} uma={} cards={:?} time_limit_secs={time_limit_secs}",
        matsuri_core::MAX_TURN,
        env.engine.sim.uma,
        env.engine.sim.cards
    )?;
    let per_turn = args.iter().any(|arg| arg == "--per-turn");
    writeln!(
        out,
        "seed,first_turn,first_E,last_turn,last_E,delta,b,reg_slope,decisions,score,pt,pure_luck_total,skill_total,luck_z,p90_prob,quit_status"
    )?;
    if per_turn {
        writeln!(
            out,
            "# per-turn T,seed,turn,surface,expected,stdev,candidates,baseline,selected,hand,best,pure_luck_total,pure_luck_delta,skill_total,luck_z,p90_prob,sigma_rem,quit_status,darc_lambda,darc_gate_safe,darc_flipped"
        )?;
    }
    out.flush()?;

    let started = Instant::now();
    let mut firsts = Vec::with_capacity(games);
    let mut lasts = Vec::with_capacity(games);
    let mut deltas = Vec::with_capacity(games);
    let mut slopes = Vec::with_capacity(games);
    let mut regs = Vec::with_capacity(games);
    let mut final_lucks = Vec::with_capacity(games);
    let mut game_luck_slopes = Vec::with_capacity(games);
    let mut final_scores = Vec::with_capacity(games);
    let mut initial_sds = Vec::with_capacity(games);
    let mut first_p90s = Vec::with_capacity(games);
    let mut last_p90s = Vec::with_capacity(games);
    let mut bonus_num = 0.0_f64;
    let mut bonus_den = 0.0_f64;
    let mut warn_games = 0usize;
    let mut quit_games = 0usize;
    let mut pure_luck_by_turn: BTreeMap<i32, Vec<f64>> = BTreeMap::new();
    let assert_darc_deadzone = args.iter().any(|arg| arg == "--assert-darc-deadzone");
    let gate = args.iter().any(|arg| arg == "--gate");
    let mut deadzone_decisions = 0usize;
    let mut deadzone_flips = 0usize;
    let mut advice_decisions = 0usize;

    for index in 0..games {
        if time_limit_secs > 0 && started.elapsed().as_secs_f64() >= time_limit_secs as f64 {
            writeln!(
                out,
                "# soft_cutoff reached after {index} games ({:.1}s >= {time_limit_secs}s)",
                started.elapsed().as_secs_f64()
            )?;
            out.flush()?;
            break;
        }
        let seed = seed0 + index as u64;
        let trainer = LuckTrainer::new(
            MatsuriSearchTrainer::new(
                config.clone(),
                env.engine.search.clone().with_search_n(search_n),
            )?
            .with_unbiased_eval_n(256),
            config.p90.clone(),
        )?;
        let mut game = env.build(&config)?;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_full_game(&trainer, &mut rng)?;
        let rows = trainer.rows();
        let train_rows: Vec<LuckRow> = rows
            .iter()
            .filter(|row| row.surface == "train")
            .cloned()
            .collect();
        let Some(first) = train_rows.first() else {
            bail!("seed {seed} 未记录到任何 Train 搜索决策");
        };
        let Some(last) = train_rows.last() else {
            bail!("seed {seed} 未记录到任何 Train 搜索决策");
        };
        let span = last.turn - first.turn;
        anyhow::ensure!(span > 0, "seed {seed} 首末回合相同（T{}）", first.turn);
        let delta = last.expected - first.expected;
        let b = delta / f64::from(span);
        let reg = ols_slope(&train_rows).unwrap_or(0.0);
        let score = game.calc_score()?;
        let pt = game.uma().skill_pt;
        let final_row = rows.last().unwrap_or(last);
        writeln!(
            out,
            "{seed},{},{:.1},{},{:.1},{:+.1},{:.3},{:.3},{},{score},{pt},{:+.1},{:+.1},{:+.3},{:.4},{}",
            first.turn,
            first.expected,
            last.turn,
            last.expected,
            delta,
            b,
            reg,
            rows.len(),
            final_row.pure_luck_total,
            final_row.skill_total,
            final_row.luck_z,
            final_row.p90_prob,
            final_row.quit_status
        )?;
        let advice_rows = trainer.advice_rows();
        advice_decisions += advice_rows.len();
        for (turn, label) in advice_rows {
            writeln!(out, "A,{seed},{turn},{label}")?;
        }
        for row in &rows {
            // 死区判定与 D-ARC 实际决策冻结的 `trace.z_luck` 同口径（无 trace 时回落终态 `row.luck_z`），
            // 避免 RACE 首轮冻结与全量收敛间的抽样噪声造成假性翻转报警
            let decision_z = row.darc_z_luck.unwrap_or(row.luck_z);
            if config.search.darc.is_enabled() && decision_z <= config.search.darc.z_cut {
                deadzone_decisions += 1;
                if row.darc_flipped {
                    deadzone_flips += 1;
                }
            }
        }
        let score_f64 = f64::from(score);
        let mut saw_warn = false;
        let mut saw_quit = false;
        for row in &train_rows {
            pure_luck_by_turn
                .entry(row.turn)
                .or_default()
                .push(row.pure_luck_total);
            let rem = f64::from((matsuri_core::MAX_TURN - row.turn).max(0));
            bonus_num += rem * (score_f64 - row.expected);
            bonus_den += rem * rem;
            if row.quit_status == "warn" {
                saw_warn = true;
            } else if row.quit_status == "quit" {
                saw_warn = true;
                saw_quit = true;
            }
        }
        if saw_warn {
            warn_games += 1;
        }
        if saw_quit {
            quit_games += 1;
        }
        final_scores.push(score_f64);
        if first.stdev.is_finite() && first.stdev > 0.0 {
            initial_sds.push(first.stdev);
        }
        first_p90s.push(first.p90_prob);
        last_p90s.push(last.p90_prob);
        if per_turn {
            for row in &rows {
                writeln!(
                    out,
                    "T,{seed},{},{},{:.1},{:.1},{},{:.1},{:.1},{:.1},{:.1},{:+.1},{:+.1},{:+.1},{:+.3},{:.4},{:.1},{},{:.4},{},{}",
                    row.turn,
                    row.surface,
                    row.expected,
                    row.stdev,
                    row.candidates,
                    row.baseline,
                    row.selected,
                    row.hand,
                    row.best,
                    row.pure_luck_total,
                    row.pure_luck_delta,
                    row.skill_total,
                    row.luck_z,
                    row.p90_prob,
                    row.sigma_rem,
                    row.quit_status,
                    row.darc_lambda,
                    u8::from(row.darc_gate_safe),
                    u8::from(row.darc_flipped),
                )?;
            }
        }
        out.flush()?;
        firsts.push(first.expected);
        lasts.push(last.expected);
        deltas.push(delta);
        slopes.push(b);
        regs.push(reg);
        final_lucks.push(final_row.pure_luck_total);
        game_luck_slopes.push(final_row.pure_luck_total / f64::from(span));
    }

    let mut report = |name: &str, values: &[f64]| -> Result<()> {
        let mean = umaai_core::stats::mean(values);
        let sd = umaai_core::stats::stdev(values);
        let se = if values.is_empty() {
            0.0
        } else {
            sd / (values.len() as f64).sqrt()
        };
        let ci = 1.96 * se;
        let t = if se > 0.0 { mean / se } else { 0.0 };
        writeln!(
            out,
            "# {name}: mean={mean:.3} sd={sd:.3} se={se:.3} ci95=±{ci:.3} t={t:.2} n={}",
            values.len()
        )?;
        Ok(())
    };
    report("first_E", &firsts)?;
    report("last_E", &lasts)?;
    report("delta", &deltas)?;
    report("b_gap", &slopes)?;
    report("b_regression", &regs)?;
    if !final_scores.is_empty() {
        let score_mean = umaai_core::stats::mean(&final_scores);
        let score_sd = umaai_core::stats::stdev(&final_scores);
        let mut sorted = final_scores.clone();
        sorted.sort_by(f64::total_cmp);
        let p90_pos = 0.90 * (sorted.len().saturating_sub(1) as f64);
        let lo = p90_pos.floor() as usize;
        let hi = (lo + 1).min(sorted.len().saturating_sub(1));
        let frac = p90_pos - lo as f64;
        let score_p90 = sorted[lo] * (1.0 - frac) + sorted[hi] * frac;
        writeln!(
            out,
            "# final_score: mean={score_mean:.1} sd={score_sd:.1} p90={score_p90:.1} n={}",
            final_scores.len()
        )?;
        let initial_sd_mean = umaai_core::stats::mean(&initial_sds);
        let gamma0_emp = if initial_sd_mean > 0.0 {
            score_sd / initial_sd_mean
        } else {
            0.0
        };
        writeln!(
            out,
            "# variance_shrink: initial_sd_mean={initial_sd_mean:.1} final_sd={score_sd:.1} gamma0_emp={gamma0_emp:.3} configured={:.3}",
            config.p90.prior_variance_shrink
        )?;
        let first_mean = umaai_core::stats::mean(&firsts);
        let b_t0 = (score_mean - first_mean) / f64::from(matsuri_core::MAX_TURN);
        let b_rms = if bonus_den > 0.0 {
            bonus_num / bonus_den
        } else {
            0.0
        };
        writeln!(
            out,
            "# bonus_fit: b_t0={b_t0:.3} b_rms={b_rms:.3} configured_bonus={}",
            env.engine.record.luck_turn_bonus
        )?;
        let first_p90_mean = umaai_core::stats::mean(&first_p90s);
        let last_p90_mean = umaai_core::stats::mean(&last_p90s);
        writeln!(
            out,
            "# p90_summary: warn_games={warn_games}/{} quit_games={quit_games}/{} first_p90={:.4} last_p90={:.4}",
            final_scores.len(),
            final_scores.len(),
            first_p90_mean,
            last_p90_mean
        )?;
    }
    let mut zero_drift_ok = true;
    if let Some(zd) = summarize_zero_drift(&final_lucks, &game_luck_slopes, &pure_luck_by_turn) {
        let ci_contains_zero =
            (zd.slope_mean - zd.slope_ci95) <= 0.0 && (zd.slope_mean + zd.slope_ci95) >= 0.0;
        let verdict = if ci_contains_zero && zd.final_luck_t.abs() <= 2.0 {
            "PASS"
        } else {
            "WARN"
        };
        zero_drift_ok = verdict == "PASS";
        writeln!(
            out,
            "# zero_drift_gate: games={} final_L={:+.1} se={:.1} t={:+.2} slope={:+.3} ci95=±{:.3} max_abs_mean={:.1} max_abs_z={:.2} worst_turn=T{} verdict={verdict}",
            zd.games,
            zd.final_luck_mean,
            zd.final_luck_se,
            zd.final_luck_t,
            zd.slope_mean,
            zd.slope_ci95,
            zd.max_abs_mean,
            zd.max_abs_z,
            zd.worst_turn
        )?;
    }
    let dz_verdict = if deadzone_flips == 0 { "PASS" } else { "FAIL" };
    writeln!(out, "# advice_decisions: count={advice_decisions}")?;
    writeln!(
        out,
        "# darc_deadzone: decisions={deadzone_decisions} flips={deadzone_flips} z_cut={:.2} verdict={dz_verdict}",
        config.search.darc.z_cut
    )?;
    out.flush()?;
    if (assert_darc_deadzone || gate) && deadzone_flips > 0 {
        bail!(
            "D-ARC 死区门禁失败: luck_z <= {:.2} 出现 {deadzone_flips}/{deadzone_decisions} 次翻转",
            config.search.darc.z_cut
        );
    }
    if gate && !zero_drift_ok {
        bail!("zero_drift_gate 未通过（verdict=WARN）");
    }
    Ok(())
}
