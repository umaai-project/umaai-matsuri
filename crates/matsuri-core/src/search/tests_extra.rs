//! 搜索核心测试（后半：Race / D-ARC / SH）

use super::darc::PairedQuantileSh;
use super::*;
use crate::game::Stage;

/// 自选比赛义务门控按 `left <= need + 2` 临近触发，`left > need + 2` 不误触
#[test]
fn darc_obligation_gate_respects_slack() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer =
        MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1)).expect("trainer");
    let mut game = crate::testing::sample_game_with_uma(102102);
    let free = &game.base.uma.free_races[1];
    let eligible_turns: Vec<i32> = (free.start_turn as i32..=free.end_turn as i32)
        .filter(|&t| free.mask.contains_turn(t))
        .collect();
    let need = free.count as usize;
    assert!(
        eligible_turns.len() > need + DARC_OBLIGATION_SLACK as usize,
        "第二自选赛区间应有足够可赛回合覆盖 slack 边界"
    );

    // 恰好 left == need + 2（倒数第 need + 2 个可赛回合）：应触发 obligation_pending
    let tight_turn = eligible_turns[eligible_turns.len() - (need + DARC_OBLIGATION_SLACK as usize)];
    game.turn = tight_turn;
    let (p_need, p_left) = game.free_race_progress().expect("应处于自选赛义务区间");
    assert_eq!(p_left, p_need + DARC_OBLIGATION_SLACK);
    assert!(game.is_obligation_pending(DARC_OBLIGATION_SLACK));
    let tight_gate = trainer.build_gate(&game);
    assert!(tight_gate.obligation_pending);
    assert!(!tight_gate.is_safe());

    // 恰好 left == need + 3（宽容度外 1 个可赛回合）：不应触发 obligation_pending
    let slack_turn =
        eligible_turns[eligible_turns.len() - (need + DARC_OBLIGATION_SLACK as usize + 1)];
    game.turn = slack_turn;
    let (p_need, p_left) = game.free_race_progress().expect("仍处于自选赛义务区间");
    assert_eq!(p_left, p_need + DARC_OBLIGATION_SLACK + 1);
    assert!(!game.is_obligation_pending(DARC_OBLIGATION_SLACK));
    let relaxed_gate = trainer.build_gate(&game);
    assert!(!relaxed_gate.obligation_pending);
}

/// 默认配置为 `Race` + `APEX` + `8192`，且显式 `scheme = Ucb, apex/darc = false` 路径与 Wave 3 逐位一致
#[test]
fn sh_disabled_ucb_bitwise_identical_to_wave3() {
    let default_cfg = MatsuriConfig::default();
    assert_eq!(default_cfg.search.scheme, SearchSchemeKind::Race);
    assert!(default_cfg.search.apex.enabled);
    assert!(!default_cfg.search.darc.enabled);
    assert_eq!(default_cfg.search.search_n, 8192);

    let mut cfg = default_cfg;
    cfg.search.scheme = SearchSchemeKind::Ucb;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.search_n = 8;
    let mut search_cfg = SearchConfig::default().with_search_n(8);
    search_cfg.search_group_size = 1024;
    let t1 = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone()).expect("t1");
    let t2 = MatsuriSearchTrainer::new(cfg, search_cfg).expect("t2");
    assert_eq!(t1.search.config().scheme, SearchScheme::Ucb);
    assert_eq!(t1.search.config().search_group_size, 1024);

    let mut game = crate::testing::sample_game();
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![Action::Train(0), Action::Train(4), Action::Rest];

    let mut rng1 = StdRng::seed_from_u64(7701);
    let mut rng2 = StdRng::seed_from_u64(7701);
    let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
    let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
    assert_eq!(c1, c2);
    assert_eq!(t1.last_search(), t2.last_search());
}

/// `Sh` 教诲直传 Top-32 进引擎 SH：即使 `hand_index` 早轮淘汰，仍完整保留在 `SearchSummary` 供 `LuckTracker` 解析
#[test]
fn sh_advice_preserves_eliminated_hand_index_for_luck_tracker() {
    let mut game = crate::testing::sample_game();
    game.turn = 23;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.apply_window_fusion(2).expect("year2 fusion");
    let actions: Vec<Action> = game
        .assignment_candidates()
        .into_iter()
        .map(Action::AssignAdvice)
        .collect();
    assert_eq!(actions.len(), 120);

    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Sh;
    cfg.search.apex.enabled = false;
    cfg.search.search_n = 20;
    let mut search_cfg = SearchConfig::default().with_search_n(20);
    search_cfg.search_group_size = 1024;
    let trainer = MatsuriSearchTrainer::new(cfg, search_cfg).expect("sh advice trainer");
    assert_eq!(trainer.search.config().search_group_size, SH_GROUP_ALIGN);
    assert_eq!(trainer.search.config().scheme, SearchScheme::sh(20));

    let mut rng = StdRng::seed_from_u64(7702);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("sh advice");
    let summary = trainer.last_search().expect("summary");
    assert_eq!(summary.chosen, chosen);
    assert_eq!(
        summary.candidates.len(),
        ADVICE_COARSE_TOPK,
        "SH 教诲应保留全部 Top-32 候选（含早轮淘汰项）"
    );
    let hand_cand = summary
        .candidates
        .iter()
        .find(|c| c.index == summary.hand_index)
        .expect("hand_index 必须可从 SH 摘要中解析");
    assert!(hand_cand.official_score.is_finite() && hand_cand.official_score > 0.0);
    assert!(hand_cand.n > 0);
    let min_n = summary.candidates.iter().map(|c| c.n).min().unwrap_or(0);
    let max_n = summary.candidates.iter().map(|c| c.n).max().unwrap_or(0);
    assert!(
        max_n > min_n,
        "SH 应产生逐轮淘汰（max_n={max_n}, min_n={min_n}）"
    );
    let chosen_cand = summary
        .candidates
        .iter()
        .find(|c| c.index == chosen)
        .expect("chosen cand");
    assert_eq!(chosen_cand.n, max_n, "中选动作必须来自终局存活集");
}

/// `PairedQuantileSh` 首轮冻结 `lambda`，`lambda == 0` 与均值 SH 逐位一致，`lambda > 0` 跳过 `final_z` 并写入 `DarcTrace`
#[test]
fn paired_quantile_sh_freezes_lambda_after_round_zero() {
    let mut game = crate::testing::sample_game();
    // T14 远离 T23 检查点视界（> DARC_GATE_HORIZON=6）且 >= min_turn(12)，安全门控放行
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Train(3),
        Action::Train(4),
        Action::Rest,
    ];

    // 1. 直接校验 PairedQuantileSh 首轮冻结：后续轮次即便 terminal_results 变化，lambda 绝不漂移
    let mut cfg_freeze = MatsuriConfig::default();
    cfg_freeze.search.scheme = SearchSchemeKind::Sh;
    cfg_freeze.search.search_n = 12;
    cfg_freeze.search.apex.enabled = false;
    cfg_freeze.search.darc.enabled = true;
    let t_freeze = MatsuriSearchTrainer::new(cfg_freeze, SearchConfig::default().with_search_n(12))
        .expect("t_freeze");
    t_freeze.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.0),
        sigma_rem: Some(1500.0),
    }));
    let idx_map = [0usize, 1, 2, 3];
    let mut ranker = PairedQuantileSh::new(
        &t_freeze.scope,
        &t_freeze.offline_luck,
        &t_freeze.external_luck,
        &game,
        DecisionSurface::Train,
        &idx_map,
        0,
    );
    let mut ar = vec![umasim::search::ActionResult::new(); 4];
    let mut tr = vec![MatsuriTerminalStats::default(); 4];
    let mut ordered = vec![Vec::new(); 4];
    for (i, base) in [1000.0, 1020.0, 990.0, 980.0].into_iter().enumerate() {
        for k in 0..4 {
            let s = base + k as f64 * (if i == 1 { 40.0 } else { 5.0 });
            ar[i].add(s);
            tr[i].official_score.add(s);
            ordered[i].push(Some(s));
        }
    }
    let view0 = ShRoundView {
        round: 0,
        n_planned: 4,
        alive: &[0, 1, 2, 3],
        action_results: &ar,
        terminal_results: &tr,
        ordered_scores: &ordered,
        radical_factor: 0.0,
    };
    let r0 = ranker.rank_round(&view0).expect("round 0");
    assert!(
        !r0.apply_mean_racing_guards,
        "lambda > 0 应关闭纯均值 racing 守卫"
    );
    let frozen_r0 = ranker.frozen.expect("round 0 必须冻结上下文");
    assert!(frozen_r0.lambda > 0.0);

    // 改写外部运气后跑第 1 轮，验证已冻结上下文纹丝不动
    t_freeze.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(-5.0),
        sigma_rem: Some(100.0),
    }));
    let view1 = ShRoundView {
        round: 1,
        n_planned: 8,
        alive: &r0.ordered_alive[..2],
        action_results: &ar,
        terminal_results: &tr,
        ordered_scores: &ordered,
        radical_factor: 0.0,
    };
    let r1 = ranker.rank_round(&view1).expect("round 1");
    assert!(!r1.apply_mean_racing_guards);
    let frozen_r1 = ranker.frozen.expect("round 1 冻结上下文");
    assert_eq!(frozen_r0.lambda, frozen_r1.lambda);
    assert_eq!(frozen_r0.z_luck, frozen_r1.z_luck);
    assert_eq!(frozen_r0.sigma_rem, frozen_r1.sigma_rem);

    // 2. lambda == 0 与纯均值 SH（radical=0）逐位一致
    let mut cfg_mean_sh = MatsuriConfig::default();
    cfg_mean_sh.search.scheme = SearchSchemeKind::Sh;
    cfg_mean_sh.search.search_n = 12;
    cfg_mean_sh.search.apex.enabled = false;
    cfg_mean_sh.search.darc.enabled = false;
    let mut sc_mean = SearchConfig::default().with_search_n(12);
    sc_mean.radical_factor_max = 0.0;
    let t_mean = MatsuriSearchTrainer::new(cfg_mean_sh, sc_mean).expect("t_mean");

    let mut cfg_darc_zero = MatsuriConfig::default();
    cfg_darc_zero.search.scheme = SearchSchemeKind::Sh;
    cfg_darc_zero.search.search_n = 12;
    cfg_darc_zero.search.apex.enabled = false;
    cfg_darc_zero.search.darc.enabled = true;
    cfg_darc_zero.search.darc.lambda_max = 0.0;
    let t_darc_zero =
        MatsuriSearchTrainer::new(cfg_darc_zero, SearchConfig::default().with_search_n(12))
            .expect("t_darc_zero");

    let mut rng_m = StdRng::seed_from_u64(7703);
    let mut rng_z = StdRng::seed_from_u64(7703);
    let cm = t_mean
        .select_action(&game, &actions, &mut rng_m)
        .expect("mean sh");
    let cz = t_darc_zero
        .select_action(&game, &actions, &mut rng_z)
        .expect("darc zero sh");
    assert_eq!(
        cm, cz,
        "lambda == 0 的 PairedQuantileSh 必须与均值 SH 逐位一致"
    );
    let trace_z = t_darc_zero
        .last_search()
        .expect("summary_z")
        .darc
        .expect("trace_z");
    assert_eq!(trace_z.lambda, 0.0);
    assert!(!trace_z.flipped);

    // 3. lambda > 0 端到端产出完整 DarcTrace
    let mut cfg_darc_pos = MatsuriConfig::default();
    cfg_darc_pos.search.scheme = SearchSchemeKind::Sh;
    cfg_darc_pos.search.search_n = 12;
    cfg_darc_pos.search.apex.enabled = false;
    cfg_darc_pos.search.darc.enabled = true;
    let t_darc_pos =
        MatsuriSearchTrainer::new(cfg_darc_pos, SearchConfig::default().with_search_n(12))
            .expect("t_darc_pos");
    t_darc_pos.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.0),
        sigma_rem: Some(1500.0),
    }));
    let mut rng_p = StdRng::seed_from_u64(7704);
    t_darc_pos
        .select_action(&game, &actions, &mut rng_p)
        .expect("darc pos sh");
    let trace_p = t_darc_pos
        .last_search()
        .expect("summary_p")
        .darc
        .expect("trace_p");
    assert!(trace_p.lambda > 0.0);
    assert_eq!(trace_p.z_luck, Some(2.0));
    assert_eq!(trace_p.sigma_rem, Some(1500.0));
    assert!(trace_p.chosen_ucvar.is_finite());
    assert!(trace_p.chosen_objective.is_finite());
}

/// D-ARC + SH 相对 D-ARC + Uniform 在多候选搜索下总 rollout 预算下降 >= 50%
#[test]
fn paired_quantile_sh_rollout_budget_reduction() {
    let mut game = crate::testing::sample_game();
    // T14 安全门控放行，lambda > 0 走严格配对减半
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    // 12 个候选（5 普通训练 + 5 稽古 + 休息 + 外出），模拟真实 Train 宽度
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Train(3),
        Action::Train(4),
        Action::ActTrain(0),
        Action::ActTrain(1),
        Action::ActTrain(2),
        Action::ActTrain(3),
        Action::ActTrain(4),
        Action::Rest,
        Action::NormalOuting,
    ];

    let mut cfg_unif = MatsuriConfig::default();
    cfg_unif.search.scheme = SearchSchemeKind::Ucb;
    cfg_unif.search.search_n = 16;
    cfg_unif.search.apex.enabled = false;
    cfg_unif.search.darc.enabled = true;
    let t_unif = MatsuriSearchTrainer::new(cfg_unif, SearchConfig::default().with_search_n(16))
        .expect("t_unif")
        .with_unbiased_eval_n(0);

    let mut cfg_sh = MatsuriConfig::default();
    cfg_sh.search.scheme = SearchSchemeKind::Sh;
    cfg_sh.search.search_n = 16;
    cfg_sh.search.apex.enabled = false;
    cfg_sh.search.darc.enabled = true;
    let t_sh = MatsuriSearchTrainer::new(cfg_sh, SearchConfig::default().with_search_n(16))
        .expect("t_sh")
        .with_unbiased_eval_n(0);

    t_unif.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.0),
        sigma_rem: Some(1500.0),
    }));
    t_sh.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.0),
        sigma_rem: Some(1500.0),
    }));

    let mut rng_u = StdRng::seed_from_u64(7705);
    let mut rng_s = StdRng::seed_from_u64(7705);
    t_unif
        .select_action(&game, &actions, &mut rng_u)
        .expect("darc uniform");
    t_sh.select_action(&game, &actions, &mut rng_s)
        .expect("darc sh");

    let unif_planned = t_unif.last_health().expect("unif health").planned;
    let sh_planned = t_sh.last_health().expect("sh health").planned;
    assert_eq!(unif_planned, actions.len() * 16);
    assert!(
        sh_planned * 2 <= unif_planned,
        "D-ARC + SH 总 rollout ({sh_planned}) 应相对 D-ARC + Uniform ({unif_planned}) 下降 >= 50%"
    );
}

/// `Race` 确定性、单次决策 RNG 消耗、`SearchSummary` / `hand_index` 合法性与 `OrderedRollouts`
#[test]
fn race_deterministic_single_rng_draw_and_summary_contract() {
    let mut game = crate::testing::sample_game();
    game.turn = 32;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Rest,
    ];

    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = RACE_INIT_N;
    let mut sc = SearchConfig::default().with_search_n(RACE_INIT_N);
    sc.record_ordered_rollouts = true;

    let t1 = MatsuriSearchTrainer::new(cfg.clone(), sc.clone()).expect("t1");
    let t2 = MatsuriSearchTrainer::new(cfg, sc).expect("t2");

    let mut rng1 = StdRng::seed_from_u64(8801);
    let mut rng2 = StdRng::seed_from_u64(8801);
    let mut probe = StdRng::seed_from_u64(8801);

    let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
    let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
    assert_eq!(c1, c2, "Race 同种子决策必须逐位确定性一致");
    assert_eq!(t1.last_search(), t2.last_search(), "Race 摘要必须完全一致");

    probe.next_u64();
    assert_eq!(
        rng1.next_u64(),
        probe.next_u64(),
        "Race 必须严格只消耗 1 次 decision RNG"
    );

    let summary = t1.last_search().expect("summary");
    assert_eq!(summary.chosen, c1);
    assert_eq!(summary.candidates.len(), actions.len());
    assert!(
        summary
            .candidates
            .iter()
            .any(|c| c.index == summary.hand_index),
        "hand_index 必须可在 candidates 中解析"
    );
    for c in &summary.candidates {
        assert!(c.n >= RACE_INIT_N as u32);
        assert!(c.score.is_finite());
        assert!(c.official_score.is_finite() && c.official_score > 0.0);
    }

    let ordered = t1
        .last_ordered()
        .expect("开启 record_ordered_rollouts 应填充 OrderedRollouts");
    assert_eq!(ordered.per_candidate.len(), actions.len());
    for (i, row) in ordered.per_candidate.iter().enumerate() {
        assert_eq!(row.len(), summary.candidates[i].n as usize);
    }
}

/// `Race` 配对统计显著性淘汰：明显劣势候选在首轮 64 局即被淘汰，提前终止节省预算
#[test]
fn race_eliminates_dominated_candidate_and_early_stops() {
    let mut game = crate::testing::sample_game();
    game.turn = 32;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![Action::Train(0), Action::Train(1), Action::Rest];

    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 512;
    let sc = SearchConfig::default().with_search_n(512);
    let trainer = MatsuriSearchTrainer::new(cfg, sc).expect("trainer");

    let mut rng = StdRng::seed_from_u64(8802);
    let out = trainer
        .run_race_search(
            &trainer.search,
            &game,
            &actions,
            &mut rng,
            |_g, action, seed| {
                // 共享噪声模拟 CRN：动作 0 显著领先动作 1 (+500) 与动作 2 (+2000)
                let noise = ((seed % 1000) as f64) - 500.0;
                let bonus = match action {
                    Action::Train(0) => 85_000.0,
                    Action::Train(1) => 84_500.0,
                    _ => 83_000.0,
                };
                Ok(RolloutOutcome {
                    score: bonus + noise,
                    terminal: MatsuriTerminal::of(_g),
                })
            },
        )
        .expect("synthetic race");

    assert_eq!(out.best_action_idx, 0, "头名必须为动作 0");
    assert_eq!(
        out.action_results[0].count(),
        RACE_INIT_N as u32,
        "仅剩 1 个存活候选时应在首轮 64 局即早停"
    );
    assert_eq!(out.action_results[1].count(), RACE_INIT_N as u32);
    assert_eq!(out.action_results[2].count(), RACE_INIT_N as u32);
}

/// `Race` 在 Advice 决策面保留全部 Top-32 候选与 `hand_index`，并可对 Event 决策面运行
#[test]
fn race_advice_and_event_surfaces() {
    let mut advice_game = crate::testing::sample_game();
    advice_game.turn = 23;
    advice_game.plan = advice_game.derive_plan();
    advice_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    advice_game.apply_window_fusion(2).expect("year2 fusion");
    let advice_actions: Vec<Action> = advice_game
        .assignment_candidates()
        .into_iter()
        .map(Action::AssignAdvice)
        .collect();

    let mut cfg = advice_game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 16;
    let trainer =
        MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(16)).expect("race");
    let mut rng = StdRng::seed_from_u64(8803);
    let mut probe = StdRng::seed_from_u64(8803);
    let chosen = trainer
        .select_action(&advice_game, &advice_actions, &mut rng)
        .expect("race advice");
    probe.next_u64();
    assert_eq!(rng.next_u64(), probe.next_u64());
    let summary = trainer.last_search().expect("advice summary");
    assert_eq!(summary.chosen, chosen);
    assert_eq!(summary.candidates.len(), advice_actions.len());
    assert!(
        summary
            .candidates
            .iter()
            .any(|c| c.index == summary.hand_index)
    );
    // 显式关闭 advice_full_race 时退回 Top-32 剪枝路径
    let mut pruned_cfg = advice_game.config.clone();
    pruned_cfg.search.scheme = SearchSchemeKind::Race;
    pruned_cfg.search.advice_full_race = false;
    pruned_cfg.search.search_n = 16;
    let pruned_trainer =
        MatsuriSearchTrainer::new(pruned_cfg, SearchConfig::default().with_search_n(16))
            .expect("race pruned");
    let mut pruned_rng = StdRng::seed_from_u64(8803);
    let _ = pruned_trainer
        .select_action(&advice_game, &advice_actions, &mut pruned_rng)
        .expect("race advice pruned");
    assert_eq!(
        pruned_trainer
            .last_search()
            .expect("pruned summary")
            .candidates
            .len(),
        ADVICE_COARSE_TOPK
    );
    // search_n > ADVICE_RACE_COARSE_N 时触发两阶段调引擎粗筛（全扫 n=16 → Top-24 + 保送 hand_index → 引擎 Race）
    let mut two_stage_cfg = advice_game.config.clone();
    two_stage_cfg.search.scheme = SearchSchemeKind::Race;
    two_stage_cfg.search.advice_full_race = true;
    two_stage_cfg.search.search_n = 64;
    let two_stage_trainer =
        MatsuriSearchTrainer::new(two_stage_cfg, SearchConfig::default().with_search_n(64))
            .expect("race two-stage");
    let mut ts_rng = StdRng::seed_from_u64(8805);
    let mut ts_probe = StdRng::seed_from_u64(8805);
    let ts_chosen = two_stage_trainer
        .select_action(&advice_game, &advice_actions, &mut ts_rng)
        .expect("race advice two-stage");
    ts_probe.next_u64();
    assert_eq!(ts_rng.next_u64(), ts_probe.next_u64());
    let ts_summary = two_stage_trainer.last_search().expect("two-stage summary");
    assert_eq!(ts_summary.chosen, ts_chosen);
    assert!(ts_summary.candidates.len() <= ADVICE_RACE_COARSE_KEEP + 1);
    assert!(
        ts_summary
            .candidates
            .iter()
            .any(|c| c.index == ts_summary.hand_index)
    );

    // Event 决策面
    let mut event_game = crate::testing::sample_game();
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    let event = EventData {
        id: 999_004,
        name: "Race 事件测试".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [20, 0, 0, 0, 0, 10],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 20,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };
    event_game.set_pending_events(vec![event.clone()]);
    let mut rng_ev = StdRng::seed_from_u64(8804);
    let mut probe_ev = StdRng::seed_from_u64(8804);
    let ev_chosen = trainer
        .select_event_choice(&event_game, &event, &event.choices, &mut rng_ev)
        .expect("race event");
    probe_ev.next_u64();
    assert_eq!(rng_ev.next_u64(), probe_ev.next_u64());
    let ev_summary = trainer.last_search().expect("event summary");
    assert_eq!(ev_summary.chosen, ev_chosen);
    assert_eq!(ev_summary.candidates.len(), 2);
    assert!(
        ev_summary
            .candidates
            .iter()
            .any(|c| c.index == ev_summary.hand_index)
    );
}

/// `Race + D-ARC` 当 `lambda == 0` 时与纯均值 `Race`（`radical=0`）逐位一致
#[test]
fn race_darc_lambda_zero_matches_mean_race() {
    let mut game = crate::testing::sample_game();
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Rest,
    ];

    let mut cfg_mean = MatsuriConfig::default();
    cfg_mean.search.scheme = SearchSchemeKind::Race;
    cfg_mean.search.search_n = RACE_INIT_N;
    cfg_mean.search.apex.enabled = false;
    cfg_mean.search.darc.enabled = false;
    let mut sc_mean = SearchConfig::default().with_search_n(RACE_INIT_N);
    sc_mean.radical_factor_max = 0.0;
    let t_mean = MatsuriSearchTrainer::new(cfg_mean, sc_mean).expect("t_mean");

    let mut cfg_darc = MatsuriConfig::default();
    cfg_darc.search.scheme = SearchSchemeKind::Race;
    cfg_darc.search.search_n = RACE_INIT_N;
    cfg_darc.search.apex.enabled = false;
    cfg_darc.search.darc.enabled = true;
    cfg_darc.search.darc.lambda_max = 0.0;
    let t_darc =
        MatsuriSearchTrainer::new(cfg_darc, SearchConfig::default().with_search_n(RACE_INIT_N))
            .expect("t_darc");

    let mut rng_m = StdRng::seed_from_u64(8901);
    let mut rng_d = StdRng::seed_from_u64(8901);
    let cm = t_mean
        .select_action(&game, &actions, &mut rng_m)
        .expect("mean race");
    let cd = t_darc
        .select_action(&game, &actions, &mut rng_d)
        .expect("darc0 race");
    assert_eq!(
        cm, cd,
        "lambda == 0 的 Race + D-ARC 必须与纯均值 Race 逐位一致"
    );
    assert_eq!(rng_m.next_u64(), rng_d.next_u64());
    let trace = t_darc
        .last_search()
        .expect("summary")
        .darc
        .expect("darc trace");
    assert_eq!(trace.lambda, 0.0);
    assert!(!trace.flipped);
}

/// `Race + D-ARC`（`lambda > 0`）：保护高右尾候选不被均值检验误杀，同时淘汰劣势候选，终局仅在同 `n` 存活集裁决
#[test]
fn race_darc_protects_right_tail_and_picks_from_survivors() {
    let mut game = crate::testing::sample_game();
    // T14 安全门控放行
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = [Action::Train(0), Action::Train(1), Action::Rest];

    let mut cfg = MatsuriConfig::default();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 256;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = true;
    cfg.search.darc.lambda_max = 0.50;
    cfg.search.darc.delta_ratio = 0.50;
    let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(256))
        .expect("race darc")
        .with_unbiased_eval_n(0);
    trainer.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.5),
        sigma_rem: Some(2000.0),
    }));

    let index_map = [0usize, 1, 2];
    let mut rng = StdRng::seed_from_u64(8902);
    let (out, decision) = trainer
        .run_race_with_darc(
            &trainer.search,
            &game,
            actions.len(),
            &mut rng,
            DecisionSurface::Train,
            &index_map,
            0,
            |g, index, seed| {
                let common = ((seed % 400) as f64) - 200.0;
                let bucket = seed % 10;
                let score = match index {
                    // 候选 0：稳健均值 85,000（均值头名）
                    0 => 85_000.0 + common,
                    // 候选 1：均值略低（约 84,840，80% 场合 -400、20% 场合 +1200），纯均值显著落后但右尾 UCVaR 极高
                    1 => {
                        let tail = if bucket < 2 { 1200.0 } else { -400.0 };
                        85_000.0 + common + tail
                    }
                    // 候选 2：均值与右尾均显著劣势，受 α·n >= 16 尾样本护栏影响于 n=128 淘汰
                    _ => 82_000.0 + common,
                };
                Ok(RolloutOutcome {
                    score,
                    terminal: MatsuriTerminal::of(g),
                })
            },
        )
        .expect("race darc inner");
    let trace = decision.trace.expect("darc trace");

    assert_eq!(
        out.action_results[2].count(),
        128,
        "α=0.15 时首轮 64 局尾样本 9.6 < 16 跳过淘汰，劣势候选 2 应在 n=128 淘汰"
    );
    assert_eq!(
        out.action_results[0].count(),
        256,
        "均值头名候选 0 应存活至满额"
    );
    assert_eq!(
        out.action_results[1].count(),
        256,
        "高右尾候选 1 应受 IF-Paired J-Race 保护不被均值淘汰，与候选 0 同 n 存活至终局"
    );
    assert_eq!(
        decision.picked, 1,
        "终局同 n 存活集 D-ARC 裁决应翻选高右尾候选 1"
    );
    assert_eq!(out.best_action_idx, 1);
    assert!(trace.flipped, "DarcTrace 应记录相对均值头名的翻转");
    assert_eq!(trace.engine_pick, 0);
    assert!(trace.lambda > 0.0);
    let probe = trainer
        .probe
        .lock()
        .expect("probe lock")
        .pop()
        .expect("race probe");
    assert_eq!(probe.sh_rounds, vec![vec![0, 1, 2], vec![0, 1], vec![0, 1]]);
    assert_eq!(probe.planned, vec![256, 256, 128]);
    assert_eq!(probe.succeeded, probe.planned);
    assert_eq!(probe.failed, vec![0; 3]);
    assert_eq!(probe.best_action_idx, 1);
    let mut control_rng = StdRng::seed_from_u64(8902);
    control_rng.next_u64();
    assert_eq!(rng.next_u64(), control_rng.next_u64());
}

/// `Race` 与 `Sh`（开/关 D-ARC）均准确填充 `paired_se` 与 `eliminated`（含末轮同 `n` 被淘汰者）
#[test]
fn race_and_sh_populate_paired_se_and_eliminated() {
    let mut game = crate::testing::sample_game();
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Train(3),
        Action::Train(4),
        Action::Rest,
    ];

    // 1. Race 末轮淘汰亚军与 chosen 同 n（均为 RACE_INIT_N = 64）时，仍准确标记 eliminated == true
    for darc_enabled in [false, true] {
        let mut cfg = game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.search_n = 512;
        cfg.search.apex.enabled = false;
        cfg.search.darc.enabled = darc_enabled;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(512))
            .expect("race trainer")
            .with_unbiased_eval_n(0);
        let mut rng = StdRng::seed_from_u64(9001);
        let synth_actions = vec![Action::Train(0), Action::Train(1), Action::Rest];
        let out = trainer
            .run_race_search(
                &trainer.search,
                &game,
                &synth_actions,
                &mut rng,
                |g, action, seed| {
                    let common = ((seed % 1000) as f64) - 500.0;
                    // 加入微小非零配对噪声使 paired_se > 0 且确定淘汰
                    let jitter = ((seed % 7) as f64) - 3.0;
                    let score = match action {
                        Action::Train(0) => 85_000.0 + common,
                        Action::Train(1) => 84_500.0 + common + jitter,
                        _ => 83_000.0 + common - jitter,
                    };
                    Ok(RolloutOutcome {
                        score,
                        terminal: MatsuriTerminal::of(g),
                    })
                },
            )
            .expect("synthetic race");
        trainer.finish_search(
            &out,
            |pos| pos,
            |idx| synth_actions[idx].decision_label(),
            ChoiceMeta {
                chosen: out.best_action_idx,
                hand_index: 0,
                unbiased_official_score: None,
                darc: None,
                display_baseline: None,
                extra_candidate: None,
            },
        );
        let summary = trainer.last_search().expect("race summary");
        assert!(summary.display_baseline.is_none());
        assert_eq!(summary.chosen, 0);
        assert_eq!(summary.candidates[0].n, RACE_INIT_N as u32);
        assert_eq!(summary.candidates[1].n, RACE_INIT_N as u32);
        assert_eq!(summary.candidates[2].n, RACE_INIT_N as u32);
        assert!(
            !summary.candidates[0].eliminated,
            "chosen 恒不为 eliminated"
        );
        assert!(
            summary.candidates[0].paired_se.is_none(),
            "chosen 自身 paired_se 为 None"
        );
        assert!(
            summary.candidates[1].eliminated,
            "darc={darc_enabled}: 末轮同 n 被淘汰亚军必须标 eliminated == true"
        );
        assert!(
            summary.candidates[2].eliminated,
            "darc={darc_enabled}: 末轮同 n 被淘汰者必须标 eliminated == true"
        );
        for pos in [1, 2] {
            let se = summary.candidates[pos]
                .paired_se
                .expect("非 chosen 候选应填充 paired_se");
            assert!(se.is_finite() && se > 0.0, "paired_se 应为有限正值");
        }
    }

    // 2. Sh（开/关 D-ARC）：6 候选多轮淘汰，验证 finalists 为 false、淘汰项为 true、paired_se 完整
    for darc_enabled in [false, true] {
        let mut cfg = game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Sh;
        cfg.search.search_n = 16;
        cfg.search.apex.enabled = false;
        cfg.search.darc.enabled = darc_enabled;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(16))
            .expect("sh trainer")
            .with_unbiased_eval_n(0);
        let mut rng = StdRng::seed_from_u64(9002);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("sh select");
        let summary = trainer.last_search().expect("sh summary");
        assert!(summary.display_baseline.is_none());
        assert_eq!(summary.chosen, chosen);
        let eliminated_count = summary.candidates.iter().filter(|c| c.eliminated).count();
        let survivor_count = summary.candidates.iter().filter(|c| !c.eliminated).count();
        assert!(
            eliminated_count > 0,
            "darc={darc_enabled}: SH 6 候选应存在淘汰项"
        );
        assert!(
            (1..=2).contains(&survivor_count),
            "darc={darc_enabled}: SH 终局存活集应为 1..=2，实得 {survivor_count}"
        );
        for cand in &summary.candidates {
            if cand.index == chosen {
                assert!(!cand.eliminated, "chosen 恒为未淘汰");
                assert!(cand.paired_se.is_none(), "chosen 自身 paired_se 应为 None");
            } else {
                let se = cand
                    .paired_se
                    .expect("darc={darc_enabled}: SH 应无条件记录有序样本并填充 paired_se");
                assert!(se.is_finite() && se >= 0.0);
            }
        }
    }
}

/// 事件搜索（2 选 1 / 3 选 1，含 Race 与关闭 D-ARC 的 Ucb）填充 `display_baseline` 且不改主 RNG / 选优结果
#[test]
fn event_noop_display_baseline_preserves_choice_and_rng() {
    let mut event_game = crate::testing::sample_game();
    event_game.turn = 10;
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    event_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);

    let event_two = EventData {
        id: 999_101,
        name: "测试二选事件".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [25, 0, 0, 0, 0, 15],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 20,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };
    let event_three = EventData {
        id: 999_102,
        name: "测试三选事件".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [25, 0, 0, 0, 0, 15],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 20,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [0, 0, 20, 0, 0, 10],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };

    for (scheme, darc_enabled) in [
        (SearchSchemeKind::Race, true),
        (SearchSchemeKind::Ucb, false),
    ] {
        let mut cfg = MatsuriConfig::default();
        cfg.search.scheme = scheme;
        cfg.search.search_n = 8;
        cfg.search.apex.enabled = false;
        cfg.search.darc.enabled = darc_enabled;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(8))
            .expect("event trainer")
            .with_unbiased_eval_n(0);

        for (seed, event) in [(9101u64, &event_two), (9102u64, &event_three)] {
            let mut g = event_game.clone();
            g.set_pending_events(vec![event.clone()]);
            let mut rng = StdRng::seed_from_u64(seed);
            let mut probe = StdRng::seed_from_u64(seed);
            let chosen = trainer
                .select_event_choice(&g, event, &event.choices, &mut rng)
                .expect("event search");
            probe.next_u64();
            assert_eq!(
                rng.next_u64(),
                probe.next_u64(),
                "事件 no-op 基准不得额外消费主 RNG"
            );
            let summary = trainer.last_search().expect("event summary");
            assert_eq!(summary.chosen, chosen);
            let disp_base = summary
                .display_baseline
                .expect("事件搜索应填充 display_baseline");
            assert!(disp_base.is_finite());
            assert!(
                (summary.baseline
                    - umaai::decision::weighted_baseline(
                        &summary
                            .candidates
                            .iter()
                            .map(|c| (c.score, c.n))
                            .collect::<Vec<_>>(),
                    ))
                .abs()
                    < 1e-9,
                "summary.baseline 原口径必须保持不变"
            );
            let chosen_cand = summary
                .candidates
                .iter()
                .find(|c| c.index == chosen)
                .expect("chosen cand");
            for cand in &summary.candidates {
                let rendered_diff = (cand.score - disp_base) - (chosen_cand.score - disp_base);
                let true_diff = cand.score - chosen_cand.score;
                assert!(
                    (rendered_diff - true_diff).abs() < 1e-9,
                    "展示基线平移必须严格保持全样本选项分差"
                );
            }
            // 与手工以同一 root_seed 计算的 no-op 基准逐位一致
            let ordered = trainer.last_ordered().expect("event ordered rollouts");
            let recomputed = trainer
                .compute_event_noop_baseline(
                    &g,
                    ordered.root_seed,
                    &ordered.per_candidate[chosen],
                    chosen_cand.score,
                )
                .expect("recomputed noop baseline");
            assert_eq!(disp_base.to_bits(), recomputed.to_bits());
        }
    }
}

/// 离线 `commit_offline_darc_luck` 在 D-ARC 翻选时 `total_regret == 0.0`（消除幽灵遗憾）
#[test]
fn offline_darc_flip_produces_zero_regret() {
    let mut game = crate::testing::sample_game();
    game.turn = 14;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();

    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 8;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = true;
    let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(8))
        .expect("trainer")
        .with_unbiased_eval_n(0);

    let actions = vec![Action::Train(0), Action::Train(1)];
    let mut action_results = vec![ActionResult::new(), ActionResult::new()];
    action_results[0].add(85_000.0);
    action_results[1].add(84_500.0);
    let mut terminal_results = vec![MatsuriTerminalStats::default(); 2];
    terminal_results[0].official_score.add(85_000.0);
    terminal_results[1].official_score.add(84_500.0);
    let out =
        SearchOutput::with_terminals_and_best(actions, action_results, terminal_results, 0.0, 1)
            .expect("synthetic search output");

    // 模拟 D-ARC 翻选：均值最优 85_000，D-ARC 选了候选 1（官方均分 84_500）
    let decision = DarcDecision {
        picked: 1,
        trace: None,
        hand_official: 84_000.0,
        best_official: 85_000.0,
        is_external: false,
    };
    trainer.commit_offline_darc_luck(&game, DecisionSurface::Train, &out, &decision, None);

    let snap = trainer
        .offline_luck
        .lock()
        .expect("offline_luck lock")
        .tracker
        .snapshot()
        .expect("应产出快照");
    assert_eq!(
        snap.total_regret, 0.0,
        "离线自博弈严格执行 AI 推荐（含 D-ARC 翻选），total_regret 必须为 0.0"
    );
}

/// 离线动态融合闭环：开启 `dynamic_fusion` 后 T23(20) / T47(6) 均走 `ChooseFusion` 搜索且零 rollout 失败
#[test]
fn dynamic_fusion_search_completes_cleanly_on_t23_and_t47() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 4;
    cfg.search.train = false;
    cfg.search.event = false;
    cfg.search.advice = true;
    cfg.search.dynamic_fusion = true;
    cfg.search.darc.enabled = false;
    let search_trainer =
        MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(4))
            .expect("dynamic fusion trainer");

    let mut game = crate::testing::sample_game().with_config(cfg);
    game.set_rule_master(42_000_001);
    let mut rng = StdRng::seed_from_u64(42_000_001);
    let mut seen_fusion_counts = Vec::new();
    loop {
        if game.stage == Stage::End
            && let Some(w) = game.plan.advice_window
            && game.is_fusion_window(w)
        {
            seen_fusion_counts.push((game.turn(), game.fusion_candidates(w).len()));
        }
        game.run_stage(&search_trainer, &mut rng)
            .expect("动态融合阶段推进不应报错");
        if let Some(health) = search_trainer.last_health() {
            assert_eq!(health.failed, 0, "动态融合搜索不应出现 rollout 失败");
        }
        if !game.next() {
            break;
        }
    }
    assert_eq!(
        seen_fusion_counts,
        vec![(23, 20), (47, 6)],
        "整局应完整经过 T23(20) 与 T47(6) 两个动态融合决策点"
    );
    assert!(
        game.advice_fused().iter().all(|&f| f != 0),
        "终局 5 槽应全部完成融合"
    );
}

/// SAU 关闭时 Race 与直接走引擎 `simulate_common_extract` 的结果逐位一致（回归基线）
#[test]
fn sau_disabled_race_matches_direct_engine_reference() {
    let mut game = crate::testing::sample_game();
    game.turn = 32;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Rest,
    ];
    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 32;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.sau.enabled = false;
    let trainer =
        MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(32)).expect("trainer");

    let mut ref_rng = StdRng::seed_from_u64(9901);
    let reference = trainer
        .search
        .search_indices_with_terminal(&game, actions.len(), &mut ref_rng, |g, index, seed| {
            trainer.search.simulate_common_extract(
                g,
                &actions[index],
                seed,
                seed,
                MatsuriTerminal::of,
            )
        })
        .expect("engine reference");

    let mut rng = StdRng::seed_from_u64(9901);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("race train");
    assert_eq!(chosen, reference.best_action_idx);
    let summary = trainer.last_search().expect("summary");
    assert_eq!(summary.chosen, chosen);
    assert_eq!(summary.candidates.len(), actions.len());
    for (pos, cand) in summary.candidates.iter().enumerate() {
        let expected = reference.action_results[pos].weighted_mean(reference.radical_factor);
        assert!(
            (cand.score - expected).abs() < 1e-9,
            "SAU 关闭时候选分必须与引擎参考一致：pos={pos} got={} expected={expected}",
            cand.score
        );
        assert_eq!(
            cand.official_score,
            reference.terminal_results[pos].official_score.mean()
        );
    }
}

/// SAU 开启时 rollout 分被覆写为 `U_τ(official_score)`，radical=0、pt_favor=1、D-ARC 不入场
#[test]
fn sau_enabled_scores_are_utility_and_summary_keeps_official_scale() {
    let mut game = crate::testing::sample_game();
    game.turn = 32;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Rest,
    ];
    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 8;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.sau.enabled = true;
    cfg.search.sau.target_score = 9000.0;
    let trainer = MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(8))
        .expect("sau trainer");
    assert_eq!(trainer.search.config().radical_factor_max, 0.0);
    assert_eq!(trainer.search.config().pt_favor_rate, 1.0);
    assert!(
        trainer.unbiased_eval.is_none(),
        "SAU 下不构造 D-ARC 无偏重估"
    );

    // 合成恒定 rollout：所有候选每局得分相同，加权均值应严格等于 U_τ(official)
    let official = MatsuriTerminal::of(&game).official_score;
    let expected_u = cfg.search.sau.utility(official);
    let mut syn_rng = StdRng::seed_from_u64(9902);
    let out = trainer
        .run_race_search(
            &trainer.search,
            &game,
            &actions,
            &mut syn_rng,
            |g, _a, _seed| {
                Ok(RolloutOutcome {
                    score: 123_456.0,
                    terminal: MatsuriTerminal::of(g),
                })
            },
        )
        .expect("synthetic race");
    for result in &out.action_results {
        let mean = result.weighted_mean(out.radical_factor);
        assert!(
            (mean - expected_u).abs() < 1e-9,
            "rollout 分数应覆写为效用：got={mean} expected={expected_u}"
        );
    }

    let mut rng = StdRng::seed_from_u64(9903);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("sau train");
    let summary = trainer.last_search().expect("summary");
    assert_eq!(summary.chosen, chosen);
    assert!(summary.darc.is_none(), "SAU 下不应产生 D-ARC trace");
    let expected_official_mean = umaai::decision::weighted_baseline(
        &summary
            .candidates
            .iter()
            .map(|c| (c.official_score, c.n))
            .collect::<Vec<_>>(),
    );
    assert!((summary.expected_score - expected_official_mean).abs() < 1e-9);
    let expected_u_mean = umaai::decision::weighted_baseline(
        &summary
            .candidates
            .iter()
            .map(|c| (c.score, c.n))
            .collect::<Vec<_>>(),
    );
    assert!((summary.baseline - expected_u_mean).abs() < 1e-9);
    let expected_sd = pooled_official_stdev(&summary.candidates);
    assert!((summary.baseline_stdev - expected_sd).abs() < 1e-9);
}

/// SAU 教诲粗筛返回 Top-48 影子集合，正式 Race 候选（扣除 hand 保送）全部落在影子里
#[test]
fn sau_advice_coarse_exposes_shadow_top48() {
    let mut game = crate::testing::sample_game();
    game.turn = 23;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.apply_window_fusion(2).expect("year2 fusion");
    let actions: Vec<Action> = game
        .assignment_candidates()
        .into_iter()
        .map(Action::AssignAdvice)
        .take(60)
        .collect();
    let mut cfg = game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.advice_full_race = true;
    cfg.search.search_n = 17;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.sau.enabled = true;
    cfg.search.sau.target_score = 9000.0;
    let trainer =
        MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(17)).expect("trainer");
    let coarse = trainer
        .advice_full_coarse
        .as_ref()
        .expect("coarse searcher");
    let hand_index = 0usize;
    let mut rng = StdRng::seed_from_u64(9904);
    let (subset, map, shadow) = trainer
        .coarse_filter_advice_full(coarse, &game, &actions, hand_index, &mut rng)
        .expect("coarse filter");
    let shadow = shadow.expect("SAU 粗筛必须返回影子集合");
    assert!(shadow.len() <= ADVICE_RACE_COARSE_SHADOW);
    assert_eq!(shadow.len(), actions.len().min(ADVICE_RACE_COARSE_SHADOW));
    assert!(subset.len() <= ADVICE_RACE_COARSE_KEEP + 1);
    assert_eq!(subset.len(), map.len());
    for &index in &map {
        assert!(
            index == hand_index || shadow.contains(&index),
            "正式 Race 候选（非 hand 保送）必须落在 Top48 影子集合内: {index}"
        );
    }
}

/// SAU 事件面同样使用效用分，且 `display_baseline` 不混入口径（置空）
#[test]
fn sau_event_uses_utility_and_clears_display_baseline() {
    let mut event_game = crate::testing::sample_game();
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    let event = EventData {
        id: 999_005,
        name: "SAU 事件测试".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [20, 0, 0, 0, 0, 10],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 20,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };
    event_game.set_pending_events(vec![event.clone()]);
    let mut cfg = event_game.config.clone();
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 8;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.sau.enabled = true;
    cfg.search.sau.target_score = 9000.0;
    let trainer =
        MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(8)).expect("trainer");
    let mut rng = StdRng::seed_from_u64(9905);
    let chosen = trainer
        .select_event_choice(&event_game, &event, &event.choices, &mut rng)
        .expect("sau event");
    let summary = trainer.last_search().expect("event summary");
    assert_eq!(summary.chosen, chosen);
    assert_eq!(summary.candidates.len(), 2);
    assert!(summary.darc.is_none());
    assert!(
        summary.display_baseline.is_none(),
        "SAU 下事件展示基线不混用效用口径"
    );
    let expected_sd = pooled_official_stdev(&summary.candidates);
    assert!((summary.baseline_stdev - expected_sd).abs() < 1e-9);
}

/// `[search.apex]` 与 `[search.advice_coarse]` TOML 解析、校验与互斥约束
#[test]
fn search_apex_and_advice_coarse_config_validation() {
    let base = std::fs::read_to_string(
        crate::testing::data_dir().join(crate::config::MATSURI_CONFIG_FILE),
    )
    .expect("仓内配置应存在");
    let cfg = MatsuriConfig::parse(&base, None).expect("默认配置应可解析");
    assert!(cfg.search.apex.enabled, "默认配置应启用 APEX");
    assert!(!cfg.search.darc.enabled, "默认配置应关闭 D-ARC");
    assert_eq!(cfg.search.apex, crate::ApexConfig::default());
    assert!(!cfg.search.advice_coarse.enabled);
    assert_eq!(
        cfg.search.advice_coarse,
        crate::AdviceCoarseConfig::default()
    );

    // 合法 APEX 覆盖：允许不限制 pt_favor_rate（包括 > 1.0）
    let apex_ok = "[search]\npt_favor_rate = 3.5\n[search.darc]\nenabled = false\n\
                   [search.apex]\nenabled = true\ntemperature = 1200.0\nref_score = 110000.0\n";
    let merged = MatsuriConfig::parse(&base, Some(apex_ok)).expect("合法 APEX 覆盖应通过");
    assert!(merged.search.apex.enabled);
    assert_eq!(merged.search.apex.temperature, 1200.0);
    assert_eq!(merged.search.apex.ref_score, Some(110_000.0));
    assert_eq!(merged.search.pt_favor_rate, Some(3.5));

    // 互斥与非法参数拒绝
    let apex_with_darc = "[search.darc]\nenabled = true\n[search.apex]\nenabled = true\n";
    assert!(
        MatsuriConfig::parse(&base, Some(apex_with_darc)).is_err(),
        "APEX + D-ARC 必须报错"
    );
    let apex_with_sau = "[search.darc]\nenabled = false\n\
                         [search.sau]\nenabled = true\ntarget_score = 9000.0\n\
                         [search.apex]\nenabled = true\n";
    assert!(
        MatsuriConfig::parse(&base, Some(apex_with_sau)).is_err(),
        "APEX + SAU 必须报错"
    );
    let apex_sh = "[search]\nscheme = \"sh\"\n[search.darc]\nenabled = false\n\
                   [search.apex]\nenabled = true\n";
    assert!(
        MatsuriConfig::parse(&base, Some(apex_sh)).is_err(),
        "APEX 仅支持 scheme = race"
    );
    let apex_bad_t = "[search.darc]\nenabled = false\n\
                      [search.apex]\nenabled = true\ntemperature = 0.0\n";
    assert!(MatsuriConfig::parse(&base, Some(apex_bad_t)).is_err());
    let apex_unknown = "[search.apex]\nfoo = 1\n";
    assert!(MatsuriConfig::parse(&base, Some(apex_unknown)).is_err());

    // 合法 advice_coarse 覆盖
    let coarse_ok = "[search]\nadvice_full_race = true\n\
                     [search.advice_coarse]\nenabled = true\nprefilter_topk = 48\ncoarse_n = 40\nkeep_topk = 24\nucb_z = 1.25\n";
    let merged_c = MatsuriConfig::parse(&base, Some(coarse_ok)).expect("合法粗筛覆盖应通过");
    assert!(merged_c.search.advice_coarse.enabled);
    assert_eq!(merged_c.search.advice_coarse.prefilter_topk, 48);
    assert_eq!(merged_c.search.advice_coarse.coarse_n, 40);
    assert_eq!(merged_c.search.advice_coarse.keep_topk, 24);
    assert_eq!(merged_c.search.advice_coarse.ucb_z, 1.25);

    // advice_coarse 非法约束拒绝
    let no_full_race = "[search]\nadvice_full_race = false\n\
                        [search.advice_coarse]\nenabled = true\n";
    assert!(
        MatsuriConfig::parse(&base, Some(no_full_race)).is_err(),
        "advice_coarse 要求 advice_full_race = true"
    );
    for bad in [
        "[search.advice_coarse]\nkeep_topk = 1\n",
        "[search.advice_coarse]\nprefilter_topk = 16\nkeep_topk = 24\n",
        "[search.advice_coarse]\nprefilter_topk = 121\n",
        "[search.advice_coarse]\ncoarse_n = 3\n",
        "[search.advice_coarse]\nucb_z = -0.1\n",
        "[search.advice_coarse]\nunknown = 1\n",
    ] {
        assert!(
            MatsuriConfig::parse(&base, Some(bad)).is_err(),
            "非法 advice_coarse 应被拒绝：{bad}"
        );
    }
}

/// APEX 与搜索层默认 `pt_favor_rate == 1.0`（与手写档脱钩），允许显式 `[search].pt_favor_rate` 覆写，
/// 设置 `score_is_utility = true`，展示与期望分保留官方分口径，并输出 `apex[` 诊断后缀
#[test]
fn apex_preserves_pt_favor_and_emits_utility_summary_and_diag() {
    let mut game = crate::testing::sample_game();
    game.turn = 32;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![
        Action::Train(0),
        Action::Train(1),
        Action::Train(2),
        Action::Rest,
    ];

    let mut cfg = game.config.clone();
    let deck_pt_favor = cfg.deck.trainer.pt_favor_rate;
    assert!(
        (deck_pt_favor - 1.0).abs() > 0.1,
        "默认档手写 pt_favor_rate 应显著偏离 1.0（当前 {deck_pt_favor}）"
    );
    cfg.search.scheme = SearchSchemeKind::Race;
    cfg.search.search_n = 8;
    cfg.search.darc.enabled = false;
    cfg.search.apex.enabled = true;
    let trainer = MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(8))
        .expect("apex trainer");

    assert!(
        (trainer.pt_favor_rate - 1.0).abs() < 1e-12,
        "搜索层缺省 pt_favor_rate 应与手写档脱钩并锁定 1.0（实得 {}）",
        trainer.pt_favor_rate
    );
    assert!((trainer.search.config().pt_favor_rate - 1.0).abs() < 1e-12);
    assert_eq!(trainer.search.config().radical_factor_max, 0.0);
    assert!(trainer.unbiased_eval.is_none());

    // 显式 `[search].pt_favor_rate = 5.0`：APEX 正常接受，且 `search_score(5.0)` 绝不放大溢出段 PT
    let mut cfg_pt5 = cfg.clone();
    cfg_pt5.search.pt_favor_rate = Some(5.0);
    let trainer_pt5 = MatsuriSearchTrainer::new(cfg_pt5, SearchConfig::default().with_search_n(8))
        .expect("apex pt5 trainer");
    assert!((trainer_pt5.pt_favor_rate - 5.0).abs() < 1e-12);
    let mut ov_game = crate::testing::sample_game();
    ov_game.uma_mut().total_hints = 400;
    ov_game.uma_mut().skill_pt = 25_000;
    let s1 = ov_game.search_score(5.0).expect("overflow score 1");
    ov_game.uma_mut().skill_pt = 26_000;
    let s2 = ov_game.search_score(5.0).expect("overflow score 2");
    let slope = (s2 - s1) / 1_000.0;
    let tail = ov_game.config.score.skill_eval.tail_slope;
    assert!(
        (slope - tail).abs() <= 0.002,
        "显式 pt_favor_rate=5.0 下溢出段边际斜率应保持 tail_slope={tail}，实得 {slope}"
    );

    // 合成 rollout 验证效用变换与 apex[ 诊断后缀
    let synth_score = 110_500.0;
    let expected_u = cfg.search.apex.utility(synth_score, trainer.apex_ref_score);
    let mut syn_rng = StdRng::seed_from_u64(9911);
    let out = trainer
        .run_race_search(
            &trainer.search,
            &game,
            &actions,
            &mut syn_rng,
            |g, _a, _seed| {
                Ok(RolloutOutcome {
                    score: synth_score,
                    terminal: MatsuriTerminal::of(g),
                })
            },
        )
        .expect("synthetic apex race");
    for res in &out.action_results {
        let mean = res.weighted_mean(out.radical_factor);
        assert!(
            (mean - expected_u).abs() < 1e-9,
            "APEX 应把搜索分覆写为指数效用：got={mean} expected={expected_u}"
        );
    }
    let diag_str = trainer.utility_diag_suffix(&out, out.best_action_idx);
    assert!(
        diag_str.starts_with(" apex[T=2500 CE=")
            && diag_str.contains(" R=")
            && diag_str.contains(" ESS=1.00]"),
        "APEX 诊断后缀格式不符：{diag_str}"
    );

    // 真实 Train 搜索验证摘要口径
    let mut rng = StdRng::seed_from_u64(9912);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("apex train");
    let summary = trainer.last_search().expect("apex summary");
    assert_eq!(summary.chosen, chosen);
    assert!(summary.score_is_utility);
    assert!(summary.darc.is_none());
    let expected_official_mean = umaai::decision::weighted_baseline(
        &summary
            .candidates
            .iter()
            .map(|c| (c.official_score, c.n))
            .collect::<Vec<_>>(),
    );
    assert!((summary.expected_score - expected_official_mean).abs() < 1e-9);
    assert!((summary.display_score_baseline() - expected_official_mean).abs() < 1e-9);
    for cand in &summary.candidates {
        assert_eq!(summary.display_score(cand), cand.official_score);
    }
    let expected_sd = pooled_official_stdev(&summary.candidates);
    assert!((summary.baseline_stdev - expected_sd).abs() < 1e-9);

    // Event 面：APEX 默认 pt_favor_rate == 1.0 可无损逆映射有序样本，应恢复官方分口径 no-op 展示基线；
    // 不可逆的 pt_favor_rate != 1.0 档仍保持 display_baseline = None
    let mut event_game = crate::testing::sample_game();
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    let event = EventData {
        id: 999_006,
        name: "APEX 事件测试".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [20, 0, 0, 0, 0, 10],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 20,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };
    event_game.set_pending_events(vec![event.clone()]);
    let mut ev_rng = StdRng::seed_from_u64(9913);
    let _ = trainer
        .select_event_choice(&event_game, &event, &event.choices, &mut ev_rng)
        .expect("apex event");
    let ev_summary = trainer.last_search().expect("apex event summary");
    assert!(ev_summary.score_is_utility);
    let ev_noop_base = ev_summary
        .display_baseline
        .expect("APEX 默认 pt_favor_rate == 1.0 事件搜索应恢复官方分口径 no-op 展示基线");
    assert!(ev_noop_base.is_finite());
    assert!(
        (ev_summary.display_score_baseline() - ev_noop_base).abs() < 1e-9,
        "有 display_baseline 时 display_score_baseline 应优先返回 no-op 基准"
    );

    let mut ev_rng_pt5 = StdRng::seed_from_u64(9914);
    let _ = trainer_pt5
        .select_event_choice(&event_game, &event, &event.choices, &mut ev_rng_pt5)
        .expect("apex pt5 event");
    let ev_summary_pt5 = trainer_pt5.last_search().expect("apex pt5 event summary");
    assert!(ev_summary_pt5.score_is_utility);
    assert!(
        ev_summary_pt5.display_baseline.is_none(),
        "APEX pt_favor_rate != 1.0 不可逆效用模式事件基线应置空"
    );
}

/// `[search.advice_coarse]` 开启时遵守 `keep_topk`、保送 `hand_index`，
/// 并在真实 T23 / T35 教诲窗口（D-ARC IF-UCB 与 APEX UCB）上干净完成
#[test]
fn advice_coarse_p02_respects_keep_topk_protects_hand_and_runs_t23_t35() {
    for turn in [23_i32, 35] {
        let mut game = crate::testing::sample_game();
        game.turn = turn;
        game.plan = game.derive_plan();
        game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
        game.apply_window_fusion(2).expect("year2 fusion");
        let actions: Vec<Action> = game
            .assignment_candidates()
            .into_iter()
            .map(Action::AssignAdvice)
            .collect();
        assert_eq!(actions.len(), 120);

        // 1. D-ARC + advice_coarse（注入外部高运气触发 lambda > 0 的 IF-UCB 路径，且粗筛不得消费外部运气）
        let mut cfg = game.config.clone();
        cfg.search.scheme = SearchSchemeKind::Race;
        cfg.search.advice_full_race = true;
        cfg.search.search_n = 16;
        cfg.search.apex.enabled = false;
        cfg.search.darc.enabled = true;
        cfg.search.advice_coarse.enabled = true;
        cfg.search.advice_coarse.prefilter_topk = 16;
        cfg.search.advice_coarse.coarse_n = 8;
        cfg.search.advice_coarse.keep_topk = 6;
        cfg.search.advice_coarse.ucb_z = 1.0;

        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(16))
            .expect("darc p02 trainer")
            .with_unbiased_eval_n(0);
        trainer.set_external_luck(Some(ExternalLuck::Resolved {
            z_luck: Some(2.0),
            sigma_rem: Some(1500.0),
        }));

        // 公开粗筛审计入口：返回晋级下标，不消费 external_luck
        let mut audit_rng = StdRng::seed_from_u64(9920 + turn as u64);
        let promoted = trainer
            .filter_advice_coarse_indices(&game, &actions, &mut audit_rng)
            .expect("filter_advice_coarse_indices");
        assert!(
            (6..=7).contains(&promoted.len()),
            "T{turn} 晋级数应为 keep_topk 或 keep_topk+1（实得 {}）",
            promoted.len()
        );
        assert!(
            trainer.peek_external_luck().is_some(),
            "粗筛阶段不得提前消费 external_luck"
        );

        let mut rng = StdRng::seed_from_u64(9930 + turn as u64);
        let mut probe = StdRng::seed_from_u64(9930 + turn as u64);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("darc p02 advice");
        probe.next_u64();
        assert_eq!(
            rng.next_u64(),
            probe.next_u64(),
            "T{turn} advice_coarse 仍应严格消费 1 次决策 RNG"
        );
        let summary = trainer.last_search().expect("summary");
        assert_eq!(summary.chosen, chosen);
        assert!(summary.candidates.len() <= 7);
        assert!(
            summary
                .candidates
                .iter()
                .any(|c| c.index == summary.hand_index),
            "T{turn} hand_index 必须受保送保护"
        );
    }

    // 2. APEX + advice_coarse 在 T23 正常完成并保持效用模式
    let mut game = crate::testing::sample_game();
    game.turn = 23;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.apply_window_fusion(2).expect("year2 fusion");
    let actions: Vec<Action> = game
        .assignment_candidates()
        .into_iter()
        .map(Action::AssignAdvice)
        .collect();
    let mut apex_cfg = game.config.clone();
    apex_cfg.search.scheme = SearchSchemeKind::Race;
    apex_cfg.search.advice_full_race = true;
    apex_cfg.search.search_n = 16;
    apex_cfg.search.darc.enabled = false;
    apex_cfg.search.apex.enabled = true;
    apex_cfg.search.advice_coarse.enabled = true;
    apex_cfg.search.advice_coarse.prefilter_topk = 16;
    apex_cfg.search.advice_coarse.coarse_n = 8;
    apex_cfg.search.advice_coarse.keep_topk = 6;
    let apex_trainer =
        MatsuriSearchTrainer::new(apex_cfg, SearchConfig::default().with_search_n(16))
            .expect("apex p02 trainer");
    let mut rng = StdRng::seed_from_u64(9940);
    let chosen = apex_trainer
        .select_action(&game, &actions, &mut rng)
        .expect("apex p02 advice");
    let summary = apex_trainer.last_search().expect("apex p02 summary");
    assert_eq!(summary.chosen, chosen);
    assert!(summary.score_is_utility);
    assert!(summary.candidates.len() <= 7);
    assert!(
        summary
            .candidates
            .iter()
            .any(|c| c.index == summary.hand_index)
    );
}

/// `rollout_distilled` 为 `None` 时搜索结果逐位一致；设置时仅替换 rollout 教师，不改变根部 `hand_index`
#[test]
fn rollout_distilled_isolates_root_fallback_and_keeps_default_exact() {
    let mut game = crate::testing::sample_game();
    game.turn = 20;
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    game.base.distribution = vec![Vec::new(); 5];
    game.uma_mut().vital = 80;
    game.uma_mut().motivation = 5;
    let actions = vec![Action::Train(0), Action::Train(1), Action::Rest];

    let mut base_cfg = game.config.clone();
    base_cfg.search.scheme = SearchSchemeKind::Race;
    base_cfg.search.search_n = 16;
    base_cfg.search.darc.enabled = false;
    base_cfg.distilled = Some(Arc::new(crate::DistilledPolicy::zero()));
    base_cfg.rollout_distilled = None;

    let base_trainer =
        MatsuriSearchTrainer::new(base_cfg.clone(), SearchConfig::default().with_search_n(16))
            .expect("base trainer");
    let mut rng_a = StdRng::seed_from_u64(9950);
    let pick_a = base_trainer
        .select_action(&game, &actions, &mut rng_a)
        .expect("base search");
    let sum_a = base_trainer.last_search().expect("base summary");

    // 显式写入与 distilled 相同的零权重到 rollout_distilled，搜索结果应逐位一致
    let mut same_cfg = base_cfg.clone();
    same_cfg.rollout_distilled = Some(Arc::new(crate::DistilledPolicy::zero()));
    let same_trainer =
        MatsuriSearchTrainer::new(same_cfg, SearchConfig::default().with_search_n(16))
            .expect("same trainer");
    let mut rng_b = StdRng::seed_from_u64(9950);
    let pick_b = same_trainer
        .select_action(&game, &actions, &mut rng_b)
        .expect("same search");
    let sum_b = same_trainer.last_search().expect("same summary");
    assert_eq!(pick_a, pick_b);
    assert_eq!(sum_a, sum_b);

    // 替换 rollout_distilled 为强烈偏好 Rest 的权重，根部 fallback 的 hand_index 必须保持不变
    let state_row = format!("[{}]", vec!["0.0"; crate::DISTILLED_STATE_DIM].join(", "));
    let cand_row = format!("[{}]", vec!["0.0"; crate::DISTILLED_CAND_DIM].join(", "));
    let h_zero = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM].join(", ");
    let mut h_one = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM];
    h_one[0] = "1.0";
    let h_one_s = h_one.join(", ");
    let mut w2_one = vec!["0.0"; crate::DISTILLED_HIDDEN_DIM];
    w2_one[0] = "1200.0";
    let mut raw_toml = format!(
        "version = {}\nhidden = {}\nw_state = [\n",
        crate::DISTILLED_VERSION,
        crate::DISTILLED_HIDDEN_DIM
    );
    for _ in 0..crate::DISTILLED_HIDDEN_DIM {
        raw_toml.push_str(&format!("  {state_row},\n"));
    }
    raw_toml.push_str("]\nw_cand = [\n");
    for _ in 0..crate::DISTILLED_HIDDEN_DIM {
        raw_toml.push_str(&format!("  {cand_row},\n"));
    }
    raw_toml.push_str("]\ngroup_bias = [\n");
    for g in 0..crate::DISTILLED_GROUPS {
        if g == 11 {
            raw_toml.push_str(&format!("  [{h_one_s}],\n"));
        } else {
            raw_toml.push_str(&format!("  [{h_zero}],\n"));
        }
    }
    raw_toml.push_str(&format!(
        "]\nb1 = [{h_zero}]\nw2 = [{}]\nb2 = 0.0\n",
        w2_one.join(", ")
    ));
    let peak = crate::DistilledPolicy::parse_toml(&raw_toml).expect("解析构造冲顶权重");

    let mut peak_cfg = base_cfg;
    peak_cfg.rollout_distilled = Some(Arc::new(peak));
    let peak_trainer =
        MatsuriSearchTrainer::new(peak_cfg, SearchConfig::default().with_search_n(16))
            .expect("peak trainer");
    let mut rng_c = StdRng::seed_from_u64(9950);
    peak_trainer
        .select_action(&game, &actions, &mut rng_c)
        .expect("peak search");
    let sum_c = peak_trainer.last_search().expect("peak summary");
    assert_eq!(
        sum_c.hand_index, sum_a.hand_index,
        "rollout_distilled 不应改变根部 fallback 的 hand_index"
    );
}

/// `rollout_advice_head` 为 `None` 时教诲搜索结果逐位一致；设置时仅替换 rollout 教师，不改变根部 `hand_index`
#[test]
fn rollout_advice_head_isolates_root_fallback_and_keeps_default_exact() {
    let mut game = crate::testing::sample_game();
    game.turn = 23;
    game.stage = Stage::End;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    let actions: Vec<Action> = game
        .assignment_candidates()
        .into_iter()
        .take(6)
        .map(Action::AssignAdvice)
        .collect();

    let zero_row = format!("[{}]", vec!["0.0"; crate::ADVICE_FEAT_DIM].join(", "));
    let zero_w1 = vec![zero_row.as_str(); crate::advice_head::ADVICE_HIDDEN_DIM].join(",\n  ");
    let zero_h = vec!["0.0"; crate::advice_head::ADVICE_HIDDEN_DIM].join(", ");
    let zero_toml = format!(
        "version = {}\nhidden = {}\nw1 = [\n  {zero_w1}\n]\nb1 = [{zero_h}]\nw2 = [{zero_h}]\nb2 = 0.0\n",
        crate::ADVICE_HEAD_VERSION,
        crate::advice_head::ADVICE_HIDDEN_DIM
    );
    let zero_head = crate::AdviceHead::parse_toml(&zero_toml).expect("解析零教诲头");

    let mut base_cfg = game.config.clone();
    base_cfg.search.scheme = SearchSchemeKind::Race;
    base_cfg.search.search_n = 16;
    base_cfg.search.darc.enabled = false;
    base_cfg.search.advice_full_race = false;
    base_cfg.advice_head = Some(Arc::new(zero_head.clone()));
    base_cfg.rollout_advice_head = None;

    let base_trainer =
        MatsuriSearchTrainer::new(base_cfg.clone(), SearchConfig::default().with_search_n(16))
            .expect("base trainer");
    let mut rng_a = StdRng::seed_from_u64(9960);
    let pick_a = base_trainer
        .select_action(&game, &actions, &mut rng_a)
        .expect("base advice search");
    let sum_a = base_trainer.last_search().expect("base advice summary");

    let mut same_cfg = base_cfg.clone();
    same_cfg.rollout_advice_head = Some(Arc::new(zero_head));
    let same_trainer =
        MatsuriSearchTrainer::new(same_cfg, SearchConfig::default().with_search_n(16))
            .expect("same trainer");
    let mut rng_b = StdRng::seed_from_u64(9960);
    let pick_b = same_trainer
        .select_action(&game, &actions, &mut rng_b)
        .expect("same advice search");
    let sum_b = same_trainer.last_search().expect("same advice summary");
    assert_eq!(pick_a, pick_b);
    assert_eq!(sum_a, sum_b);

    let mut peak_w1_rows = vec![zero_row; crate::advice_head::ADVICE_HIDDEN_DIM];
    let mut r0 = vec!["0.0"; crate::ADVICE_FEAT_DIM];
    r0[0] = "1.0";
    r0[18] = "1.0";
    peak_w1_rows[0] = format!("[{}]", r0.join(", "));
    let mut w2_v = vec!["0.0"; crate::advice_head::ADVICE_HIDDEN_DIM];
    w2_v[0] = "500.0";
    let peak_toml = format!(
        "version = {}\nhidden = {}\nw1 = [\n  {}\n]\nb1 = [{zero_h}]\nw2 = [{}]\nb2 = 0.0\n",
        crate::ADVICE_HEAD_VERSION,
        crate::advice_head::ADVICE_HIDDEN_DIM,
        peak_w1_rows.join(",\n  "),
        w2_v.join(", ")
    );
    let peak_head = crate::AdviceHead::parse_toml(&peak_toml).expect("解析冲顶教诲头");

    let mut peak_cfg = base_cfg;
    peak_cfg.rollout_advice_head = Some(Arc::new(peak_head));
    let peak_trainer =
        MatsuriSearchTrainer::new(peak_cfg, SearchConfig::default().with_search_n(16))
            .expect("peak trainer");
    let mut rng_c = StdRng::seed_from_u64(9960);
    peak_trainer
        .select_action(&game, &actions, &mut rng_c)
        .expect("peak advice search");
    let sum_c = peak_trainer.last_search().expect("peak advice summary");
    assert_eq!(
        sum_c.hand_index, sum_a.hand_index,
        "rollout_advice_head 不应改变根部 fallback 的 hand_index"
    );
}
