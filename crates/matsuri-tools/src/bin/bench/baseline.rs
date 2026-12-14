//! 基线复跑子命令（拆分自 `bench`）

use super::*;

/// 基线复跑：`bench baseline [--name a-normal] [--trainer hand|search|both] [--games N]`
///
/// 读仓根 `benchmark/baselines/*.json`，按档内的马娘 / 切状态 / 心情盾 / 搜索参数复跑，再按
/// 合并标准误与相对容差判定。任一档漂移即以非零退出码返回，便于 CI 当门禁用。
pub(crate) fn cmd_baseline(env: &Env, args: &[String]) -> Result<()> {
    let only = parse_arg(args, "--name");
    let games = parse_usize(args, "--games", 0)?;
    let sigma = parse_arg(args, "--sigma")
        .map(|v| v.parse::<f64>())
        .transpose()
        .with_context(|| "--sigma 非法")?
        .unwrap_or(3.0);
    let rel = parse_arg(args, "--rel")
        .map(|v| v.parse::<f64>())
        .transpose()
        .with_context(|| "--rel 非法")?
        .unwrap_or(0.01);
    let want = parse_arg(args, "--trainer").unwrap_or_else(|| "both".to_string());

    let dir = env.root.join("benchmark").join("baselines");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| format!("读取基线目录失败: {}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .filter(|path| path.file_name().and_then(|s| s.to_str()) != Some("README.json"))
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("{} 下没有基线文件", dir.display());
    }

    let mut failed = 0;
    for path in files {
        let case = matsuri_sim::baseline::Case::load(&path)?;
        if only.as_deref().is_some_and(|name| name != case.name) {
            continue;
        }
        println!(
            "# 基线 {} uma={} qie={} shield={}（{}）",
            case.name, case.uma, case.qie, case.shield, case.note
        );
        println!(
            "trainer,search_n,games,score_mean,score_sd,score_delta,score_allow,pt_mean,pt_sd,skill_pt_mean,skill_pt_sd,pt_delta,pt_allow,verdict"
        );
        for record in &case.records {
            let run_search = match want.as_str() {
                "both" => true,
                "search" => record.search_n > 0,
                "hand" | "handwritten" => record.search_n == 0,
                other => bail!("--trainer 只能取 hand / search / both（收到 {other}）"),
            };
            if !run_search {
                continue;
            }
            let n = if games > 0 { games } else { record.games };
            let mut config = env.config.clone();
            config.search.search_n = record.search_n;
            config.pre.qie = match case.qie.as_str() {
                "none" => Qie::None,
                "xiaoqie" => Qie::Xiaoqie,
                "qiezhe" => Qie::Qiezhe,
                other => bail!("基线 {} 的 qie 非法: {other}", case.name),
            };
            config.pre.positive_thinking = case.shield;
            let mut engine = env.engine.clone();
            engine.sim.uma = case.uma;
            let started = Instant::now();
            let samples: Vec<(i32, i32, i32)> = if record.search_n > 0 {
                let trainer = MatsuriSearchTrainer::new(
                    config.clone(),
                    engine.search.clone().with_search_n(record.search_n),
                )?;
                (0..n)
                    .map(|i| {
                        let outcome = play_with_engine(
                            env,
                            &engine,
                            &config,
                            record.seed0 + i as u64,
                            &trainer,
                        )?;
                        Ok((outcome.score, outcome.pt, outcome.skill_pt))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                let trainer = MatsuriTrainer::new(config.clone());
                (0..n)
                    .map(|i| {
                        let outcome = play_with_engine(
                            env,
                            &engine,
                            &config,
                            record.seed0 + i as u64,
                            &trainer,
                        )?;
                        Ok((outcome.score, outcome.pt, outcome.skill_pt))
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            let pairs: Vec<(i32, i32)> = samples.iter().map(|(s, p, _)| (*s, *p)).collect();
            let skills: Vec<f64> = samples.iter().map(|(_, _, k)| f64::from(*k)).collect();
            let verdict = judge(record, &pairs, sigma, rel);
            let score: Vec<f64> = samples.iter().map(|(s, _, _)| f64::from(*s)).collect();
            let pts: Vec<f64> = samples.iter().map(|(_, p, _)| f64::from(*p)).collect();
            println!(
                "{},{},{},{:.1},{:.1},{:+.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:+.1},{:.1},{}（{:.1}s）",
                record.trainer,
                record.search_n,
                n,
                umaai_core::stats::mean(&score),
                umaai_core::stats::stdev(&score),
                verdict.score_delta,
                verdict.score_allow,
                umaai_core::stats::mean(&pts),
                umaai_core::stats::stdev(&pts),
                umaai_core::stats::mean(&skills),
                umaai_core::stats::stdev(&skills),
                verdict.pt_delta,
                verdict.pt_allow,
                if verdict.ok { "OK" } else { "DRIFT" },
                started.elapsed().as_secs_f64()
            );
            if !verdict.ok {
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} 条基线漂移");
    }
    Ok(())
}

/// 统计 `bench game` 搜索模式下各决策面（Train / Advice / Event）的计划 rollout 数与决策次数
pub(crate) struct SearchRolloutCounter {
    inner: MatsuriSearchTrainer,
    scheme: SearchSchemeKind,
    search_n: usize,
    train_calls: AtomicU64,
    train_rollouts: AtomicU64,
    advice_calls: AtomicU64,
    advice_rollouts: AtomicU64,
    fusion_calls: AtomicU64,
    fusion_rollouts: AtomicU64,
    event_calls: AtomicU64,
    event_rollouts: AtomicU64,
    fusion_picks: Mutex<std::collections::BTreeMap<(i32, String), usize>>,
}

impl SearchRolloutCounter {
    pub(crate) fn new(
        inner: MatsuriSearchTrainer,
        scheme: SearchSchemeKind,
        search_n: usize,
    ) -> Self {
        Self {
            inner,
            scheme,
            search_n,
            train_calls: AtomicU64::new(0),
            train_rollouts: AtomicU64::new(0),
            advice_calls: AtomicU64::new(0),
            advice_rollouts: AtomicU64::new(0),
            fusion_calls: AtomicU64::new(0),
            fusion_rollouts: AtomicU64::new(0),
            event_calls: AtomicU64::new(0),
            event_rollouts: AtomicU64::new(0),
            fusion_picks: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    pub(crate) fn print_summary(&self, total_games: usize) {
        let g = total_games.max(1) as f64;
        let tc = self.train_calls.load(Ordering::Relaxed);
        let tr = self.train_rollouts.load(Ordering::Relaxed);
        let ac = self.advice_calls.load(Ordering::Relaxed);
        let ar = self.advice_rollouts.load(Ordering::Relaxed);
        let fc = self.fusion_calls.load(Ordering::Relaxed);
        let fr = self.fusion_rollouts.load(Ordering::Relaxed);
        let ec = self.event_calls.load(Ordering::Relaxed);
        let er = self.event_rollouts.load(Ordering::Relaxed);
        let tot = tr + ar + fr + er;
        if fc > 0 {
            println!(
                "# rollouts_per_game={:.1} train={:.1}({:.1}c) advice={:.1}({:.1}c) fusion={:.1}({:.1}c) event={:.1}({:.1}c)",
                tot as f64 / g,
                tr as f64 / g,
                tc as f64 / g,
                ar as f64 / g,
                ac as f64 / g,
                fr as f64 / g,
                fc as f64 / g,
                er as f64 / g,
                ec as f64 / g,
            );
            if let Ok(picks) = self.fusion_picks.lock() {
                for turn in [23, 47] {
                    let mut rows: Vec<(&str, usize)> = picks
                        .iter()
                        .filter(|((t, _), _)| *t == turn)
                        .map(|((_, label), &cnt)| (label.as_str(), cnt))
                        .collect();
                    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                    if !rows.is_empty() {
                        let summary: Vec<String> = rows
                            .into_iter()
                            .take(6)
                            .map(|(lbl, cnt)| format!("{lbl}:{cnt}"))
                            .collect();
                        println!("# fusion_picks T{turn}: {}", summary.join(" | "));
                    }
                }
            }
        } else {
            println!(
                "# rollouts_per_game={:.1} train={:.1}({:.1}c) advice={:.1}({:.1}c) event={:.1}({:.1}c)",
                tot as f64 / g,
                tr as f64 / g,
                tc as f64 / g,
                ar as f64 / g,
                ac as f64 / g,
                er as f64 / g,
                ec as f64 / g,
            );
        }
    }
}

impl Trainer<MatsuriGame> for SearchRolloutCounter {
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
        let is_fusion = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::ChooseFusion(_)));
        let res = self.inner.select_action(game, actions, rng)?;
        if is_fusion
            && let Some(Action::ChooseFusion(plan)) = actions.get(res)
            && let Ok(mut picks) = self.fusion_picks.lock()
        {
            *picks.entry((game.turn(), plan.to_string())).or_insert(0) += 1;
        }
        if let Some(health) = self.inner.last_health() {
            if is_fusion {
                self.fusion_calls.fetch_add(1, Ordering::Relaxed);
                self.fusion_rollouts
                    .fetch_add(health.planned as u64, Ordering::Relaxed);
            } else if is_advice {
                self.advice_calls.fetch_add(1, Ordering::Relaxed);
                // UCB 两段教诲 Stage 1 粗筛（<=32 × min(search_n, 256)）未挂入主 probe，此处一并计入
                let extra = if self.scheme == SearchSchemeKind::Ucb && actions.len() > 8 {
                    actions.len().min(32) * self.search_n.min(256)
                } else {
                    0
                };
                self.advice_rollouts
                    .fetch_add((health.planned + extra) as u64, Ordering::Relaxed);
            } else {
                self.train_calls.fetch_add(1, Ordering::Relaxed);
                self.train_rollouts
                    .fetch_add(health.planned as u64, Ordering::Relaxed);
            }
        }
        Ok(res)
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
        let res = self.inner.select_event_choice(game, event, choices, rng)?;
        if let Some(health) = self.inner.last_health() {
            self.event_calls.fetch_add(1, Ordering::Relaxed);
            self.event_rollouts
                .fetch_add(health.planned as u64, Ordering::Relaxed);
        }
        Ok(res)
    }
}
