//! APEX（指数效用 / 风险寻求确定性等价）计算与诊断
//!
//! 终局效用 `U(S) = exp(clamp((S - R_ref) / T, -50, 50))`，其中 `S` 为保留当前
//! `pt_favor_rate` 的搜索分、`R_ref` 为数值平稳化参考分、`T > 0` 为温度。
//! 平移 `R_ref` 仅对所有样本乘以同一正常数，在未触及 `±50` 钳制边界时严格不改变
//! 效用比值、确定性等价 `CE = R_ref + T·ln(E[U])` 与有效样本比 `ESS`。

use crate::config::ApexConfig;

/// 指数项数值安全钳制上/下界，防止极端分数溢出 `f64`
const EXP_CLAMP: f64 = 50.0;
/// `ref_score` 缺省时的基准官方评分参考值（`pt_favor_rate = 1.0`）
const DEFAULT_REF_BASE: f64 = 85_000.0;
/// `pt_favor_rate` 每增加 1.0 对应的参考搜索分平移量
const DEFAULT_REF_PT_SLOPE: f64 = 26_000.0;

impl ApexConfig {
    /// 计算本次搜索生效的数值平稳化参考分 `R_ref`
    ///
    /// 显式配置 `ref_score` 时直接沿用；否则按 `pt_favor_rate` 线性推导，使指数项落在 0 附近。
    #[must_use]
    pub fn effective_ref_score(&self, pt_favor_rate: f64) -> f64 {
        self.ref_score
            .unwrap_or(DEFAULT_REF_BASE + (pt_favor_rate - 1.0) * DEFAULT_REF_PT_SLOPE)
    }

    /// 计算搜索分 `search_score` 的指数效用 `exp(clamp((S - R_ref) / T, -50, 50))`
    ///
    /// `search_score` 或 `ref_score` 为 `NaN` 时返回 `NaN`；其余输入保证返回有限正值。
    #[must_use]
    pub fn utility(&self, search_score: f64, ref_score: f64) -> f64 {
        if search_score.is_nan() || ref_score.is_nan() {
            return f64::NAN;
        }
        ((search_score - ref_score) / self.temperature)
            .clamp(-EXP_CLAMP, EXP_CLAMP)
            .exp()
    }

    /// 将单条 APEX 指数效用样本反推回搜索分 `S = R_ref + T · ln(utility)`
    ///
    /// 仅当 `utility` 为有限正数、`ref_score` 有限且反推结果有限时返回 `Some(score)`。
    /// 未触及 `±50·T` 钳制边界且 `pt_favor_rate == 1.0` 时，该逆变换对官方分严格无损。
    #[must_use]
    pub fn invert_score(&self, utility: f64, ref_score: f64) -> Option<f64> {
        if !utility.is_finite() || utility <= 0.0 || !ref_score.is_finite() {
            return None;
        }
        let score = ref_score + self.temperature * utility.ln();
        score.is_finite().then_some(score)
    }

    /// 由平均效用反推确定性等价 `CE = R_ref + T · ln(mean_utility)`
    ///
    /// 仅当 `mean_utility` 为有限正数且 `ref_score` 有限时返回 `Some(ce)`。
    #[must_use]
    pub fn certainty_equivalent(&self, mean_utility: f64, ref_score: f64) -> Option<f64> {
        self.invert_score(mean_utility, ref_score)
    }
}

/// 计算效用权重样本的 Kish 有效样本比例 `ESS / n = (Σ y_i)² / (n · Σ y_i²) ∈ (0, 1]`
///
/// 忽略 `None`、非有限及非正样本；先按最大样本归一化，避免极端权重平方溢出或下溢。
pub(crate) fn ess_ratio(samples: &[Option<f64>]) -> Option<f64> {
    let mut max_y = 0.0_f64;
    let mut n = 0usize;
    for sample in samples {
        if let Some(y) = *sample
            && y.is_finite()
            && y > 0.0
        {
            if y > max_y {
                max_y = y;
            }
            n += 1;
        }
    }
    if n == 0 || max_y <= 0.0 {
        return None;
    }
    let mut sum_w = 0.0_f64;
    let mut sum_w2 = 0.0_f64;
    for sample in samples {
        if let Some(y) = *sample
            && y.is_finite()
            && y > 0.0
        {
            let w = y / max_y;
            sum_w += w;
            sum_w2 += w * w;
        }
    }
    if !sum_w.is_finite() || !sum_w2.is_finite() || sum_w2 <= 0.0 {
        return None;
    }
    let ratio = (sum_w * sum_w) / (n as f64 * sum_w2);
    ratio.is_finite().then(|| ratio.clamp(0.0, 1.0))
}

/// 格式化 APEX 诊断后缀：` apex[T=2500 CE=... R=... ESS=0.xx]`
pub(crate) fn format_apex_diag(
    cfg: &ApexConfig,
    mean_utility: f64,
    official_mean: f64,
    ref_score: f64,
    ess: Option<f64>,
) -> String {
    let ce = cfg
        .certainty_equivalent(mean_utility, ref_score)
        .map_or_else(|| "-".to_string(), |v| format!("{v:.1}"));
    let r = if official_mean.is_finite() {
        format!("{official_mean:.1}")
    } else {
        "-".to_string()
    };
    let ess_str = ess.map_or_else(|| "-".to_string(), |v| format!("{v:.2}"));
    format!(
        " apex[T={:.0} CE={ce} R={r} ESS={ess_str}]",
        cfg.temperature
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ApexConfig {
        ApexConfig {
            enabled: true,
            temperature: 2500.0,
            ref_score: None,
        }
    }

    /// `ref_score` 平移在非钳制区间内严格保持效用比值、确定性等价 CE 与 ESS 不变
    #[test]
    fn ref_score_shift_invariance() {
        let c = cfg();
        let scores = [104_000.0, 107_500.0, 109_200.0, 111_000.0, 114_800.0];
        let r1 = c.effective_ref_score(1.931954);
        let r2 = r1 + 4_321.0;

        let u1: Vec<f64> = scores.iter().map(|&s| c.utility(s, r1)).collect();
        let u2: Vec<f64> = scores.iter().map(|&s| c.utility(s, r2)).collect();

        let base_ratio = u1[0] / u2[0];
        for (&a, &b) in u1.iter().zip(u2.iter()) {
            assert!(
                ((a / b) - base_ratio).abs() < 1e-12 * base_ratio,
                "ref_score 平移应保持逐点效用比值不变"
            );
        }

        let mean1 = u1.iter().sum::<f64>() / u1.len() as f64;
        let mean2 = u2.iter().sum::<f64>() / u2.len() as f64;
        let ce1 = c.certainty_equivalent(mean1, r1).expect("ce1");
        let ce2 = c.certainty_equivalent(mean2, r2).expect("ce2");
        assert!(
            (ce1 - ce2).abs() < 1e-9,
            "确定性等价 CE 应对 ref_score 平移不变：{ce1} vs {ce2}"
        );

        let s1: Vec<Option<f64>> = u1.into_iter().map(Some).collect();
        let s2: Vec<Option<f64>> = u2.into_iter().map(Some).collect();
        let ess1 = ess_ratio(&s1).expect("ess1");
        let ess2 = ess_ratio(&s2).expect("ess2");
        assert!(
            (ess1 - ess2).abs() < 1e-12,
            "ESS 应对 ref_score 平移不变：{ess1} vs {ess2}"
        );
    }

    /// 效用对搜索分严格单调递增（钳制边界内），且全局单调不减
    #[test]
    fn utility_monotone_in_search_score() {
        let c = cfg();
        let r = c.effective_ref_score(1.0);
        let mut prev = c.utility(r - 20_000.0, r);
        let mut score = r - 20_000.0;
        while score <= r + 20_000.0 {
            score += 500.0;
            let cur = c.utility(score, r);
            assert!(cur > prev, "钳制区间内应严格递增：{prev} -> {cur}");
            prev = cur;
        }
    }

    /// 大温度 T 下确定性等价收敛到算术均值，排序与均值排序一致
    #[test]
    fn large_temperature_matches_mean_ordering() {
        let c = ApexConfig {
            enabled: true,
            temperature: 1.0e6,
            ref_score: Some(100_000.0),
        };
        let r = c.effective_ref_score(1.0);
        // 臂 A 均值 100_100（稳健），臂 B 均值 100_000（高方差）
        let arm_a = [100_100.0, 100_100.0, 100_100.0, 100_100.0];
        let arm_b = [98_000.0, 99_000.0, 100_000.0, 103_000.0];
        let mean_u_a = arm_a.iter().map(|&s| c.utility(s, r)).sum::<f64>() / arm_a.len() as f64;
        let mean_u_b = arm_b.iter().map(|&s| c.utility(s, r)).sum::<f64>() / arm_b.len() as f64;
        assert!(mean_u_a > mean_u_b, "极大温度下均值更高的臂 A 应胜出");
        let ce_b = c.certainty_equivalent(mean_u_b, r).expect("ce_b");
        assert!(
            (ce_b - 100_000.0).abs() < 5.0,
            "极大温度下 CE 应贴近均值 100000（实得 {ce_b}）"
        );
    }

    /// 极端分数安全：不产生 inf / NaN；NaN 输入保留 NaN
    #[test]
    fn extreme_scores_safe() {
        let c = cfg();
        let r = c.effective_ref_score(1.0);
        let neg = c.utility(-1.0e300, r);
        let pos = c.utility(1.0e300, r);
        assert!(neg.is_finite() && neg > 0.0, "极端负分应返回有限正值");
        assert!(pos.is_finite() && pos > 0.0, "极端正分应返回有限正值");
        assert!(c.utility(f64::NEG_INFINITY, r).is_finite());
        assert!(c.utility(f64::INFINITY, r).is_finite());
        assert!(c.utility(f64::NAN, r).is_nan());
        assert!(c.certainty_equivalent(0.0, r).is_none());
        assert!(c.certainty_equivalent(-1.0, r).is_none());
        assert!(c.certainty_equivalent(f64::NAN, r).is_none());
        assert!(c.certainty_equivalent(f64::INFINITY, r).is_none());
    }

    /// ESS：恒定样本为 1.0，单尖峰样本收敛到 1/n，空或非正样本返回 None
    #[test]
    fn ess_ratio_constant_and_spike() {
        let constant = vec![Some(3.5); 16];
        let ess_const = ess_ratio(&constant).expect("constant ess");
        assert!((ess_const - 1.0).abs() < 1e-12);

        let mut spike = vec![Some(1.0); 20];
        spike[0] = Some(1.0e9);
        let ess_spike = ess_ratio(&spike).expect("spike ess");
        assert!(
            (ess_spike - 1.0 / 20.0).abs() < 1e-6,
            "单尖峰 ESS 应约等于 1/n=0.05，实得 {ess_spike}"
        );

        assert!(ess_ratio(&[]).is_none());
        assert!(ess_ratio(&[None, Some(0.0), Some(-1.0), Some(f64::NAN)]).is_none());
    }

    /// 诊断格式化正确处理有效值与缺失值
    #[test]
    fn format_diag_handles_valid_and_missing() {
        let c = cfg();
        let r = 109_230.0;
        let ok = format_apex_diag(&c, 1.0, 85_123.4, r, Some(0.746));
        assert_eq!(ok, " apex[T=2500 CE=109230.0 R=85123.4 ESS=0.75]");

        let missing = format_apex_diag(&c, f64::NAN, f64::NAN, r, None);
        assert_eq!(missing, " apex[T=2500 CE=- R=- ESS=-]");
    }

    /// 单样本逆映射：正常区间往返无损，非法效用返回 None，极端值受 ±50·T 钳制
    #[test]
    fn invert_score_roundtrip_and_invalid() {
        let c = cfg();
        let r = c.effective_ref_score(1.0);
        for &score in &[72_345.0, 85_000.0, 88_912.5, 96_400.0] {
            let u = c.utility(score, r);
            let recovered = c.invert_score(u, r).expect("valid roundtrip");
            assert!(
                (recovered - score).abs() < 1e-9,
                "逆映射往返误差过大：orig={score} recovered={recovered}"
            );
        }
        // 超出 ±50*T 钳制边界时回落到边界值
        let clamped = c
            .invert_score(c.utility(r + 200_000.0, r), r)
            .expect("clamped");
        assert!((clamped - (r + EXP_CLAMP * c.temperature)).abs() < 1e-6);

        // 非正 / 非有限效用与非有限参考分一律返回 None
        assert!(c.invert_score(0.0, r).is_none());
        assert!(c.invert_score(-1.0, r).is_none());
        assert!(c.invert_score(f64::NAN, r).is_none());
        assert!(c.invert_score(f64::INFINITY, r).is_none());
        assert!(c.invert_score(1.0, f64::NAN).is_none());
        assert!(c.invert_score(1.0, f64::INFINITY).is_none());
    }
}
