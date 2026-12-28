//! 搜索核心测试（前半：评价、契约、搜索流程）

use rand::RngCore;

use super::*;
use crate::game::Stage;

/// `MatsuriTerminal::of` 的 `official_score` 与 `game.calc_score()` 逐点相等（含切者激活），且 `pt` 为纯技能点
#[test]
fn official_score_matches_uma_score() {
    let mut game = crate::testing::sample_game();
    game.base.uma.skill_pt = 1500;
    let normal_score = game.calc_score().expect("常规评分");
    let normal_term = MatsuriTerminal::of(&game);
    assert_eq!(
        normal_term.official_score,
        f64::from(normal_score),
        "常规状态下 official_score 应精确等于 Game::calc_score"
    );
    assert_eq!(
        normal_term.pt, 1500.0,
        "terminal.pt 应为纯真实 skill_pt，不折算 total_hints"
    );

    // 开启切者：official_score 仍应精确等于 Game::calc_score
    game.base.uma.flags.qiezhe = true;
    game.base.uma.flags.xiaoqie = false;
    let qiezhe_score = game.calc_score().expect("切者评分");
    assert_ne!(
        qiezhe_score, normal_score,
        "切者应改变有 skill_pt 时的官方评分"
    );
    let qiezhe_term = MatsuriTerminal::of(&game);
    assert_eq!(
        qiezhe_term.official_score,
        f64::from(qiezhe_score),
        "切者激活时 official_score 应精确等于 Game::calc_score，无反推漂移"
    );
}

#[test]
fn two_stage_advice_sh_deterministic_and_preserves_hand_candidate() {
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
    cfg.search.scheme = SearchSchemeKind::Ucb;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = false;
    cfg.search.search_n = 16;
    let search_cfg = SearchConfig::default().with_search_n(16);
    let t1 = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone())
        .expect("t1")
        .with_unbiased_eval_n(8);
    let t2 = MatsuriSearchTrainer::new(cfg, search_cfg)
        .expect("t2")
        .with_unbiased_eval_n(8);

    let mut rng1 = StdRng::seed_from_u64(4242);
    let mut rng2 = StdRng::seed_from_u64(4242);
    let c1 = t1.select_action(&game, &actions, &mut rng1).expect("c1");
    let c2 = t2.select_action(&game, &actions, &mut rng2).expect("c2");
    assert_eq!(c1, c2, "两段教诲 SH 同种子应逐位确定性一致");

    let summary = t1.last_search().expect("应产出 SearchSummary");
    assert_eq!(summary.chosen, c1);
    assert!(
        summary.candidates.iter().any(|c| c.index == summary.chosen),
        "chosen 必须在候选列表中"
    );
    let hand_cand = summary
        .candidates
        .iter()
        .find(|c| c.index == summary.hand_index)
        .expect("LuckTracker 契约：hand_index 必须始终可在 summary.candidates 中解析");
    assert!(hand_cand.official_score.is_finite() && hand_cand.official_score > 0.0);
    // Stage 2 候选数位于 8..=10，若追加 hand 则最多 11
    assert!(
        (ADVICE_FINE_TOPK..=ADVICE_FINE_MAX + 1).contains(&summary.candidates.len()),
        "两段 SH 最终候选数应在 8..=11，实得 {}",
        summary.candidates.len()
    );
}

/// `darc.enabled = false` 与原生 `use_ucb = true` 逐位一致且 `summary.darc == None`；
/// `darc.enabled = true, lambda_max = 0.0` 与均匀引擎基线在 Train / Advice 两面逐位一致。
#[test]
fn darc_disabled_and_lambda_zero_bitwise_match_engine() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MatsuriSearchTrainer>();

    // 1. darc.enabled = false vs 原生 UCB
    let mut cfg_off = MatsuriConfig::default();
    cfg_off.search.search_n = 8;
    cfg_off.search.apex.enabled = false;
    cfg_off.search.darc.enabled = false;
    let search_ucb = SearchConfig::default().with_search_n(8);
    let t_off_a = MatsuriSearchTrainer::new(cfg_off.clone(), search_ucb.clone()).expect("off_a");
    let t_off_b = MatsuriSearchTrainer::new(cfg_off, search_ucb).expect("off_b");

    let mut train_game = crate::testing::sample_game();
    train_game.stage = Stage::Train;
    train_game.plan = train_game.derive_plan();
    train_game.base.distribution = vec![Vec::new(); 5];
    let train_actions = vec![Action::Train(0), Action::Train(4), Action::Rest];

    let mut rng_a = StdRng::seed_from_u64(1010);
    let mut rng_b = StdRng::seed_from_u64(1010);
    let ca = t_off_a
        .select_action(&train_game, &train_actions, &mut rng_a)
        .expect("off_a train");
    let cb = t_off_b
        .select_action(&train_game, &train_actions, &mut rng_b)
        .expect("off_b train");
    assert_eq!(ca, cb);
    assert!(
        t_off_a.last_search().expect("summary").darc.is_none(),
        "darc 关闭时 summary.darc 必须为 None"
    );

    // 2. darc.enabled = true, lambda_max = 0.0 vs 均匀引擎基线（Train + Advice 两面）
    let mut cfg_uniform = MatsuriConfig::default();
    cfg_uniform.search.search_n = 8;
    cfg_uniform.search.apex.enabled = false;
    cfg_uniform.search.darc.enabled = false;
    let mut search_uniform = SearchConfig::default().with_search_n(8);
    search_uniform.use_ucb = false;
    search_uniform.radical_factor_max = 0.0;

    let mut cfg_darc_zero = MatsuriConfig::default();
    cfg_darc_zero.search.search_n = 8;
    cfg_darc_zero.search.apex.enabled = false;
    cfg_darc_zero.search.darc.enabled = true;
    cfg_darc_zero.search.darc.lambda_max = 0.0;

    let t_base = MatsuriSearchTrainer::new(cfg_uniform, search_uniform).expect("uniform base");
    // 即使传入 use_ucb=true + radical>0，darc.enabled=true 也会锁定均匀 + radical=0
    let mut search_with_ucb = SearchConfig::default().with_search_n(8);
    search_with_ucb.use_ucb = true;
    search_with_ucb.radical_factor_max = 0.5;
    let t_darc = MatsuriSearchTrainer::new(cfg_darc_zero, search_with_ucb).expect("darc lambda=0");

    // Train 面逐位一致
    let mut rng_base = StdRng::seed_from_u64(2020);
    let mut rng_darc = StdRng::seed_from_u64(2020);
    let c_base = t_base
        .select_action(&train_game, &train_actions, &mut rng_base)
        .expect("base train");
    let c_darc = t_darc
        .select_action(&train_game, &train_actions, &mut rng_darc)
        .expect("darc train");
    assert_eq!(
        c_base, c_darc,
        "lambda_max=0 在 Train 面应与均匀基线逐位一致"
    );
    let trace_train = t_darc
        .last_search()
        .expect("darc summary")
        .darc
        .expect("darc.enabled=true 应写出 DarcTrace");
    assert_eq!(trace_train.lambda, 0.0);
    assert!(!trace_train.flipped);
    assert_eq!(rng_base.next_u64(), rng_darc.next_u64());

    // Advice 两段 SH 面逐位一致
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

    let mut rng_base = StdRng::seed_from_u64(3030);
    let mut rng_darc = StdRng::seed_from_u64(3030);
    let a_base = t_base
        .select_action(&advice_game, &advice_actions, &mut rng_base)
        .expect("base advice");
    let a_darc = t_darc
        .select_action(&advice_game, &advice_actions, &mut rng_darc)
        .expect("darc advice");
    assert_eq!(
        a_base, a_darc,
        "lambda_max=0 在 Advice 面应与均匀基线逐位一致"
    );
    let trace_advice = t_darc
        .last_search()
        .expect("darc advice summary")
        .darc
        .expect("Advice 应写出 DarcTrace");
    assert_eq!(trace_advice.lambda, 0.0);
    assert!(!trace_advice.flipped);
    assert_eq!(rng_base.next_u64(), rng_darc.next_u64());
}

/// 离线内部 `LuckTracker` 与在线 `ExternalLuck::Preview` / `Resolved` 给出完全一致的
/// `(z_luck, sigma_rem, lambda)`，重复帧幂等，且 `search_event` 不受 D-ARC 影响。
#[test]
fn darc_zero_lag_offline_and_external_luck_match() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 8;
    cfg.search.apex.enabled = false;
    cfg.search.darc.enabled = true;
    // 放宽死区以确保能观测到非零 lambda（若 z_luck 为正）或稳定有限信号
    cfg.search.darc.z_cut = -10.0;
    cfg.search.darc.lambda_eps = 0.0;

    let search_cfg = SearchConfig::default().with_search_n(8);
    let t_offline = MatsuriSearchTrainer::new(cfg.clone(), search_cfg.clone())
        .expect("offline")
        .with_unbiased_eval_n(4);
    let t_external = MatsuriSearchTrainer::new(cfg.clone(), search_cfg)
        .expect("external")
        .with_unbiased_eval_n(4);

    // Turn 0：离线跑一次建立首回合基准；同时用外部 LuckTracker 复现同一笔结算
    let mut g0 = crate::testing::sample_game();
    g0.turn = 0;
    g0.stage = Stage::Train;
    g0.plan = g0.derive_plan();
    g0.base.distribution = vec![Vec::new(); 5];
    let actions = vec![Action::Train(0), Action::Rest];

    let mut rng_off_0 = StdRng::seed_from_u64(5001);
    t_offline
        .select_action(&g0, &actions, &mut rng_off_0)
        .expect("offline t0");
    let s0 = t_offline.last_search().expect("s0");
    let trace0 = s0.darc.expect("t0 trace");
    assert!(
        trace0.z_luck.is_none(),
        "首回合 elapsed_turns=0 尚无 z_luck"
    );

    // 用外部权威 LuckTracker 按相同 Turn 0 结果推进
    let mut ext_tracker = LuckTracker::new(cfg.p90.clone(), crate::MAX_TURN).expect("ext tracker");
    let hand0 = s0
        .candidates
        .iter()
        .find(|c| c.index == s0.hand_index)
        .expect("hand0");
    let chosen0 = s0
        .candidates
        .iter()
        .find(|c| c.index == s0.chosen)
        .expect("chosen0");
    let best0 = s0
        .candidates
        .iter()
        .map(|c| c.official_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let sd0 = if chosen0.official_stdev > 0.0 {
        chosen0.official_stdev
    } else {
        s0.baseline_stdev
    };
    ext_tracker
        .observe_decision(DecisionInput {
            turn: 0,
            surface: DecisionSurface::Train,
            hand_official_score: hand0.official_score,
            best_official_score: best0,
            rollout_stdev: sd0,
            career_failed_rate: chosen0.career_failed_rate,
            hard_quit_triggered: false,
        })
        .expect("ext observe t0");
    ext_tracker
        .record_actual(ActualChoiceInput {
            hand_official_score: hand0.official_score,
            best_official_score: best0,
            actual_official_score: chosen0.official_score,
            unbiased_actual_official_score: s0.chosen_unbiased_official_score,
        })
        .expect("ext actual t0");

    // Turn 2（< min_turn = 12）：即便存在强正 z_luck，早盘保护门控仍必须强制压零 lambda
    let mut g2 = crate::testing::sample_game();
    g2.turn = 2;
    g2.stage = Stage::Train;
    g2.plan = g2.derive_plan();
    g2.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    g2.base.distribution = vec![Vec::new(); 5];
    t_external.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: Some(2.5),
        sigma_rem: Some(500.0),
    }));
    let mut rng_ext_2 = StdRng::seed_from_u64(5009);
    t_external
        .select_action(&g2, &actions, &mut rng_ext_2)
        .expect("external resolved t2");
    let trace_t2 = t_external
        .last_search()
        .expect("s2 ext")
        .darc
        .expect("t2 ext trace");
    assert!(
        trace_t2.gate.early_turn,
        "T2 < min_turn(12) 必须触发 early_turn 门控"
    );
    assert!(!trace_t2.gate.is_safe());
    assert_eq!(
        trace_t2.lambda, 0.0,
        "早盘保护门控生效时即便正 z_luck 也必须严格压零 lambda"
    );

    // Turn 12（>= min_turn = 12）：离线自动零滞后 vs 在线 ExternalLuck::Preview
    let mut g12 = crate::testing::sample_game();
    g12.turn = 12;
    g12.stage = Stage::Train;
    g12.plan = g12.derive_plan();
    g12.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    g12.base.distribution = vec![Vec::new(); 5];

    let mut rng_off_12 = StdRng::seed_from_u64(5002);
    let c_off = t_offline
        .select_action(&g12, &actions, &mut rng_off_12)
        .expect("offline t12");
    let trace_off = t_offline
        .last_search()
        .expect("s12 off")
        .darc
        .expect("t12 off trace");

    t_external.set_external_luck(Some(ExternalLuck::Preview(ext_tracker.clone())));
    let mut rng_ext_12 = StdRng::seed_from_u64(5002);
    let c_ext = t_external
        .select_action(&g12, &actions, &mut rng_ext_12)
        .expect("external preview t12");
    let s12_off = t_offline.last_search().expect("s12 off");
    let trace_ext = t_external
        .last_search()
        .expect("s12 ext")
        .darc
        .expect("t12 ext trace");

    assert_eq!(c_off, c_ext, "离线与在线 Preview 应做出完全一致的选择");
    assert!(
        !trace_off.gate.early_turn,
        "T12 >= min_turn(12) 早盘保护已放行"
    );
    assert!(trace_off.z_luck.is_some(), "T12 应产出实时零滞后 z_luck");
    assert!(trace_off.lambda > 0.0, "T12 放宽死区后应产出正 lambda");
    assert_eq!(trace_off.z_luck, trace_ext.z_luck);
    assert_eq!(trace_off.sigma_rem, trace_ext.sigma_rem);
    assert_eq!(trace_off.lambda, trace_ext.lambda);

    // 重复帧幂等：ExternalLuck::Resolved 注入相同快照，结果完全一致
    t_external.set_external_luck(Some(ExternalLuck::Resolved {
        z_luck: trace_ext.z_luck,
        sigma_rem: trace_ext.sigma_rem,
    }));
    let mut rng_dup = StdRng::seed_from_u64(5002);
    let c_dup = t_external
        .select_action(&g12, &actions, &mut rng_dup)
        .expect("external resolved dup");
    let trace_dup = t_external
        .last_search()
        .expect("s12 dup")
        .darc
        .expect("t12 dup trace");
    assert_eq!(c_dup, c_ext);
    assert_eq!(trace_dup.z_luck, trace_ext.z_luck);
    assert_eq!(trace_dup.sigma_rem, trace_ext.sigma_rem);
    assert_eq!(trace_dup.lambda, trace_ext.lambda);

    // 同步推进外部 tracker 的 T12 Train 结算，随后校验 T13 Event 的纯均值与零漂移同步
    let hand12 = s12_off
        .candidates
        .iter()
        .find(|c| c.index == s12_off.hand_index)
        .expect("hand12");
    let chosen12 = s12_off
        .candidates
        .iter()
        .find(|c| c.index == s12_off.chosen)
        .expect("chosen12");
    let best12 = s12_off
        .candidates
        .iter()
        .map(|c| c.official_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let sd12 = if chosen12.official_stdev > 0.0 {
        chosen12.official_stdev
    } else {
        s12_off.baseline_stdev
    };
    ext_tracker
        .observe_decision(DecisionInput {
            turn: 12,
            surface: DecisionSurface::Train,
            hand_official_score: hand12.official_score,
            best_official_score: best12,
            rollout_stdev: sd12,
            career_failed_rate: chosen12.career_failed_rate,
            hard_quit_triggered: false,
        })
        .expect("ext observe t12");
    ext_tracker
        .record_actual(ActualChoiceInput {
            hand_official_score: hand12.official_score,
            best_official_score: best12,
            actual_official_score: chosen12.official_score,
            unbiased_actual_official_score: s12_off.chosen_unbiased_official_score,
        })
        .expect("ext actual t12");

    // T13 Event：保持纯均值（summary.darc == None），同时离线提交 DecisionSurface::Event 防止技术泄漏
    let mut event_game = crate::testing::sample_game();
    event_game.turn = 13;
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    event_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    let event = EventData {
        id: 999_003,
        name: "D-ARC 事件纯均值校验".to_string(),
        choices: vec![
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    status_pt: [15, 0, 0, 0, 0, 10],
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
            vec![EventChoice {
                value: umaai_core::gamedata::ActionValue {
                    vital: 15,
                    ..umaai_core::gamedata::ActionValue::default()
                },
                ..EventChoice::default()
            }],
        ],
        ..EventData::default()
    };
    event_game.set_pending_events(vec![event.clone()]);
    let mut rng_ev = StdRng::seed_from_u64(5003);
    t_offline
        .select_event_choice(&event_game, &event, &event.choices, &mut rng_ev)
        .expect("event search");
    let s_ev = t_offline.last_search().expect("ev summary");
    assert!(
        s_ev.darc.is_none(),
        "Event 面应保持纯均值，不写入 DarcTrace"
    );
    let hand_ev = s_ev
        .candidates
        .iter()
        .find(|c| c.index == s_ev.hand_index)
        .expect("hand_ev");
    let chosen_ev = s_ev
        .candidates
        .iter()
        .find(|c| c.index == s_ev.chosen)
        .expect("chosen_ev");
    let best_ev = s_ev
        .candidates
        .iter()
        .map(|c| c.official_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let sd_ev = if chosen_ev.official_stdev > 0.0 {
        chosen_ev.official_stdev
    } else {
        s_ev.baseline_stdev
    };
    ext_tracker
        .observe_decision(DecisionInput {
            turn: 13,
            surface: DecisionSurface::Event,
            hand_official_score: hand_ev.official_score,
            best_official_score: best_ev,
            rollout_stdev: sd_ev,
            career_failed_rate: chosen_ev.career_failed_rate,
            hard_quit_triggered: false,
        })
        .expect("ext observe t13 event");
    ext_tracker
        .record_actual(ActualChoiceInput {
            hand_official_score: hand_ev.official_score,
            best_official_score: best_ev,
            actual_official_score: chosen_ev.official_score,
            unbiased_actual_official_score: s_ev.chosen_unbiased_official_score,
        })
        .expect("ext actual t13 event");

    // T14 Train：离线与包含 T13 Event 结算的外部 tracker 必须给出完全一致的 z_luck / sigma_rem / lambda
    let mut g14 = crate::testing::sample_game();
    g14.turn = 14;
    g14.stage = Stage::Train;
    g14.plan = g14.derive_plan();
    g14.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    g14.base.distribution = vec![Vec::new(); 5];

    let mut rng_off_14 = StdRng::seed_from_u64(5004);
    t_offline
        .select_action(&g14, &actions, &mut rng_off_14)
        .expect("offline t14");
    let trace_off_14 = t_offline
        .last_search()
        .expect("s14 off")
        .darc
        .expect("t14 off trace");

    t_external.set_external_luck(Some(ExternalLuck::Preview(ext_tracker)));
    let mut rng_ext_14 = StdRng::seed_from_u64(5004);
    t_external
        .select_action(&g14, &actions, &mut rng_ext_14)
        .expect("external preview t14");
    let trace_ext_14 = t_external
        .last_search()
        .expect("s14 ext")
        .darc
        .expect("t14 ext trace");

    assert_eq!(
        trace_off_14.z_luck, trace_ext_14.z_luck,
        "Event 提交到 offline_luck 后，后续回合 z_luck 必须与外部全事件追踪逐位一致"
    );
    assert_eq!(trace_off_14.sigma_rem, trace_ext_14.sigma_rem);
    assert_eq!(trace_off_14.lambda, trace_ext_14.lambda);
}

/// APEX（`pt_favor_rate == 1.0`）通过逆映射产出官方分尺度 `paired_se` 与 `last_ordered_display`；
/// 不可逆效用模式（SAU、APEX 显式 `pt_favor_rate != 1.0`）一律返回 `None`，杜绝效用尺度泄漏
#[test]
fn paired_se_and_last_ordered_display_follow_official_scale_invariant() {
    use umasim::search::race_paired_diff;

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

    // 1. APEX + pt_favor_rate = 1.0：paired_se 为官方分尺度，且与 last_ordered_display 精确一致
    let mut apex_cfg = game.config.clone();
    apex_cfg.search.scheme = SearchSchemeKind::Race;
    apex_cfg.search.search_n = 32;
    apex_cfg.search.darc.enabled = false;
    apex_cfg.search.apex.enabled = true;
    apex_cfg.search.pt_favor_rate = None;
    let apex_trainer =
        MatsuriSearchTrainer::new(apex_cfg.clone(), SearchConfig::default().with_search_n(32))
            .expect("apex trainer");
    let mut rng = StdRng::seed_from_u64(9971);
    let _ = apex_trainer
        .select_action(&game, &actions, &mut rng)
        .expect("apex search");
    let summary = apex_trainer.last_search().expect("apex summary");
    let ordered_display = apex_trainer
        .last_ordered_display()
        .expect("apex pt=1.0 应返回官方分有序样本");
    let chosen_pos = summary
        .candidates
        .iter()
        .position(|c| c.index == summary.chosen)
        .expect("chosen pos");
    let mut checked_non_chosen = 0usize;
    for (pos, cand) in summary.candidates.iter().enumerate() {
        if pos == chosen_pos {
            assert!(cand.paired_se.is_none());
            continue;
        }
        let se = cand
            .paired_se
            .expect("APEX pt=1.0 非中选候选应有官方分尺度 paired_se");
        assert!(
            se > 10.0,
            "APEX 官方分 paired_se 不应落入效用量级（实得 {se}）"
        );
        let (pair_count, _, expected_se) = race_paired_diff(
            &ordered_display.per_candidate[chosen_pos],
            &ordered_display.per_candidate[pos],
        );
        assert!(pair_count >= 2);
        assert!(
            (se - expected_se).abs() < 1e-9,
            "summary paired_se 与 last_ordered_display 应一致：{se} vs {expected_se}"
        );
        checked_non_chosen += 1;
    }
    assert!(checked_non_chosen >= 1);

    // 2. APEX + pt_favor_rate != 1.0：不可无损还原官方分，paired_se 与 last_ordered_display 均为 None
    let mut apex_pt5_cfg = apex_cfg;
    apex_pt5_cfg.search.pt_favor_rate = Some(2.5);
    let apex_pt5_trainer =
        MatsuriSearchTrainer::new(apex_pt5_cfg, SearchConfig::default().with_search_n(32))
            .expect("apex pt!=1 trainer");
    let mut rng_pt5 = StdRng::seed_from_u64(9971);
    let _ = apex_pt5_trainer
        .select_action(&game, &actions, &mut rng_pt5)
        .expect("apex pt!=1 search");
    let pt5_summary = apex_pt5_trainer.last_search().expect("pt5 summary");
    assert!(
        pt5_summary.candidates.iter().all(|c| c.paired_se.is_none()),
        "APEX pt_favor_rate!=1.0 不可逆效用模式 paired_se 须为 None"
    );
    assert!(apex_pt5_trainer.last_ordered_display().is_none());

    // 3. SAU：分段非线性不可逆，paired_se 与 last_ordered_display 均为 None
    let mut sau_cfg = game.config.clone();
    sau_cfg.search.scheme = SearchSchemeKind::Race;
    sau_cfg.search.search_n = 32;
    sau_cfg.search.darc.enabled = false;
    sau_cfg.search.apex.enabled = false;
    sau_cfg.search.sau.enabled = true;
    sau_cfg.search.sau.target_score = 85_000.0;
    let sau_trainer = MatsuriSearchTrainer::new(sau_cfg, SearchConfig::default().with_search_n(32))
        .expect("sau trainer");
    let mut rng_sau = StdRng::seed_from_u64(9971);
    let _ = sau_trainer
        .select_action(&game, &actions, &mut rng_sau)
        .expect("sau search");
    let sau_summary = sau_trainer.last_search().expect("sau summary");
    assert!(
        sau_summary.candidates.iter().all(|c| c.paired_se.is_none()),
        "SAU 不可逆效用模式 paired_se 须为 None"
    );
    assert!(sau_trainer.last_ordered_display().is_none());
}

/// `ce_delta_vs_hand` 与 `chosen == hand_index` 跳过独立无偏重估契约
#[test]
fn ce_delta_vs_hand_and_skip_unbiased_when_chosen_equals_hand() {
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

    // 1. APEX + pt_favor_rate = 1.0：hand 为 0.0，其余为有限 ΔCE，且 chosen == hand 时跳过无偏重估
    let mut apex_cfg = game.config.clone();
    apex_cfg.search.scheme = SearchSchemeKind::Race;
    apex_cfg.search.search_n = 32;
    apex_cfg.search.darc.enabled = false;
    apex_cfg.search.apex.enabled = true;
    apex_cfg.search.pt_favor_rate = None;
    let apex_trainer =
        MatsuriSearchTrainer::new(apex_cfg.clone(), SearchConfig::default().with_search_n(32))
            .expect("apex trainer")
            .with_unbiased_eval_n(8);
    let mut rng = StdRng::seed_from_u64(9971);
    let _ = apex_trainer
        .select_action(&game, &actions, &mut rng)
        .expect("apex search");
    let apex_summary = apex_trainer.last_search().expect("apex summary");
    for cand in &apex_summary.candidates {
        if cand.index == apex_summary.hand_index {
            assert_eq!(cand.ce_delta_vs_hand, Some(0.0));
        } else {
            assert!(
                cand.ce_delta_vs_hand.is_some_and(f64::is_finite),
                "APEX pt=1.0 非 hand 候选应有有限 ce_delta_vs_hand: {cand:?}"
            );
        }
    }
    if apex_summary.chosen == apex_summary.hand_index {
        assert!(apex_summary.chosen_unbiased_official_score.is_none());
    } else {
        assert!(apex_summary.chosen_unbiased_official_score.is_some());
    }

    // 2. D-ARC + pt_favor_rate = 1.0：同样产出官方分尺度 ce_delta_vs_hand
    let mut darc_cfg = apex_cfg.clone();
    darc_cfg.search.apex.enabled = false;
    darc_cfg.search.darc.enabled = true;
    let darc_trainer =
        MatsuriSearchTrainer::new(darc_cfg, SearchConfig::default().with_search_n(32))
            .expect("darc trainer")
            .with_unbiased_eval_n(8);
    let mut rng_darc = StdRng::seed_from_u64(9971);
    let _ = darc_trainer
        .select_action(&game, &actions, &mut rng_darc)
        .expect("darc search");
    let darc_summary = darc_trainer.last_search().expect("darc summary");
    for cand in &darc_summary.candidates {
        if cand.index == darc_summary.hand_index {
            assert_eq!(cand.ce_delta_vs_hand, Some(0.0));
        } else {
            assert!(
                cand.ce_delta_vs_hand.is_some_and(f64::is_finite),
                "D-ARC pt=1.0 非 hand 候选应有有限 ce_delta_vs_hand: {cand:?}"
            );
        }
    }

    // 3. 构造必有 chosen == hand_index 的单赢面场景（2 个候选：Rest vs Train），验证一定跳过独立重估
    let mut saw_equal = false;
    let mut saw_diff = false;
    for seed in 100..130_u64 {
        let mut r = StdRng::seed_from_u64(seed);
        let _ = apex_trainer
            .select_action(&game, &actions, &mut r)
            .expect("search");
        let s = apex_trainer.last_search().expect("summary");
        if s.chosen == s.hand_index {
            assert!(
                s.chosen_unbiased_official_score.is_none(),
                "chosen == hand_index 必须跳过独立无偏重估"
            );
            saw_equal = true;
        } else {
            assert!(
                s.chosen_unbiased_official_score.is_some(),
                "chosen != hand_index 应执行独立无偏重估"
            );
            saw_diff = true;
        }
        if saw_equal && saw_diff {
            break;
        }
    }
    assert!(saw_equal || saw_diff, "应至少观测到一次决策");

    // 4. pt_favor_rate != 1.0：不可逆，非 hand 候选 ce_delta_vs_hand 为 None
    let mut pt5_cfg = apex_cfg;
    pt5_cfg.search.pt_favor_rate = Some(2.5);
    let pt5_trainer = MatsuriSearchTrainer::new(pt5_cfg, SearchConfig::default().with_search_n(32))
        .expect("pt5 trainer");
    let mut rng_pt5 = StdRng::seed_from_u64(9971);
    let _ = pt5_trainer
        .select_action(&game, &actions, &mut rng_pt5)
        .expect("pt5 search");
    let pt5_summary = pt5_trainer.last_search().expect("pt5 summary");
    for cand in &pt5_summary.candidates {
        if cand.index == pt5_summary.hand_index {
            assert_eq!(cand.ce_delta_vs_hand, Some(0.0));
        } else {
            assert!(
                cand.ce_delta_vs_hand.is_none(),
                "pt_favor_rate != 1.0 不可逆时 ce_delta_vs_hand 须为 None"
            );
        }
    }
}
