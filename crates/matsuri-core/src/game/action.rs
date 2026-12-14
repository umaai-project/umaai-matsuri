//! 剧本动作（`Action`）与结算入口
//!
//! `apply` 只负责把动作落到局面上，**取哪条随机流由 `run_stage` 决定**（策略流）。
//! 训练 / 稽古的数值与后处理在 [`train`](super::train)，比赛 / 休息 / 出行 / 治病
//! 的结算入口在 [`settle`](super::settle)，契约 impl 在 [`traits`](super::traits)。

use std::fmt::Display;

use super::advice::{AdviceAssignment, FusionPlan};

/// 剧本动作
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// 普通训练（0–4：速 / 耐 / 力 / 根 / 智）
    Train(u8),
    /// 演目稽古（0–4：演目下标 = 训练位下标；合宿回合全部训练变稽古、槽满时对应位变稽古）
    ActTrain(u8),
    /// 比赛（目标赛 / URA 决赛强制，或非比赛回合自选）
    Race,
    /// 休息（普通 / 合宿版由回合决定）
    Rest,
    /// 普通出行
    NormalOuting,
    /// 友人（吾妻）出行
    FriendOuting,
    /// 治病
    Clinic,
    /// 教诲分配方案（**只作为剧本决策点的候选出现**，不在 `list_actions` 动作集里）
    ///
    /// 每个教诲窗口由 `stage_body` 构造 120 个候选、交给 `Trainer::select_action` 选；
    /// 应用时只做槽位重排，不消耗随机流。
    AssignAdvice(AdviceAssignment),
    /// 教诲动态融合方案（**仅在 `[search].dynamic_fusion = true` 的 T23/T47 `End` 窗口出现**）
    ///
    /// 复用 `Stage::End` 阶段号，应用时就地写入融合槽位并执行硬约束，不消耗随机流。
    ChooseFusion(FusionPlan),
}

impl Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Train(idx) => write!(f, "训练{idx}"),
            Self::ActTrain(act) => write!(f, "稽古{act}"),
            Self::Race => write!(f, "比赛"),
            Self::Rest => write!(f, "休息"),
            Self::NormalOuting => write!(f, "普通出行"),
            Self::FriendOuting => write!(f, "友人出行"),
            Self::Clinic => write!(f, "治病"),
            Self::AssignAdvice(assign) => write!(f, "教诲分配{assign}"),
            Self::ChooseFusion(plan) => write!(f, "教诲融合({plan})"),
        }
    }
}

/// 五维轴名（与 CLI 面板同口径）
const AXIS_LABELS: [&str; 5] = ["速", "耐", "力", "根", "智"];
/// 演目短名（与 CLI 面板同口径）
const ACT_SHORT_LABELS: [&str; 5] = ["流镝", "神旗", "纳舞", "大曳", "飞悬"];

impl Action {
    /// 决策展示名：`速训练` / `飞悬稽古` / `比赛` / `友人出行`
    #[must_use]
    pub fn decision_label(&self) -> String {
        match self {
            Self::Train(train) => format!(
                "{}训练",
                AXIS_LABELS.get(usize::from(*train)).copied().unwrap_or("?")
            ),
            Self::ActTrain(act) => format!(
                "{}稽古",
                ACT_SHORT_LABELS
                    .get(usize::from(*act))
                    .copied()
                    .unwrap_or("演目")
            ),
            Self::ChooseFusion(plan) => format!("融合({})", plan.describe()),
            other => other.to_string(),
        }
    }
}

#[cfg(test)]
mod label_tests {
    use super::Action;

    #[test]
    fn decision_labels_are_readable() {
        assert_eq!(Action::Train(0).decision_label(), "速训练");
        assert_eq!(Action::Train(4).decision_label(), "智训练");
        assert_eq!(Action::ActTrain(0).decision_label(), "流镝稽古");
        assert_eq!(Action::ActTrain(4).decision_label(), "飞悬稽古");
        assert_eq!(Action::FriendOuting.decision_label(), "友人出行");
    }
}
