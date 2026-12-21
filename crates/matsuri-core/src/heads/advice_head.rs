//! 轻量教诲宏观排序头（Macro Advice Head）：纯栈上 `f32` 前向推理（`30 → 24 → 1` ReLU MLP）
//!
//! 仅对 5 演目 × 5 教诲槽共 25 个 `(act, source)` 槽位对计算非线性打分矩阵，120 个排列的最终分由
//! 5 槽相加得到（单窗口 25 次前向约 3–5 µs，0 次堆分配，与卡组及动态转成组合完全无关）。
//! 权重文件与 `distilled_{darc,apex}.toml` 同风格，置于数据根 `advice_head_{darc,apex}.toml`（按搜索方案加载）。

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::advice_effect::AdviceSlotEffect;

/// D-ARC / 默认搜索方案的教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；存在才加载）
pub const ADVICE_HEAD_DARC_FILE: &str = "advice_head_darc.toml";

/// APEX 搜索方案的冲顶教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；开启 APEX 时加载）
pub const ADVICE_HEAD_APEX_FILE: &str = "advice_head_apex.toml";

/// 单个 `(act, source)` 槽位对的无量纲输入特征维度（18 槽效果 + 12 演目/窗口上下文）
pub const ADVICE_FEAT_DIM: usize = 30;

/// 槽效果子特征维度（仅依赖 `AdviceSlotEffect`）
pub(crate) const ADVICE_EFFECT_DIM: usize = 18;

/// 演目与窗口上下文子特征维度（同一 `act` 下 5 个 `source` 共享）
pub(crate) const ADVICE_ACT_DIM: usize = 12;

/// 隐藏层宽度（总参数 `30×24 + 24 + 24 + 1 = 769`）
pub const ADVICE_HIDDEN_DIM: usize = 24;

/// 单个演目与窗口上下文的纯值输入（同一 `act` 的 5 个槽共享）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceActInputs {
    /// 当前演目 Lv（1–10）
    pub(crate) act_level: i32,
    /// 当前演目槽进度（0–5）
    pub(crate) act_gauge: i32,
    /// 该演目当前在场的担当总人数（卡 + 嘉宾）
    pub(crate) persons: f64,
    /// 该演目当前在场的编组支援卡人数
    pub(crate) cards: f64,
    /// 该演目编组卡平均牵绊（0–100）
    pub(crate) avg_friend: f64,
    /// 该演目对应主属性的上限余量系数（0–1）
    pub(crate) headroom: f64,
    /// 该演目对应主属性的策略权重
    pub(crate) stat_weight: f64,
    /// 该演目距下一未结算检查点门槛的等级缺口（≥0）
    pub(crate) act_cp_gap: i32,
    /// 当前回合（0–77）
    pub(crate) turn: i32,
    /// 距下一教诲窗口或终局的窗口跨度回合数
    pub(crate) horizon: f64,
    /// 窗口内的合宿回合数
    pub(crate) camp_turns: f64,
    /// 当前窗口是否覆盖 URA 决赛（T59 起为 `true`）
    pub(crate) ura_flag: bool,
}

/// 单个 `(act, source)` 槽位特征提取的纯值输入（零局面借用，保持叶模块无环）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceSlotInputs {
    /// 该槽位在当前演目 Lv 下生效的完整教诲效果（含融合前/后叠加）
    pub(crate) effect: AdviceSlotEffect,
    /// 当前演目 Lv（1–10）
    pub(crate) act_level: i32,
    /// 当前演目槽进度（0–5）
    pub(crate) act_gauge: i32,
    /// 该演目当前在场的担当总人数（卡 + 嘉宾）
    pub(crate) persons: f64,
    /// 该演目当前在场的编组支援卡人数
    pub(crate) cards: f64,
    /// 该演目编组卡平均牵绊（0–100）
    pub(crate) avg_friend: f64,
    /// 该演目对应主属性的上限余量系数（0–1）
    pub(crate) headroom: f64,
    /// 该演目对应主属性的策略权重
    pub(crate) stat_weight: f64,
    /// 该演目距下一未结算检查点门槛的等级缺口（≥0）
    pub(crate) act_cp_gap: i32,
    /// 当前回合（0–77）
    pub(crate) turn: i32,
    /// 距下一教诲窗口或终局的窗口跨度回合数
    pub(crate) horizon: f64,
    /// 窗口内的合宿回合数
    pub(crate) camp_turns: f64,
    /// 当前窗口是否覆盖 URA 决赛（T59 起为 `true`）
    pub(crate) ura_flag: bool,
}

/// 提取槽效果子特征（18 维）
#[inline]
#[must_use]
pub(crate) fn extract_effect_features(e: &AdviceSlotEffect) -> [f32; ADVICE_EFFECT_DIM] {
    let fail_cover = e
        .fail_vital_threshold
        .map_or(0.0, |t| (1.0 - f64::from(t) / 50.0).clamp(0.1, 1.0));
    [
        f64::from(e.main_gain) as f32 / 25.0,
        f64::from(e.non_friend_training_effect) as f32 / 40.0,
        f64::from(e.dual_sub_gain) as f32 / 25.0,
        f64::from(e.deyilv) as f32 / 50.0,
        f64::from(e.hint_rate) as f32 / 80.0,
        f64::from(e.keiko_main_bonus) as f32 / 15.0,
        f64::from(e.keiko_training_effect) as f32 / 15.0,
        f64::from(e.keiko_vital_cost_drop) as f32 / 15.0,
        f64::from(e.keiko_friendship) as f32 / 10.0,
        f64::from(e.keiko_hint_level) as f32,
        f64::from(e.relationship_gain) as f32 / 3.0,
        f64::from(e.cooperate_friendship) as f32 / 10.0,
        f64::from(e.cooperate_split) as f32,
        f64::from(e.camp_extra_person) as f32,
        f64::from(e.kensan_rate) as f32 / 80.0,
        f64::from(e.status_limit) as f32 / 25.0,
        if e.support_assist { 1.0 } else { 0.0 },
        fail_cover as f32,
    ]
}

/// 提取演目与窗口上下文子特征（12 维，同一演目下 5 个教诲槽复用）
#[inline]
#[must_use]
pub(crate) fn extract_act_features(inp: &AdviceActInputs) -> [f32; ADVICE_ACT_DIM] {
    [
        f64::from(inp.act_level) as f32 / 10.0,
        inp.persons as f32 / 5.0,
        inp.cards as f32 / 3.0,
        inp.avg_friend as f32 / 100.0,
        inp.headroom as f32,
        inp.stat_weight as f32,
        f64::from(inp.act_cp_gap.max(0)) as f32 / 5.0,
        f64::from(inp.act_gauge.max(0)) as f32 / 5.0,
        f64::from(inp.turn.max(0)) as f32 / 77.0,
        inp.horizon as f32 / 18.0,
        inp.camp_turns as f32 / 4.0,
        if inp.ura_flag { 1.0 } else { 0.0 },
    ]
}

/// 提取单个 `(act, source)` 槽位对的 30 维无量纲特征（纯栈计算，0 堆分配）
#[must_use]
pub(crate) fn extract_slot_features(inp: &AdviceSlotInputs) -> [f32; ADVICE_FEAT_DIM] {
    let eff = extract_effect_features(&inp.effect);
    let act = extract_act_features(&AdviceActInputs {
        act_level: inp.act_level,
        act_gauge: inp.act_gauge,
        persons: inp.persons,
        cards: inp.cards,
        avg_friend: inp.avg_friend,
        headroom: inp.headroom,
        stat_weight: inp.stat_weight,
        act_cp_gap: inp.act_cp_gap,
        turn: inp.turn,
        horizon: inp.horizon,
        camp_turns: inp.camp_turns,
        ura_flag: inp.ura_flag,
    });
    let mut out = [0.0f32; ADVICE_FEAT_DIM];
    out[..ADVICE_EFFECT_DIM].copy_from_slice(&eff);
    out[ADVICE_EFFECT_DIM..].copy_from_slice(&act);
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdviceHead {
    version: u32,
    w1: Vec<Vec<f32>>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: f32,
}

/// 轻量教诲宏观排序头权重（`30 → 24 → 1` ReLU MLP）
#[derive(Debug, Clone, PartialEq)]
pub struct AdviceHead {
    w1: [[f32; ADVICE_FEAT_DIM]; ADVICE_HIDDEN_DIM],
    b1: [f32; ADVICE_HIDDEN_DIM],
    w2: [f32; ADVICE_HIDDEN_DIM],
    b2: f32,
}

impl AdviceHead {
    /// 从 TOML 文件载入并校验权重
    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取教诲宏观头权重失败: {}", path.display()))?;
        Self::parse_toml(&text)
            .with_context(|| format!("解析教诲宏观头权重失败: {}", path.display()))
    }

    /// 解析 TOML 文本并校验维度与有限性
    pub fn parse_toml(text: &str) -> Result<Self> {
        let raw: RawAdviceHead = toml::from_str(text)?;
        ensure!(
            raw.version == 1,
            "不支持的 advice_head version={}（仅支持 1）",
            raw.version
        );
        ensure!(
            raw.w1.len() == ADVICE_HIDDEN_DIM
                && raw.b1.len() == ADVICE_HIDDEN_DIM
                && raw.w2.len() == ADVICE_HIDDEN_DIM,
            "advice_head 隐藏层维度不匹配（期望 {}）",
            ADVICE_HIDDEN_DIM
        );
        let mut w1 = [[0.0f32; ADVICE_FEAT_DIM]; ADVICE_HIDDEN_DIM];
        let mut b1 = [0.0f32; ADVICE_HIDDEN_DIM];
        let mut w2 = [0.0f32; ADVICE_HIDDEN_DIM];
        for j in 0..ADVICE_HIDDEN_DIM {
            ensure!(
                raw.w1[j].len() == ADVICE_FEAT_DIM,
                "advice_head w1[{j}] 特征维度不匹配（期望 {}，实际 {}）",
                ADVICE_FEAT_DIM,
                raw.w1[j].len()
            );
            w1[j].copy_from_slice(&raw.w1[j]);
            b1[j] = raw.b1[j];
            w2[j] = raw.w2[j];
        }
        let head = Self {
            w1,
            b1,
            w2,
            b2: raw.b2,
        };
        head.validate()?;
        Ok(head)
    }

    /// 校验全部参数均为有限值（防 NaN / Inf 污染搜索与排序）
    pub fn validate(&self) -> Result<()> {
        ensure!(self.b2.is_finite(), "advice_head b2 含非有限值");
        for (j, ((&b, &w2), row)) in self.b1.iter().zip(&self.w2).zip(&self.w1).enumerate() {
            ensure!(
                b.is_finite() && w2.is_finite(),
                "advice_head 隐藏单元 {j} 含非有限值"
            );
            for (i, &w) in row.iter().enumerate() {
                ensure!(w.is_finite(), "advice_head w1[{j}][{i}] 含非有限值");
            }
        }
        Ok(())
    }

    /// 单槽位前向打分（纯栈数组计算，0 次堆分配）
    #[inline]
    #[must_use]
    pub fn eval_slot(&self, x: &[f32; ADVICE_FEAT_DIM]) -> f64 {
        let mut out = f64::from(self.b2);
        for ((&b, &w2), row) in self.b1.iter().zip(&self.w2).zip(&self.w1) {
            let mut acc = b;
            for (&w, &xi) in row.iter().zip(x) {
                acc += w * xi;
            }
            if acc > 0.0 {
                out += f64::from(w2) * f64::from(acc);
            }
        }
        out
    }

    /// 预计算某演目共享上下文对 24 个隐藏单元的偏置贡献（每演目只算 1 次，复用给 5 个槽）
    #[inline]
    #[must_use]
    pub(crate) fn precompute_act_bias(
        &self,
        act: &[f32; ADVICE_ACT_DIM],
    ) -> [f32; ADVICE_HIDDEN_DIM] {
        let mut bias = self.b1;
        for (b, row) in bias.iter_mut().zip(&self.w1) {
            let mut acc = *b;
            for (&w, &ai) in row[ADVICE_EFFECT_DIM..].iter().zip(act) {
                acc += w * ai;
            }
            *b = acc;
        }
        bias
    }

    /// 基于预计算的演目偏置对单个槽效果做前向打分（仅做 18×24 乘加，零临时大数组）
    #[inline]
    #[must_use]
    pub(crate) fn eval_slot_with_act_bias(
        &self,
        eff: &[f32; ADVICE_EFFECT_DIM],
        act_bias: &[f32; ADVICE_HIDDEN_DIM],
    ) -> f64 {
        let mut out = f64::from(self.b2);
        for ((&b, &w2), row) in act_bias.iter().zip(&self.w2).zip(&self.w1) {
            let mut acc = b;
            for (&w, &ei) in row[..ADVICE_EFFECT_DIM].iter().zip(eff) {
                acc += w * ei;
            }
            if acc > 0.0 {
                out += f64::from(w2) * f64::from(acc);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_head_toml_roundtrip_and_forward() {
        let w1_rows: Vec<String> = (0..ADVICE_HIDDEN_DIM)
            .map(|j| {
                let row: Vec<String> = (0..ADVICE_FEAT_DIM)
                    .map(|i| {
                        if j == 0 && i == 0 {
                            "2.0"
                        } else if j == 0 && i == ADVICE_EFFECT_DIM {
                            "0.5"
                        } else {
                            "0.0"
                        }
                        .to_string()
                    })
                    .collect();
                format!("[{}]", row.join(", "))
            })
            .collect();
        let b1 = vec!["0.0"; ADVICE_HIDDEN_DIM].join(", ");
        let mut w2_v = vec!["0.0"; ADVICE_HIDDEN_DIM];
        w2_v[0] = "3.0";
        let toml_text = format!(
            "version = 1\nw1 = [\n{}\n]\nb1 = [{}]\nw2 = [{}]\nb2 = 1.5\n",
            w1_rows.join(",\n"),
            b1,
            w2_v.join(", ")
        );
        let head = AdviceHead::parse_toml(&toml_text).expect("解析合法权重");
        let mut x = [0.0f32; ADVICE_FEAT_DIM];
        x[0] = 0.5;
        x[ADVICE_EFFECT_DIM] = 0.4;
        // relu(2.0 * 0.5 + 0.5 * 0.4) * 3.0 + 1.5 = 1.2 * 3.0 + 1.5 = 5.1
        let full = head.eval_slot(&x);
        assert!((full - 5.1).abs() < 1e-5);
        let mut eff = [0.0f32; ADVICE_EFFECT_DIM];
        eff.copy_from_slice(&x[..ADVICE_EFFECT_DIM]);
        let mut act = [0.0f32; ADVICE_ACT_DIM];
        act.copy_from_slice(&x[ADVICE_EFFECT_DIM..]);
        let bias = head.precompute_act_bias(&act);
        let fast = head.eval_slot_with_act_bias(&eff, &bias);
        assert!((full - fast).abs() < 1e-5);
        x[0] = -1.0;
        // relu(-2.0 + 0.2) * 3.0 + 1.5 = 1.5
        assert!((head.eval_slot(&x) - 1.5).abs() < 1e-6);
    }
}
