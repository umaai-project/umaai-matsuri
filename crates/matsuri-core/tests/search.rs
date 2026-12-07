//! FlatSearch 搜索档：整局可复现 / 搜索预算 / 根动作与常规训练随机流对齐 / 事件队列恢复的代码正确性
//!
//! 常规单测覆盖 `search_n=1` 与 128 种子根动作对齐；大预算 `Race + D-ARC` 确定性由 `bench gate` 守护。

use anyhow::{Result, anyhow};
use matsuri_core::testing::sample_game;
use matsuri_core::{
    Action, MAX_TURN, MatsuriConfig, MatsuriGame, MatsuriSearchTrainer, MatsuriTrainer,
    MatsuriView, Stage,
};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use umaai_core::gamedata::EventChoice;
use umasim::game::{Game, Trainer};
use umasim::search::{FlatSearchGame, SearchConfig};

/// 整局观测：评分 / PT / 终局快照
type Outcome = (i32, i32, MatsuriView);

/// 用指定训练员跑满一局（固定主种子）
fn run(seed: u64, trainer: &impl Trainer<matsuri_core::MatsuriGame>) -> Result<Outcome> {
    let mut game = sample_game();
    game.set_rule_master(seed);
    let mut decision = StdRng::seed_from_u64(7);
    for _ in 0..=MAX_TURN {
        for _ in 0..5 {
            game.run_stage(trainer, &mut decision)?;
            if !game.next() {
                break;
            }
        }
        if game.career_failed || game.turn() >= MAX_TURN {
            break;
        }
    }
    game.on_simulation_end(trainer, &mut decision)?;
    Ok((
        game.uma().calc_score()?,
        game.uma().total_pt()?,
        game.view(),
    ))
}

fn search_config(n: usize) -> SearchConfig {
    SearchConfig::default().with_search_n(n).with_ucb(false)
}

/// 三类决策全开、小预算：同种子两次逐位一致
#[test]
fn search_full_game_is_reproducible() -> Result<()> {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer = MatsuriSearchTrainer::new(cfg, search_config(1))?;
    let a = run(61444, &trainer)?;
    let b = run(61444, &trainer)?;
    assert_eq!(a, b, "同种子搜索档应逐位一致");
    Ok(())
}

/// 搜索开关逐类关闭：关闭后与手写档同种子逐位一致
#[test]
fn search_scopes_off_match_handwritten() -> Result<()> {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    cfg.search.train = false;
    cfg.search.advice = false;
    cfg.search.event = false;
    let trainer = MatsuriSearchTrainer::new(cfg, search_config(1))?;
    let hand = MatsuriTrainer::new(MatsuriConfig::default());
    assert_eq!(run(61444, &trainer)?, run(61444, &hand)?);
    Ok(())
}

/// rollout 分支静默事件明细：记录开关不影响决策与终局，fork 后 `event_log` 为空
#[test]
fn rollout_fork_skips_event_log_without_changing_game() -> Result<()> {
    let mut base = sample_game();
    base.set_rule_master(61444);
    let trainer = MatsuriTrainer::new(MatsuriConfig::default());

    let mut normal = base.clone();
    let mut quiet = base.clone();
    quiet.record_events = false;
    let mut rng_normal = StdRng::seed_from_u64(7);
    let mut rng_quiet = StdRng::seed_from_u64(7);
    normal.run_full_game(&trainer, &mut rng_normal)?;
    quiet.run_full_game(&trainer, &mut rng_quiet)?;
    assert_eq!(
        normal.uma().calc_score()?,
        quiet.uma().calc_score()?,
        "事件明细开关不应改变评分"
    );
    assert_eq!(normal.uma().total_pt()?, quiet.uma().total_pt()?);
    assert!(!normal.event_log.is_empty(), "正常局面应记录事件");
    assert!(quiet.event_log.is_empty(), "静默局面不应记录事件");

    let mut forked = base.fork_for_rollout(61444);
    assert!(!forked.record_events, "fork_for_rollout 应关闭事件明细");
    forked.run_full_game(&trainer, &mut rng_quiet)?;
    assert!(forked.event_log.is_empty(), "rollout 分支不应记录事件");
    Ok(())
}

/// 单候选不搜：教练分配窗口之外的强制赛也走手写
#[test]
fn single_candidate_skips_search() -> Result<()> {
    let mut cfg = MatsuriConfig::default();
    cfg.search.search_n = 1;
    let trainer = MatsuriSearchTrainer::new(cfg, search_config(1))?;
    let game = sample_game();
    let actions = vec![matsuri_core::Action::Race];
    let mut rng = StdRng::seed_from_u64(1);
    let index = trainer.select_action(&game, &actions, &mut rng)?;
    assert_eq!(index, 0);
    Ok(())
}

struct SpeedOnly;

impl Trainer<MatsuriGame> for SpeedOnly {
    fn select_action(&self, _: &MatsuriGame, actions: &[Action], _: &mut StdRng) -> Result<usize> {
        actions
            .iter()
            .position(|a| *a == Action::Train(0))
            .ok_or_else(|| anyhow!("speed training missing"))
    }

    fn select_choice(
        &self,
        _: &MatsuriGame,
        _: &[Vec<EventChoice>],
        _: &mut StdRng,
    ) -> Result<usize> {
        Ok(0)
    }
}

/// 128 种子对齐：搜索根 `apply_root_action` 与常规 `run_stage` 在训练及训练后事件队列逐位一致
#[test]
fn root_and_live_train_share_failures_and_events() -> Result<()> {
    let mut root = sample_game();
    let mut prepare = StdRng::seed_from_u64(7);
    while root.stage != Stage::Train {
        root.run_stage(&SpeedOnly, &mut prepare)?;
        assert!(root.next());
    }
    root.uma_mut().vital = 25;
    let mut outcomes = [0; 3];
    let mut after_events = 0;
    for seed in 0..128 {
        let mut live = root.fork_for_rollout(seed);
        live.record_events = true;
        let mut branch = live.clone();
        let mut clean = StdRng::seed_from_u64(123);
        let mut noisy = clean.clone();
        for _ in 0..5 {
            noisy.next_u64();
        }
        let untouched = noisy.clone();
        live.run_stage(&SpeedOnly, &mut clean)?;
        branch.apply_root_action(&Action::Train(0), &mut noisy)?;
        assert_eq!(noisy, untouched, "root consumed decision RNG: seed={seed}");
        assert_eq!(live, branch, "root outcome or RNG cursor: seed={seed}");
        let success = branch.train_level_count[0] > root.train_level_count[0];
        let severe = branch.uma().flags.bad_trainer;
        let outcome = match (success, severe) {
            (true, _) => 0,
            (false, false) => 1,
            (false, true) => 2,
        };
        outcomes[outcome] += 1;
        after_events += branch.unresolved_events.len();
        assert!(live.next() && branch.next());
        assert_eq!(branch.stage, Stage::AfterTrain);
        live.run_stage(&SpeedOnly, &mut clean)?;
        branch.run_stage(&SpeedOnly, &mut noisy)?;
        assert_eq!(
            live, branch,
            "after-training events or RNG cursor: seed={seed}"
        );
    }
    assert!(outcomes.iter().all(|&n| n > 0));
    assert!(after_events > 0);
    Ok(())
}
