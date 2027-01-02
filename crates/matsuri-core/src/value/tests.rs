//! `value::Model` 单元测试（拆分自 `value/model.rs` 以保持文件精炼）

use super::*;
use crate::testing::sample_game;

#[test]
fn flags_value_signs_benefit_and_harm() {
    let game = sample_game();
    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    let good = UmaFlags {
        good_trainer: true,
        ..Default::default()
    };
    let bad = UmaFlags {
        bad_trainer: true,
        ill: Ill::BAD_TRAINER,
        ..Default::default()
    };
    assert!(
        model.flags_value(Some(&good), 1.0) > 0.0,
        "加好调应为正收益"
    );
    assert!(model.flags_value(Some(&bad), 1.0) < 0.0, "加不调应为负收益");
    assert_eq!(
        model.flags_value(Some(&bad), -1.0),
        -model.flags_value(Some(&bad), 1.0),
        "移除与添加应反号"
    );
    assert_eq!(
        model.flags_value(Some(&bad), 1.0),
        -40.0,
        "BAD_TRAINER 不应双计"
    );
}

/// 教诲分配：价值矩阵会把 801 槽放到担当数最多的演目（与 apply_assignment 硬约束同口径）
#[test]
fn assignment_puts_801_on_most_assigned_act() {
    let mut game = sample_game();
    game.acquire_advice();
    game.set_advice_fused([801, 0, 0, 0, 0]);
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    let candidates = game.assignment_candidates();
    let best = candidates
        .iter()
        .max_by(|left, right| {
            model
                .assignment_value(left)
                .partial_cmp(&model.assignment_value(right))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .expect("120 个候选")
        .to_owned();
    let mut probe = game.clone();
    probe.apply_assignment(&best).expect("合法分配");
    let counts: Vec<usize> = (0..5)
        .map(|act| {
            probe
                .persons
                .iter()
                .filter(|person| person.act == Some(act))
                .count()
        })
        .collect();
    let target = (0..5)
        .max_by_key(|act| (counts[*act], usize::MAX - *act))
        .expect("5 演目");
    let slot = (0..5)
        .find(|act| probe.advice_fused()[*act] == 801)
        .expect("801 已分配");
    assert_eq!(slot, target, "801 应落在担当数最多的演目（{counts:?}）");
}

/// 五维边际评分：正增量有分、到上限后为 0
#[test]
fn status_marginal_saturates_at_limit() {
    let mut game = sample_game();
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert!(model.status_gain(&[50, 0, 0, 0, 0]) > 0.0, "速度增量应有分");
    let limit = game.uma().five_status_limit[0];
    game.uma_mut().five_status[0] = limit;
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert_eq!(
        model.status_gain(&[50, 0, 0, 0, 0]),
        0.0,
        "到上限后边际为 0"
    );
}

/// 溢出层：按生效上限标记近顶轴，只放大非近顶轴；全 0 时因子恒 1
#[test]
fn overflow_tilts_away_from_capped_axis() {
    let mut game = sample_game();
    let limit = game.uma().five_status_limit[0];
    game.uma_mut().five_status[0] = limit;
    let mut cfg = game.config.deck.trainer.clone();
    cfg.overflow = crate::deck_config::OverflowConfig {
        margin: 0.01,
        tilt: 0.5,
        keep: 0.0,
    };
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(model.ctx.near_cap[0], "速顶满应标记近顶");
    assert_eq!(model.ctx.overflow_factor[0], 1.0, "近顶轴不再额外压低");
    assert!(
        model.ctx.overflow_factor[3] > 1.0,
        "非近顶轴应被放大: {:?}",
        model.ctx.overflow_factor
    );

    cfg.overflow = crate::deck_config::OverflowConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    assert_eq!(model.ctx.overflow_factor, [1.0; 5], "全 0 = 关闭");
}
