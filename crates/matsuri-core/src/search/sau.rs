//! SAU（Smooth Asymmetric Utility）平滑效用计算
//!
//! `U_τ(R_T) = ε·(R_T − τ) + g(x)·[B + h(x) + c_q·h(x)²]`，其中
//! `x = R_T − τ`、`z = x / T_sm`、`g = sigmoid(z)`、`h = T_sm·softplus(z)`。
//! 公式用正负分支的 stable sigmoid / softplus 实现，极端分数不溢出、不产生 NaN。

use crate::config::SauConfig;

impl SauConfig {
    /// 计算官方终局分 `official_score` 的平滑效用 `U_τ(R_T)`
    ///
    /// 对有限输入单调不减；`eps = 0` 且 `B = 0` 时退化为纯 sigmoid 阶跃收益。
    #[must_use]
    pub fn utility(&self, official_score: f64) -> f64 {
        if official_score.is_nan() {
            return f64::NAN;
        }
        let tau = self.target_score;
        let t = self.smooth_temperature;
        let x = official_score - tau;
        let z = x / t;
        let g = stable_sigmoid(z);
        let h = t * stable_softplus(z);
        let linear = if self.eps == 0.0 { 0.0 } else { self.eps * x };
        let mut upside = self.pass_bonus + h;
        if self.upside_c > 0.0 {
            upside += self.upside_c * h * h;
        }
        let gated = if g == 0.0 { 0.0 } else { g * upside };
        linear + gated
    }
}

/// 数值稳定的 sigmoid：按 z 符号分支，避免 `exp(-z)` 溢出
fn stable_sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

/// 数值稳定的 softplus：`ln(1 + exp(z)) = max(z, 0) + ln(1 + exp(-|z|))`
fn stable_softplus(z: f64) -> f64 {
    if z >= 0.0 {
        z + (-z).exp().ln_1p()
    } else {
        z.exp().ln_1p()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SauConfig {
        SauConfig {
            enabled: true,
            target_score: 9000.0,
            ..SauConfig::default()
        }
    }

    /// 极远低于 / 极远高于 τ 时退化到线性项 / 满额过线收益
    #[test]
    fn degenerates_far_from_target() {
        let c = cfg();
        let low = c.utility(-5000.0);
        let expect_low = c.eps * (-5000.0 - c.target_score);
        assert!((low - expect_low).abs() < 1e-6, "远低于 τ 应退化为线性项");

        let high = c.utility(20_000.0);
        // z = 11000/250 = 44：h ≈ x（误差 < 1e-15）
        let expect_high =
            c.eps * (20_000.0 - c.target_score) + c.pass_bonus + (20_000.0 - c.target_score);
        assert!((high - expect_high).abs() < 1e-6, "远高于 τ 应满额过线");
        assert!(high > low);
    }

    /// 效用对官方终局分单调不减
    #[test]
    fn monotone_in_official_score() {
        for c in [
            cfg(),
            SauConfig {
                upside_c: 0.5,
                ..cfg()
            },
        ] {
            let mut prev = c.utility(-2000.0);
            let mut score = -2000.0;
            while score <= 20_000.0 {
                score += 50.0;
                let cur = c.utility(score);
                assert!(cur >= prev, "score={score} 处效用应单调：{prev} -> {cur}");
                prev = cur;
            }
        }
    }

    /// 高温段凸收益：c_q > 0 只在过线区域抬高效用，c_q = 0 与之在低区重合
    #[test]
    fn upside_convexity_only_above_target() {
        let base = cfg();
        let convex = SauConfig {
            upside_c: 0.5,
            ..cfg()
        };
        let above = 12_000.0;
        assert!(convex.utility(above) > base.utility(above));
        assert!((convex.utility(-2000.0) - base.utility(-2000.0)).abs() < 1e-9);
        // τ 处过线概率 = 0.5，h(0) = T·ln2：c_q 仍有小幅增量，但远小于过线后的凸收益
        let at_target = convex.utility(base.target_score) - base.utility(base.target_score);
        let above_diff = convex.utility(above) - base.utility(above);
        assert!(at_target > 0.0 && at_target < above_diff * 0.01);
    }

    /// official_score = 0 时也为有限值；超大正负数值不溢出、不产生 NaN
    #[test]
    fn extreme_values_stable() {
        let c = cfg();
        assert!(c.utility(0.0).is_finite());
        let neg = c.utility(-1.0e300);
        assert!(neg.is_finite(), "超大负分应给出有限效用：{neg}");
        let pos = c.utility(1.0e300);
        assert!(
            pos.is_finite() && pos > 0.0,
            "超大正分应给出有限效用：{pos}"
        );
        let convex = SauConfig {
            upside_c: 0.5,
            ..cfg()
        };
        let big = convex.utility(1.0e6);
        assert!(big.is_finite(), "凸收益大分应有限：{big}");
        assert!(convex.utility(f64::NAN).is_nan());
    }
}
