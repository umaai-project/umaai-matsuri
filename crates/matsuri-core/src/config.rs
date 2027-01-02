//! 剧本全局配置段（`matsuri_config.toml`）：schema、载入与覆盖层合并
//!
//! 「默认层 + 覆盖层」两层 TOML：默认层字段齐全、未知键严格报错；覆盖层按字段级深度合并
//! （只覆盖写出的键，未写的键与嵌套子段沿用默认层），顶层只允许全局运行设置段。
//! 根目录由宿主注入，本模块不写死路径。
//!
//! 文件只保留**全局运行设置**：`[pre]`（局外切 / 心情盾）与 `[search]`（搜索预算 / 作用面）。
//! 按卡组的融合 / 教诲落位 / 训练员旋钮在 [`crate::deck_config`] 的 `[decks.*]` 段；
//! `MatsuriConfig.deck` 是本次跑局解析后的生效参数（`#[serde(skip)]`，文件里不出现）。

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::advice_head::{ADVICE_HEAD_APEX_FILE, ADVICE_HEAD_DARC_FILE, AdviceHead};
use crate::deck_config::{DeckParams, DeckTable};
pub use crate::distilled_head::{DISTILLED_APEX_FILE, DISTILLED_DARC_FILE, DistilledPolicy};
use crate::luck::P90Config;
use crate::risk_config::DarcConfig;

/// 剧本配置文件名（放在宿主注入的剧本配置根下）
pub const MATSURI_CONFIG_FILE: &str = "matsuri_config.toml";

/// 剧本专属配置段
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatsuriConfig {
    /// 育成前（局外）状态
    #[serde(default)]
    pub pre: PreConfig,
    /// 搜索档作用面（`search_n > 0` 时生效）
    #[serde(default)]
    pub search: SearchScopeConfig,
    /// 零漂移运气追踪与 P90 早期重开配置
    #[serde(default)]
    pub p90: P90Config,
    /// 终局评分参数（`[score]`）
    #[serde(default)]
    pub score: ScoreConfig,
    /// 在线继承事件实测评估参数（`[inherit_eval]`）
    #[serde(default)]
    pub inherit_eval: InheritEvalConfig,
    /// 搜索蒸馏权重（独立 `distilled_{darc,apex}.toml`；`None` = 纯手写打分）
    ///
    /// `Arc` 共享只读权重，避免 rollout 克隆复制；加载时由 `Self::load` 按当前搜索方案从同目录读取。
    #[serde(skip)]
    pub distilled: Option<Arc<DistilledPolicy>>,
    /// 搜索 rollout 教师专用蒸馏权重（`None` = 沿用 `distilled`）
    ///
    /// 仅由 [`crate::MatsuriTrainer::for_rollout`] 消费，与根部 `fallback` / 运气追踪锚点解耦。
    #[serde(skip)]
    pub rollout_distilled: Option<Arc<DistilledPolicy>>,
    /// 轻量教诲宏观排序头权重（独立 `advice_head_{darc,apex}.toml`；`None` = 使用手写 `slot_value`）
    ///
    /// `Arc` 共享只读权重，避免 rollout 克隆复制；加载时由 `Self::load` 按当前搜索方案从同目录按需读取。
    #[serde(skip)]
    pub advice_head: Option<Arc<AdviceHead>>,
    /// 搜索 rollout 教师专用教诲宏观排序头权重（`None` = 沿用 `advice_head`）
    ///
    /// 仅由 [`crate::MatsuriTrainer::for_rollout`] 消费，与根部 `fallback` / 运气锚点及粗筛预剪解耦。
    #[serde(skip)]
    pub rollout_advice_head: Option<Arc<AdviceHead>>,
    /// 按卡组的参数表（`[decks.*]`；载入时解析完成）
    ///
    /// `Arc`：`MatsuriGame` 每次 rollout 克隆只拷指针，不深拷贝整张表。
    #[serde(default)]
    pub decks: Arc<DeckTable>,
    /// 本次跑局的生效参数（`for_deck` / `for_profile` 填充；文件里不出现）
    #[serde(skip)]
    pub deck: Arc<DeckParams>,
}

/// 搜索决策目标方案（CLI / 启动器切换用）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchObjective {
    /// 凸分模式（APEX 指数效用排序，追上限）
    Apex,
    /// 常规模式（D-ARC 分布风险控制，偏稳健）
    Darc,
}

/// 剧本搜索分配方案（`matsuri_config.toml [search].scheme`）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSchemeKind {
    /// 引擎既有 UCB 分配（兼容旧基线）
    Ucb,
    /// 引擎 CRN 配对 Successive Halving / Racing
    Sh,
    /// 自适应 CRN 配对 Racing（倍增批次 + 统计显著性早停淘汰，默认）
    #[default]
    Race,
}

/// 搜索档作用面：预算 + 并行度 + 每一类决策走搜索还是手写
///
/// `search_n` 归剧本配置（每候选 rollout 次数，`0` = 手写档，默认 8192）；`scheme`
/// 决定引擎样本分配策略（默认 [`SearchSchemeKind::Ucb`]，可选 [`SearchSchemeKind::Sh`]）；
/// `threads` 是搜索 rayon 全局池线程数（`0` = 自动，由入口在首次搜索前应用）；其余内核参数
/// （`max_depth` / UCB / 激进度）仍取引擎 `[search]`。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchScopeConfig {
    /// 搜索样本分配方案（`ucb` = 既有 UCB 分配，`sh` = CRN 配对 Successive Halving）
    #[serde(default)]
    pub scheme: SearchSchemeKind,
    /// 每个候选的 rollout 次数（0 = 手写档；测试 1/1024；默认 8192）
    pub search_n: usize,
    /// 搜索 rayon 全局池线程数（0 = 自动；显式 `RAYON_NUM_THREADS` 优先）
    pub threads: usize,
    /// Train 主动作是否走搜索
    pub train: bool,
    /// 教诲分配是否走搜索（120 候选先按手写分剪枝）
    pub advice: bool,
    /// `Race` 方案下对 120 候选教诲窗口启用两阶段引擎粗筛（`n=16` 全扫 → Top-24 → 引擎 Race；默认开启）
    pub advice_full_race: bool,
    /// T23/T47 融合窗口是否启用离线动态转成搜索（默认关闭，保持静态 `DeckParams.fusion`）
    pub dynamic_fusion: bool,
    /// 事件选项是否走搜索（应用当前选项后从同 stage 的下一事件继续）
    pub event: bool,
    /// 搜索内核的 PT 偏好覆盖（`None` = 1.0 官方评分口径，不再继承手写档 `pt_favor_rate`）
    ///
    /// 只作用于搜索排序有效区（`P <= C_max`）；手写训练员（剪枝 / fallback / rollout 教师）
    /// 仍读 `[decks.<档>].trainer.pt_favor_rate`。
    pub pt_favor_rate: Option<f64>,
    /// D-ARC 阶段 1 分布风险控制配置（默认关闭；APEX 为默认方案）
    #[serde(default)]
    pub darc: DarcConfig,
    /// SAU 平滑效用排序配置（默认关闭；开启后要求 `scheme = race` 且关闭 D-ARC 与 APEX）
    #[serde(default)]
    pub sau: SauConfig,
    /// APEX 指数效用排序配置（默认开启；要求 `scheme = race` 且关闭 D-ARC 与 SAU）
    #[serde(default)]
    pub apex: ApexConfig,
    /// 120 候选教诲两阶段粗筛增强配置（默认关闭；开启后要求 `advice_full_race = true`）
    #[serde(default)]
    pub advice_coarse: AdviceCoarseConfig,
}

impl Default for SearchScopeConfig {
    /// 与仓内默认层 `[search]` 段同值
    fn default() -> Self {
        Self {
            scheme: SearchSchemeKind::Race,
            search_n: 8192,
            threads: 0,
            train: true,
            advice: true,
            advice_full_race: true,
            dynamic_fusion: false,
            event: true,
            pt_favor_rate: None,
            darc: DarcConfig::default(),
            sau: SauConfig::default(),
            apex: ApexConfig::default(),
            advice_coarse: AdviceCoarseConfig::default(),
        }
    }
}

/// SAU（Smooth Asymmetric Utility）平滑效用配置（`[search.sau]`）
///
/// 终局平滑效用 `U_τ(R_T)` 把「是否达到目标分 τ」的阶跃收益换成温度 `T_sm` 的平滑
/// sigmoid 收益，`R_T` 取官方终局分（`MatsuriTerminal.official_score`）；各字段共同定义
/// 效用曲线，具体公式见 [`crate::search::sau`]。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SauConfig {
    /// 是否启用 SAU 排序（默认 `false`；开启后必须 `scheme = race` 且 `darc.enabled = false`）
    pub enabled: bool,
    /// 目标分 τ：效用拐点（`enabled = true` 时须 > 0；与 `[p90].target_score` 独立）
    pub target_score: f64,
    /// 过线收益 B ≥ 0（默认 `200.0`）
    pub pass_bonus: f64,
    /// 超高分段凸收益系数 c_q ≥ 0（默认 `0.0`）
    pub upside_c: f64,
    /// 线性底噪斜率 ε ≥ 0（默认 `0.05`）
    pub eps: f64,
    /// 平滑温度 T_sm > 0（默认 `250.0`）
    pub smooth_temperature: f64,
}

impl Default for SauConfig {
    /// 与仓内默认层 `[search.sau]` 段同值（默认关闭）
    fn default() -> Self {
        Self {
            enabled: false,
            target_score: 0.0,
            pass_bonus: 200.0,
            upside_c: 0.0,
            eps: 0.05,
            smooth_temperature: 250.0,
        }
    }
}

impl SauConfig {
    /// 是否启用 SAU 排序
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 返回启用开关改为 `enabled` 的配置副本（保留其余超参）
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// 校验字段有限性与取值范围；启用时额外要求目标分 τ > 0
    pub fn validate(&self) -> Result<(), String> {
        if !self.target_score.is_finite() || self.target_score < 0.0 {
            return Err(format!(
                "target_score 应为非负有限数（当前 {}）",
                self.target_score
            ));
        }
        if self.enabled && self.target_score <= 0.0 {
            return Err("enabled = true 时 target_score 必须大于 0".to_string());
        }
        if !self.pass_bonus.is_finite() || self.pass_bonus < 0.0 {
            return Err(format!(
                "pass_bonus 应为非负有限数（当前 {}）",
                self.pass_bonus
            ));
        }
        if !self.upside_c.is_finite() || self.upside_c < 0.0 {
            return Err(format!("upside_c 应为非负有限数（当前 {}）", self.upside_c));
        }
        if !self.eps.is_finite() || self.eps < 0.0 {
            return Err(format!("eps 应为非负有限数（当前 {}）", self.eps));
        }
        if !self.smooth_temperature.is_finite() || self.smooth_temperature <= 0.0 {
            return Err(format!(
                "smooth_temperature 应为正有限数（当前 {}）",
                self.smooth_temperature
            ));
        }
        Ok(())
    }
}

/// APEX（指数效用 / 风险寻求确定性等价）搜索配置（`[search.apex]`）
///
/// 终局效用 `U(S) = exp(clamp((S - ref_score) / temperature, -50, 50))`，其中 `S` 为保留当前
/// `pt_favor_rate` 的搜索分；不限制或覆写 `pt_favor_rate`。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApexConfig {
    /// 是否启用 APEX 排序（默认 `true`；开启后必须 `scheme = race` 且关闭 D-ARC 与 SAU）
    pub enabled: bool,
    /// 指数效用温度 T > 0（默认 `2500.0`）
    pub temperature: f64,
    /// 数值平稳化参考分 R_ref（`None` = 按生效 `pt_favor_rate` 自动推导）
    pub ref_score: Option<f64>,
}

impl Default for ApexConfig {
    /// 与仓内默认层 `[search.apex]` 段同值（默认开启）
    fn default() -> Self {
        Self {
            enabled: true,
            temperature: 2500.0,
            ref_score: None,
        }
    }
}

impl ApexConfig {
    /// 是否启用 APEX 排序
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 返回启用开关改为 `enabled` 的配置副本（保留其余超参）
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// 校验字段有限性与取值范围
    pub fn validate(&self) -> Result<(), String> {
        if !self.temperature.is_finite() || self.temperature <= 0.0 {
            return Err(format!(
                "temperature 应为正有限数（当前 {}）",
                self.temperature
            ));
        }
        if !self.ref_score.is_none_or(f64::is_finite) {
            return Err(format!("ref_score 应为有限数（当前 {:?}）", self.ref_score));
        }
        Ok(())
    }
}

/// 120 候选教诲两阶段粗筛增强配置（`[search.advice_coarse]`）
///
/// 启用时先按手写打分预剪至 `prefilter_topk`，再以 `coarse_n` 次 CRN rollout 按
/// UCB（效用/均值）或 IF-UCB（D-ARC）筛出 `keep_topk` 候选并保送 `hand_index` 进入正式 Race。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdviceCoarseConfig {
    /// 是否启用增强两阶段粗筛（默认 `false`；关闭时沿用既有 120×16→24 路径）
    pub enabled: bool,
    /// 手写预剪候选数（`keep_topk..=120`，默认 `48`）
    pub prefilter_topk: usize,
    /// 粗筛单候选 rollout 次数（`>= 4`，默认 `40`）
    pub coarse_n: usize,
    /// 粗筛保留进入正式 Race 的候选上限（`>= 2`，默认 `24`）
    pub keep_topk: usize,
    /// 上置信界系数 `ucb_z >= 0.0`（默认 `1.0`）
    pub ucb_z: f64,
}

impl Default for AdviceCoarseConfig {
    /// 与仓内默认层 `[search.advice_coarse]` 段同值（默认关闭）
    fn default() -> Self {
        Self {
            enabled: false,
            prefilter_topk: 48,
            coarse_n: 40,
            keep_topk: 24,
            ucb_z: 1.0,
        }
    }
}

impl AdviceCoarseConfig {
    /// 是否启用增强两阶段粗筛
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 校验字段有限性与取值范围
    pub fn validate(&self) -> Result<(), String> {
        if self.keep_topk < 2 {
            return Err(format!("keep_topk 必须 >= 2（当前 {}）", self.keep_topk));
        }
        if self.prefilter_topk < self.keep_topk || self.prefilter_topk > 120 {
            return Err(format!(
                "prefilter_topk 应在 {}..=120（当前 {}）",
                self.keep_topk, self.prefilter_topk
            ));
        }
        if self.coarse_n < 4 {
            return Err(format!("coarse_n 必须 >= 4（当前 {}）", self.coarse_n));
        }
        if !self.ucb_z.is_finite() || self.ucb_z < 0.0 {
            return Err(format!("ucb_z 应为非负有限数（当前 {}）", self.ucb_z));
        }
        Ok(())
    }
}

/// 局外「切」状态：小切 / 切者二选一，建局时注入
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Qie {
    /// 不注入（默认：按账号实际情况用覆盖层选）
    #[default]
    None,
    /// 小切（勉強家）：评分 PT 项 ×1.04；局内获得切者后失效
    Xiaoqie,
    /// 切者：评分 PT 项 ×1.1；与小切互斥，局内获得切者时同样落到本状态
    Qiezhe,
}

/// 继承折扣等级分配模式（`[pre.inherit].mode`）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InheritHintMode {
    /// 分桶近似：覆盖系数部分按每卡剩余容量吸收（溢出丢弃），其余视作新技能直接进总等级
    #[default]
    Bucket,
    /// 全部直接进总等级（不计覆盖损耗）
    Flat,
}

/// 继承扩展（`[pre.inherit]`）：7 项 `extra_count` + 折扣等级分配
///
/// 前 6 项（速/耐/力/根/智/PT）覆盖引擎 `InheritInfo.extra_count`；第 7 项是每次继承的
/// **折扣等级**（名义级数 × 随机 `scale ∈ [0, 2)` 后按下述模式分配）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InheritConfig {
    /// 7 项：五维 / PT / 折扣等级
    pub extra_count: [i32; 7],
    /// 覆盖系数（0–1）：折扣等级中分给「已有技能桶」的比例，其余视作新技能
    pub cover: f64,
    /// 分配模式
    pub mode: InheritHintMode,
}

impl Default for InheritConfig {
    fn default() -> Self {
        Self {
            extra_count: [0, 0, 90, 90, 0, 10, 70],
            cover: 0.5,
            mode: InheritHintMode::Bucket,
        }
    }
}

/// 育成前（局外）状态
///
/// 与引擎 `[sim]` 的种马因子同属**建局前**输入；剧本自持，不进引擎配置。
/// 默认不注入任何局外状态；理想测试档用 `bench --qie xiaoqie --shield 2` 或覆盖层开启。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreConfig {
    /// 局外切状态（默认不注入）
    pub qie: Qie,
    /// 心情盾（ポジティブ思考）次数：抵消 N 次干劲下降（一次扣减只消耗 1 层）
    pub positive_thinking: i32,
    /// 继承扩展（局外种马因子 + 折扣等级）
    pub inherit: InheritConfig,
    /// 灵感效率：把「单技能封顶」的期望损耗折算成确定性折扣（0–1，默认 0.92）
    pub hint_efficiency: f64,
}

impl Default for PreConfig {
    fn default() -> Self {
        Self {
            qie: Qie::None,
            positive_thinking: 0,
            inherit: InheritConfig::default(),
            hint_efficiency: 0.92,
        }
    }
}

/// 终局评分配置（`[score]`）
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScoreConfig {
    /// PT 与技能池两段凹函数估值参数（`[score.skill_eval]`）
    #[serde(default)]
    pub skill_eval: SkillEvalConfig,
}

/// PT 与技能池两段凹函数估值参数（`[score.skill_eval]`）
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillEvalConfig {
    /// 折点前高效率区基准每 PT 评分系数（默认 `1.56`）
    pub k_hi: f64,
    /// 折点后低效率区基准每 PT 评分系数（默认 `0.95`）
    pub k_lo: f64,
    /// 折点占最大有效消费额 `C_max` 的比例（默认 `0.78`）
    pub knee_ratio: f64,
    /// 溢出区（`P > C_max`）每 PT 边际评分斜率（默认 `0.10`）
    pub tail_slope: f64,
    /// 离线模式继承追加技能数估计（默认 `30.0`）
    pub inherit_skill_count: f64,
    /// 54 回合后终局前固定尾部技能数估计（默认 `7.0`）
    pub post_inherit_fixed_tail: f64,
    /// 缺失技能条目的回退基础消耗（默认 `165.0`）
    pub fallback_base_cost: f64,
    /// 缺失支援卡条目按 `cardDB.skillCount` 估算时的去重比例（默认 `0.85`）
    pub fallback_card_dedup_ratio: f64,
}

impl Default for SkillEvalConfig {
    /// 与仓内默认层 `[score.skill_eval]` 段同值
    fn default() -> Self {
        Self {
            k_hi: 1.56,
            k_lo: 0.95,
            knee_ratio: 0.78,
            tail_slope: 0.10,
            inherit_skill_count: 30.0,
            post_inherit_fixed_tail: 7.0,
            fallback_base_cost: 165.0,
            fallback_card_dedup_ratio: 0.85,
        }
    }
}

impl SkillEvalConfig {
    /// 校验字段有限性与取值范围
    pub fn validate(&self) -> Result<(), String> {
        if !self.k_hi.is_finite() || self.k_hi <= 0.0 {
            return Err(format!("k_hi 应为正有限数（当前 {}）", self.k_hi));
        }
        if !self.k_lo.is_finite() || self.k_lo < 0.0 {
            return Err(format!("k_lo 应为非负有限数（当前 {}）", self.k_lo));
        }
        if !self.knee_ratio.is_finite() || self.knee_ratio <= 0.0 || self.knee_ratio > 1.0 {
            return Err(format!(
                "knee_ratio 应在 (0, 1]（当前 {}）",
                self.knee_ratio
            ));
        }
        if !self.tail_slope.is_finite() || self.tail_slope < 0.0 {
            return Err(format!(
                "tail_slope 应为非负有限数（当前 {}）",
                self.tail_slope
            ));
        }
        if !self.inherit_skill_count.is_finite() || self.inherit_skill_count < 0.0 {
            return Err(format!(
                "inherit_skill_count 应为非负有限数（当前 {}）",
                self.inherit_skill_count
            ));
        }
        if !self.post_inherit_fixed_tail.is_finite() || self.post_inherit_fixed_tail < 0.0 {
            return Err(format!(
                "post_inherit_fixed_tail 应为非负有限数（当前 {}）",
                self.post_inherit_fixed_tail
            ));
        }
        if !self.fallback_base_cost.is_finite() || self.fallback_base_cost <= 0.0 {
            return Err(format!(
                "fallback_base_cost 应为正有限数（当前 {}）",
                self.fallback_base_cost
            ));
        }
        if !self.fallback_card_dedup_ratio.is_finite()
            || self.fallback_card_dedup_ratio <= 0.0
            || self.fallback_card_dedup_ratio > 1.0
        {
            return Err(format!(
                "fallback_card_dedup_ratio 应在 (0, 1]（当前 {}）",
                self.fallback_card_dedup_ratio
            ));
        }
        Ok(())
    }
}

/// 在线继承事件实测评估配置（`[inherit_eval]`）
///
/// 仅作用于在线搜索档 T30 / T54 的独立诊断评估，不影响离线模拟器 `[pre.inherit]` 结算。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InheritEvalConfig {
    /// 是否启用在线继承评估（默认 `true`）
    pub enabled: bool,
    /// 五维增量总量基准线（默认 `126.0` = `21 × 6`）
    pub stat_sum_baseline: f64,
    /// 总量盈亏在五维综合净值中的权重 α ∈ `[0, 1]`（默认 `0.3`）
    pub sum_weight: f64,
    /// 估算五维单轴边际价值 $w_i(t)$ 的探针增量（须 `> 0`，默认 `20`）
    pub probe_delta: i32,
    /// CRN `no-op` 与各对照分支的 rollout 次数（须 `> 0`，默认 `256`）
    pub noop_n: usize,
    /// 是否额外执行实测五维增量的精确 CRN 差分（默认 `true`；关闭则用线性内积 `Σ w_i Δs_i`）
    pub use_exact_pos_rollout: bool,
}

impl Default for InheritEvalConfig {
    /// 与仓内默认层 `[inherit_eval]` 段同值
    fn default() -> Self {
        Self {
            enabled: true,
            stat_sum_baseline: 126.0,
            sum_weight: 0.3,
            probe_delta: 20,
            noop_n: 256,
            use_exact_pos_rollout: true,
        }
    }
}

impl InheritEvalConfig {
    /// 校验字段有限性与取值范围
    pub fn validate(&self) -> Result<(), String> {
        if !self.stat_sum_baseline.is_finite() || self.stat_sum_baseline < 0.0 {
            return Err(format!(
                "stat_sum_baseline 应为非负有限数（当前 {}）",
                self.stat_sum_baseline
            ));
        }
        if !self.sum_weight.is_finite() || !(0.0..=1.0).contains(&self.sum_weight) {
            return Err(format!(
                "sum_weight 应在 [0, 1]（当前 {}）",
                self.sum_weight
            ));
        }
        if self.probe_delta <= 0 {
            return Err(format!(
                "probe_delta 必须大于 0（当前 {}）",
                self.probe_delta
            ));
        }
        if self.noop_n == 0 {
            return Err("noop_n 必须大于 0".to_string());
        }
        Ok(())
    }
}

/// 覆盖层允许出现的顶层段：只开放全局运行设置，卡组参数（`[decks.*]`）不提供玩家覆盖。
const OVERLAY_SECTIONS: [&str; 5] = ["pre", "search", "p90", "score", "inherit_eval"];

/// 递归合并 TOML 表：覆盖层只覆盖写出的键，未写键（含嵌套子段里的键）沿用默认层。
fn merge_toml_table(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_child)), toml::Value::Table(overlay_child)) => {
                merge_toml_table(base_child, overlay_child);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

impl MatsuriConfig {
    /// 解析 TOML 文本（默认层 + 可选覆盖层；测试 / 内嵌场景复用）
    ///
    /// 覆盖层按字段级深合并进默认层：未写的键继承默认层的值，不再整段替换 `[search]` / `[p90]`
    /// 等段。顶层只允许 [`OVERLAY_SECTIONS`]，未知顶层段与任何未知识别键严格报错。
    /// 解析并校验后把 `deck` 预置为 `[decks.default]`；入口再按实际卡组 `for_deck` 覆盖。
    pub fn parse(base_toml: &str, overlay_toml: Option<&str>) -> Result<Self> {
        let mut base: toml::Table = toml::from_str(base_toml).context("解析默认配置失败")?;
        if let Some(text) = overlay_toml {
            let overlay: toml::Table = toml::from_str(text).context("解析覆盖配置失败")?;
            for key in overlay.keys() {
                if !OVERLAY_SECTIONS.contains(&key.as_str()) {
                    bail!(
                        "覆盖配置含不允许的段 `{key}`（只允许 {}）",
                        OVERLAY_SECTIONS.join(" / ")
                    );
                }
            }
            merge_toml_table(&mut base, overlay);
        }
        let mut config: Self = toml::Value::Table(base)
            .try_into()
            .context("解析合并后的剧本配置失败")?;
        config.validate()?;
        config.deck = Arc::new(config.decks.default_params().clone());
        Ok(config)
    }

    /// 切换搜索决策目标方案：将 `scheme` 归一为 `Race`、关闭 `sau` 并互斥置位 `apex` / `darc`
    ///
    /// 切换后须调用 [`Self::reload_weights`] 按新方案重新载入对应双头权重并执行全量校验。
    pub fn set_search_objective(&mut self, objective: SearchObjective) {
        self.search.scheme = SearchSchemeKind::Race;
        self.search.sau = self.search.sau.clone().with_enabled(false);
        match objective {
            SearchObjective::Apex => {
                self.search.apex = self.search.apex.clone().with_enabled(true);
                self.search.darc = self.search.darc.clone().with_override(Some(false));
            }
            SearchObjective::Darc => {
                self.search.apex = self.search.apex.clone().with_enabled(false);
                self.search.darc = self.search.darc.clone().with_override(Some(true));
            }
        }
    }

    /// 清空已载入双头权重并按当前生效搜索方案从 `base_dir` → `overlay_dir` 单次载入与校验
    ///
    /// 防止先按默认方案载入旧权重后切换方案造成残留，并在载入后执行完整 [`Self::validate`]。
    pub fn reload_weights(
        &mut self,
        base_dir: impl AsRef<Path>,
        overlay_dir: impl AsRef<Path>,
    ) -> Result<()> {
        self.distilled = None;
        self.advice_head = None;
        let base_dir = base_dir.as_ref();
        let overlay_dir = overlay_dir.as_ref();
        self.load_weights_from_dir_opts(base_dir, false, false)?;
        if overlay_dir != base_dir {
            self.load_weights_from_dir_opts(overlay_dir, false, false)?;
        }
        self.validate()
    }

    /// 按当前搜索方案返回应加载的蒸馏权重文件名（APEX 用 `distilled_apex.toml`，其余用 `distilled_darc.toml`）
    #[must_use]
    pub fn distilled_file_name(&self) -> &'static str {
        if self.search.apex.is_enabled() {
            DISTILLED_APEX_FILE
        } else {
            DISTILLED_DARC_FILE
        }
    }

    /// 按当前搜索方案返回应加载的教诲宏观排序头文件名（APEX 用 `advice_head_apex.toml`，其余用 `advice_head_darc.toml`）
    #[must_use]
    pub fn advice_head_file_name(&self) -> &'static str {
        if self.search.apex.is_enabled() {
            ADVICE_HEAD_APEX_FILE
        } else {
            ADVICE_HEAD_DARC_FILE
        }
    }

    /// 从指定目录按当前搜索方案载入同名蒸馏与教诲权重（存在才覆盖；可按需跳过某头）
    fn load_weights_from_dir_opts(
        &mut self,
        dir: &Path,
        skip_distilled: bool,
        skip_advice_head: bool,
    ) -> Result<()> {
        if !skip_distilled {
            let policy = dir.join(self.distilled_file_name());
            if policy.exists() {
                self.distilled = Some(Arc::new(DistilledPolicy::load_file(&policy)?));
            }
        }
        if !skip_advice_head {
            let head = dir.join(self.advice_head_file_name());
            if head.exists() {
                self.advice_head = Some(Arc::new(AdviceHead::load_file(&head)?));
            }
        }
        Ok(())
    }

    /// 载入：默认层文件 + 显式指定的覆盖层文件（给了就必须存在）
    pub fn load(base: impl AsRef<Path>, overlay: Option<&Path>) -> Result<Self> {
        Self::load_opts(base, overlay, false, false)
    }

    /// 载入默认层与显式覆盖层，并允许跳过同目录蒸馏或教诲权重自动加载（离线重训 / 覆盖启动用）
    pub fn load_opts(
        base: impl AsRef<Path>,
        overlay: Option<&Path>,
        skip_distilled: bool,
        skip_advice_head: bool,
    ) -> Result<Self> {
        let base = base.as_ref();
        let base_text = std::fs::read_to_string(base)
            .with_context(|| format!("读取剧本配置失败: {}", base.display()))?;
        let overlay_text = match overlay {
            Some(path) => Some(
                std::fs::read_to_string(path)
                    .with_context(|| format!("读取剧本覆盖配置失败: {}", path.display()))?,
            ),
            None => None,
        };
        let mut config = Self::parse(&base_text, overlay_text.as_deref())
            .with_context(|| format!("剧本配置来源: {}", base.display()))?;
        if let Some(dir) = base.parent() {
            config.load_weights_from_dir_opts(dir, skip_distilled, skip_advice_head)?;
        }
        Ok(config)
    }

    /// 载入：默认层 + **约定覆盖层**（`<dir>/matsuri_config.toml`，存在才合并）
    ///
    /// 与引擎 `Config::load_with_overlay_file` 同语义：覆盖层缺席不报错。
    pub fn load_with_overlay_file(
        base_dir: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::load_with_overlay_file_opts(base_dir, dir, false, false)
    }

    /// 载入默认层与约定覆盖层，并允许跳过默认蒸馏或教诲权重自动解析（离线采样与重训用）
    pub fn load_with_overlay_file_opts(
        base_dir: impl AsRef<Path>,
        dir: impl AsRef<Path>,
        skip_distilled: bool,
        skip_advice_head: bool,
    ) -> Result<Self> {
        let overlay = dir.as_ref().join(MATSURI_CONFIG_FILE);
        let overlay = overlay.exists().then_some(overlay);
        let mut config = Self::load_opts(
            base_dir.as_ref().join(MATSURI_CONFIG_FILE),
            overlay.as_deref(),
            skip_distilled,
            skip_advice_head,
        )?;
        config.load_weights_from_dir_opts(dir.as_ref(), skip_distilled, skip_advice_head)?;
        Ok(config)
    }

    /// 按卡组构成解析出生效参数（找不到 → default 档）
    #[must_use]
    pub fn for_deck(&self, comp: [usize; 5]) -> Self {
        let mut config = self.clone();
        config.deck = Arc::new(self.decks.resolve_comp(comp).clone());
        config
    }

    /// 按档名解析出生效参数（`default` / 显式档 / 扫参 variant）
    pub fn for_profile(&self, name: &str) -> Result<Self> {
        let params = self
            .decks
            .resolve_name(name)
            .with_context(|| format!("未知卡组档: {name}"))?;
        let mut config = self.clone();
        config.deck = Arc::new(params.clone());
        Ok(config)
    }

    /// 载入期校验：默认档 / 各卡组档（含深合并结果）已在 `DeckTable` 解析时完成；
    /// 这里再查一遍，保证 `Default` 兜底与覆盖层路径也不会带进非法参数。
    fn validate(&self) -> Result<()> {
        self.decks.validate()?;
        self.deck.validate()?;
        self.p90
            .validate(crate::MAX_TURN)
            .map_err(|msg| anyhow::anyhow!("p90 配置非法: {msg}"))?;
        self.score
            .skill_eval
            .validate()
            .map_err(|msg| anyhow::anyhow!("score.skill_eval 配置非法: {msg}"))?;
        self.inherit_eval
            .validate()
            .map_err(|msg| anyhow::anyhow!("inherit_eval 配置非法: {msg}"))?;
        self.search
            .darc
            .validate()
            .map_err(|msg| anyhow::anyhow!("search.darc 配置非法: {msg}"))?;
        self.search
            .sau
            .validate()
            .map_err(|msg| anyhow::anyhow!("search.sau 配置非法: {msg}"))?;
        self.search
            .apex
            .validate()
            .map_err(|msg| anyhow::anyhow!("search.apex 配置非法: {msg}"))?;
        self.search
            .advice_coarse
            .validate()
            .map_err(|msg| anyhow::anyhow!("search.advice_coarse 配置非法: {msg}"))?;
        if let Some(policy) = &self.distilled {
            policy.validate()?;
        }
        if let Some(policy) = &self.rollout_distilled {
            policy.validate()?;
        }
        if let Some(head) = &self.advice_head {
            head.validate()?;
        }
        if let Some(head) = &self.rollout_advice_head {
            head.validate()?;
        }
        if let Some(rate) = self.search.pt_favor_rate {
            ensure!(
                rate.is_finite() && rate > 0.0,
                "search.pt_favor_rate 应为正数（当前 {}）",
                rate
            );
        }
        if self.search.sau.is_enabled() {
            ensure!(
                self.search.scheme == SearchSchemeKind::Race,
                "search.sau 仅支持 scheme = \"race\"（当前 {:?}）",
                self.search.scheme
            );
            ensure!(
                !self.search.darc.is_enabled(),
                "search.sau 要求关闭 D-ARC（[search.darc] enabled = false）"
            );
            if let Some(rate) = self.search.pt_favor_rate {
                ensure!(
                    rate <= 1.0,
                    "启用 search.sau 时 search.pt_favor_rate 不得大于 1.0（当前 {}）",
                    rate
                );
            }
        }
        if self.search.apex.is_enabled() {
            ensure!(
                self.search.scheme == SearchSchemeKind::Race,
                "search.apex 仅支持 scheme = \"race\"（当前 {:?}）",
                self.search.scheme
            );
            ensure!(
                !self.search.darc.is_enabled(),
                "search.apex 要求关闭 D-ARC（[search.darc] enabled = false）"
            );
            ensure!(
                !self.search.sau.is_enabled(),
                "search.apex 与 search.sau 互斥，不可同时启用"
            );
        }
        if self.search.advice_coarse.is_enabled() {
            ensure!(
                self.search.advice_full_race,
                "search.advice_coarse 要求开启 search.advice_full_race = true"
            );
        }
        let inherit = &self.pre.inherit;
        ensure!(
            inherit.cover.is_finite() && (0.0..=1.0).contains(&inherit.cover),
            "pre.inherit.cover 应在 [0, 1]（当前 {}）",
            inherit.cover
        );
        ensure!(
            inherit.extra_count.iter().all(|v| *v >= 0),
            "pre.inherit.extra_count 不得为负"
        );
        ensure!(
            self.pre.hint_efficiency.is_finite()
                && self.pre.hint_efficiency > 0.0
                && self.pre.hint_efficiency <= 1.0,
            "pre.hint_efficiency 应在 (0, 1]（当前 {}）",
            self.pre.hint_efficiency
        );
        Ok(())
    }
}

impl Default for MatsuriConfig {
    /// 与仓内默认层同值（未注入配置的宿主 / 测试兜底）；默认档 = 内置 `DeckParams`
    ///
    /// `[p90]` 默认档位取均衡（`Balanced`）：引擎 `P90Config::default()` 的 `Conservative` 只是
    /// 引擎通用兜底，本剧本默认层与内置兜底都显式用均衡。
    fn default() -> Self {
        Self {
            pre: PreConfig::default(),
            search: SearchScopeConfig::default(),
            p90: P90Config {
                mode: crate::luck::P90Mode::Balanced,
                ..P90Config::default()
            },
            score: ScoreConfig::default(),
            inherit_eval: InheritEvalConfig::default(),
            distilled: None,
            rollout_distilled: None,
            advice_head: None,
            rollout_advice_head: None,
            decks: Arc::new(DeckTable::default()),
            deck: Arc::new(DeckParams::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 仓内默认层文本
    fn repo_text() -> String {
        std::fs::read_to_string(crate::testing::data_dir().join(MATSURI_CONFIG_FILE))
            .expect("仓内剧本配置默认层应存在")
    }

    /// 测试临时根：放测试二进制旁边（target 内可写），沙箱下系统临时目录不可写
    fn temp_base() -> std::path::PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
            .map_or_else(std::env::temp_dir, |path| path.join("tmp-tests"))
    }

    /// 覆盖层按字段级合并：只写的键生效，未写字段与卡组档保持默认层
    #[test]
    fn overlay_merges_pre_and_search_fields() {
        let overlay = "[pre]\nqie = \"xiaoqie\"\npositive_thinking = 2\n\
                       [search]\nsearch_n = 1024\nthreads = 8\n\
                       train = false\nadvice = false\nevent = false\n";
        let cfg = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(cfg.pre.qie, Qie::Xiaoqie);
        assert_eq!(cfg.pre.positive_thinking, 2);
        assert!(cfg.pre.hint_efficiency > 0.0, "未写的 pre 字段应继承默认层");
        assert_eq!(cfg.pre.inherit.extra_count, [0, 0, 90, 90, 0, 10, 70]);
        assert_eq!(cfg.search.search_n, 1024);
        assert_eq!(cfg.search.threads, 8, "覆盖层可指定搜索线程数");
        assert!(!cfg.search.train);
        assert!(
            cfg.search.advice_full_race,
            "未写的 [search] 字段应继承默认层"
        );
        assert_eq!(cfg.search.pt_favor_rate, None);
        assert_eq!(*cfg.deck, DeckParams::default(), "卡组档不受覆盖层影响");
    }

    /// 覆盖层只写部分嵌套字段时继承默认层的其余字段（包括 `[search.apex]` / `[p90]`）
    #[test]
    fn overlay_deep_merges_nested_tables() {
        let base = repo_text()
            .replace("threads = 0", "threads = 7")
            .replace("temperature = 2500.0", "temperature = 1234.0")
            .replace("search_n = 8192", "search_n = 8192\npt_favor_rate = 3.0");
        let overlay = "[search]\nsearch_n = 256\nthreads = 8\n[p90]\nmode = \"aggressive\"\n";
        let cfg = MatsuriConfig::parse(&base, Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(cfg.search.search_n, 256);
        assert_eq!(cfg.search.threads, 8);
        assert_eq!(
            cfg.search.pt_favor_rate,
            Some(3.0),
            "未写的键继承默认层而非回落内置默认"
        );
        assert_eq!(
            cfg.search.apex.temperature, 1234.0,
            "未写的嵌套字段继承默认层"
        );
        assert!(cfg.search.apex.is_enabled());
        assert_eq!(cfg.p90.mode, crate::luck::P90Mode::Aggressive);
        assert!(cfg.p90.enabled, "只写 mode 时 enabled 应继承默认层");
        assert_eq!(cfg.p90.guard_turn, 12);
        assert_eq!(cfg.p90.confirm_turns, 2);

        let default_cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        assert_eq!(
            default_cfg.p90.mode,
            crate::luck::P90Mode::Balanced,
            "仓内默认层与内置兜底都应为均衡档"
        );
        assert_eq!(default_cfg.p90, MatsuriConfig::default().p90);
    }

    #[test]
    fn search_scope_overlay_and_unknown_key() {
        let overlay = "[search]\n\
                       search_n = 1024\n\
                       train = false\n\
                       advice = false\n\
                       event = false\n";
        let cfg = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(cfg.search.search_n, 1024);
        assert_eq!(
            cfg.search.threads, 0,
            "未写 threads 时继承默认层的 0（自动）"
        );
        assert!(!cfg.search.train);

        let bad_key = repo_text().replace("[search]", "[search]\nunknown = 1");
        assert!(MatsuriConfig::parse(&bad_key, None).is_err());
        assert!(
            MatsuriConfig::parse(&repo_text(), Some("[search]\nunknown = 1\n")).is_err(),
            "覆盖层未知键必须报错"
        );
        assert!(
            MatsuriConfig::parse(&repo_text(), Some("[decks.default]\nnote = \"x\"\n")).is_err(),
            "覆盖层不得覆盖卡组档"
        );
        assert!(
            MatsuriConfig::parse(&repo_text(), Some("[unknown]\nx = 1\n")).is_err(),
            "覆盖层未知顶层段必须报错"
        );
    }

    /// 搜索内核 PT 偏好：缺省 None（= 1.0 官方评分口径）、覆盖层可单点设置、非正数拒绝
    #[test]
    fn search_pt_favor_rate_override() {
        let cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        assert!(
            cfg.search.pt_favor_rate.is_none(),
            "默认层不写覆盖 = 跟手写档同值"
        );

        let overlay = "[search]\nsearch_n = 128\npt_favor_rate = 5.0\n";
        let cfg = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(cfg.search.pt_favor_rate, Some(5.0));

        let bad = repo_text().replace("[search]", "[search]\npt_favor_rate = 0.0");
        assert!(
            MatsuriConfig::parse(&bad, None).is_err(),
            "非正 search.pt_favor_rate 应报错"
        );
    }

    /// 覆盖层切回 D-ARC 时自动切换到同目录 `distilled_darc.toml` / `advice_head_darc.toml`
    #[test]
    fn darc_overlay_loads_darc_weights() {
        let data_dir = crate::testing::data_dir();
        let tmp = temp_base().join(format!("matsuri_darc_weights_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("建临时覆盖目录");
        std::fs::write(
            tmp.join(MATSURI_CONFIG_FILE),
            "[search.apex]\nenabled = false\n[search.darc]\nenabled = true\n",
        )
        .expect("写 D-ARC 覆盖配置");

        let cfg = MatsuriConfig::load_with_overlay_file(&data_dir, &tmp)
            .expect("D-ARC 覆盖层 + D-ARC 权重应可载入");
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(!cfg.search.apex.is_enabled());
        assert!(cfg.search.darc.is_enabled());
        assert_eq!(cfg.distilled_file_name(), DISTILLED_DARC_FILE);
        assert_eq!(cfg.advice_head_file_name(), ADVICE_HEAD_DARC_FILE);
        assert!(cfg.rollout_distilled.is_none());
        assert!(cfg.rollout_advice_head.is_none());

        let expected_apex_policy = DistilledPolicy::load_file(&data_dir.join(DISTILLED_APEX_FILE))
            .expect("加载 distilled_apex.toml");
        let expected_apex_head = AdviceHead::load_file(&data_dir.join(ADVICE_HEAD_APEX_FILE))
            .expect("加载 advice_head_apex.toml");
        let expected_darc_policy = DistilledPolicy::load_file(&data_dir.join(DISTILLED_DARC_FILE))
            .expect("加载 distilled_darc.toml");
        let expected_darc_head = AdviceHead::load_file(&data_dir.join(ADVICE_HEAD_DARC_FILE))
            .expect("加载 advice_head_darc.toml");

        assert_eq!(
            cfg.distilled.as_deref().expect("D-ARC 蒸馏权重应被读取"),
            &expected_darc_policy
        );
        assert_eq!(
            cfg.advice_head
                .as_deref()
                .expect("D-ARC 教诲头权重应被读取"),
            &expected_darc_head
        );
        assert_ne!(expected_apex_policy, expected_darc_policy);
        assert_ne!(expected_apex_head, expected_darc_head);
    }

    #[test]
    fn search_scheme_default_overlay_and_rejection() {
        let cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        assert_eq!(cfg.search.scheme, SearchSchemeKind::Race);
        assert_eq!(cfg.search.search_n, 8192);

        let overlay_sh =
            "[search]\nscheme = \"sh\"\nsearch_n = 4096\n[search.apex]\nenabled = false\n";
        let merged =
            MatsuriConfig::parse(&repo_text(), Some(overlay_sh)).expect("sh 覆盖层应可合并");
        assert_eq!(merged.search.scheme, SearchSchemeKind::Sh);
        assert_eq!(merged.search.search_n, 4096);

        let overlay_ucb =
            "[search]\nscheme = \"ucb\"\nsearch_n = 2048\n[search.apex]\nenabled = false\n";
        let merged_ucb =
            MatsuriConfig::parse(&repo_text(), Some(overlay_ucb)).expect("ucb 覆盖层应可合并");
        assert_eq!(merged_ucb.search.scheme, SearchSchemeKind::Ucb);
        assert_eq!(merged_ucb.search.search_n, 2048);

        let overlay_omitted = "[search]\nsearch_n = 1024\n";
        let omitted = MatsuriConfig::parse(&repo_text(), Some(overlay_omitted))
            .expect("省略 scheme 应回落默认");
        assert_eq!(omitted.search.scheme, SearchSchemeKind::Race);

        let bad_scheme = "[search]\nscheme = \"racing\"\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad_scheme)).is_err(),
            "未知 scheme 必须被拒绝"
        );
    }
}
