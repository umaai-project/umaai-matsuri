//! 搜索核心测试（前半：评价、契约、搜索流程）

use rand::RngCore;

use super::*;
use crate::game::Stage;

/// 期望分与单局终局 σ：候选按样本数加权合并
#[test]
fn baseline_and_stdev_weight_by_samples() {
    let candidate = |score: f64, stdev: f64, n: u32| SearchCandidate {
        index: 0,
        description: String::new(),
        score,
        stdev,
        n,
        five: [0.0; 5],
        pt: score,
        official_score: score,
        official_stdev: stdev,
        career_failed_rate: 0.0,
        paired_se: None,
        eliminated: false,
    };
    let candidates = [candidate(100.0, 10.0, 3), candidate(200.0, 20.0, 1)];
    assert!(
        (umaai::decision::weighted_baseline(
            &candidates
                .iter()
                .map(|c| (c.score, c.n))
                .collect::<Vec<_>>(),
        ) - 125.0)
            .abs()
            < 1e-9,
        "加权期望"
    );
    // σ² = (3×100 + 1×400) / 4 = 175
    assert!(
        (pooled_stdev(&candidates) - 175f64.sqrt()).abs() < 1e-9,
        "合并 σ"
    );
    // 无有效样本 → 0（在线运气行按 0 视为「不显示 σ」）
    assert_eq!(pooled_stdev(&[]), 0.0);
    assert_eq!(pooled_stdev(&[candidate(1.0, 5.0, 0)]), 0.0);
    assert_eq!(umaai::decision::weighted_baseline(&[]), 0.0);
}

#[test]
fn score_leaf_returns_search_score() {
    let game = crate::testing::sample_game();
    let leaf = ScoreLeaf;
    let value = leaf.evaluate(&game).expect("叶估");
    assert_eq!(
        value,
        game.search_score(1.0).expect("搜索分"),
        "占位叶估应等于 pt_favor=1.0 的搜索分"
    );
}

/// 最近一次搜索摘要：候选分 / 样本数 / 中选下标与返回值一致；fallback 时清空
#[test]
fn search_summary_matches_selected_candidate() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
        .expect("搜索训练员");
    let mut game = crate::testing::sample_game();
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.base.distribution = vec![Vec::new(); 5];

    let actions = vec![Action::Train(0), Action::Rest];
    let mut rng = StdRng::seed_from_u64(42);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("搜索决策");
    let summary = trainer.last_search().expect("搜索路径应留下摘要");
    assert_eq!(summary.chosen, chosen, "摘要中选下标应与返回值一致");
    assert_eq!(
        summary.candidates.len(),
        actions.len(),
        "Train 搜索候选应覆盖全部动作"
    );
    for (position, candidate) in summary.candidates.iter().enumerate() {
        assert_eq!(candidate.index, position, "Train 摘要保留下标顺序");
        assert!(candidate.score.is_finite(), "候选分应为有限值");
        assert!(candidate.n > 0, "搜索过就应有样本");
        assert!(candidate.stdev >= 0.0, "候选分标准差非负");
        assert!(candidate.five.iter().all(|value| value.is_finite()));
        assert!(candidate.pt.is_finite());
        assert!(summary.baseline.is_finite());
        assert_eq!(candidate.description, actions[position].decision_label());
    }

    // 单候选走 fallback → 必须清空上一次摘要（在线档不能贴旧分）
    let single = vec![Action::Race];
    trainer
        .select_action(&game, &single, &mut rng)
        .expect("单候选决策");
    assert!(trainer.last_search().is_none(), "fallback 不应留下摘要");
}

/// 搜索随机流独立派生：不消费调用方决策流
#[test]
fn search_consumes_one_decision_draw() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer = MatsuriSearchTrainer::new(cfg, super::SearchConfig::default().with_search_n(1))
        .expect("搜索训练员");
    let mut game = crate::testing::sample_game();
    game.stage = crate::game::Stage::Train;
    game.plan = game.derive_plan();
    game.base.distribution = vec![Vec::new(); 5];
    let actions = vec![Action::Train(0), Action::Rest];
    let mut rng = StdRng::seed_from_u64(123);
    let mut probe = StdRng::seed_from_u64(123);
    trainer
        .select_action(&game, &actions, &mut rng)
        .expect("搜索决策");
    // 与 ramen 一致：FlatSearch 从调用方决策流取一个 rollout 种子；
    // 局面规则流由 fork_for_rollout 独立派生，不读真实局面的规则流。
    probe.next_u64();
    assert_eq!(
        rng.next_u64(),
        probe.next_u64(),
        "搜索应恰好消费一个决策流随机字"
    );
}

/// 自选比赛最后期限：只搜比赛（必败候选不进期望基线）；中选与决策流消费不变
#[test]
fn deadline_turn_searches_race_only() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
        .expect("搜索训练员");
    let mut game = crate::testing::sample_game_with_uma(102102);
    game.turn = (29..=48)
        .rev()
        .find(|turn| game.base.uma.free_races[1].mask.contains_turn(*turn))
        .expect("第二区间应有可赛回合");
    game.stage = Stage::Train;
    game.plan = game.derive_plan();
    game.base.distribution = vec![Vec::new(); 5];
    let actions = game.list_actions().expect("候选动作");
    let race = game
        .forced_race(&actions)
        .expect("期限回合只剩比赛可避免育成失败");
    assert!(actions.len() > 1, "期限回合仍列出其它动作：{actions:?}");

    let mut rng = StdRng::seed_from_u64(123);
    let mut probe = StdRng::seed_from_u64(123);
    let chosen = trainer
        .select_action(&game, &actions, &mut rng)
        .expect("搜索决策");
    assert_eq!(chosen, race, "中选仍是比赛");
    let summary = trainer.last_search().expect("仍走搜索、留下摘要");
    assert_eq!(summary.candidates.len(), 1, "只搜比赛");
    assert_eq!(summary.candidates[0].index, race);
    assert_eq!(summary.chosen, race);
    assert!(
        (summary.baseline - summary.candidates[0].score).abs() < 1e-9,
        "期望基线 = 比赛期望分"
    );
    probe.next_u64();
    assert_eq!(rng.next_u64(), probe.next_u64(), "决策流仍只消费一个随机字");
}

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

/// Train / Advice / Event 三决策面的 `hand_index` 与 `MatsuriTrainer` 一致且在搜索候选内
#[test]
fn hand_index_matches_fallback_across_surfaces() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    cfg.search.train = true;
    cfg.search.advice = true;
    cfg.search.event = true;
    let fallback = MatsuriTrainer::new(cfg.clone());
    let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
        .expect("搜索训练员");

    // 1. Train 决策面
    let mut train_game = crate::testing::sample_game();
    train_game.stage = Stage::Train;
    train_game.plan = train_game.derive_plan();
    train_game.base.distribution = vec![Vec::new(); 5];
    let train_actions = vec![Action::Train(0), Action::Train(4), Action::Rest];
    let expected_train = fallback
        .select_action(&train_game, &train_actions, &mut StdRng::seed_from_u64(0))
        .expect("Train 手写");
    let mut rng = StdRng::seed_from_u64(77);
    let mut probe = StdRng::seed_from_u64(77);
    trainer
        .select_action(&train_game, &train_actions, &mut rng)
        .expect("Train 搜索");
    let train_summary = trainer.last_search().expect("Train 摘要");
    assert_eq!(train_summary.hand_index, expected_train);
    assert!(
        train_summary
            .candidates
            .iter()
            .any(|c| c.index == train_summary.hand_index),
        "Train hand_index 应在 candidates 内"
    );
    for c in &train_summary.candidates {
        assert!(c.official_score.is_finite());
        assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
    }
    probe.next_u64();
    assert_eq!(rng.next_u64(), probe.next_u64(), "Train 决策流仅消费 1 字");

    // 2. Advice 决策面（120 候选剪枝到 top-16，hand_index 必须保留在候选子集内）
    let mut advice_game = crate::testing::sample_game();
    advice_game.stage = Stage::Begin;
    advice_game.ensure_base_advice();
    let advice_actions = advice_game.advice_actions();
    assert!(advice_actions.len() > ADVICE_FINE_TOPK);
    let expected_advice = fallback
        .select_action(&advice_game, &advice_actions, &mut StdRng::seed_from_u64(0))
        .expect("Advice 手写");
    let mut rng = StdRng::seed_from_u64(88);
    let mut probe = StdRng::seed_from_u64(88);
    trainer
        .select_action(&advice_game, &advice_actions, &mut rng)
        .expect("Advice 搜索");
    let advice_summary = trainer.last_search().expect("Advice 摘要");
    assert_eq!(advice_summary.hand_index, expected_advice);
    assert!(
        advice_summary
            .candidates
            .iter()
            .any(|c| c.index == advice_summary.hand_index),
        "Advice 剪枝后 hand_index 必须在 candidates 内"
    );
    for c in &advice_summary.candidates {
        assert!(c.official_score.is_finite());
        assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
    }
    probe.next_u64();
    assert_eq!(rng.next_u64(), probe.next_u64(), "Advice 决策流仅消费 1 字");

    // 3. Event 决策面
    let mut event_game = crate::testing::sample_game();
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    let event = EventData {
        id: 999_001,
        name: "测试双选事件".to_string(),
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
    let expected_event = fallback
        .select_event_choice(
            &event_game,
            &event,
            &event.choices,
            &mut StdRng::seed_from_u64(0),
        )
        .expect("Event 手写");
    let mut rng = StdRng::seed_from_u64(99);
    let mut probe = StdRng::seed_from_u64(99);
    trainer
        .select_event_choice(&event_game, &event, &event.choices, &mut rng)
        .expect("Event 搜索");
    let event_summary = trainer.last_search().expect("Event 摘要");
    assert_eq!(event_summary.hand_index, expected_event);
    assert!(
        event_summary
            .candidates
            .iter()
            .any(|c| c.index == event_summary.hand_index),
        "Event hand_index 应在 candidates 内"
    );
    for c in &event_summary.candidates {
        assert!(c.official_score.is_finite());
        assert!(c.official_stdev >= 0.0 && c.official_stdev.is_finite());
    }
    probe.next_u64();
    assert_eq!(rng.next_u64(), probe.next_u64(), "Event 决策流仅消费 1 字");
}

/// 开启 `with_unbiased_eval_n` 不改变中选动作与主决策 RNG，且三决策面均产出有限无偏官方评分
#[test]
fn unbiased_eval_preserves_rng_and_choice_across_surfaces() {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 2;
    cfg.search.darc.enabled = false;
    cfg.search.train = true;
    cfg.search.advice = true;
    cfg.search.event = true;
    let plain = MatsuriSearchTrainer::new(cfg.clone(), SearchConfig::default().with_search_n(2))
        .expect("plain");
    let eval = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(2))
        .expect("eval")
        .with_unbiased_eval_n(4);

    // 1. Train
    let mut train_game = crate::testing::sample_game();
    train_game.stage = Stage::Train;
    train_game.plan = train_game.derive_plan();
    train_game.base.distribution = vec![Vec::new(); 5];
    let train_actions = vec![Action::Train(0), Action::Rest];
    let mut rng_plain = StdRng::seed_from_u64(314);
    let mut rng_eval = StdRng::seed_from_u64(314);
    let c_plain = plain
        .select_action(&train_game, &train_actions, &mut rng_plain)
        .expect("plain train");
    let c_eval = eval
        .select_action(&train_game, &train_actions, &mut rng_eval)
        .expect("eval train");
    assert_eq!(c_plain, c_eval, "Train 中选动作应逐比特一致");
    assert_eq!(
        rng_plain.next_u64(),
        rng_eval.next_u64(),
        "Train 主 RNG 不变"
    );
    assert!(
        plain
            .last_search()
            .expect("plain")
            .chosen_unbiased_official_score
            .is_none()
    );
    let u_train = eval
        .last_search()
        .expect("eval")
        .chosen_unbiased_official_score
        .expect("Train 应产出无偏评分");
    assert!(u_train.is_finite() && u_train > 0.0);

    // 2. Advice
    let mut advice_game = crate::testing::sample_game();
    advice_game.stage = Stage::Begin;
    advice_game.ensure_base_advice();
    let advice_actions = advice_game.advice_actions();
    let mut rng_plain = StdRng::seed_from_u64(271);
    let mut rng_eval = StdRng::seed_from_u64(271);
    let c_plain = plain
        .select_action(&advice_game, &advice_actions, &mut rng_plain)
        .expect("plain advice");
    let c_eval = eval
        .select_action(&advice_game, &advice_actions, &mut rng_eval)
        .expect("eval advice");
    assert_eq!(c_plain, c_eval, "Advice 中选动作应逐比特一致");
    assert_eq!(
        rng_plain.next_u64(),
        rng_eval.next_u64(),
        "Advice 主 RNG 不变"
    );
    let u_advice = eval
        .last_search()
        .expect("eval")
        .chosen_unbiased_official_score
        .expect("Advice 应产出无偏评分");
    assert!(u_advice.is_finite() && u_advice > 0.0);

    // 3. Event
    let mut event_game = crate::testing::sample_game();
    event_game.stage = Stage::Begin;
    event_game.plan = event_game.derive_plan();
    let event = EventData {
        id: 999_002,
        name: "无偏重估事件测试".to_string(),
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
    let mut rng_plain = StdRng::seed_from_u64(161);
    let mut rng_eval = StdRng::seed_from_u64(161);
    let c_plain = plain
        .select_event_choice(&event_game, &event, &event.choices, &mut rng_plain)
        .expect("plain event");
    let c_eval = eval
        .select_event_choice(&event_game, &event, &event.choices, &mut rng_eval)
        .expect("eval event");
    assert_eq!(c_plain, c_eval, "Event 中选选项应逐比特一致");
    assert_eq!(
        rng_plain.next_u64(),
        rng_eval.next_u64(),
        "Event 主 RNG 不变"
    );
    let u_event = eval
        .last_search()
        .expect("eval")
        .chosen_unbiased_official_score
        .expect("Event 应产出无偏评分");
    assert!(u_event.is_finite() && u_event > 0.0);
}

#[test]
fn route_dropped_on_substituted_fusion_and_non_standard_comp() {
    // 1. 标准默认卡组 [2,1,1,0,1] + 预设融合：is_route_deviated 必须为 false
    let mut std_game = crate::testing::sample_game();
    std_game.turn = 23;
    std_game.plan = std_game.derive_plan();
    std_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    assert!(
        !std_game.is_route_deviated(),
        "标准默认卡组在预设路线内不应触发偏离"
    );
    std_game.apply_window_fusion(2).expect("预设融合");
    assert!(
        !std_game.is_route_deviated(),
        "按预设完成的融合不应触发偏离"
    );

    // 2. 融合偏离（非预设 fused 配对 / 顶替）：is_route_deviated == true，且 route 权重自动失效（改大 route 不影响打分）
    let mut dev_game = crate::testing::sample_game();
    dev_game.turn = 47;
    dev_game.plan = dev_game.derive_plan();
    // 默认档 year2 融合 101->601, 201->701；此处改为 501->601（非预设配对）
    dev_game.set_advice(true, [101, 201, 301, 401, 501], [0, 0, 0, 0, 601]);
    assert!(
        dev_game.is_route_deviated(),
        "非预设融合配对必须触发 is_route_deviated"
    );
    let actions: Vec<Action> = dev_game
        .assignment_candidates()
        .into_iter()
        .map(Action::AssignAdvice)
        .collect();
    let mut cfg_zero_route = dev_game.config.clone();
    let mut deck_zero = (*cfg_zero_route.deck).clone();
    deck_zero.trainer.advice.route = 0.0;
    cfg_zero_route.deck = Arc::new(deck_zero);
    let mut cfg_huge_route = dev_game.config.clone();
    let mut deck_huge = (*cfg_huge_route.deck).clone();
    deck_huge.trainer.advice.route = 500.0;
    cfg_huge_route.deck = Arc::new(deck_huge);
    let scores_zero = MatsuriTrainer::new(cfg_zero_route)
        .score_actions(&dev_game, &actions)
        .expect("zero route scores");
    let scores_huge = MatsuriTrainer::new(cfg_huge_route)
        .score_actions(&dev_game, &actions)
        .expect("huge route scores");
    let max_diff = scores_zero
        .iter()
        .zip(scores_huge.iter())
        .map(|(a, b)| (a.1 - b.1).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_diff < 1e-9,
        "偏离时 route 先验必须完全失效（max_diff={max_diff}）"
    );

    // 3. 非标准 3 速卡组 [3,1,0,0,1]（回落 default 且 != [2,1,1,0,1]）：is_route_deviated == true
    let mut non_std = crate::testing::sample_game();
    // 将第 3 张力量卡（card_type=2）改为速卡（card_type=0），构造 [3,1,0,0,1]
    for card in &mut non_std.base.deck {
        if card.card_type == 2 {
            card.card_type = 0;
            break;
        }
    }
    assert!(
        non_std.is_route_deviated(),
        "非标准 3 速卡组回落 default 时必须触发 is_route_deviated"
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

/// 事件搜索 `run_event_rollout` 与 `run_event_noop_rollout` 使用 `rollout_trainer`（响应 `rollout_advice_head`）
#[test]
fn event_rollout_uses_rollout_trainer_instead_of_fallback() {
    let mut game = crate::testing::sample_game();
    game.turn = 22;
    game.stage = Stage::Begin;
    game.plan = game.derive_plan();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    let event = EventData {
        id: 999_009,
        name: "事件 rollout 教师一致性测试".to_string(),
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
    game.set_pending_events(vec![event.clone()]);

    let zero_row = format!("[{}]", vec!["0.0"; crate::ADVICE_FEAT_DIM].join(", "));
    let zero_w1 = vec![zero_row.as_str(); crate::advice_head::ADVICE_HIDDEN_DIM].join(",\n  ");
    let zero_h = vec!["0.0"; crate::advice_head::ADVICE_HIDDEN_DIM].join(", ");
    let zero_toml = format!(
        "version = {}\nhidden = {}\nw1 = [\n  {zero_w1}\n]\nb1 = [{zero_h}]\nw2 = [{zero_h}]\nb2 = 0.0\n",
        crate::ADVICE_HEAD_VERSION,
        crate::advice_head::ADVICE_HIDDEN_DIM
    );
    let zero_head = crate::AdviceHead::parse_toml(&zero_toml).expect("zero head");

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
    let peak_head = crate::AdviceHead::parse_toml(&peak_toml).expect("peak head");

    // 对照 A：主 advice_head 与 rollout_advice_head 均为 peak_head
    let mut cfg_direct = game.config.clone();
    cfg_direct.search.darc.enabled = false;
    cfg_direct.advice_head = Some(Arc::new(peak_head.clone()));
    cfg_direct.rollout_advice_head = None;
    let direct = MatsuriSearchTrainer::new(cfg_direct, SearchConfig::default().with_search_n(8))
        .expect("direct trainer");

    // 对照 B：fallback 为 zero_head，仅通过 rollout_advice_head 注入 peak_head
    let mut cfg_split = game.config.clone();
    cfg_split.search.darc.enabled = false;
    cfg_split.advice_head = Some(Arc::new(zero_head));
    cfg_split.rollout_advice_head = Some(Arc::new(peak_head));
    let split = MatsuriSearchTrainer::new(cfg_split, SearchConfig::default().with_search_n(8))
        .expect("split trainer");

    // 同一 seed 下，事件 rollout 与 no-op rollout 必须完全一致（证明走 rollout_trainer 而非 fallback）
    for seed in [42_u64, 1337, 9001] {
        let out_a = direct
            .run_event_rollout(&game, &event, 0, seed)
            .expect("direct event rollout");
        let out_b = split
            .run_event_rollout(&game, &event, 0, seed)
            .expect("split event rollout");
        assert!(
            (out_a.score - out_b.score).abs() < 1e-12,
            "run_event_rollout 应使用 rollout_trainer（seed={seed}: {} vs {}）",
            out_a.score,
            out_b.score
        );
        let noop_a = direct
            .run_event_noop_rollout(&game, seed)
            .expect("direct noop rollout");
        let noop_b = split
            .run_event_noop_rollout(&game, seed)
            .expect("split noop rollout");
        assert!(
            (noop_a - noop_b).abs() < 1e-12,
            "run_event_noop_rollout 应使用 rollout_trainer（seed={seed}: {noop_a} vs {noop_b}）"
        );
    }
}
