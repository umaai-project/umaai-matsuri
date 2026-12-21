//! FlatSearch 搜索契约适配：`impl FlatSearchGame for MatsuriGame`
//!
//! 搜索契约（默认 rollout 训练员 / 根动作 / 分支）属于搜索层；局面模块不依赖具体训练员。

use anyhow::{Result, anyhow};
use rand::rngs::StdRng;
use umasim::game::Game;
use umasim::search::FlatSearchGame;

use crate::config::MatsuriConfig;
use crate::game::{Action, MatsuriGame, Stage};
use crate::trainer::MatsuriTrainer;

impl FlatSearchGame for MatsuriGame {
    /// rollout 基策 = 本剧本的手写训练员（随机基策搜出来的动作价值没有可用口径）
    type RolloutTrainer = MatsuriTrainer;

    /// 没有 leaf 估值器时声明 `false`：搜索入口会直接拒绝 `max_depth > 0`
    const SUPPORTS_TRUNCATED_LEAF: bool = false;

    fn default_rollout_trainer() -> Self::RolloutTrainer {
        // 兜底用仓内默认档；调用方应经 `with_rollout_trainer` 注入随局配置
        MatsuriTrainer::new(MatsuriConfig::default())
    }

    fn apply_root_action(&mut self, action: &Self::Action, _rng: &mut StdRng) -> Result<()> {
        // 必须与 `run_stage` 内执行动作的方式逐字一致：走本局面自持的策略流，
        // 不能用调用方的决策流（否则根动作随机来源不一致，CRN 在根节点分叉）
        self.apply_selected_action(action)
    }

    /// 根动作后的阶段收尾：教诲分配停 `Begin` / `End` 内部，必须补跑剩余逻辑
    ///
    /// - `Begin + AssignAdvice`：只重掷追加稽古（授予 / 分配已由根动作完成）；
    /// - `Begin + 事件`：补跑完整 `begin_tail`；
    /// - `End + AssignAdvice`：补跑进化提示 + 追加稽古作废；
    /// - `End + 事件`：先补教诲窗口（事件在 `End` 中早于教诲处理），再补尾部。
    fn finish_root_stage(
        &mut self,
        action: &Self::Action,
        trainer: &Self::RolloutTrainer,
        decision: &mut StdRng,
    ) -> Result<()> {
        match self.stage {
            Stage::Begin => {
                let Some(mut strategy) = self.strategy.take() else {
                    return Err(anyhow!(
                        "策略流缺失：根动作收尾应由 fork_for_rollout 派生策略流"
                    ));
                };
                let result = if matches!(action, Action::AssignAdvice(_)) {
                    self.roll_kensan(&mut strategy);
                    Ok(())
                } else {
                    self.begin_tail(trainer, decision, &mut strategy)
                };
                self.strategy = Some(strategy);
                result
            }
            Stage::End => {
                let result = match action {
                    Action::AssignAdvice(_) => Ok(()),
                    Action::ChooseFusion(_) => self.decide_advice_assignment(trainer, decision),
                    _ => self.settle_advice_window(trainer, decision),
                };
                self.finish_end_tail();
                result
            }
            _ => Ok(()),
        }
    }

    fn fork_for_rollout(&self, rollout_seed: u64) -> Self {
        // 分支 = 轻量克隆（跳过 event_log / deck_warnings）+ 注入 rollout 主种子
        let mut game = self.clone_for_rollout();
        game.set_rule_master(rollout_seed);
        game
    }

    /// 搜索口径：技能 + 有效区 PT 估值 × `pt_favor_rate` + 溢出区 PT 估值 + 五维公式
    ///
    /// `pt_favor_rate = 1.0` 时严格等于 [`Game::calc_score`]；显式 `pt_favor_rate > 1`
    /// 只放大有效区（`P <= C_max`），不放大溢出区斜率。
    fn search_score(&self, pt_favor_rate: f64) -> Result<f64> {
        let parts = self.score_parts()?;
        let (eff, overflow) = self.eval_skill_score_parts();
        let pt = (eff * pt_favor_rate + overflow).round() as i32;
        Ok((parts.skill + pt + parts.five_status.iter().sum::<i32>()) as f64)
    }
}
