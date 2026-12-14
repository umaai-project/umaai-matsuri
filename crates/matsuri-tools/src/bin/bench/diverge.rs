//! 决策分歧子命令（拆分自 `bench`）

use super::*;

/// 分歧采样单步记录（覆盖普通决策与守门 ⓪–⑤ 决策）
pub(crate) struct DivergeRow {
    turn: i32,
    vital: i32,
    max_vital: i32,
    motivation: i32,
    checkpoint_gap: i32,
    camp: bool,
    friend_avail: bool,
    ill_fat: bool,
    guardrail: &'static str,
    hand_plain: &'static str,
    hand_distilled: &'static str,
    search_chosen: &'static str,
    delta_q_plain: f64,
    se_plain: f64,
    delta_off_plain: f64,
    plain_elim: bool,
    delta_q_distilled: f64,
    se_distilled: f64,
    delta_off_distilled: f64,
    distilled_elim: bool,
}

/// 单局过程统计（供管线 4 分位归因）
#[derive(Default)]
pub(crate) struct DivergeGameStats {
    cp23_reach_turn: Option<i32>,
    cp47_reach_turn: Option<i32>,
    cp67_reach_turn: Option<i32>,
    cp23_min_lv: Option<i32>,
    cp47_min_lv: Option<i32>,
    cp67_min_lv: Option<i32>,
    pre_camp1_vital: Option<i32>,
    pre_camp2_vital: Option<i32>,
    pre_camp3_vital: Option<i32>,
    vital_near_cap_turns: u32,
    vital_waste_est: i32,
    friend_turns: Vec<i32>,
}

pub(crate) fn action_group_label(action: &Action) -> &'static str {
    match action {
        Action::Train(0) => "TrainSpd",
        Action::Train(1) => "TrainSta",
        Action::Train(2) => "TrainPow",
        Action::Train(3) => "TrainGut",
        Action::Train(4) => "TrainWiz",
        Action::Train(_) => "TrainOther",
        Action::ActTrain(0) => "ActSpd",
        Action::ActTrain(1) => "ActSta",
        Action::ActTrain(2) => "ActPow",
        Action::ActTrain(3) => "ActGut",
        Action::ActTrain(4) => "ActWiz",
        Action::ActTrain(_) => "ActOther",
        Action::Race => "Race",
        Action::Rest => "Rest",
        Action::NormalOuting => "NormalOuting",
        Action::FriendOuting => "FriendOuting",
        Action::Clinic => "Clinic",
        Action::AssignAdvice(_) => "Advice",
        Action::ChooseFusion(_) => "Fusion",
    }
}

pub(crate) fn classify_guardrail(reason: &str) -> &'static str {
    if reason.starts_with("守门·自选比赛补足") {
        "forced_race"
    } else if reason.starts_with("守门·治病优先") {
        "clinic"
    } else if reason.starts_with("守门·合宿全练") {
        "camp_vital"
    } else if reason.starts_with("守门·友人外出截止") {
        "friend_deadline"
    } else if reason.starts_with("守门·体力危险") {
        "low_vital_rest"
    } else if reason.starts_with("守门·心情崩坏") {
        "low_mood_outing"
    } else {
        "none"
    }
}

pub(crate) fn next_checkpoint_gap(game: &MatsuriGame) -> i32 {
    let need = if game.turn() <= 23 {
        3
    } else if game.turn() <= 47 {
        5
    } else if game.turn() <= 67 {
        6
    } else {
        return 0;
    };
    game.acts.level.iter().map(|&lv| (need - lv).max(0)).sum()
}

/// 分歧挖掘训练员：记录每步搜索首选 vs 纯手写 / 带蒸馏手写的 CRN 遗憾与单局节奏指标
pub(crate) struct DivergeTrainer {
    search: MatsuriSearchTrainer,
    hand_plain: MatsuriTrainer,
    hand_distilled: MatsuriTrainer,
    rows: Mutex<Vec<DivergeRow>>,
    stats: Mutex<DivergeGameStats>,
}

impl DivergeTrainer {
    fn new(config: MatsuriConfig, search_cfg: umasim::search::SearchConfig) -> Result<Self> {
        let mut plain_cfg = config.clone();
        plain_cfg.distilled = None;
        let hand_plain = MatsuriTrainer::new(plain_cfg);
        let hand_distilled = MatsuriTrainer::new(config.clone());
        let search = MatsuriSearchTrainer::new(config, search_cfg)?;
        Ok(Self {
            search,
            hand_plain,
            hand_distilled,
            rows: Mutex::new(Vec::new()),
            stats: Mutex::new(DivergeGameStats::default()),
        })
    }

    fn take_outputs(&self) -> (Vec<DivergeRow>, DivergeGameStats) {
        let rows = self
            .rows
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let stats = self
            .stats
            .lock()
            .map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default();
        (rows, stats)
    }

    fn observe_turn(&self, game: &MatsuriGame, chosen: &Action) {
        let Ok(mut st) = self.stats.lock() else {
            return;
        };
        let turn = game.turn();
        let min_lv = game.acts.level.iter().copied().min().unwrap_or(0);
        if st.cp23_reach_turn.is_none() && min_lv >= 3 {
            st.cp23_reach_turn = Some(turn);
        }
        if st.cp47_reach_turn.is_none() && min_lv >= 5 {
            st.cp47_reach_turn = Some(turn);
        }
        if st.cp67_reach_turn.is_none() && min_lv >= 6 {
            st.cp67_reach_turn = Some(turn);
        }
        if turn == 23 {
            st.cp23_min_lv = Some(min_lv);
        } else if turn == 47 {
            st.cp47_min_lv = Some(min_lv);
        } else if turn == 67 {
            st.cp67_min_lv = Some(min_lv);
        }
        let vital = game.uma().vital;
        let max_vital = game.uma().max_vital;
        if turn == 11 && st.pre_camp1_vital.is_none() {
            st.pre_camp1_vital = Some(vital);
        } else if turn == 35 && st.pre_camp2_vital.is_none() {
            st.pre_camp2_vital = Some(vital);
        } else if turn == 59 && st.pre_camp3_vital.is_none() {
            st.pre_camp3_vital = Some(vital);
        }
        if vital >= max_vital - 5 {
            st.vital_near_cap_turns += 1;
        }
        let est_rec = match chosen {
            Action::Rest => 50,
            Action::NormalOuting => 10,
            Action::FriendOuting => 30,
            Action::Clinic => 20,
            _ => 0,
        };
        if est_rec > 0 {
            st.vital_waste_est += (vital + est_rec - max_vital).max(0);
        }
        if matches!(chosen, Action::FriendOuting) {
            st.friend_turns.push(turn);
        }
    }
}

impl Trainer<MatsuriGame> for DivergeTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_) | Action::ChooseFusion(_)));
        let chosen = self.search.select_action(game, actions, rng)?;
        if is_advice {
            return Ok(chosen);
        }
        if let Some(act) = actions.get(chosen) {
            self.observe_turn(game, act);
        }
        if actions.len() < 2 {
            return Ok(chosen);
        }
        let Some(summary) = self.search.last_search() else {
            return Ok(chosen);
        };
        let plain_exp = self.hand_plain.explain_action(game, actions)?;
        let dist_exp = self.hand_distilled.explain_action(game, actions)?;
        let find_cand = |idx: usize| summary.candidates.iter().find(|c| c.index == idx);
        let (Some(c_search), Some(c_plain), Some(c_dist)) = (
            find_cand(chosen),
            find_cand(plain_exp.chosen),
            find_cand(dist_exp.chosen),
        ) else {
            return Ok(chosen);
        };
        let row = DivergeRow {
            turn: game.turn(),
            vital: game.uma().vital,
            max_vital: game.uma().max_vital,
            motivation: game.uma().motivation,
            checkpoint_gap: next_checkpoint_gap(game),
            camp: game.plan.camp_train(game.forced_rest),
            friend_avail: actions.contains(&Action::FriendOuting),
            ill_fat: game.uma().flags.ill.contains(Ill::FAT),
            guardrail: classify_guardrail(&plain_exp.reason),
            hand_plain: action_group_label(&actions[plain_exp.chosen]),
            hand_distilled: action_group_label(&actions[dist_exp.chosen]),
            search_chosen: action_group_label(&actions[chosen]),
            delta_q_plain: c_search.score - c_plain.score,
            se_plain: c_plain.paired_se.unwrap_or(0.0),
            delta_off_plain: c_search.official_score - c_plain.official_score,
            plain_elim: c_plain.eliminated,
            delta_q_distilled: c_search.score - c_dist.score,
            se_distilled: c_dist.paired_se.unwrap_or(0.0),
            delta_off_distilled: c_search.official_score - c_dist.official_score,
            distilled_elim: c_dist.eliminated,
        };
        if let Ok(mut rows) = self.rows.lock() {
            rows.push(row);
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

/// `bench diverge`：搜索 vs 手写分歧聚类与终局归因采样（落盘 `decisions.csv` + `summary.csv`）
pub(crate) fn cmd_diverge(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 32)?;
    let seed0 = parse_usize(args, "--seed", 40_000_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 512)?;
    let out_dir = parse_arg(args, "--out").unwrap_or_else(|| "logs/diverge".to_string());
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(search_n > 0, "--search-n 必须大于 0");

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    let out_path = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out_path)
        .with_context(|| format!("创建输出目录失败: {}", out_path.display()))?;
    let mut dec_out = BufWriter::new(
        File::create(out_path.join("decisions.csv")).context("创建 decisions.csv 失败")?,
    );
    let mut sum_out = BufWriter::new(
        File::create(out_path.join("summary.csv")).context("创建 summary.csv 失败")?,
    );
    writeln!(
        dec_out,
        "seed,turn,deck_tag,vital,max_vital,motivation,checkpoint_gap,camp,friend_avail,ill_fat,guardrail,hand_plain,hand_distilled,search_chosen,delta_q_plain,se_plain,delta_off_plain,plain_elim,delta_q_distilled,se_distilled,delta_off_distilled,distilled_elim"
    )?;
    writeln!(
        sum_out,
        "seed,deck_tag,score,pt,skill_pt,turn,stat_cap_hits,stat_total,vital_near_cap_turns,vital_waste_est,cp23_reach_turn,cp47_reach_turn,cp67_reach_turn,cp23_min_lv,cp47_min_lv,cp67_min_lv,friend_used,friend_turns,pre_camp1_vital,pre_camp2_vital,pre_camp3_vital"
    )?;

    let started = Instant::now();
    let mut total_rows = 0usize;
    let template = env.build(&config)?;
    for index in 0..games {
        let seed = seed0 + index as u64;
        let trainer = DivergeTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
        )?;
        let mut game = template.clone();
        game.record_events = false;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_stage(&trainer, &mut rng)?;
        while game.next() {
            game.run_stage(&trainer, &mut rng)?;
        }
        game.on_simulation_end(&trainer, &mut rng)?;

        let (rows, st) = trainer.take_outputs();
        for r in &rows {
            writeln!(
                dec_out,
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.2},{:.2},{:.2},{},{:.2},{:.2},{:.2},{}",
                seed,
                r.turn,
                deck_tag,
                r.vital,
                r.max_vital,
                r.motivation,
                r.checkpoint_gap,
                u8::from(r.camp),
                u8::from(r.friend_avail),
                u8::from(r.ill_fat),
                r.guardrail,
                r.hand_plain,
                r.hand_distilled,
                r.search_chosen,
                r.delta_q_plain,
                r.se_plain,
                r.delta_off_plain,
                u8::from(r.plain_elim),
                r.delta_q_distilled,
                r.se_distilled,
                r.delta_off_distilled,
                u8::from(r.distilled_elim),
            )?;
        }
        total_rows += rows.len();

        let uma = game.uma();
        let score = uma.calc_score()?;
        let pt = uma.total_pt()?;
        let stat_cap_hits = uma
            .five_status
            .iter()
            .zip(uma.five_status_limit.iter())
            .filter(|&(&v, &lim)| v >= lim)
            .count();
        let stat_total: i32 = uma.five_status.iter().sum();
        let friend_used = game.friend.out_used.iter().filter(|&&u| u).count();
        let friend_turns: String = st
            .friend_turns
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join("|");
        writeln!(
            sum_out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            seed,
            deck_tag,
            score,
            pt,
            uma.skill_pt,
            game.turn(),
            stat_cap_hits,
            stat_total,
            st.vital_near_cap_turns,
            st.vital_waste_est,
            st.cp23_reach_turn.unwrap_or(-1),
            st.cp47_reach_turn.unwrap_or(-1),
            st.cp67_reach_turn.unwrap_or(-1),
            st.cp23_min_lv.unwrap_or(-1),
            st.cp47_min_lv.unwrap_or(-1),
            st.cp67_min_lv.unwrap_or(-1),
            friend_used,
            friend_turns,
            st.pre_camp1_vital.unwrap_or(-1),
            st.pre_camp2_vital.unwrap_or(-1),
            st.pre_camp3_vital.unwrap_or(-1),
        )?;
        dec_out.flush()?;
        sum_out.flush()?;
    }
    eprintln!(
        "# diverge done: deck_tag={deck_tag} games={games} rows={total_rows} elapsed={:.1}s out={}",
        started.elapsed().as_secs_f64(),
        out_path.display()
    );
    Ok(())
}
