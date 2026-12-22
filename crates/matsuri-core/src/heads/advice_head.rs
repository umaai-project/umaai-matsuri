//! 轻量教诲宏观排序头（Macro Advice Head v2）：纯栈上 `f32` 前向推理（`36 → 32 → 1` ReLU MLP）
//!
//! 仅对 5 演目 × 5 教诲槽共 25 个 `(act, source)` 槽位对计算非线性打分矩阵，120 个排列的最终分由
//! 5 槽相加得到。采用「全局 `G(7)` 1 次 + 演目 `A(14)` 5 次 + 稀疏槽效 `E(15)` 25 次零跳过」
//! 三级预计算，0 次堆分配、4.75 KB 常驻 L1 缓存。
//! 权重文件与 `distilled_{darc,apex}.toml` 同风格，置于数据根 `advice_head_{darc,apex}.toml`（按搜索方案加载）。

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::advice_effect::AdviceSlotEffect;

/// D-ARC 搜索方案的教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；存在才加载）
pub const ADVICE_HEAD_DARC_FILE: &str = "advice_head_darc.toml";

/// APEX（默认）搜索方案的冲顶教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；开启 APEX 时加载）
pub const ADVICE_HEAD_APEX_FILE: &str = "advice_head_apex.toml";

/// 当前教诲宏观排序头权重格式版本号
pub const ADVICE_HEAD_VERSION: u32 = 2;

/// 槽效果子特征维度（去除了 801 死维与 `status_limit` 共线维，剩余 15 维）
pub const ADVICE_EFFECT_DIM: usize = 15;

/// 演目上下文子特征维度（同一 `act` 下 5 个 `source` 共享）
pub const ADVICE_ACT_DIM: usize = 14;

/// 全局窗口与技能池经济子特征维度（同一教诲窗口 25 格共享，每窗仅预计算 1 次）
pub const ADVICE_GLOBAL_DIM: usize = 7;

/// 单个 `(act, source)` 槽位对的无量纲输入特征总维度（`15 + 14 + 7 = 36`）
pub const ADVICE_FEAT_DIM: usize = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM + ADVICE_GLOBAL_DIM;

/// 隐藏层宽度（总参数 `36×32 + 32 + 32 + 1 = 1,217`，4.75 KB 常驻 L1d）
pub const ADVICE_HIDDEN_DIM: usize = 32;

/// 单个教诲窗口共享的全局与技能池经济输入（每窗口构造 1 次）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceGlobalInputs {
    /// 当前回合（0–77）
    pub(crate) turn: i32,
    /// 距下一教诲窗口或终局的窗口跨度回合数
    pub(crate) horizon: f64,
    /// 窗口内的合宿回合数
    pub(crate) camp_turns: f64,
    /// 当前窗口是否覆盖 URA 决赛（T59 起为 `true`）
    pub(crate) ura_flag: bool,
    /// 两段凹技能池饱和度 `(skill_pt / C_max).clamp(0.0, 1.5)`
    pub(crate) pt_sat: f32,
    /// 折扣均级饱和度 `(h_bar / 5.0).clamp(0.0, 1.0)`
    pub(crate) hint_sat: f32,
    /// 切折扣归一化（无 `0.0` / 小切 `0.4` / 切者 `1.0`）
    pub(crate) qie_norm: f32,
}

/// 单个演目的物理与相对上下文输入（同一 `act` 的 5 个槽共享）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceActInputs {
    /// 当前演目 Lv（1–10）
    pub(crate) act_level: i32,
    /// 当前演目槽进度（0–5）
    pub(crate) act_gauge: i32,
    /// 该演目在窗口生效回合的担当总人数（卡 + 嘉宾；W4 已按 T48 纳入第 2 批神驹）
    pub(crate) persons: f64,
    /// 该演目当前在场的编组支援卡人数
    pub(crate) cards: f64,
    /// 该演目编组卡平均牵绊（0–100）
    pub(crate) avg_friend: f64,
    /// 该演目对应主属性的真实剩余上限占比 `(limit - status).max(0) / limit`（顶满精确为 `0.0`）
    pub(crate) rem_ratio: f64,
    /// 该演目距下一未结算检查点门槛的等级缺口（≥0；W2/W4 已对准下一检查点）
    pub(crate) act_cp_gap: i32,
    /// 是否智力回体位（`act == 4`）
    pub(crate) is_wit: bool,
    /// 该演目在场担当人数占全队总人数的比例
    pub(crate) persons_share: f64,
    /// 该演目未满 80 牵绊的编组支援卡人数
    pub(crate) unbonded_cards: f64,
    /// 该演目本职匹配（`card_type == act`）的编组支援卡人数
    pub(crate) native_cards: f64,
    /// 相对全队最低演目的等级差 `(act_level - min_level) / 5.0`
    pub(crate) act_level_rel: f64,
    /// 相对全队平均剩余上限占比的差 `rem_ratio - mean_rem_ratio`
    pub(crate) headroom_rel: f64,
    /// 当前主属性绝对水位 `five_status[act] / 3200.0`
    pub(crate) status_norm: f64,
}

/// 提取槽效果子特征（15 维；`camp_active = camp_turns > 0.0` 门控合宿分身）
#[inline]
#[must_use]
pub(crate) fn extract_effect_features(
    e: &AdviceSlotEffect,
    camp_active: bool,
) -> [f32; ADVICE_EFFECT_DIM] {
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
        if camp_active {
            f64::from(e.camp_extra_person) as f32
        } else {
            0.0
        },
        f64::from(e.kensan_rate) as f32 / 80.0,
        if e.support_assist { 1.0 } else { 0.0 },
        fail_cover as f32,
    ]
}

/// 提取演目物理与相对上下文子特征（14 维，同一演目下 5 个教诲槽复用）
#[inline]
#[must_use]
pub(crate) fn extract_act_features(inp: &AdviceActInputs) -> [f32; ADVICE_ACT_DIM] {
    [
        f64::from(inp.act_level) as f32 / 10.0,
        inp.persons as f32 / 5.0,
        inp.cards as f32 / 3.0,
        inp.avg_friend as f32 / 100.0,
        inp.rem_ratio as f32,
        f64::from(inp.act_cp_gap.max(0)) as f32 / 5.0,
        f64::from(inp.act_gauge.max(0)) as f32 / 5.0,
        if inp.is_wit { 1.0 } else { 0.0 },
        inp.persons_share as f32,
        inp.unbonded_cards as f32 / 2.0,
        inp.native_cards as f32 / 2.0,
        inp.act_level_rel as f32,
        inp.headroom_rel as f32,
        inp.status_norm as f32,
    ]
}

/// 提取全局窗口与技能池经济子特征（7 维，整窗 25 格共享）
#[inline]
#[must_use]
pub(crate) fn extract_global_features(inp: &AdviceGlobalInputs) -> [f32; ADVICE_GLOBAL_DIM] {
    [
        f64::from(inp.turn.max(0)) as f32 / 77.0,
        inp.horizon as f32 / 18.0,
        inp.camp_turns as f32 / 4.0,
        if inp.ura_flag { 1.0 } else { 0.0 },
        inp.pt_sat,
        inp.hint_sat,
        inp.qie_norm,
    ]
}

/// 拼接单个 `(act, source)` 槽位对的 36 维完整无量纲特征（供离线采样导出）
#[inline]
#[must_use]
pub(crate) fn concat_slot_features(
    eff: &[f32; ADVICE_EFFECT_DIM],
    act: &[f32; ADVICE_ACT_DIM],
    global: &[f32; ADVICE_GLOBAL_DIM],
) -> [f32; ADVICE_FEAT_DIM] {
    let mut out = [0.0f32; ADVICE_FEAT_DIM];
    out[..ADVICE_EFFECT_DIM].copy_from_slice(eff);
    out[ADVICE_EFFECT_DIM..ADVICE_EFFECT_DIM + ADVICE_ACT_DIM].copy_from_slice(act);
    out[ADVICE_EFFECT_DIM + ADVICE_ACT_DIM..].copy_from_slice(global);
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdviceHead {
    version: u32,
    hidden: usize,
    w1: Vec<Vec<f32>>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: f32,
}

/// 轻量教诲宏观排序头权重（v2：`36 → 32 → 1` ReLU MLP，转置存储以支持三级预计算与稀疏跳零）
#[derive(Debug, Clone, PartialEq)]
pub struct AdviceHead {
    /// 转置后的首层权重 `[feat_dim][hidden]`（32 宽 SIMD 向量累加友好）
    w1_t: [[f32; ADVICE_HIDDEN_DIM]; ADVICE_FEAT_DIM],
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

    /// 解析 TOML 文本并校验版本、维度与有限性
    pub fn parse_toml(text: &str) -> Result<Self> {
        let raw: RawAdviceHead = toml::from_str(text)?;
        ensure!(
            raw.version == ADVICE_HEAD_VERSION,
            "不支持的 advice_head version={}（仅支持 {ADVICE_HEAD_VERSION}）",
            raw.version
        );
        ensure!(
            raw.hidden == ADVICE_HIDDEN_DIM,
            "advice_head hidden={} 不匹配（编译期定长 {ADVICE_HIDDEN_DIM}）",
            raw.hidden
        );
        ensure!(
            raw.w1.len() == ADVICE_HIDDEN_DIM
                && raw.b1.len() == ADVICE_HIDDEN_DIM
                && raw.w2.len() == ADVICE_HIDDEN_DIM,
            "advice_head 隐藏层维度不匹配（期望 {}）",
            ADVICE_HIDDEN_DIM
        );
        let mut w1_t = [[0.0f32; ADVICE_HIDDEN_DIM]; ADVICE_FEAT_DIM];
        let mut b1 = [0.0f32; ADVICE_HIDDEN_DIM];
        let mut w2 = [0.0f32; ADVICE_HIDDEN_DIM];
        for j in 0..ADVICE_HIDDEN_DIM {
            ensure!(
                raw.w1[j].len() == ADVICE_FEAT_DIM,
                "advice_head w1[{j}] 特征维度不匹配（期望 {}，实际 {}）",
                ADVICE_FEAT_DIM,
                raw.w1[j].len()
            );
            for (i, &w) in raw.w1[j].iter().enumerate() {
                w1_t[i][j] = w;
            }
            b1[j] = raw.b1[j];
            w2[j] = raw.w2[j];
        }
        let head = Self {
            w1_t,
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
        for (j, (&b, &w2)) in self.b1.iter().zip(&self.w2).enumerate() {
            ensure!(
                b.is_finite() && w2.is_finite(),
                "advice_head 隐藏单元 {j} 含非有限值"
            );
        }
        for (i, col) in self.w1_t.iter().enumerate() {
            for (j, &w) in col.iter().enumerate() {
                ensure!(w.is_finite(), "advice_head w1[{j}][{i}] 含非有限值");
            }
        }
        Ok(())
    }

    /// 单槽位完整前向打分（纯栈数组计算，0 次堆分配）
    #[inline]
    #[must_use]
    pub fn eval_slot(&self, x: &[f32; ADVICE_FEAT_DIM]) -> f64 {
        let mut acc = self.b1;
        for (&xi, col) in x.iter().zip(self.w1_t.iter()) {
            if xi == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += xi * w;
            }
        }
        let mut out = f64::from(self.b2);
        for (&a, &w2) in acc.iter().zip(self.w2.iter()) {
            if a > 0.0 {
                out += f64::from(w2) * f64::from(a);
            }
        }
        out
    }

    /// 第 1 级预计算：全局窗口与技能池特征对隐藏层的偏置贡献 `b1 + W_G · global`（每窗口只算 1 次）
    #[inline]
    #[must_use]
    pub(crate) fn precompute_global_bias(
        &self,
        global: &[f32; ADVICE_GLOBAL_DIM],
    ) -> [f32; ADVICE_HIDDEN_DIM] {
        let mut acc = self.b1;
        let g_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        for (&gi, col) in global.iter().zip(self.w1_t[g_start..].iter()) {
            if gi == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += gi * w;
            }
        }
        acc
    }

    /// 第 2 级预计算：叠加某演目上下文对隐藏层的偏置贡献（每演目只算 1 次，复用给 5 个槽）
    #[inline]
    #[must_use]
    pub(crate) fn precompute_act_bias(
        &self,
        global_bias: &[f32; ADVICE_HIDDEN_DIM],
        act: &[f32; ADVICE_ACT_DIM],
    ) -> [f32; ADVICE_HIDDEN_DIM] {
        let mut acc = *global_bias;
        let a_end = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        for (&ai, col) in act.iter().zip(self.w1_t[ADVICE_EFFECT_DIM..a_end].iter()) {
            if ai == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += ai * w;
            }
        }
        acc
    }

    /// 第 3 级求值：基于演目偏置对稀疏槽效果做零跳过乘加与 ReLU 归约（每槽通常仅 1–3 维非零）
    #[inline]
    #[must_use]
    pub(crate) fn eval_slot_with_act_bias(
        &self,
        eff: &[f32; ADVICE_EFFECT_DIM],
        act_bias: &[f32; ADVICE_HIDDEN_DIM],
    ) -> f64 {
        let mut acc = *act_bias;
        for (&ei, col) in eff.iter().zip(self.w1_t[..ADVICE_EFFECT_DIM].iter()) {
            if ei == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += ei * w;
            }
        }
        let mut out = f64::from(self.b2);
        for (&a, &w2) in acc.iter().zip(self.w2.iter()) {
            if a > 0.0 {
                out += f64::from(w2) * f64::from(a);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_head_toml_roundtrip_and_three_stage_forward() {
        let g_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        let w1_rows: Vec<String> = (0..ADVICE_HIDDEN_DIM)
            .map(|j| {
                let row: Vec<String> = (0..ADVICE_FEAT_DIM)
                    .map(|i| {
                        if j == 0 && i == 0 {
                            "2.0"
                        } else if j == 0 && i == ADVICE_EFFECT_DIM {
                            "0.5"
                        } else if j == 0 && i == g_start {
                            "1.0"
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
            "version = {ADVICE_HEAD_VERSION}\nhidden = {ADVICE_HIDDEN_DIM}\nw1 = [\n{}\n]\nb1 = [{}]\nw2 = [{}]\nb2 = 1.5\n",
            w1_rows.join(",\n"),
            b1,
            w2_v.join(", ")
        );
        let head = AdviceHead::parse_toml(&toml_text).expect("解析合法 v2 权重");
        let mut eff = [0.0f32; ADVICE_EFFECT_DIM];
        eff[0] = 0.5;
        let mut act = [0.0f32; ADVICE_ACT_DIM];
        act[0] = 0.4;
        let mut global = [0.0f32; ADVICE_GLOBAL_DIM];
        global[0] = 0.3;
        let x = concat_slot_features(&eff, &act, &global);
        // relu(2.0 * 0.5 + 0.5 * 0.4 + 1.0 * 0.3) * 3.0 + 1.5 = 1.5 * 3.0 + 1.5 = 6.0
        let full = head.eval_slot(&x);
        assert!((full - 6.0).abs() < 1e-5, "full={full}");
        let g_bias = head.precompute_global_bias(&global);
        let a_bias = head.precompute_act_bias(&g_bias, &act);
        let fast = head.eval_slot_with_act_bias(&eff, &a_bias);
        assert!((full - fast).abs() < 1e-5, "full={full} fast={fast}");

        let mut x_neg = x;
        x_neg[0] = -1.0;
        // relu(-2.0 + 0.2 + 0.3) * 3.0 + 1.5 = 1.5
        assert!((head.eval_slot(&x_neg) - 1.5).abs() < 1e-6);

        // 旧版本 v1 或不匹配 hidden 必须拒绝
        let old_ver = toml_text.replace(&format!("version = {ADVICE_HEAD_VERSION}"), "version = 1");
        assert!(AdviceHead::parse_toml(&old_ver).is_err());
        let bad_h = toml_text.replace(&format!("hidden = {ADVICE_HIDDEN_DIM}"), "hidden = 24");
        assert!(AdviceHead::parse_toml(&bad_h).is_err());
    }
}
