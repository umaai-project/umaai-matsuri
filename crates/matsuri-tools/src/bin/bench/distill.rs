//! 蒸馏数据子命令（拆分自 `bench`）

use super::*;

/// 蒸馏 v3 单候选记录（JSONL 子项）
#[derive(serde::Serialize)]
pub(crate) struct DistillCandRecord {
    group: usize,
    hand_base: f64,
    search_score: f64,
    cand: [f32; matsuri_core::DISTILLED_CAND_DIM],
}

/// 蒸馏 v3 单决策点记录（一行 JSONL）
#[derive(serde::Serialize)]
pub(crate) struct DistillDecisionRecord {
    decision_id: u64,
    seed: u64,
    turn: i32,
    deck_tag: String,
    state: [f32; matsuri_core::DISTILLED_STATE_DIM],
    candidates: Vec<DistillCandRecord>,
}

/// 蒸馏数据采样训练员：以 MCTS 驱动自博弈，并在每个非守门普通训练决策点导出 v3 特征与搜索分
pub(crate) struct DistillTrainer {
    search: MatsuriSearchTrainer,
    hand: MatsuriTrainer,
    deck_tag: String,
    seed: u64,
    next_decision_id: Arc<AtomicU64>,
    records: Mutex<Vec<DistillDecisionRecord>>,
}

impl DistillTrainer {
    fn new(
        config: MatsuriConfig,
        search_cfg: umasim::search::SearchConfig,
        deck_tag: String,
        seed: u64,
        next_decision_id: Arc<AtomicU64>,
    ) -> Result<Self> {
        let mut plain_cfg = config.clone();
        plain_cfg.distilled = None;
        let hand = MatsuriTrainer::new(plain_cfg);
        let search = MatsuriSearchTrainer::new(config, search_cfg)?;
        Ok(Self {
            search,
            hand,
            deck_tag,
            seed,
            next_decision_id,
            records: Mutex::new(Vec::new()),
        })
    }

    fn take_records(&self) -> Vec<DistillDecisionRecord> {
        self.records
            .lock()
            .map(|mut rows| std::mem::take(&mut *rows))
            .unwrap_or_default()
    }
}

impl Trainer<MatsuriGame> for DistillTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_ordinary = self.hand.is_ordinary_decision(game, actions);
        let chosen = self.search.select_action(game, actions, rng)?;
        if is_ordinary && let Some(summary) = self.search.last_search() {
            let feats = self.hand.extract_v3_features(game, actions)?;
            let mut candidates = Vec::with_capacity(feats.len);
            for item in feats.as_slice() {
                if !item.hand_base_score.is_finite() {
                    continue;
                }
                let Some(sc) = summary
                    .candidates
                    .iter()
                    .find(|cand| cand.index == item.action_index)
                else {
                    continue;
                };
                if !sc.score.is_finite() {
                    continue;
                }
                candidates.push(DistillCandRecord {
                    group: item.action_group,
                    hand_base: item.hand_base_score,
                    search_score: sc.score,
                    cand: item.cand,
                });
            }
            if candidates.len() >= 2
                && let Ok(mut records) = self.records.lock()
            {
                let decision_id = self.next_decision_id.fetch_add(1, Ordering::Relaxed);
                records.push(DistillDecisionRecord {
                    decision_id,
                    seed: self.seed,
                    turn: game.turn(),
                    deck_tag: self.deck_tag.clone(),
                    state: feats.state,
                    candidates,
                });
            }
        }
        Ok(chosen)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_event_choice(game, event, choices, rng)
    }
}

/// `bench distill`：多卡组 MCTS 自博弈采样无量纲 v3 特征与搜索评分（JSONL），供 `scripts/fit_distilled.py` 拟合
pub(crate) fn cmd_distill(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 20)?;
    let seed0 = parse_usize(args, "--seed", 30_400_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 1024)?;
    let time_limit_secs = parse_usize(args, "--time-limit-secs", 0)? as u64;
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    let out_path = parse_arg(args, "--out");
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(
        search_n > 0,
        "--search-n 必须大于 0（蒸馏采样需要 MCTS 搜索分）"
    );

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    if no_distilled {
        config.distilled = None;
    }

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

    let started = Instant::now();
    let next_decision_id = Arc::new(AtomicU64::new(1));
    let mut completed_games = 0usize;
    let mut total_decisions = 0usize;

    for index in 0..games {
        if time_limit_secs > 0 && started.elapsed().as_secs_f64() >= time_limit_secs as f64 {
            eprintln!(
                "# distill soft_cutoff: {deck_tag} completed {completed_games} games ({total_decisions} decisions) in {:.1}s",
                started.elapsed().as_secs_f64()
            );
            break;
        }
        let seed = seed0 + index as u64;
        let trainer = DistillTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
            deck_tag.clone(),
            seed,
            Arc::clone(&next_decision_id),
        )?;
        let _ = play(env, &config, seed, &trainer)?;
        let records = trainer.take_records();
        for rec in &records {
            serde_json::to_writer(&mut out, rec)?;
            writeln!(out)?;
        }
        out.flush()?;
        total_decisions += records.len();
        completed_games += 1;
    }

    eprintln!(
        "# distill done: deck_tag={deck_tag} games={completed_games} decisions={total_decisions} elapsed={:.1}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
