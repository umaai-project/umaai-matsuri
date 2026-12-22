//! D-ARC 剧本侧配置与诊断 DTO
//!
//! 风险排序、λ 调度与中位数护栏已下沉到 `umasim::search::objective::risk`；
//! 本模块只保留剧本专属的配置解析（`[search.darc]` 含 `enabled` 开关）与
//! 写入搜索摘要的诊断快照。

use serde::Deserialize;
use umasim::search::objective::risk::{RiskConfig, RiskGate};

use crate::MAX_TURN;

/// D-ARC 阶段 1 风险控制配置（`[search.darc]`）
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarcConfig {
    /// 是否启用 D-ARC 分布排序（默认 `false`；APEX 为默认方案，按需关闭 APEX 后开启）
    pub enabled: bool,
    /// 右尾条件期望分位带宽 α ∈ (0, 1]（默认 `0.15`）
    pub alpha: f64,
    /// 风险预算上限 λ_max ∈ [0, 1]（默认 `0.35`）
    pub lambda_max: f64,
    /// Logistic 调度斜率 k > 0（默认 `2.5`）
    pub k: f64,
    /// Logistic 中心阈值 z0（默认 `0.75`）
    pub z0: f64,
    /// 硬死区运气 Z 下界（z ≤ z_cut 时 λ ≡ 0，默认 `0.20`）
    pub z_cut: f64,
    /// 硬死区风险预算下界（λ_raw < λ_ε 时 λ ≡ 0，默认 `0.02`）
    pub lambda_eps: f64,
    /// 相对中位数护栏容差系数 c_δ ≥ 0（默认 `0.15`）
    pub delta_ratio: f64,
    /// 无法取得 σ_rem(t) 时的绝对保底容差 δ_floor ≥ 0（默认 `150.0`）
    pub delta_floor: f64,
    /// 中位数护栏软罚系数 μ ≥ 0（默认 `0.0`：走零罚快路径）
    pub mu: f64,
    /// 早盘保护回合数，`turn < min_turn` 时强制压零 λ（默认 `12`）
    pub min_turn: i32,
}

impl Default for DarcConfig {
    /// 与仓内默认层 `[search.darc]` 段同值（默认关闭）
    fn default() -> Self {
        Self {
            enabled: false,
            alpha: 0.15,
            lambda_max: 0.35,
            k: 2.5,
            z0: 0.75,
            z_cut: 0.20,
            lambda_eps: 0.02,
            delta_ratio: 0.15,
            delta_floor: 150.0,
            mu: 0.0,
            min_turn: 12,
        }
    }
}

impl DarcConfig {
    /// 关闭 D-ARC 的配置值（其余超参与默认档一致）
    pub const OFF: Self = Self {
        enabled: false,
        alpha: 0.15,
        lambda_max: 0.35,
        k: 2.5,
        z0: 0.75,
        z_cut: 0.20,
        lambda_eps: 0.02,
        delta_ratio: 0.15,
        delta_floor: 150.0,
        mu: 0.0,
        min_turn: 12,
    };

    /// 是否启用 D-ARC 排序（关闭时走引擎原生快路径）
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 覆盖启用开关（值语义：返回新配置并保留其余超参；命令行探针用）
    #[must_use]
    pub fn with_override(mut self, enabled: Option<bool>) -> Self {
        if let Some(enabled) = enabled {
            self.enabled = enabled;
        }
        self
    }

    /// 校验全部超参范围与有限性
    pub fn validate(&self) -> Result<(), String> {
        if !self.alpha.is_finite() || self.alpha <= 0.0 || self.alpha > 1.0 {
            return Err(format!("alpha 应在 (0, 1]（当前 {}）", self.alpha));
        }
        if !self.lambda_max.is_finite() || !(0.0..=1.0).contains(&self.lambda_max) {
            return Err(format!(
                "lambda_max 应在 [0, 1]（当前 {}）",
                self.lambda_max
            ));
        }
        if !self.k.is_finite() || self.k <= 0.0 {
            return Err(format!("k 应为正有限数（当前 {}）", self.k));
        }
        if !self.z0.is_finite() {
            return Err(format!("z0 应为有限数（当前 {}）", self.z0));
        }
        if !self.z_cut.is_finite() {
            return Err(format!("z_cut 应为有限数（当前 {}）", self.z_cut));
        }
        if !self.lambda_eps.is_finite() || self.lambda_eps < 0.0 || self.lambda_eps >= 1.0 {
            return Err(format!(
                "lambda_eps 应在 [0, 1)（当前 {}）",
                self.lambda_eps
            ));
        }
        if !self.delta_ratio.is_finite() || self.delta_ratio < 0.0 {
            return Err(format!(
                "delta_ratio 应为非负有限数（当前 {}）",
                self.delta_ratio
            ));
        }
        if !self.delta_floor.is_finite() || self.delta_floor < 0.0 {
            return Err(format!(
                "delta_floor 应为非负有限数（当前 {}）",
                self.delta_floor
            ));
        }
        if !self.mu.is_finite() || self.mu < 0.0 {
            return Err(format!("mu 应为非负有限数（当前 {}）", self.mu));
        }
        if !(0..=MAX_TURN).contains(&self.min_turn) {
            return Err(format!(
                "min_turn 应在 0..={MAX_TURN}（当前 {}）",
                self.min_turn
            ));
        }
        Ok(())
    }

    /// 转成引擎风险计算配置（丢弃剧本侧 `enabled` 调度开关）
    #[must_use]
    pub fn risk(&self) -> RiskConfig {
        RiskConfig {
            alpha: self.alpha,
            lambda_max: self.lambda_max,
            k: self.k,
            z0: self.z0,
            z_cut: self.z_cut,
            lambda_eps: self.lambda_eps,
            delta_ratio: self.delta_ratio,
            delta_floor: self.delta_floor,
            mu: self.mu,
            min_turn: self.min_turn,
        }
    }
}

/// 单次搜索的 D-ARC 诊断摘要（写入 `SearchSummary.darc`）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DarcTrace {
    /// 本次生效的风险预算 λ
    pub lambda: f64,
    /// 参与调度的实时运气 Z 值（首回合或不可用时为 `None`）
    pub z_luck: Option<f64>,
    /// 参与护栏的剩余不确定度 σ_rem(t)
    pub sigma_rem: Option<f64>,
    /// 生效的相对中位数容差 δ(t)
    pub delta: f64,
    /// 安全门控明细
    pub gate: RiskGate,
    /// 引擎纯均值首选在完整候选空间里的下标
    pub engine_pick: usize,
    /// D-ARC 是否改变了引擎首选（`chosen != engine_pick`）
    pub flipped: bool,
    /// 胜出候选的右尾条件期望 UC VaR
    pub chosen_ucvar: f64,
    /// 胜出候选的综合目标分 J
    pub chosen_objective: f64,
    /// 胜出候选承受的护栏软罚
    pub chosen_penalty: f64,
}
