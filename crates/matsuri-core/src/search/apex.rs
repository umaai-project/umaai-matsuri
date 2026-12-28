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

/// `summary_of` 计算单候选 CRN 配对指标的只读上下文
pub(crate) struct PairedMetricContext<'a> {
    pub(crate) utility_mode: bool,
    pub(crate) invert_for_paired: bool,
    pub(crate) ce_temp: f64,
    pub(crate) chosen_raw: Option<&'a [Option<f64>]>,
    pub(crate) chosen_inverted: Option<&'a [Option<f64>]>,
    pub(crate) hand_official: Option<&'a [Option<f64>]>,
}

impl PairedMetricContext<'_> {
    /// 在共同有限的 CRN 槽位上计算单候选的 `(paired_se, ce_delta_vs_hand)`
    pub(crate) fn compute(
        &self,
        is_chosen: bool,
        is_hand: bool,
        cand_raw: Option<&[Option<f64>]>,
        cand_inverted: Option<&[Option<f64>]>,
    ) -> (Option<f64>, Option<f64>) {
        let paired_se = if is_chosen || (self.utility_mode && !self.invert_for_paired) {
            None
        } else {
            let pair = if self.invert_for_paired {
                self.chosen_inverted.zip(cand_inverted)
            } else {
                self.chosen_raw.zip(cand_raw)
            };
            pair.and_then(|(chosen_scores, cand_scores)| {
                let (pair_count, _mean_d, se) =
                    umasim::search::race_paired_diff(chosen_scores, cand_scores);
                (pair_count >= 2 && se.is_finite()).then_some(se)
            })
        };
        let ce_delta_vs_hand = if is_hand {
            Some(0.0)
        } else if let Some(hand_scores) = self.hand_official {
            let cand_scores = if self.invert_for_paired {
                cand_inverted
            } else {
                cand_raw
            };
            cand_scores.and_then(|scores| paired_ce_delta(scores, hand_scores, self.ce_temp))
        } else {
            None
        };
        (paired_se, ce_delta_vs_hand)
    }
}

/// 在共同有限的 CRN 槽位上计算候选相对手写基策的确定性等价差
/// $\Delta\text{CE}_T = \text{CE}_T(\text{cand}) - \text{CE}_T(\text{hand})$。
///
/// 双方样本均须为官方评分尺度；使用按组最大值平移的 log-sum-exp 防止指数溢出。
/// 温度非正/非有限或无共同有限样本时返回 `None`。
pub(crate) fn paired_ce_delta(
    cand: &[Option<f64>],
    hand: &[Option<f64>],
    temperature: f64,
) -> Option<f64> {
    if !temperature.is_finite() || temperature <= 0.0 {
        return None;
    }
    let mut count = 0usize;
    let mut max_c = f64::NEG_INFINITY;
    let mut max_h = f64::NEG_INFINITY;
    for (vc, vh) in cand.iter().zip(hand.iter()) {
        if let (Some(c), Some(h)) = (*vc, *vh)
            && c.is_finite()
            && h.is_finite()
        {
            if c > max_c {
                max_c = c;
            }
            if h > max_h {
                max_h = h;
            }
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    let inv_t = 1.0 / temperature;
    let mut sum_exp_c = 0.0;
    let mut sum_exp_h = 0.0;
    for (vc, vh) in cand.iter().zip(hand.iter()) {
        if let (Some(c), Some(h)) = (*vc, *vh)
            && c.is_finite()
            && h.is_finite()
        {
            sum_exp_c += ((c - max_c) * inv_t).exp();
            sum_exp_h += ((h - max_h) * inv_t).exp();
        }
    }
    let n = count as f64;
    let ce_c = max_c + temperature * (sum_exp_c / n).ln();
    let ce_h = max_h + temperature * (sum_exp_h / n).ln();
    let delta = ce_c - ce_h;
    delta.is_finite().then_some(delta)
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

    #[test]
    fn paired_ce_delta_captures_mean_plus_upside_and_ignores_unpaired_slots() {
        // 相同样本恒为 0
        let hand = [Some(80_000.0), Some(80_000.0), None, Some(80_000.0)];
        assert_eq!(paired_ce_delta(&hand, &hand, 2500.0), Some(0.0));

        // 候选均分比 hand 低 50（79_950 vs 80_000），但方差大（77_950 / 81_950），
        // 溢价约 σ²/(2T) = 2000²/5000 ≈ 800 → 综合 ΔCE 应显著为正；第 3 槽未配对须忽略
        let cand = [Some(77_950.0), Some(81_950.0), Some(120_000.0), None];
        let hand2 = [Some(80_000.0), Some(80_000.0), None, Some(50_000.0)];
        let delta = paired_ce_delta(&cand, &hand2, 2500.0).expect("paired ce");
        let expected_ce = 81_950.0 + 2500.0 * ((1.0 + (-4000.0_f64 / 2500.0).exp()) / 2.0).ln();
        let expected = expected_ce - 80_000.0;
        assert!(delta > 600.0, "高上限补偿低均分后 ΔCE 应为正：{delta}");
        assert!((delta - expected).abs() < 1e-9, "{delta} vs {expected}");

        assert_eq!(paired_ce_delta(&[None], &[Some(80_000.0)], 2500.0), None);
        assert_eq!(paired_ce_delta(&hand, &hand, 0.0), None);
    }
}
