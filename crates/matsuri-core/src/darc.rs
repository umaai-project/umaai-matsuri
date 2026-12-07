//! 修净版 D-ARC 阶段 1（Distribution-Aware Risk Control）纯计算模块
//!
//! 本模块为无 I/O、无模拟器耦合的纯叶模块（仅依赖 `std` 与 `serde`），负责：
//! - 解析并校验 `[search.darc]` 风险控制配置 [`DarcConfig`]；
//! - 基于实时运气 $Z_{\text{luck}}(t)$ 与安全门控 [`Gate`] 计算带硬死区的风险预算 $\lambda(s_t)$；
//! - 在公共随机数（CRN）对齐的逐候选 rollout 分布上，结合右尾条件期望 $\operatorname{UCVaR}_\alpha$
//!   与连续缩放的逐候选配对差分中位数护栏软罚，完成候选排序与诊断追踪 [`DarcTrace`]。

use serde::Deserialize;

use crate::MAX_TURN;

/// D-ARC 阶段 1 风险控制配置（`[search.darc]`）
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarcConfig {
    /// 是否启用 D-ARC 分布排序（默认 `true`；关闭时走引擎原生快路径）
    pub enabled: bool,
    /// 右尾条件期望分位带宽 $\alpha \in (0, 1]$（默认 `0.15`）
    pub alpha: f64,
    /// 风险预算上限 $\lambda_{\max} \in [0, 1]$（默认 `0.35`）
    pub lambda_max: f64,
    /// Logistic 调度斜率 $k > 0$（默认 `2.5`）
    pub k: f64,
    /// Logistic 中心阈值 $z_0$（默认 `0.75`）
    pub z0: f64,
    /// 硬死区运气 Z 下界（$z \le z_{\text{cut}}$ 时 $\lambda \equiv 0$，默认 `0.20`）
    pub z_cut: f64,
    /// 硬死区风险预算下界（$\lambda_{\text{raw}} < \lambda_\varepsilon$ 时 $\lambda \equiv 0$，默认 `0.02`）
    pub lambda_eps: f64,
    /// 相对中位数护栏容差系数 $c_\delta \ge 0$（$\delta(t) = c_\delta \cdot \sigma_{\text{rem}}(t)$，默认 `0.15`）
    pub delta_ratio: f64,
    /// 无法取得 $\sigma_{\text{rem}}(t)$ 时的绝对保底容差 $\delta_{\text{floor}} \ge 0$（默认 `150.0`）
    pub delta_floor: f64,
    /// 中位数护栏软罚系数 $\mu \ge 0$（默认 `0.0`：走零罚快路径；覆盖层可按需设正值启用）
    pub mu: f64,
    /// 早盘保护回合数，`turn < min_turn` 时强制压零 $\lambda$，与 `[p90].guard_turn` 同口径（默认 `12`）
    pub min_turn: i32,
}

impl Default for DarcConfig {
    /// 与仓内默认层 `[search.darc]` 段同值（默认开启）
    fn default() -> Self {
        Self {
            enabled: true,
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
}

/// D-ARC 安全门控（任一异常/硬约束激活则强制压零 $\lambda$）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gate {
    /// 早盘保护回合未过（`game.turn() < cfg.min_turn`）
    pub early_turn: bool,
    /// 自选比赛义务区间临近（`game.is_obligation_pending(DARC_OBLIGATION_SLACK)`，`left <= need + 2`）
    pub obligation_pending: bool,
    /// 未来 `DARC_GATE_HORIZON` 回合内有未达标的発表会 / 本番检查点
    pub checkpoint_tight: bool,
    /// 马娘存在任意异常状态（`!game.uma().flags.ill.is_empty()`）
    pub ill: bool,
}

impl Gate {
    /// 安全门控是否全部放行（早盘保护已过、无强制义务、无紧迫检查点、无异常状态）
    #[must_use]
    pub const fn is_safe(self) -> bool {
        !self.early_turn && !self.obligation_pending && !self.checkpoint_tight && !self.ill
    }
}

/// 单个候选的 D-ARC 分布评估结果
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    /// 候选在输入切片中的位置下标
    pub index: usize,
    /// 算术均值 $\overline{Z}_a$
    pub mean: f64,
    /// 右尾条件期望 $\operatorname{UCVaR}_\alpha(Z_a)$
    pub ucvar: f64,
    /// 相对基准动作 $a^\star$ 的配对差分中位数损失 $\max(0, Q_{0.5}(Z_{a^\star} - Z_a))$
    pub median_loss: f64,
    /// 连续缩放后的中位数护栏软罚项
    pub penalty: f64,
    /// D-ARC 综合目标分 $J_a$
    pub objective: f64,
    /// 本次生效的风险预算 $\lambda(s_t)$
    pub lambda: f64,
    /// 本次生效的容差 $\delta(t)$
    pub delta: f64,
}

/// 单次搜索的 D-ARC 诊断摘要（写入 `SearchSummary.darc`）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DarcTrace {
    /// 本次生效的风险预算 $\lambda(s_t)$
    pub lambda: f64,
    /// 参与调度的实时运气 Z 值（首回合或不可用时为 `None`）
    pub z_luck: Option<f64>,
    /// 参与护栏的剩余不确定度 $\sigma_{\text{rem}}(t)$
    pub sigma_rem: Option<f64>,
    /// 生效的相对中位数容差 $\delta(t)$
    pub delta: f64,
    /// 安全门控明细
    pub gate: Gate,
    /// 引擎纯均值首选在完整候选空间里的下标
    pub engine_pick: usize,
    /// D-ARC 是否改变了引擎首选（`chosen != engine_pick`）
    pub flipped: bool,
    /// 胜出候选的 $\operatorname{UCVaR}_\alpha$
    pub chosen_ucvar: f64,
    /// 胜出候选的综合目标分 $J$
    pub chosen_objective: f64,
    /// 胜出候选承受的护栏软罚
    pub chosen_penalty: f64,
}

/// 计算带硬死区与安全门控的生效风险预算 $\lambda(s_t)$
///
/// 当门控关闭、`lambda_max <= 0`、`z_luck` 缺失/非有限、$z \le z_{\text{cut}}$ 或
/// Logistic 原值小于 `lambda_eps` 时，严格返回 `0.0`。
#[must_use]
pub fn effective_lambda(cfg: &DarcConfig, z_luck: Option<f64>, gate: Gate) -> f64 {
    if !gate.is_safe()
        || !cfg.lambda_max.is_finite()
        || cfg.lambda_max <= 0.0
        || !cfg.k.is_finite()
        || cfg.k <= 0.0
        || !cfg.z0.is_finite()
        || !cfg.z_cut.is_finite()
        || !cfg.lambda_eps.is_finite()
    {
        return 0.0;
    }
    let Some(z) = z_luck.filter(|v| v.is_finite()) else {
        return 0.0;
    };
    if z <= cfg.z_cut {
        return 0.0;
    }
    let raw = cfg.lambda_max / (1.0 + (-cfg.k * (z - cfg.z0)).exp());
    if !raw.is_finite() || raw < cfg.lambda_eps {
        0.0
    } else {
        raw
    }
}

/// 计算生效的中位数护栏相对容差 $\delta(t)$
fn effective_delta(cfg: &DarcConfig, sigma_rem: Option<f64>) -> f64 {
    match sigma_rem {
        Some(sigma) if sigma.is_finite() && sigma > 0.0 => cfg.delta_ratio * sigma,
        _ => cfg.delta_floor,
    }
}

/// 计算右尾条件期望 $\operatorname{UCVaR}_\alpha$（边界样本按剩余质量线性加权）
fn ucvar_alpha(samples: &[f64], alpha: f64, mean: f64) -> f64 {
    if alpha >= 1.0 || samples.len() <= 1 {
        return mean;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| b.total_cmp(a));
    let step = 1.0 / sorted.len() as f64;
    let mut remaining = alpha;
    let mut weighted_sum = 0.0;
    for &value in &sorted {
        if remaining <= 0.0 {
            break;
        }
        let take = remaining.min(step);
        weighted_sum += value * take;
        remaining -= take;
    }
    weighted_sum / alpha
}

/// 计算候选相对基准动作在 CRN 配对交集上的差分中位数损失 $\max(0, Q_{0.5}(Z_{a^\star} - Z_a))$
fn paired_median_loss(base_row: &[Option<f64>], cand_row: &[Option<f64>]) -> f64 {
    let mut diffs: Vec<f64> = base_row
        .iter()
        .zip(cand_row.iter())
        .filter_map(|(b, c)| match (b, c) {
            (Some(bv), Some(cv)) if bv.is_finite() && cv.is_finite() => Some(*bv - *cv),
            _ => None,
        })
        .collect();
    if diffs.is_empty() {
        return 0.0;
    }
    diffs.sort_by(|a, b| a.total_cmp(b));
    let m = diffs.len();
    let median = if m % 2 == 1 {
        diffs[m / 2]
    } else {
        0.5 * (diffs[m / 2 - 1] + diffs[m / 2])
    };
    median.max(0.0)
}

/// 对 CRN 对齐的逐候选 rollout 样本执行 D-ARC 阶段 1 分布排序
///
/// - `rows`：每行对应一个候选的有序原始 rollout 得分（失败槽位为 `None`）；
/// - `engine_pick`：引擎纯均值首选在 `rows` 中的下标（用作配对护栏基准与平局优先项）；
/// - 输入为空、`engine_pick` 越界、配置非法或任意候选无有效样本时返回 `None`；
/// - $\lambda = 0$ 时走零罚项快路径，严格将 `engine_pick` 置首位以保证与引擎纯均值逐位等价；
/// - $\lambda > 0$ 时按综合目标分 $J_a$ 降序排列，严格平局优先保留 `engine_pick`，其次取较小下标，绝不硬过滤任何候选。
#[must_use]
pub fn rank(
    rows: &[Vec<Option<f64>>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z_luck: Option<f64>,
    sigma_rem: Option<f64>,
    gate: Gate,
) -> Option<Vec<Pick>> {
    if rows.is_empty() || engine_pick >= rows.len() || cfg.validate().is_err() {
        return None;
    }

    let mut finite_rows: Vec<Vec<f64>> = Vec::with_capacity(rows.len());
    let mut means: Vec<f64> = Vec::with_capacity(rows.len());
    for row in rows {
        let samples: Vec<f64> = row
            .iter()
            .filter_map(|v| v.filter(|x| x.is_finite()))
            .collect();
        if samples.is_empty() {
            return None;
        }
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        if !mean.is_finite() {
            return None;
        }
        finite_rows.push(samples);
        means.push(mean);
    }

    let lambda = effective_lambda(cfg, z_luck, gate);
    let delta = effective_delta(cfg, sigma_rem);

    if lambda == 0.0 {
        let mut picks: Vec<Pick> = means
            .into_iter()
            .enumerate()
            .map(|(index, mean)| Pick {
                index,
                mean,
                ucvar: mean,
                median_loss: 0.0,
                penalty: 0.0,
                objective: mean,
                lambda: 0.0,
                delta,
            })
            .collect();
        picks.sort_by(|a, b| {
            (a.index != engine_pick)
                .cmp(&(b.index != engine_pick))
                .then_with(|| b.mean.total_cmp(&a.mean))
                .then_with(|| a.index.cmp(&b.index))
        });
        return Some(picks);
    }

    let base_row = &rows[engine_pick];
    let penalty_scale = if cfg.lambda_max > 0.0 {
        lambda / cfg.lambda_max
    } else {
        0.0
    };

    let mut picks: Vec<Pick> = finite_rows
        .iter()
        .enumerate()
        .map(|(index, samples)| {
            let mean = means[index];
            let ucvar = ucvar_alpha(samples, cfg.alpha, mean);
            let (median_loss, penalty) = if index == engine_pick || cfg.mu == 0.0 {
                (0.0, 0.0)
            } else {
                let loss = paired_median_loss(base_row, &rows[index]);
                (loss, cfg.mu * penalty_scale * (loss - delta).max(0.0))
            };
            let objective = (1.0 - lambda) * mean + lambda * ucvar - penalty;
            Pick {
                index,
                mean,
                ucvar,
                median_loss,
                penalty,
                objective,
                lambda,
                delta,
            }
        })
        .collect();

    picks.sort_by(|a, b| {
        b.objective
            .total_cmp(&a.objective)
            .then_with(|| (a.index != engine_pick).cmp(&(b.index != engine_pick)))
            .then_with(|| a.index.cmp(&b.index))
    });
    Some(picks)
}

/// 返回 D-ARC 分布排序后的首选候选（等价于 `rank(...).and_then(|v| v.into_iter().next())`）
#[must_use]
pub fn pick(
    rows: &[Vec<Option<f64>>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z_luck: Option<f64>,
    sigma_rem: Option<f64>,
    gate: Gate,
) -> Option<Pick> {
    rank(rows, engine_pick, cfg, z_luck, sigma_rem, gate).and_then(|v| v.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadzone_returns_exact_zero_lambda() {
        let cfg = DarcConfig {
            enabled: true,
            ..DarcConfig::default()
        };
        let safe = Gate::default();

        // z_luck 缺失或非有限
        assert_eq!(effective_lambda(&cfg, None, safe), 0.0);
        assert_eq!(effective_lambda(&cfg, Some(f64::NAN), safe), 0.0);
        assert_eq!(effective_lambda(&cfg, Some(f64::INFINITY), safe), 0.0);

        // z <= z_cut 硬死区严格返回 0.0
        assert_eq!(effective_lambda(&cfg, Some(-1.0), safe), 0.0);
        assert_eq!(effective_lambda(&cfg, Some(0.0), safe), 0.0);
        assert_eq!(effective_lambda(&cfg, Some(cfg.z_cut), safe), 0.0);

        // raw < lambda_eps 硬死区严格返回 0.0（抬高 lambda_eps 触发该分支）
        let high_eps = DarcConfig {
            enabled: true,
            z_cut: -5.0,
            lambda_eps: 0.10,
            ..DarcConfig::default()
        };
        assert_eq!(effective_lambda(&high_eps, Some(0.0), safe), 0.0);

        // 高顺风超过双死区：返回严格正的 Logistic 风险预算且不超过 lambda_max
        let lam = effective_lambda(&cfg, Some(1.5), safe);
        assert!(lam > cfg.lambda_eps && lam < cfg.lambda_max);
    }

    #[test]
    fn penalty_scales_continuously_with_lambda() {
        let cfg = DarcConfig {
            enabled: true,
            z_cut: -10.0,
            lambda_eps: 0.0,
            delta_ratio: 0.0,
            delta_floor: 10.0,
            mu: 6.0,
            ..DarcConfig::default()
        };
        let safe = Gate::default();
        // 基准稳定 100，备选全样本低 60（median_loss = 60 > delta = 10）
        let rows = vec![vec![Some(100.0); 10], vec![Some(40.0); 10]];

        // 令 z 从 -3.0 逐步增大，观测 penalty 与 lambda / lambda_max 的连续线性比例关系
        let mut prev_penalty = 0.0;
        for z in [-3.0, -2.0, -1.0, 0.0, 1.0, 2.0] {
            let picks = rank(&rows, 0, &cfg, Some(z), None, safe).expect("应正常排序");
            let cand = picks.iter().find(|p| p.index == 1).expect("候选 1 存在");
            let expected = cfg.mu * (cand.lambda / cfg.lambda_max) * (60.0 - 10.0);
            assert!(
                (cand.penalty - expected).abs() < 1e-12,
                "罚项应严格按 lambda / lambda_max 连续缩放"
            );
            assert!(
                cand.penalty >= prev_penalty,
                "z 增大时罚项应单调连续上升（无悬崖跳变）"
            );
            prev_penalty = cand.penalty;
        }
        // lambda -> 0+ 时 penalty -> 0+
        let tiny = rank(&rows, 0, &cfg, Some(-5.0), None, safe).expect("极小 lambda");
        let tiny_cand = tiny.iter().find(|p| p.index == 1).expect("候选 1");
        assert!(tiny_cand.penalty > 0.0 && tiny_cand.penalty < 1e-3);
    }

    #[test]
    fn paired_median_diff_guardrail_reduces_variance() {
        let cfg = DarcConfig {
            enabled: true,
            alpha: 0.25,
            lambda_max: 0.5,
            k: 2.5,
            z0: 0.5,
            z_cut: 0.0,
            lambda_eps: 0.01,
            delta_ratio: 0.15,
            delta_floor: 100.0,
            mu: 2.0,
            min_turn: 12,
        };
        let safe = Gate::default();

        // 8 个 CRN 场景，含 1 个基准失败槽位（None）与 1 个候选失败槽位（None）
        // 配对交集为下标 0,1,2,3,4,7（共 6 对），其中：
        // - 基准 [1000, 1000, 1000, 1000, 1000, None, 1000, 1000]
        // - 高右尾备选：前 4 槽略低 120，第 5 槽低 120，第 8 槽暴涨 +800（均值略低但右尾极强）
        let base_a = vec![
            Some(1000.0),
            Some(1000.0),
            Some(1000.0),
            Some(1000.0),
            Some(1000.0),
            None,
            Some(1000.0),
            Some(1000.0),
        ];
        let cand_b = vec![
            Some(880.0),
            Some(880.0),
            Some(880.0),
            Some(880.0),
            Some(880.0),
            Some(500.0),
            None,
            Some(1800.0),
        ];
        // 共因平移 +5000：配对差分中位数损失必须严格不变
        let shift = |row: &[Option<f64>]| -> Vec<Option<f64>> {
            row.iter().map(|v| v.map(|x| x + 5000.0)).collect()
        };
        let p_raw = rank(
            &[base_a.clone(), cand_b.clone()],
            0,
            &cfg,
            Some(2.0),
            Some(600.0),
            safe,
        )
        .expect("原始排序");
        let p_shifted = rank(
            &[shift(&base_a), shift(&cand_b)],
            0,
            &cfg,
            Some(2.0),
            Some(600.0),
            safe,
        )
        .expect("共因平移排序");

        let b_raw = p_raw.iter().find(|p| p.index == 1).expect("raw cand 1");
        let b_shift = p_shifted
            .iter()
            .find(|p| p.index == 1)
            .expect("shift cand 1");
        assert!(
            (b_raw.median_loss - 120.0).abs() < 1e-12,
            "配对交集 6 槽差分为 [120,120,120,120,120,-800]，中位数应为 120，实得 {}",
            b_raw.median_loss
        );
        assert!(
            (b_raw.median_loss - b_shift.median_loss).abs() < 1e-12,
            "配对差分中位数对共因平移应严格不变"
        );
        assert!(b_raw.penalty > 0.0, "median_loss=120 > delta=90 应承受软罚");
        // 高右尾候选在付出软罚后仍可合法胜出（绝不硬过滤）
        assert_eq!(p_raw[0].index, 1, "高右尾候选付罚后应可反超基准");
    }

    #[test]
    fn gate_closes_on_ill_checkpoint_and_obligation() {
        let cfg = DarcConfig {
            enabled: true,
            ..DarcConfig::default()
        };
        let high_z = Some(2.5);
        assert!(effective_lambda(&cfg, high_z, Gate::default()) > 0.0);

        let closed_cases = [
            Gate {
                early_turn: true,
                obligation_pending: false,
                checkpoint_tight: false,
                ill: false,
            },
            Gate {
                early_turn: false,
                obligation_pending: true,
                checkpoint_tight: false,
                ill: false,
            },
            Gate {
                early_turn: false,
                obligation_pending: false,
                checkpoint_tight: true,
                ill: false,
            },
            Gate {
                early_turn: false,
                obligation_pending: false,
                checkpoint_tight: false,
                ill: true,
            },
        ];
        let rows = vec![
            vec![Some(1000.0), Some(1000.0), Some(1000.0), Some(1000.0)],
            vec![Some(800.0), Some(800.0), Some(800.0), Some(1500.0)],
        ];
        for gate in closed_cases {
            assert!(!gate.is_safe());
            assert_eq!(effective_lambda(&cfg, high_z, gate), 0.0);
            let picked = pick(&rows, 0, &cfg, high_z, Some(500.0), gate).expect("门控关闭仍可排序");
            assert_eq!(picked.index, 0, "门控关闭时必须严格保留 engine_pick");
            assert_eq!(picked.lambda, 0.0);
            assert_eq!(picked.penalty, 0.0);
        }
    }

    #[test]
    fn tie_prefers_engine_pick_then_lower_index() {
        let cfg = DarcConfig {
            enabled: true,
            ..DarcConfig::default()
        };
        let safe = Gate::default();
        // 三个候选分布完全相同 -> objective 严格平局
        let rows = vec![
            vec![Some(100.0), Some(200.0), Some(300.0), Some(400.0)],
            vec![Some(100.0), Some(200.0), Some(300.0), Some(400.0)],
            vec![Some(100.0), Some(200.0), Some(300.0), Some(400.0)],
        ];

        // 1. lambda > 0：严格平局优先保留 engine_pick (= 2)，其余按较小下标 0 < 1
        let ranked_pos =
            rank(&rows, 2, &cfg, Some(2.0), Some(500.0), safe).expect("正 lambda 平局");
        let order_pos: Vec<usize> = ranked_pos.iter().map(|p| p.index).collect();
        assert_eq!(order_pos, vec![2, 0, 1]);

        // 2. lambda == 0：严格平局同样优先保留 engine_pick (= 1)，其余按较小下标 0 < 2
        let ranked_zero =
            rank(&rows, 1, &cfg, Some(0.0), Some(500.0), safe).expect("零 lambda 平局");
        let order_zero: Vec<usize> = ranked_zero.iter().map(|p| p.index).collect();
        assert_eq!(order_zero, vec![1, 0, 2]);
    }

    #[test]
    fn min_turn_validation_enforces_turn_bounds() {
        let valid_zero = DarcConfig {
            min_turn: 0,
            ..DarcConfig::default()
        };
        assert!(valid_zero.validate().is_ok());

        let valid_max = DarcConfig {
            min_turn: MAX_TURN,
            ..DarcConfig::default()
        };
        assert!(valid_max.validate().is_ok());

        let neg = DarcConfig {
            min_turn: -1,
            ..DarcConfig::default()
        };
        assert!(neg.validate().is_err(), "min_turn = -1 应被拒绝");

        let over = DarcConfig {
            min_turn: MAX_TURN + 1,
            ..DarcConfig::default()
        };
        assert!(over.validate().is_err(), "min_turn = MAX_TURN + 1 应被拒绝");
    }

    #[test]
    fn mu_zero_fast_path_skips_penalty() {
        let cfg = DarcConfig {
            enabled: true,
            z_cut: -10.0,
            lambda_eps: 0.0,
            delta_ratio: 0.0,
            delta_floor: 10.0,
            mu: 0.0,
            ..DarcConfig::default()
        };
        let safe = Gate::default();
        // 备选全样本低于基准 60（远超 delta = 10），mu == 0.0 时应走零罚快路径
        let rows = vec![
            vec![Some(100.0); 8],
            vec![
                Some(40.0),
                Some(40.0),
                Some(40.0),
                Some(40.0),
                Some(40.0),
                Some(40.0),
                Some(40.0),
                Some(400.0),
            ],
        ];
        let picks = rank(&rows, 0, &cfg, Some(2.0), None, safe).expect("mu=0 应正常排序");
        let cand = picks.iter().find(|p| p.index == 1).expect("候选 1 存在");
        assert!(cand.lambda > 0.0, "应处于正风险预算区间");
        assert_eq!(cand.median_loss, 0.0, "mu=0 快路径应跳过中位数损失计算");
        assert_eq!(cand.penalty, 0.0, "mu=0 快路径软罚必须严格为 0.0");
        let expected_obj = (1.0 - cand.lambda) * cand.mean + cand.lambda * cand.ucvar;
        assert!(
            (cand.objective - expected_obj).abs() < 1e-12,
            "mu=0 目标分应精确等于 (1-λ)*mean + λ*ucvar"
        );
    }
}
