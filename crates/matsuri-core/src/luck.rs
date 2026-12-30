//! 零漂移运气追踪与 P90 早期重开：引擎实现的薄层
//!
//! 实现在 [`umasim::luck`]（总回合作为构造参数 `total_turns`）；本模块只做再导出，
//! 保持 `matsuri_core::luck::*` 与顶层 re-export 的路径不变。

pub use umasim::luck::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn train_in(turn: i32, hand: f64, best: f64, stdev: f64) -> DecisionInput {
        DecisionInput {
            turn,
            surface: DecisionSurface::Train,
            hand_official_score: hand,
            best_official_score: best,
            rollout_stdev: stdev,
            career_failed_rate: 0.0,
            hard_quit_triggered: false,
        }
    }

    #[test]
    fn dynamic_rank_thresholds_and_regret_trigger_warn_and_quit() {
        let cases = [
            (P90Mode::Aggressive, 0.50, 0.50, 0.50),
            (P90Mode::Balanced, 0.50, 0.375, 0.25 + 0.25 / 66.0),
            (P90Mode::Conservative, 0.25, 0.125, 0.25 / 66.0),
        ];
        for (mode, at_12, at_45, at_77) in cases {
            let mut tracker = LuckTracker::new(
                P90Config {
                    mode,
                    guard_turn: 12,
                    ..P90Config::default()
                },
                crate::MAX_TURN,
            )
            .expect("valid");
            let s0 = tracker
                .step_selfplay(train_in(0, 80_000.0, 80_000.0, 1_500.0), 80_000.0)
                .expect("t0");
            assert_eq!(s0.quit_threshold, None);
            assert!((s0.luck_rank_pct - 0.5).abs() < 1e-9);

            let s12 = tracker
                .step_selfplay(train_in(12, 80_000.0, 80_000.0, 1_400.0), 80_000.0)
                .expect("t12");
            assert!((s12.quit_threshold.expect("t12 th") - at_12).abs() < 1e-9);

            let s45 = tracker
                .step_selfplay(train_in(45, 80_000.0, 80_000.0, 1_000.0), 80_000.0)
                .expect("t45");
            assert!((s45.quit_threshold.expect("t45 th") - at_45).abs() < 1e-9);

            let s77 = tracker
                .step_selfplay(train_in(77, 80_000.0, 80_000.0, 300.0), 80_000.0)
                .expect("t77");
            assert!((s77.quit_threshold.expect("t77 th") - at_77).abs() < 1e-9);
        }

        // 激进档（50% → 50%）：手气持平（0）但偏离 AI 产生遗憾 -> 净排位 < 50% 触发 Warn -> Quit
        let mut tracker = LuckTracker::new(
            P90Config {
                mode: P90Mode::Aggressive,
                guard_turn: 12,
                confirm_turns: 2,
                ..P90Config::default()
            },
            crate::MAX_TURN,
        )
        .expect("valid");
        tracker
            .observe_decision(train_in(0, 80_000.0, 80_500.0, 1_500.0))
            .expect("t0");
        tracker
            .record_actual(ActualChoiceInput {
                hand_official_score: 80_000.0,
                best_official_score: 80_500.0,
                actual_official_score: 79_500.0,
                unbiased_actual_official_score: None,
            })
            .expect("actual");
        let s12 = tracker
            .observe_decision(train_in(12, 79_500.0, 79_500.0, 1_300.0))
            .expect("t12");
        assert!(s12.luck_z.abs() < 1e-9);
        assert!(s12.luck_rank_pct < 0.50);
        assert_eq!(s12.quit_status, QuitStatus::Warn { streak: 1 });
        tracker
            .record_actual(ActualChoiceInput {
                hand_official_score: 79_500.0,
                best_official_score: 79_500.0,
                actual_official_score: 79_500.0,
                unbiased_actual_official_score: None,
            })
            .expect("actual 12");
        let s13 = tracker
            .observe_decision(train_in(13, 79_500.0, 79_500.0, 1_300.0))
            .expect("t13");
        assert_eq!(
            s13.quit_status,
            QuitStatus::Quit {
                reason: QuitReason::LowP90Probability { streak: 2 }
            }
        );
    }

    #[test]
    fn absolute_target_score_uses_mode_prob_thresholds() {
        for (mode, expected_th) in [
            (P90Mode::Aggressive, 0.05),
            (P90Mode::Balanced, 0.02),
            (P90Mode::Conservative, 0.01),
        ] {
            let mut tracker = LuckTracker::new(
                P90Config {
                    mode,
                    target_score: 90_000.0,
                    guard_turn: 12,
                    confirm_turns: 2,
                    ..P90Config::default()
                },
                crate::MAX_TURN,
            )
            .expect("valid");
            tracker
                .step_selfplay(train_in(0, 80_000.0, 80_000.0, 1_000.0), 80_000.0)
                .expect("t0");
            let s20 = tracker
                .step_selfplay(train_in(20, 80_000.0, 80_000.0, 800.0), 80_000.0)
                .expect("t20");
            assert_eq!(s20.quit_threshold, Some(expected_th));
            assert!(s20.p90_prob < expected_th);
            assert_eq!(s20.quit_status, QuitStatus::Warn { streak: 1 });
        }
    }
}
