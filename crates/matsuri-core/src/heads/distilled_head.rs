//! 轻量动作残差头（Distilled v4）：纯栈上 `f32` 前向推理（`State 24 + Cand 21 + GroupBias[15] → H → 1` ReLU MLP）
//!
//! 叠加在纯手写基线分 `hand_base_score` 之上的非线性动作级残差：
//! `final_score(a) = hand_base_score(a) + clamp(mlp_residual(state, cand_a, group_a), ±1500)`。
//! 局面全局特征（24 维）在单次普通决策内预计算一次 `h_state`，逐候选仅需查表动作组偏置与
//! 21 维候选特征乘加，严格 0 堆分配、常驻 L1 缓存。

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

/// D-ARC 搜索方案的蒸馏权重文件名（与 `matsuri_config.toml` 同目录；存在才加载）
pub const DISTILLED_DARC_FILE: &str = "distilled_darc.toml";

/// APEX（默认）搜索方案的冲顶蒸馏权重文件名（与 `matsuri_config.toml` 同目录；开启 APEX 时加载）
pub const DISTILLED_APEX_FILE: &str = "distilled_apex.toml";

/// 当前蒸馏权重格式版本号
pub const DISTILLED_VERSION: u32 = 4;

/// 局面全局与盘面汇总特征维度（每决策点计算 1 次）
pub const DISTILLED_STATE_DIM: usize = 24;

/// 单候选盘面与相对上下文特征维度（逐候选计算）
pub const DISTILLED_CAND_DIM: usize = 21;

/// 动作组数量（普通训练 5 + 稽古 5 + 比赛 + 休息 + 普通出行 + 友人出行 + 治病）
pub const DISTILLED_GROUPS: usize = 15;

/// 隐藏层宽度（总参数 `(24 + 21 + 15 + 2) × 32 + 1 = 1,985`，7.75 KB 常驻 L1d）
pub const DISTILLED_HIDDEN_DIM: usize = 32;

/// 非训练动作（`group >= 10`）可能非零的候选特征下标（与特征提取与 Python 训练脚本严格对齐）
pub const DISTILLED_NON_TRAIN_CAND_INDICES: [usize; 9] = [5, 6, 7, 10, 11, 12, 13, 14, 20];

/// 残差输出安全限幅（分；正常训练样本远在此区间内，防止极端未见局面输出失控）
pub const DISTILLED_RESIDUAL_CLAMP: f64 = 1500.0;

/// 搜索蒸馏权重（v4 纯栈 MLP 残差）
///
/// 与 `[decks.*.trainer.weights]` 不是同一层参数：weights 是手写 base 的内部换算，
/// 本结构是叠加在 base 之上的非线性动作级残差。训练导出时已将特征标准化参数融合进
/// 首层权重，在线推理零除法、零堆分配。
#[derive(Debug, Clone, PartialEq)]
pub struct DistilledPolicy {
    /// 转置后的状态首层权重 `[state_dim][hidden]`（便于 24 宽 SIMD 向量累加与零特征跳过）
    w_state_t: [[f32; DISTILLED_HIDDEN_DIM]; DISTILLED_STATE_DIM],
    /// 转置后的候选首层权重 `[cand_dim][hidden]`（非训练动作大量零维可直接跳过）
    w_cand_t: [[f32; DISTILLED_HIDDEN_DIM]; DISTILLED_CAND_DIM],
    group_bias: [[f32; DISTILLED_HIDDEN_DIM]; DISTILLED_GROUPS],
    b1: [f32; DISTILLED_HIDDEN_DIM],
    w2: [f32; DISTILLED_HIDDEN_DIM],
    b2: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDistilledPolicy {
    version: u32,
    hidden: usize,
    w_state: Vec<Vec<f32>>,
    w_cand: Vec<Vec<f32>>,
    group_bias: Vec<Vec<f32>>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: f32,
}

fn parse_matrix<const R: usize, const C: usize>(
    raw: &[Vec<f32>],
    name: &str,
) -> std::result::Result<[[f32; C]; R], String> {
    if raw.len() != R {
        return Err(format!(
            "[distilled] {name} 行数应为 {R}，实得 {}",
            raw.len()
        ));
    }
    let mut out = [[0.0_f32; C]; R];
    for (r, (dst_row, src_row)) in out.iter_mut().zip(raw.iter()).enumerate() {
        if src_row.len() != C {
            return Err(format!(
                "[distilled] {name}[{r}] 列数应为 {C}，实得 {}",
                src_row.len()
            ));
        }
        dst_row.copy_from_slice(src_row);
    }
    Ok(out)
}

fn parse_vec<const N: usize>(raw: &[f32], name: &str) -> std::result::Result<[f32; N], String> {
    if raw.len() != N {
        return Err(format!(
            "[distilled] {name} 长度应为 {N}，实得 {}",
            raw.len()
        ));
    }
    let mut out = [0.0_f32; N];
    out.copy_from_slice(raw);
    Ok(out)
}

fn transpose_matrix<const R: usize, const C: usize>(src: &[[f32; C]; R]) -> [[f32; R]; C] {
    let mut dst = [[0.0_f32; R]; C];
    for (r, row) in src.iter().enumerate() {
        for (dst_row, &v) in dst.iter_mut().zip(row.iter()) {
            dst_row[r] = v;
        }
    }
    dst
}

impl<'de> serde::Deserialize<'de> for DistilledPolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawDistilledPolicy::deserialize(deserializer)?;
        if raw.version != DISTILLED_VERSION {
            return Err(serde::de::Error::custom(format!(
                "[distilled] 不支持的权重版本 version={}（仅支持 v{DISTILLED_VERSION}）",
                raw.version
            )));
        }
        if raw.hidden != DISTILLED_HIDDEN_DIM {
            return Err(serde::de::Error::custom(format!(
                "[distilled] 不支持的隐藏层宽度 hidden={}（编译期定长 {DISTILLED_HIDDEN_DIM}）",
                raw.hidden
            )));
        }
        let w_state =
            parse_matrix::<DISTILLED_HIDDEN_DIM, DISTILLED_STATE_DIM>(&raw.w_state, "w_state")
                .map_err(serde::de::Error::custom)?;
        let w_cand =
            parse_matrix::<DISTILLED_HIDDEN_DIM, DISTILLED_CAND_DIM>(&raw.w_cand, "w_cand")
                .map_err(serde::de::Error::custom)?;
        Ok(Self {
            w_state_t: transpose_matrix(&w_state),
            w_cand_t: transpose_matrix(&w_cand),
            group_bias: parse_matrix::<DISTILLED_GROUPS, DISTILLED_HIDDEN_DIM>(
                &raw.group_bias,
                "group_bias",
            )
            .map_err(serde::de::Error::custom)?,
            b1: parse_vec::<DISTILLED_HIDDEN_DIM>(&raw.b1, "b1")
                .map_err(serde::de::Error::custom)?,
            w2: parse_vec::<DISTILLED_HIDDEN_DIM>(&raw.w2, "w2")
                .map_err(serde::de::Error::custom)?,
            b2: raw.b2,
        })
    }
}

impl DistilledPolicy {
    /// 构造全零权重（残差恒为 `0.0`，等价于纯手写训练员）
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            w_state_t: [[0.0; DISTILLED_HIDDEN_DIM]; DISTILLED_STATE_DIM],
            w_cand_t: [[0.0; DISTILLED_HIDDEN_DIM]; DISTILLED_CAND_DIM],
            group_bias: [[0.0; DISTILLED_HIDDEN_DIM]; DISTILLED_GROUPS],
            b1: [0.0; DISTILLED_HIDDEN_DIM],
            w2: [0.0; DISTILLED_HIDDEN_DIM],
            b2: 0.0,
        }
    }

    /// 返回策略版本号（固定为 [`DISTILLED_VERSION`]）
    #[must_use]
    pub const fn version(&self) -> u32 {
        DISTILLED_VERSION
    }

    /// 校验全部权重有限（拒绝 NaN / Inf）
    pub fn validate(&self) -> Result<()> {
        let ok = self.w_state_t.iter().flatten().all(|v| v.is_finite())
            && self.w_cand_t.iter().flatten().all(|v| v.is_finite())
            && self.group_bias.iter().flatten().all(|v| v.is_finite())
            && self.b1.iter().all(|v| v.is_finite())
            && self.w2.iter().all(|v| v.is_finite())
            && self.b2.is_finite();
        ensure!(ok, "[distilled] 权重必须全部为有限数");
        Ok(())
    }

    /// 从 JSON 文本解析并校验蒸馏权重（非路径宿主用；仅支持 v4）
    pub fn parse_json(text: &str) -> Result<Self> {
        let policy: Self = serde_json::from_str(text).context("解析 JSON 蒸馏权重失败")?;
        policy.validate()?;
        Ok(policy)
    }

    /// 从 TOML 文本解析并校验蒸馏权重（非路径宿主用；仅支持 v4）
    pub fn parse_toml(text: &str) -> Result<Self> {
        let policy: Self = toml::from_str(text).context("解析 TOML 蒸馏权重失败")?;
        policy.validate()?;
        Ok(policy)
    }

    /// 从 TOML 或 JSON 文件读取并校验蒸馏权重（按扩展名判断；缺省尝试 JSON 后回退 TOML）
    ///
    /// 只能拿到文本的宿主（Web / Android）改用 [`Self::parse_json`] / [`Self::parse_toml`]。
    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取蒸馏权重失败: {}", path.display()))?;
        match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => Self::parse_toml(&text)
                .with_context(|| format!("解析 TOML 蒸馏权重失败: {}", path.display())),
            Some("json") => Self::parse_json(&text)
                .with_context(|| format!("解析 JSON 蒸馏权重失败: {}", path.display())),
            _ => Self::parse_json(&text)
                .or_else(|_| Self::parse_toml(&text))
                .with_context(|| format!("解析蒸馏权重失败: {}", path.display())),
        }
    }

    /// 预计算局面全局特征对隐藏层的线性贡献 `b1 + W_state · state`（每决策点调用 1 次，无分支 SIMD 友好）
    #[inline]
    #[must_use]
    pub fn precompute_state(
        &self,
        state: &[f32; DISTILLED_STATE_DIM],
    ) -> [f32; DISTILLED_HIDDEN_DIM] {
        let mut acc = self.b1;
        for (&x, col) in state.iter().zip(self.w_state_t.iter()) {
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += x * w;
            }
        }
        acc
    }

    /// 结合预计算的 `h_state` 与候选动作特征计算限幅后的残差分（0 堆分配，无分支向量化）
    ///
    /// 非训练动作（`group >= 10`）仅 [`DISTILLED_NON_TRAIN_CAND_INDICES`] 中的 9 维可能非零，走稀疏快路径。
    #[inline]
    #[must_use]
    pub fn eval_candidate(
        &self,
        h_state: &[f32; DISTILLED_HIDDEN_DIM],
        group: usize,
        cand: &[f32; DISTILLED_CAND_DIM],
    ) -> f64 {
        let Some(gb) = self.group_bias.get(group) else {
            return 0.0;
        };
        let mut acc = *h_state;
        for (a, &g) in acc.iter_mut().zip(gb.iter()) {
            *a += g;
        }
        if group < 10 {
            for (&x, col) in cand.iter().zip(self.w_cand_t.iter()) {
                for (a, &w) in acc.iter_mut().zip(col.iter()) {
                    *a += x * w;
                }
            }
        } else {
            // 非训练/稽古动作：仅累加有效稀疏下标，与 `build_v4_features` 零填充严格一致
            for idx in DISTILLED_NON_TRAIN_CAND_INDICES {
                let x = cand[idx];
                let col = &self.w_cand_t[idx];
                for (a, &w) in acc.iter_mut().zip(col.iter()) {
                    *a += x * w;
                }
            }
        }
        let mut out = self.b2;
        for (&a, &w_out) in acc.iter().zip(self.w2.iter()) {
            out += w_out * a.max(0.0);
        }
        f64::from(out).clamp(-DISTILLED_RESIDUAL_CLAMP, DISTILLED_RESIDUAL_CLAMP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_toml(b2: &str) -> String {
        let ws = (0..DISTILLED_HIDDEN_DIM)
            .map(|_| {
                let row = ["0.0"; DISTILLED_STATE_DIM].join(", ");
                format!("  [{row}],")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let wc = (0..DISTILLED_HIDDEN_DIM)
            .map(|_| {
                let row = ["0.0"; DISTILLED_CAND_DIM].join(", ");
                format!("  [{row}],")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let gb = (0..DISTILLED_GROUPS)
            .map(|_| {
                let row = ["0.0"; DISTILLED_HIDDEN_DIM].join(", ");
                format!("  [{row}],")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let b1 = ["0.0"; DISTILLED_HIDDEN_DIM].join(", ");
        let w2 = ["0.0"; DISTILLED_HIDDEN_DIM].join(", ");
        format!(
            "version = {DISTILLED_VERSION}\nhidden = {DISTILLED_HIDDEN_DIM}\n\
             w_state = [\n{ws}\n]\nw_cand = [\n{wc}\n]\ngroup_bias = [\n{gb}\n]\n\
             b1 = [{b1}]\nw2 = [{w2}]\nb2 = {b2}\n"
        )
    }

    #[test]
    fn zero_policy_returns_zero_residual() {
        let p = DistilledPolicy::zero();
        p.validate().expect("零权重合法");
        let hs = p.precompute_state(&[1.0; DISTILLED_STATE_DIM]);
        assert_eq!(p.eval_candidate(&hs, 0, &[0.5; DISTILLED_CAND_DIM]), 0.0);
        assert_eq!(p.eval_candidate(&hs, 99, &[0.5; DISTILLED_CAND_DIM]), 0.0);
    }

    #[test]
    fn toml_roundtrip_clamp_and_validation() {
        let text = sample_toml("12.5");
        let policy: DistilledPolicy = toml::from_str(&text).expect("合法 v3 TOML 应解析成功");
        assert_eq!(policy.version(), DISTILLED_VERSION);
        policy.validate().expect("有限权重合法");
        let hs = policy.precompute_state(&[0.0; DISTILLED_STATE_DIM]);
        assert!((policy.eval_candidate(&hs, 3, &[0.0; DISTILLED_CAND_DIM]) - 12.5).abs() < 1e-6);

        // 超过安全限幅时被截断至 ±DISTILLED_RESIDUAL_CLAMP
        let huge: DistilledPolicy = toml::from_str(&sample_toml("9999.0")).expect("解析");
        let hs_h = huge.precompute_state(&[0.0; DISTILLED_STATE_DIM]);
        assert_eq!(
            huge.eval_candidate(&hs_h, 0, &[0.0; DISTILLED_CAND_DIM]),
            DISTILLED_RESIDUAL_CLAMP
        );

        // NaN / Inf 必须拒绝
        let parsed_nan: DistilledPolicy = toml::from_str(&sample_toml("nan")).expect("nan 字面量");
        assert!(parsed_nan.validate().is_err());
        let parsed_inf: DistilledPolicy = toml::from_str(&sample_toml("inf")).expect("inf 字面量");
        assert!(parsed_inf.validate().is_err());

        // 旧版本号 v2 必须拒绝
        let old_ver = text.replace(&format!("version = {DISTILLED_VERSION}"), "version = 2");
        assert!(toml::from_str::<DistilledPolicy>(&old_ver).is_err());

        // 非匹配隐藏层宽度必须拒绝
        let bad_hidden = text.replace(&format!("hidden = {DISTILLED_HIDDEN_DIM}"), "hidden = 8");
        assert!(toml::from_str::<DistilledPolicy>(&bad_hidden).is_err());

        // 无路径字符串解析入口：parse_toml / parse_json 均执行版本与有限性校验
        let from_toml = DistilledPolicy::parse_toml(&text).expect("parse_toml 应成功");
        assert_eq!(from_toml, policy);
        assert!(DistilledPolicy::parse_toml(&sample_toml("nan")).is_err());
        assert!(DistilledPolicy::parse_toml(&old_ver).is_err());

        let ws_json = vec![vec![0.0_f32; DISTILLED_STATE_DIM]; DISTILLED_HIDDEN_DIM];
        let wc_json = vec![vec![0.0_f32; DISTILLED_CAND_DIM]; DISTILLED_HIDDEN_DIM];
        let gb_json = vec![vec![0.0_f32; DISTILLED_HIDDEN_DIM]; DISTILLED_GROUPS];
        let json_text = serde_json::json!({
            "version": DISTILLED_VERSION,
            "hidden": DISTILLED_HIDDEN_DIM,
            "w_state": ws_json,
            "w_cand": wc_json,
            "group_bias": gb_json,
            "b1": vec![0.0_f32; DISTILLED_HIDDEN_DIM],
            "w2": vec![0.0_f32; DISTILLED_HIDDEN_DIM],
            "b2": 12.5_f32,
        })
        .to_string();
        let from_json = DistilledPolicy::parse_json(&json_text).expect("parse_json 应成功");
        assert_eq!(from_json, policy);
        assert!(DistilledPolicy::parse_json(r#"{"version": 2}"#).is_err());
    }
}
