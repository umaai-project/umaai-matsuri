//! 终局 PT 与技能池两段凹函数估值模块
//!
//! 将终局纯技能点 `skill_pt`、技能池容量（总基础消耗 `total_base_cost` 与技能数 `n_end`）、
//! 折扣等级和（`total_hints`）以及切状态（小切 / 切者）统一折算为可归因的终局技能评分分量
//! `(effective_score, overflow_score)`：
//! - **离线模式**：由静态资产 `cardSkillPool.json` 按 `(uma_id, deck)` 去重构造先验 [`DeckPoolPrior`]，
//!   叠加继承技能数先验；缺失卡回退 `cardDB.skillCount × fallback_card_dedup_ratio`。
//! - **在线模式**：由真机帧 `skillHints` 构造实测快照 [`OnlineSkillSnapshot`]，再按剩余回合推进尾部估计。
//! - **两段凹函数 + 溢出护栏**：`P <= C_knee` 斜率 `k_hi * mult`，`C_knee < P <= C_max` 斜率 `k_lo * mult`，
//!   `P > C_max` 溢出段按 `tail_slope` 计入独立分量，避免搜索期 `pt_favor_rate > 1` 放大溢出 PT。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::config::SkillEvalConfig;

/// 静态技能池文件名（放在宿主注入的数据根下）
pub const CARD_SKILL_POOL_FILE: &str = "cardSkillPool.json";

/// 骏大祭剧本 ID（查询 `scenarioFixedSkills` 用）
const MATSURI_SCENARIO_ID: u32 = 15;

/// 支持的技能池资产 schema 版本
const EXPECTED_SCHEMA_VERSION: u32 = 1;

/// 在线未出卡组技能的泊松到达速率（剩余 `rem = MAX_TURN - turn` 回合的期望回收率 `1 - exp(-λ * rem)`）
const DECK_SKILL_RECOVERY_LAMBDA: f64 = 0.045;

/// 单个可购技能的基础属性（来自 `cardSkillPool.json`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkillEntry {
    /// 技能组 ID（`○/◎/金` 共用，保留以供扩展/校验）
    _group_id: u32,
    /// 稀有度（`<2` 白/双圈、`>=2` 金/进化）
    _rarity: i32,
    /// 未打折基础消耗（PT）
    base_cost: i32,
    /// 官方评分价值
    _grade_value: i32,
}

/// 单张支援卡的灵感技能与事件技能列表
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SupportCardSkillSet {
    /// 灵感池技能 ID（已展开 `○ -> ○ + ◎`）
    hint_skills: Vec<u32>,
    /// 事件池技能 ID（互斥分支已去重并展开）
    event_skills: Vec<u32>,
}

/// 静态技能池资产（反序列化自 `data/cardSkillPool.json`）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardSkillPool {
    schema_version: u32,
    skills: BTreeMap<u32, SkillEntry>,
    support_cards: BTreeMap<u32, SupportCardSkillSet>,
    uma_fixed_skills: BTreeMap<u32, Vec<u32>>,
    scenario_fixed_skills: BTreeMap<u32, Vec<u32>>,
}

/// JSON 反序列化中间层（`camelCase` + 字符串数字键）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCardSkillPool {
    schema_version: u32,
    #[serde(default)]
    skills: BTreeMap<String, RawSkillEntry>,
    #[serde(default)]
    support_cards: BTreeMap<String, RawSupportCardSkillSet>,
    #[serde(default)]
    uma_fixed_skills: BTreeMap<String, Vec<u32>>,
    #[serde(default)]
    scenario_fixed_skills: BTreeMap<String, Vec<u32>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSkillEntry {
    group_id: u32,
    rarity: i32,
    base_cost: i32,
    grade_value: i32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSupportCardSkillSet {
    #[serde(default)]
    hint_skills: Vec<u32>,
    #[serde(default)]
    event_skills: Vec<u32>,
}

/// 编成技能池查询上下文（马娘、支援卡与缺失卡回退技能数）
#[derive(Debug, Clone, Copy)]
pub struct DeckSkillSpec<'a> {
    /// 育成马娘 ID
    pub uma_id: u32,
    /// 编成支援卡 ID 列表（支持 5 位或 6 位 `card_id * 10 + rank`）
    pub card_ids: &'a [u32],
    /// 资产缺失卡的技能数回退表（`card_id -> skillCount`）
    pub fallback_card_skills: &'a BTreeMap<u32, i32>,
}

/// 离线卡组技能池先验（建局 / 换配置时算一次，rollout 零分配拷贝）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckPoolPrior {
    /// 编成内去重技能总数估计（含缺失卡回退项）
    pub n_deck: f64,
    /// 技能池平均未打折基础消耗（PT）
    pub avg_base_cost: f64,
}

/// 在线帧实测技能池快照（还原时由帧 `skillHints` 算一次，rollout 零分配拷贝）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnlineSkillSnapshot {
    /// 观测到该快照的回合（0 基）
    pub observed_turn: i32,
    /// 帧内观测到的技能条目数
    pub observed_n: f64,
    /// 帧内观测到的技能基础消耗总和（PT）
    pub observed_base_cost_sum: f64,
    /// 帧内观测到的技能折扣等级总和
    pub observed_hints: f64,
    /// 观测帧时刻 `uma.total_hints` 基线（后续 rollout 增量据此推算）
    pub baseline_total_hints: i32,
    /// 编成 / 马娘 / 剧本先验技能池中当前尚未观测到的技能数估计（含缺失卡回退项）
    pub missing_deck_n: f64,
    /// 未观测先验技能的未打折基础消耗总和（PT）
    pub missing_deck_base_cost_sum: f64,
}

/// 规范化支援卡 ID：6 位 `card_id * 10 + rank` 折回 5 位基础卡 ID
#[inline]
fn normalize_card_id(id: u32) -> u32 {
    if id >= 100_000 { id / 10 } else { id }
}

/// 将 JSON 字符串键表解析为 `BTreeMap<u32, V>`
fn parse_u32_map<Raw, V>(
    section: &str,
    raw: BTreeMap<String, Raw>,
    mut convert: impl FnMut(Raw) -> V,
) -> Result<BTreeMap<u32, V>> {
    let mut out = BTreeMap::new();
    for (key, value) in raw {
        let id = key
            .parse::<u32>()
            .with_context(|| format!("cardSkillPool.{section} 键无法解析为 u32: {key:?}"))?;
        out.insert(id, convert(value));
    }
    Ok(out)
}

impl CardSkillPool {
    /// 构造空技能池（用于不含 `cardSkillPool.json` 的合成单测临时目录）
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// 从指定路径读取并解析 `cardSkillPool.json`
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取技能池资产失败: {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("技能池资产来源: {}", path.display()))
    }

    /// 解析 `cardSkillPool.json` 文本内容并校验 schema 版本
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawCardSkillPool =
            serde_json::from_str(text).context("解析 cardSkillPool.json 失败")?;
        ensure!(
            raw.schema_version == EXPECTED_SCHEMA_VERSION,
            "cardSkillPool.json schemaVersion 应为 {EXPECTED_SCHEMA_VERSION}，实际 {}",
            raw.schema_version
        );
        let skills = parse_u32_map("skills", raw.skills, |s| SkillEntry {
            _group_id: s.group_id,
            _rarity: s.rarity,
            base_cost: s.base_cost,
            _grade_value: s.grade_value,
        })?;
        let support_cards =
            parse_u32_map("supportCards", raw.support_cards, |c| SupportCardSkillSet {
                hint_skills: c.hint_skills,
                event_skills: c.event_skills,
            })?;
        let uma_fixed_skills = parse_u32_map("umaFixedSkills", raw.uma_fixed_skills, |v| v)?;
        let scenario_fixed_skills =
            parse_u32_map("scenarioFixedSkills", raw.scenario_fixed_skills, |v| v)?;
        Ok(Self {
            schema_version: raw.schema_version,
            skills,
            support_cards,
            uma_fixed_skills,
            scenario_fixed_skills,
        })
    }

    /// 技能池是否为空（未加载资产）
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// 已加载的 schema 版本号（空池为 0）
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// 技能目录条目数
    #[must_use]
    pub fn skill_count(&self) -> usize {
        self.skills.len()
    }

    /// 支援卡条目数
    #[must_use]
    pub fn support_card_count(&self) -> usize {
        self.support_cards.len()
    }

    /// 马娘固定技能条目数
    #[must_use]
    pub fn uma_count(&self) -> usize {
        self.uma_fixed_skills.len()
    }

    /// 查询指定剧本的固定技能数
    #[must_use]
    pub fn scenario_skill_count(&self, scenario_id: u32) -> usize {
        self.scenario_fixed_skills
            .get(&scenario_id)
            .map_or(0, Vec::len)
    }

    /// 是否收录指定支援卡（自动规范化 6 位 ID）
    #[must_use]
    pub fn has_support_card(&self, card_id: u32) -> bool {
        self.support_cards.contains_key(&normalize_card_id(card_id))
    }

    /// 是否收录指定育成马娘
    #[must_use]
    pub fn has_uma(&self, uma_id: u32) -> bool {
        self.uma_fixed_skills.contains_key(&uma_id)
    }

    /// 查询单个技能的未打折基础消耗（未收录时回退 `fallback_base_cost`）
    #[must_use]
    pub fn base_cost_or(&self, skill_id: u32, fallback_base_cost: f64) -> f64 {
        self.skills
            .get(&skill_id)
            .map_or(fallback_base_cost, |entry| f64::from(entry.base_cost))
    }

    /// 收集当前编成的已知去重技能集合与缺失卡回退技能数
    fn collect_deck_skills(
        &self,
        deck: DeckSkillSpec<'_>,
        params: &SkillEvalConfig,
    ) -> (BTreeSet<u32>, f64) {
        let mut known_skills = BTreeSet::new();
        if let Some(uma_skills) = self.uma_fixed_skills.get(&deck.uma_id) {
            known_skills.extend(uma_skills.iter().copied());
        }
        if let Some(scen_skills) = self.scenario_fixed_skills.get(&MATSURI_SCENARIO_ID) {
            known_skills.extend(scen_skills.iter().copied());
        }
        let mut fallback_n = 0.0_f64;
        for &raw_id in deck.card_ids {
            let card_id = normalize_card_id(raw_id);
            if let Some(card) = self.support_cards.get(&card_id) {
                known_skills.extend(card.hint_skills.iter().copied());
                known_skills.extend(card.event_skills.iter().copied());
            } else if let Some(&count) = deck.fallback_card_skills.get(&card_id)
                && count > 0
            {
                fallback_n += f64::from(count) * params.fallback_card_dedup_ratio;
            }
        }
        (known_skills, fallback_n)
    }

    /// 按育成马娘与编成支援卡构造离线技能池先验 [`DeckPoolPrior`]
    ///
    /// - 6 位支援卡 ID（`card_id * 10 + rank`）自动归一到 5 位 ID；
    /// - 合并去重 `umaFixedSkills[uma_id]`、`scenarioFixedSkills[15]` 与各卡 `hintSkills ∪ eventSkills`；
    /// - 资产中缺失的支援卡按 `fallback_card_skills[card] * params.fallback_card_dedup_ratio`
    ///   以 `params.fallback_base_cost` 兜底；总技能数 `<= 0` 时均价回退 `params.fallback_base_cost`。
    #[must_use]
    pub fn build_deck_prior(
        &self,
        uma_id: u32,
        card_ids: &[u32],
        fallback_card_skills: &BTreeMap<u32, i32>,
        params: &SkillEvalConfig,
    ) -> DeckPoolPrior {
        let deck = DeckSkillSpec {
            uma_id,
            card_ids,
            fallback_card_skills,
        };
        let (known_skills, fallback_n) = self.collect_deck_skills(deck, params);
        let known_cost_sum: f64 = known_skills
            .iter()
            .map(|sid| self.base_cost_or(*sid, params.fallback_base_cost))
            .sum();
        let n_deck = known_skills.len() as f64 + fallback_n;
        let avg_base_cost = if n_deck > 0.0 {
            (known_cost_sum + fallback_n * params.fallback_base_cost) / n_deck
        } else {
            params.fallback_base_cost
        };
        DeckPoolPrior {
            n_deck,
            avg_base_cost,
        }
    }

    /// 由在线帧 `skillHints` 与编成先验构造实测技能池快照 [`OnlineSkillSnapshot`]
    ///
    /// 显式拆出卡组 / 马娘 / 剧本先验中尚未观测到的技能集合与真实基础消耗和，
    /// 避免终局估计在二次继承后（`T >= 54`）把未出卡组技能一次性归零。
    #[must_use]
    pub fn snapshot_from_hints(
        &self,
        turn: i32,
        deck: DeckSkillSpec<'_>,
        skill_hints: &BTreeMap<u32, i32>,
        baseline_total_hints: i32,
        params: &SkillEvalConfig,
    ) -> OnlineSkillSnapshot {
        let observed_n = skill_hints.len() as f64;
        let mut observed_hints = 0.0_f64;
        let mut observed_base_cost_sum = 0.0_f64;
        for (&skill_id, &level) in skill_hints {
            observed_hints += f64::from(level.max(0));
            observed_base_cost_sum += self.base_cost_or(skill_id, params.fallback_base_cost);
        }
        let (known_skills, fallback_n) = self.collect_deck_skills(deck, params);
        let mut missing_known_n = 0.0_f64;
        let mut missing_known_cost = 0.0_f64;
        for sid in &known_skills {
            if !skill_hints.contains_key(sid) {
                missing_known_n += 1.0;
                missing_known_cost += self.base_cost_or(*sid, params.fallback_base_cost);
            }
        }
        let missing_fallback_n = if !known_skills.is_empty() {
            fallback_n * (missing_known_n / (known_skills.len() as f64))
        } else {
            (fallback_n - observed_n).max(0.0)
        };
        OnlineSkillSnapshot {
            observed_turn: turn,
            observed_n,
            observed_base_cost_sum,
            observed_hints,
            baseline_total_hints,
            missing_deck_n: missing_known_n + missing_fallback_n,
            missing_deck_base_cost_sum: missing_known_cost
                + missing_fallback_n * params.fallback_base_cost,
        }
    }
}

/// 推算终局技能池规模与总折扣等级：返回 `(n_end, total_base_cost, total_hints_est)`
///
/// - 离线（`snapshot == None`）：`n_end = (prior.n_deck + inherit_skill_count).max(1.0)`；
/// - 在线（`Some(snap)`）：拆分「已观测技能 + 未出卡组技能 × 泊松平滑回收率 + 未发生继承技能」：
///   - 未出卡组技能按 `1 - exp(-λ · (MAX_TURN - turn))` 平滑收敛至终局（`T77` 严格归 0），
///     消除 `T54` 撤销 `prior_end` 下界导致的一次性负跳；
///   - 未发生继承技能仍按离散节点（`turn < 30` 为 100%、`30 <= turn < 54` 为 40%、`turn >= 54` 归 0）。
#[must_use]
pub fn resolve_terminal_pool(
    prior: DeckPoolPrior,
    snapshot: Option<OnlineSkillSnapshot>,
    current_total_hints: i32,
    params: &SkillEvalConfig,
) -> (f64, f64, f64) {
    let Some(snap) = snapshot else {
        let n_end = (prior.n_deck + params.inherit_skill_count).max(1.0);
        let total_base_cost = n_end * prior.avg_base_cost;
        let total_hints_est = f64::from(current_total_hints.max(0));
        return (n_end, total_base_cost, total_hints_est);
    };
    let delta_h = f64::from((current_total_hints - snap.baseline_total_hints).max(0));
    let total_hints_est = snap.observed_hints + delta_h;
    let rem_turns = f64::from((crate::MAX_TURN - snap.observed_turn).clamp(0, crate::MAX_TURN));
    let deck_recovery = 1.0 - (-DECK_SKILL_RECOVERY_LAMBDA * rem_turns).exp();
    let rem_deck_n = snap.missing_deck_n.max(0.0) * deck_recovery;
    let rem_deck_cost = snap.missing_deck_base_cost_sum.max(0.0) * deck_recovery;
    let inherit_rem_ratio = if snap.observed_turn < 30 {
        1.0
    } else if snap.observed_turn < 54 {
        0.4
    } else {
        0.0
    };
    let rem_inherit_n = params.inherit_skill_count * inherit_rem_ratio;
    let n_end = (snap.observed_n + rem_deck_n + rem_inherit_n).max(1.0);
    let total_base_cost =
        snap.observed_base_cost_sum + rem_deck_cost + rem_inherit_n * prior.avg_base_cost;
    (n_end, total_base_cost, total_hints_est)
}

/// 计算纯技能点两段凹函数估值分量 `(effective_score, overflow_score)`
///
/// - `P <= C_knee`：`(P * m1, 0.0)`
/// - `C_knee < P <= C_max`：`(C_knee * m1 + (P - C_knee) * m2, 0.0)`
/// - `P > C_max`：`(C_knee * m1 + (C_max - C_knee) * m2, (P - C_max) * tail_slope)`
#[must_use]
pub fn eval_skill_score_parts(
    pure_pt: f64,
    n_end: f64,
    total_base_cost: f64,
    total_hints: f64,
    qie_discount: f64,
    params: &SkillEvalConfig,
) -> (f64, f64) {
    let p = pure_pt.max(0.0);
    let n = n_end.max(1.0);
    let h_bar = (total_hints / n).clamp(0.0, 5.0);
    let q = qie_discount.clamp(0.0, 0.50);
    let f0 = 1.0 / (1.0 - q);
    let f5 = 1.0 / (0.60 - q);
    let mult = f0 + (f5 - f0) * (h_bar / 5.0);
    let c_max = (total_base_cost / mult).max(0.0);
    let c_knee = params.knee_ratio * c_max;
    let m1 = params.k_hi * mult;
    let m2 = params.k_lo * mult;
    if p <= c_knee {
        (p * m1, 0.0)
    } else if p <= c_max {
        (c_knee * m1 + (p - c_knee) * m2, 0.0)
    } else {
        (
            c_knee * m1 + (c_max - c_knee) * m2,
            (p - c_max) * params.tail_slope,
        )
    }
}

/// 读取马娘状态里的「切」折扣率：切者 `0.10`、小切 `0.04`、无 `0.0`（切者优先于小切）
#[must_use]
pub fn qie_discount_of(flags: &umaai_core::UmaFlags) -> f64 {
    if flags.qiezhe {
        0.10
    } else if flags.xiaoqie {
        0.04
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 溢出区斜率护栏：`pt_favor_rate = 5.0` 只放大有效区，绝不放大 `P > C_max` 的溢出斜率
    #[test]
    fn pt_favor_rate_does_not_amplify_overflow_slope() {
        let params = SkillEvalConfig::default();
        let n_end = 104.0;
        let total_base_cost = 16_910.0;
        let total_hints = 415.0;
        let q = 0.04;

        let (eff1, ov1) =
            eval_skill_score_parts(12_000.0, n_end, total_base_cost, total_hints, q, &params);
        let (eff2, ov2) =
            eval_skill_score_parts(13_000.0, n_end, total_base_cost, total_hints, q, &params);

        assert_eq!(eff1, eff2, "超过 C_max 后有效区得分饱和不再增长");
        assert!(ov2 > ov1, "溢出区随 PT 缓慢增长");

        let pt_favor = 5.0;
        let search_pt_1 = eff1 * pt_favor + ov1;
        let search_pt_2 = eff2 * pt_favor + ov2;
        let marginal_slope = (search_pt_2 - search_pt_1) / 1000.0;
        assert!(
            (marginal_slope - params.tail_slope).abs() < 1e-9,
            "溢出段在 pt_favor=5.0 下的边际斜率应严格为 tail_slope={}，实得 {marginal_slope}",
            params.tail_slope
        );
    }

    /// `build_deck_prior` 与 `snapshot_from_hints` / `resolve_terminal_pool` 逻辑校验
    #[test]
    fn prior_dedup_fallback_and_online_terminal_resolution() {
        let json = r#"{
            "schemaVersion": 1,
            "skills": {
                "1001": { "groupId": 100, "rarity": 1, "baseCost": 120, "gradeValue": 217 },
                "1002": { "groupId": 100, "rarity": 2, "baseCost": 180, "gradeValue": 508 },
                "2001": { "groupId": 200, "rarity": 1, "baseCost": 160, "gradeValue": 217 }
            },
            "supportCards": {
                "30242": { "hintSkills": [1001, 1002], "eventSkills": [1002] }
            },
            "umaFixedSkills": {
                "107501": [1001]
            },
            "scenarioFixedSkills": {
                "15": [2001]
            }
        }"#;
        let pool = CardSkillPool::parse(json).expect("解析合成技能池");
        let params = SkillEvalConfig::default();
        let mut fallback = BTreeMap::new();
        fallback.insert(30999, 10);

        // 302424（6 位自动归一 30242）+ 309994（缺失卡回退 10 * 0.85 = 8.5）
        // 去重已知技能 = {1001, 1002, 2001}，总消耗 = 120 + 180 + 160 = 460
        let prior = pool.build_deck_prior(107501, &[302424, 309994], &fallback, &params);
        assert!((prior.n_deck - 11.5).abs() < 1e-9);
        let expect_avg = (460.0 + 8.5 * params.fallback_base_cost) / 11.5;
        assert!((prior.avg_base_cost - expect_avg).abs() < 1e-9);

        // 在线快照：T77 剩余回合为 0，严格收敛至已观测实测池
        let deck = DeckSkillSpec {
            uma_id: 107501,
            card_ids: &[302424, 309994],
            fallback_card_skills: &fallback,
        };
        let mut hints = BTreeMap::new();
        hints.insert(1001, 3);
        hints.insert(9999, 2); // 未收录外部技能回退 fallback_base_cost
        let snap = pool.snapshot_from_hints(77, deck, &hints, 20, &params);
        assert_eq!(snap.observed_n, 2.0);
        assert_eq!(snap.observed_hints, 5.0);
        assert!((snap.observed_base_cost_sum - (120.0 + params.fallback_base_cost)).abs() < 1e-9);
        // 已知池 {1001, 1002, 2001} 已观测 {1001}，剩余未出 2/3（1002:180 + 2001:160 = 340），
        // 缺失卡回退 8.5 按 2/3 计入未出项
        let expected_missing_n = 2.0 + 8.5 * (2.0 / 3.0);
        let expected_missing_cost = 340.0 + (8.5 * (2.0 / 3.0)) * params.fallback_base_cost;
        assert!((snap.missing_deck_n - expected_missing_n).abs() < 1e-9);
        assert!((snap.missing_deck_base_cost_sum - expected_missing_cost).abs() < 1e-9);

        let (n_end, cost, h_est) = resolve_terminal_pool(prior, Some(snap), 24, &params);
        assert_eq!(n_end, 2.0);
        assert!((cost - snap.observed_base_cost_sum).abs() < 1e-9);
        assert_eq!(h_est, 9.0, "5 observed + (24 - 20) delta");

        // T53 -> T54（二次继承兑现预期 12 个外部新技能）时，未出卡组技能平滑过渡、不会一次性扣光
        let snap_t53 = pool.snapshot_from_hints(53, deck, &hints, 10, &params);
        let (n_t53, _, _) = resolve_terminal_pool(prior, Some(snap_t53), 10, &params);
        let mut hints_t54 = hints.clone();
        for ext_id in 80001..80013 {
            hints_t54.insert(ext_id, 2);
        }
        let snap_t54 = pool.snapshot_from_hints(54, deck, &hints_t54, 10, &params);
        let (n_t54, cost_t54, _) = resolve_terminal_pool(prior, Some(snap_t54), 10, &params);
        assert!(
            (n_t54 - n_t53).abs() < 0.5,
            "二次继承兑现等量外部技能时 n_end 应几乎连续：T53={n_t53:.2}, T54={n_t54:.2}"
        );
        assert!(
            n_t54 > snap_t54.observed_n + 4.0,
            "T54 后仍应按剩余回合保留未出卡组技能，不应一次性扣光：n_t54={n_t54:.2}"
        );
        assert!(cost_t54 > snap_t54.observed_base_cost_sum);

        // T54 -> T65 -> T77 在无新观测时随剩余回合单调平滑收敛至 observed_n
        let snap_t65 = pool.snapshot_from_hints(65, deck, &hints_t54, 10, &params);
        let snap_t77 = pool.snapshot_from_hints(77, deck, &hints_t54, 10, &params);
        let (n_t65, _, _) = resolve_terminal_pool(prior, Some(snap_t65), 10, &params);
        let (n_t77, _, _) = resolve_terminal_pool(prior, Some(snap_t77), 10, &params);
        assert!(n_t54 > n_t65 && n_t65 > n_t77);
        assert!((n_t77 - snap_t77.observed_n).abs() < 1e-9);
    }
}
