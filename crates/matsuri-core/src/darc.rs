//! D-ARC 排序层：中位数锚定的非对称风险约束。
//!
//! 设计文档：`docs/darc.md`。淘汰与决赛共用 `rank`，`pick` 只取排序首项。
//! 本模块只处理候选在配对种子上的原始分，不碰模拟器、随机流或 rollout 策略。
//!
//! ```text
//! λ = 0: J = mean
//! λ > 0: J = (1−λ)·mean + λ·UCVaR_α − λ·μ·max(0, best_median − median − δ)
//! ```
//!
//! `λ = 0` 时保留引擎首选，其余候选按原始样本的累计均值降序排列。
//! `λ > 0` 时中位数差只产生随 `λ` 缩放的软罚，不淘汰候选，也不另设死区。
//! `UCVaR_α` 按最高 `α` 概率质量加权，边界样本按所需质量计入。

use serde::Deserialize;

/// D-ARC 排序配置（`matsuri_config [search.darc]`；缺省整段 = 关闭）
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarcConfig {
    /// 是否启用 D-ARC 风险预算
    pub enabled: bool,
    /// 上尾质量 `α`：取最高 `α` 概率质量上的条件均值
    pub alpha: f64,
    /// 风险预算上限 `λ_max`
    pub lambda_max: f64,
    /// 门控陡度 `k`
    pub k: f64,
    /// 门控中点 `z0`：`z = z0` 时开一半风险预算
    pub z0: f64,
    /// 中位数护栏容差 `δ`（分）
    pub delta: f64,
    /// 护栏软罚系数 `μ`
    pub mu: f64,
    /// 计算 `z_t` 所需的最少历史决策数
    pub min_history: usize,
}

impl Default for DarcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            alpha: 0.15,
            lambda_max: 0.4,
            k: 3.0,
            z0: 0.5,
            delta: 200.0,
            mu: 8.0,
            min_history: 3,
        }
    }
}

impl DarcConfig {
    /// 校验参数域；非法即报错，不静默降级。
    pub fn validate(&self) -> Result<(), String> {
        if !self.alpha.is_finite() || self.alpha <= 0.0 || self.alpha > 1.0 {
            return Err(format!("darc.alpha 必须落在 (0,1]，实际 {}", self.alpha));
        }
        if !(0.0..=1.0).contains(&self.lambda_max) {
            return Err(format!(
                "darc.lambda_max 必须落在 [0,1]，实际 {}",
                self.lambda_max
            ));
        }
        if !self.k.is_finite() || self.k <= 0.0 {
            return Err(format!("darc.k 必须为正有限值，实际 {}", self.k));
        }
        if !self.z0.is_finite() {
            return Err(format!("darc.z0 必须有限，实际 {}", self.z0));
        }
        if !self.delta.is_finite() || self.delta < 0.0 {
            return Err(format!("darc.delta 必须为非负有限值，实际 {}", self.delta));
        }
        if !self.mu.is_finite() || self.mu < 0.0 {
            return Err(format!("darc.mu 必须为非负有限值，实际 {}", self.mu));
        }
        if self.min_history < 2 {
            return Err(format!(
                "darc.min_history 至少 2（样本标准差需要两个点），实际 {}",
                self.min_history
            ));
        }
        Ok(())
    }

    /// 风险预算 `λ = λ_max · sigmoid(k·(z − z0)) · g_safe`
    #[must_use]
    pub fn lambda(&self, z: Option<f64>, gate: Gate) -> f64 {
        let (Some(z), true) = (z, gate.open()) else {
            return 0.0;
        };
        if !z.is_finite() || self.lambda_max <= 0.0 {
            return 0.0;
        }
        // 指数的自变量始终非正，两个分支都不会出现 inf/inf。
        let x = self.k * (z - self.z0);
        let e = (-x.abs()).exp();
        let sigmoid = if x >= 0.0 {
            1.0 / (1.0 + e)
        } else {
            e / (1.0 + e)
        };
        self.lambda_max * sigmoid
    }
}

/// 安全门控 `g_safe` 的输入（三项任一为真即关闭）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gate {
    /// 本回合存在义务赛（自选赛截止 / 强制参赛）
    pub obligation_pending: bool,
    /// 下一次発表会 / 本番的达标余量已耗尽
    pub checkpoint_tight: bool,
    /// 身上带异常状态
    pub ill: bool,
}

impl Gate {
    /// 安全门是否打开（`true` 才允许非零风险预算）
    #[must_use]
    pub fn open(&self) -> bool {
        !(self.obligation_pending || self.checkpoint_tight || self.ill)
    }
}

/// 一个候选在配对样本上的分布摘要
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    /// 按原始样本顺序累加的均值
    pub mean: f64,
    /// 配对样本中位数（P50）
    pub median: f64,
    /// 上尾条件均值 `UCVaR_α`
    pub ucv: f64,
    /// 样本数
    pub n: usize,
}

/// 排序中的一个候选
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    /// 候选在原始输入中的下标
    pub index: usize,
    /// 候选的分布摘要
    pub stats: Stats,
    /// 候选的目标值 `J`
    pub objective: f64,
    /// 本次使用的 `λ`
    pub lambda: f64,
    /// 引擎均值排序会选的候选
    pub mean_pick: usize,
}

/// 线性插值分位点（type 7）；输入须已升序。空切片返回 `NaN`。
#[must_use]
pub fn quantile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = p.clamp(0.0, 1.0);
    let h = (sorted.len() - 1) as f64 * p;
    let lower = h.floor() as usize;
    let upper = (lower + 1).min(sorted.len() - 1);
    let frac = h - lower as f64;
    if frac == 0.0 {
        sorted[lower]
    } else if frac == 0.5 {
        sorted[lower].midpoint(sorted[upper])
    } else if sorted[lower].is_sign_negative() != sorted[upper].is_sign_negative() {
        (1.0 - frac) * sorted[lower] + frac * sorted[upper]
    } else {
        sorted[lower] + (sorted[upper] - sorted[lower]) * frac
    }
}

/// 上尾条件均值：输入须已升序，`alpha ∈ (0,1]`。
///
/// 从最高分起按质量 `1/n` 累加到 `α`，边界样本只贡献所需的剩余质量。
#[must_use]
pub fn upper_tail_mean(sorted: &[f64], alpha: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let n = sorted.len();
    let w = 1.0 / n as f64;
    if alpha > 0.0 && alpha <= w {
        return sorted[n - 1];
    }
    let mut left = alpha.clamp(0.0, 1.0);
    let mut acc = 0.0;
    let mut mass = 0.0;
    for &score in sorted.iter().rev() {
        if left <= 0.0 {
            break;
        }
        let take = w.min(left);
        acc += score * take;
        mass += take;
        left -= take;
    }
    if mass > 0.0 {
        acc / mass
    } else {
        sorted[n - 1]
    }
}

/// 计算一个候选在同一批配对种子上的分布摘要。
#[must_use]
pub fn stats(scores: &[f64], alpha: f64) -> Option<Stats> {
    if scores.is_empty() || scores.iter().any(|s| !s.is_finite()) {
        return None;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let mean = scores.iter().sum::<f64>() / n as f64;
    let median = quantile(&sorted, 0.5);
    let ucv = upper_tail_mean(&sorted, alpha);
    if !mean.is_finite() || !median.is_finite() || !ucv.is_finite() {
        return None;
    }
    Some(Stats {
        mean,
        median,
        ucv,
        n,
    })
}

/// 返回所有候选从优到劣的顺序。目标相同则引擎首选优先，其余按原始下标升序。
///
/// `λ = 0` 时引擎首选固定在首位：引擎与这里的浮点归约顺序未必一致，
/// 不能用重新计算的均值覆盖基线选择。剩余候选仍按累计均值降序排列。
/// 下标越界、样本为空或不等长、样本或计算结果非有限时，整次返回 `None`。
#[must_use]
pub fn rank(
    rows: &[Vec<f64>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z: Option<f64>,
    gate: Gate,
) -> Option<Vec<Pick>> {
    let n = rows.get(engine_pick)?.len();
    if n == 0 || rows.iter().any(|row| row.len() != n) {
        return None;
    }
    let lambda = if cfg.enabled {
        cfg.lambda(z, gate)
    } else {
        0.0
    };
    let mut picks = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let stats = stats(row, cfg.alpha)?;
        picks.push(Pick {
            index,
            stats,
            objective: stats.mean,
            lambda,
            mean_pick: engine_pick,
        });
    }

    let ranked = if lambda == 0.0 {
        // 首位留给引擎；只对剩余候选排序，不计算护栏或罚项。
        picks.swap(0, engine_pick);
        &mut picks[1..]
    } else {
        let best_median = picks
            .iter()
            .map(|p| p.stats.median)
            .fold(f64::NEG_INFINITY, f64::max);
        for p in &mut picks {
            let s = p.stats;
            let penalty = (lambda * cfg.mu) * (best_median - s.median - cfg.delta).max(0.0);
            p.objective = (1.0 - lambda) * s.mean + lambda * s.ucv - penalty;
            if !p.objective.is_finite() {
                return None;
            }
        }
        &mut picks[..]
    };

    ranked.sort_unstable_by(|a, b| {
        // 所有目标值均已验证有限；数值比较让 -0.0 与 +0.0 进入同一平局。
        b.objective
            .partial_cmp(&a.objective)
            .expect("finite objectives")
            .then_with(|| (b.index == engine_pick).cmp(&(a.index == engine_pick)))
            .then_with(|| a.index.cmp(&b.index))
    });
    Some(picks)
}

/// 取完整排序的首项；无可用排序时由调用方回落到引擎首选。
#[must_use]
pub fn pick(
    rows: &[Vec<f64>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z: Option<f64>,
    gate: Gate,
) -> Option<Pick> {
    rank(rows, engine_pick, cfg, z, gate).and_then(|v| v.into_iter().next())
}

/// 跨回合基线历史：给出本回合相对自身历史的标准化偏离 `z_t`。
#[derive(Debug, Clone, Default)]
pub struct BaselineHistory {
    values: Vec<f64>,
}

impl BaselineHistory {
    /// 空历史
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 已记录的点数
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// 是否还没有任何历史
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// `z_t = (current − mean) / sd`，历史不含尚未追加的当前值。
    /// 使用样本标准差；历史不足或标准差不大于 1e-9 时返回 `None`。
    #[must_use]
    pub fn z(&self, current: f64, min_history: usize) -> Option<f64> {
        if !current.is_finite() || self.values.len() < min_history.max(2) {
            return None;
        }
        let n = self.values.len() as f64;
        let mean = self.values.iter().sum::<f64>() / n;
        let var = self.values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let sd = var.sqrt();
        if !sd.is_finite() || sd <= 1e-9 {
            return None;
        }
        let z = (current - mean) / sd;
        z.is_finite().then_some(z)
    }

    /// 追加一个有限的基线点。
    pub fn push(&mut self, current: f64) {
        if current.is_finite() {
            self.values.push(current);
        }
    }

    /// 清空（换局 / 换种子重跑时调用）
    pub fn clear(&mut self) {
        self.values.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DarcConfig {
        DarcConfig {
            enabled: true,
            ..DarcConfig::default()
        }
    }

    fn indices(picks: &[Pick]) -> Vec<usize> {
        picks.iter().map(|p| p.index).collect()
    }

    #[test]
    fn invalid_config_rejected() {
        let mut c = cfg();
        c.alpha = 0.0;
        assert!(c.validate().is_err());
        c.alpha = f64::NAN;
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.min_history = 1;
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.delta = -1.0;
        assert!(c.validate().is_err());
        assert!(cfg().validate().is_ok());
    }

    #[test]
    fn lambda_zero_on_closed_gate_or_missing_z() {
        let c = cfg();
        let gate = Gate {
            obligation_pending: true,
            ..Gate::default()
        };
        assert_eq!(c.lambda(Some(5.0), gate), 0.0);
        assert_eq!(c.lambda(None, Gate::default()), 0.0);
        let half = c.lambda(Some(0.5), Gate::default());
        assert!((half - 0.2).abs() < 1e-12, "half = {half}");
        assert!(c.lambda(Some(50.0), Gate::default()) > 0.39);
        assert!(c.lambda(Some(1e300), Gate::default()).is_finite());
    }

    #[test]
    fn quantile_matches_type7() {
        let v = [10.0, 20.0, 30.0, 40.0];
        assert!((quantile(&v, 0.5) - 25.0).abs() < 1e-12);
        assert!((quantile(&v, 0.0) - 10.0).abs() < 1e-12);
        assert!((quantile(&v, 1.0) - 40.0).abs() < 1e-12);
        assert!((quantile(&v, 0.9) - 37.0).abs() < 1e-12);
        assert!((quantile(&[0.0, 0.0, 1000.0], 0.5) - 0.0).abs() < 1e-12);
    }

    #[test]
    fn tail_uses_mass_not_threshold() {
        let mut v: Vec<f64> = (0..9).map(|i| f64::from(i) * 10.0).collect();
        v.push(1000.0);
        let ucv = upper_tail_mean(&v, 0.15);
        assert!((ucv - 104.0 / 0.15).abs() < 1e-9, "ucv = {ucv}");
        let mut w = v.clone();
        w[9] = 2000.0;
        assert!((upper_tail_mean(&w, 0.15) - 204.0 / 0.15).abs() < 1e-9);
        assert_eq!(upper_tail_mean(&w, 0.05), 2000.0);
        let mean: f64 = v.iter().sum::<f64>() / v.len() as f64;
        assert!((upper_tail_mean(&v, 1.0) - mean).abs() < 1e-9);
    }

    #[test]
    fn lambda_zero_defers_to_engine_pick() {
        let c = DarcConfig {
            lambda_max: 0.0,
            ..cfg()
        };
        let rows = vec![vec![100.0, 110.0, 120.0], vec![80.0, 100.0, 130.0]];
        let p = pick(&rows, 0, &c, Some(10.0), Gate::default()).expect("pick");
        assert_eq!(p.lambda, 0.0);
        assert_eq!(p.index, 0);
        assert!((p.objective - 110.0).abs() < 1e-12);
    }

    #[test]
    fn lambda_zero_is_pure_mean_even_with_skew() {
        let rows = vec![vec![400.0, 400.0, 400.0], vec![100.0, 100.0, 1100.0]];
        let off = DarcConfig {
            lambda_max: 0.0,
            ..cfg()
        };
        let zero = pick(&rows, 1, &off, Some(99.0), Gate::default()).expect("pick");
        assert_eq!(zero.lambda, 0.0);
        assert_eq!(zero.index, 1);
        assert!(
            (zero.objective - 1300.0 / 3.0).abs() < 1e-9,
            "objective = {}",
            zero.objective
        );
        let on = pick(&rows, 1, &cfg(), Some(99.0), Gate::default()).expect("pick");
        assert!(on.lambda > 0.0);
        assert_eq!(on.index, 0);
    }

    #[test]
    fn positive_budget_has_no_dead_zone() {
        let c = cfg();
        let tiny = c.lambda(Some(-50.0), Gate::default());
        assert!(tiny > 0.0, "lambda = {tiny}");
        assert!(tiny < 1e-9);
        let rows = vec![vec![400.0, 400.0, 400.0], vec![100.0, 100.0, 1100.0]];
        let p = pick(&rows, 1, &c, Some(-50.0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.0);
        assert_eq!(p.index, 1, "lambda 极小时罚项趋零，均值冠军应保持首位");
    }

    #[test]
    fn low_median_can_win_after_paying_penalty() {
        let c = cfg();
        let rows = vec![vec![400.0, 400.0, 400.0], vec![10.0, 100.0, 9000.0]];
        let p = pick(&rows, 1, &c, Some(99.0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.39);
        assert_eq!(p.index, 1);
        assert!((p.objective - 5102.0).abs() < 1e-9);
    }

    #[test]
    fn within_delta_has_no_penalty() {
        let c = cfg();
        let rows = vec![vec![400.0, 400.0, 400.0], vec![250.0, 300.0, 350.0]];
        let p = pick(&rows, 0, &c, Some(99.0), Gate::default()).expect("pick");
        let penalty = c.mu * (400.0 - p.stats.median - c.delta).max(0.0);
        assert_eq!(penalty, 0.0);
        let expected = (1.0 - p.lambda) * p.stats.mean + p.lambda * p.stats.ucv;
        assert!((p.objective - expected).abs() < 1e-9);
    }

    #[test]
    fn tail_candidate_wins_when_guard_passes() {
        let c = cfg();
        let rows = vec![vec![100.0, 100.0, 100.0], vec![0.0, 100.0, 400.0]];
        let p = pick(&rows, 0, &c, Some(99.0), Gate::default()).expect("pick");
        assert_eq!(p.index, 1);
    }

    #[test]
    fn ragged_or_invalid_rows_fall_back() {
        let c = cfg();
        assert!(pick(&[], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[vec![1.0], vec![1.0, 2.0]], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[vec![f64::NAN]], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[Vec::new()], 0, &c, None, Gate::default()).is_none());
    }

    #[test]
    fn tie_prefers_engine_pick() {
        let c = cfg();
        let rows = vec![vec![10.0, 10.0, 10.0], vec![10.0, 10.0, 10.0]];
        let p = pick(&rows, 1, &c, Some(c.z0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.0);
        assert_eq!(p.index, 1);
    }

    #[test]
    fn history_z_requires_variation() {
        let mut h = BaselineHistory::new();
        assert_eq!(h.z(100.0, 3), None);
        h.push(100.0);
        h.push(100.0);
        h.push(100.0);
        assert_eq!(h.z(100.0, 3), None);
        h.push(140.0);
        let z = h.z(140.0, 3).expect("z");
        assert!((z - 1.5).abs() < 1e-9, "z = {z}");
        h.clear();
        assert!(h.is_empty());
    }

    #[test]
    fn stats_rejects_nan_sample() {
        assert!(stats(&[1.0, f64::INFINITY], 0.15).is_none());
        let s = stats(&[0.0, 10.0], 0.5).expect("stats");
        assert_eq!(s.n, 2);
        assert!((s.median - 5.0).abs() < 1e-12);
    }

    #[test]
    fn rank_returns_every_candidate_in_objective_order() {
        let c = cfg();
        let rows = [vec![400.0; 3], vec![100.0, 100.0, 1100.0], vec![350.0; 3]];
        let gate = Gate::default();
        let z = Some(99.0);
        let ranked = rank(&rows, 1, &c, z, gate).expect("rank");
        assert_eq!(indices(&ranked), [0, 1, 2]);
        assert!(ranked.windows(2).all(|w| w[0].objective > w[1].objective));
        for p in &ranked {
            assert_eq!(p.mean_pick, 1);
            assert_eq!(p.lambda, c.lambda(z, gate));
            assert_eq!(Some(p.stats), stats(&rows[p.index], c.alpha));
        }
        assert_eq!(pick(&rows, 1, &c, z, gate), ranked.first().copied());
    }

    #[test]
    fn rank_zero_pins_engine_then_orders_by_original_sample_mean() {
        // 候选 1 按原序累加得到 1；先排序再累加则得到 0。
        let rows = [
            vec![0.25; 3],
            vec![1e16, -1e16, 1.0],
            vec![0.25; 3],
            vec![-1.0; 3],
        ];
        let ranked = rank(&rows, 3, &cfg(), None, Gate::default()).expect("rank");
        assert_eq!(indices(&ranked), [3, 1, 0, 2]);
        assert_eq!(ranked[1].objective, 1.0 / 3.0);
        for p in ranked {
            assert_eq!(p.lambda, 0.0);
            assert_eq!(p.mean_pick, 3);
            assert_eq!(p.objective, p.stats.mean);
        }
    }

    #[test]
    fn rank_ties_prefer_engine_then_original_index() {
        let rows = [vec![1.0], vec![2.0], vec![1.0], vec![2.0], vec![1.0]];
        let c = cfg();
        let ranked = rank(&rows, 4, &c, Some(c.z0), Gate::default()).expect("rank");
        assert_eq!(indices(&ranked), [1, 3, 4, 0, 2]);
    }

    #[test]
    fn rank_rejects_invalid_inputs_in_both_branches() {
        let c = cfg();
        let gate = Gate::default();
        for z in [None, Some(c.z0)] {
            assert!(rank(&[], 0, &c, z, gate).is_none());
            assert!(rank(&[vec![1.0]], 1, &c, z, gate).is_none());
            assert!(rank(&[vec![]], 0, &c, z, gate).is_none());
            assert!(rank(&[vec![1.0], vec![2.0; 2]], 0, &c, z, gate).is_none());
            for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert!(rank(&[vec![1.0], vec![bad]], 0, &c, z, gate).is_none());
            }
        }
    }

    #[test]
    fn rank_rejects_nonfinite_objective_only_when_penalty_applies() {
        let c = DarcConfig {
            delta: 0.0,
            mu: f64::MAX,
            ..cfg()
        };
        let rows = [vec![10.0], vec![0.0]];
        let gate = Gate::default();
        assert!(rank(&rows, 0, &c, Some(c.z0), gate).is_none());
        let ranked = rank(&rows, 0, &c, None, gate).expect("no penalty");
        assert_eq!(indices(&ranked), [0, 1]);
    }

    #[test]
    fn tiny_lambda_penalty_vanishes() {
        let c = DarcConfig {
            lambda_max: 2e-10,
            delta: 0.0,
            ..cfg()
        };
        let rows = [vec![9.0; 3], vec![0.0, 0.0, 30.0]];
        let r = rank(&rows, 1, &c, Some(c.z0), Gate::default()).expect("rank");
        assert_eq!(r[0].lambda, 1e-10);
        assert_eq!(indices(&r), [1, 0]);
        assert!((r[0].objective - 9.999_999_994_8).abs() < 1e-12);
        assert!((r[1].objective - 9.0).abs() < 1e-12);
    }

    #[test]
    fn penalty_scales_with_lambda() {
        let rows = [vec![9.0; 3], vec![0.0, 0.0, 30.0]];
        for (lambda_max, lambda, expected) in [(0.5, 0.25, -3.0), (1.0, 0.5, -16.0)] {
            let c = DarcConfig {
                lambda_max,
                delta: 0.0,
                ..cfg()
            };
            let r = rank(&rows, 1, &c, Some(c.z0), Gate::default()).expect("rank");
            assert_eq!(indices(&r), [0, 1]);
            assert_eq!(r[1].lambda, lambda);
            assert!((r[1].objective - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn lambda_one_penalty_is_full() {
        let c = DarcConfig {
            lambda_max: 1.0,
            delta: 0.0,
            ..cfg()
        };
        let rows = [vec![9.0; 3], vec![0.0, 0.0, 30.0]];
        let r = rank(&rows, 1, &c, Some(999.0), Gate::default()).expect("rank");
        assert_eq!(r[1].lambda, 1.0);
        assert_eq!(indices(&r), [0, 1]);
        assert_eq!(r[1].objective, -42.0);
    }
}
