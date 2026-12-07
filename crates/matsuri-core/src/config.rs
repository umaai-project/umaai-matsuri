//! 剧本全局配置段（`matsuri_config.toml`）：schema、载入与覆盖层合并
//!
//! 复用引擎「默认层 + 覆盖层」的泛型解析（`OverlayConfig` / `parse_with_overlay`）：
//! 默认层字段齐全、未知键严格报错；覆盖层同构、字段全 `Option`，段缺失整段沿用。
//! 根目录由宿主注入，本模块不写死路径。
//!
//! 文件只保留**全局运行设置**：`[pre]`（局外切 / 心情盾）与 `[search]`（搜索预算 / 作用面）。
//! 按卡组的融合 / 教诲落位 / 训练员旋钮在 [`crate::deck_config`] 的 `[decks.*]` 段；
//! `MatsuriConfig.deck` 是本次跑局解析后的生效参数（`#[serde(skip)]`，文件里不出现）。

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use umaai::config::{OverlayConfig, parse_with_overlay};

use crate::darc::DarcConfig;
use crate::deck_config::{DeckParams, DeckTable};
use crate::luck::P90Config;

/// 剧本配置文件名（放在宿主注入的剧本配置根下）
pub const MATSURI_CONFIG_FILE: &str = "matsuri_config.toml";

/// 搜索蒸馏权重文件名（与剧本配置同目录；存在才加载）
pub const DISTILLED_FILE: &str = "distilled.toml";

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
    /// 搜索蒸馏权重（独立 `distilled.toml`；`None` = 纯手写打分）
    ///
    /// 不写进 `matsuri_config.toml`：加载时由 `Self::load` 从同目录读取。
    #[serde(skip)]
    pub distilled: Option<DistilledPolicy>,
    /// 按卡组的参数表（`[decks.*]`；载入时解析完成）
    ///
    /// `Arc`：`MatsuriGame` 每次 rollout 克隆只拷指针，不深拷贝整张表。
    #[serde(default)]
    pub decks: Arc<DeckTable>,
    /// 本次跑局的生效参数（`for_deck` / `for_profile` 填充；文件里不出现）
    #[serde(skip)]
    pub deck: Arc<DeckParams>,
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
    /// 事件选项是否走搜索（应用当前选项后从同 stage 的下一事件继续）
    pub event: bool,
    /// 搜索内核的 PT 偏好覆盖（None = 与手写档同口径）
    ///
    /// 只作用于搜索排序与搜索侧期望分换算；手写训练员（剪枝 / fallback / rollout 教师）
    /// 仍读 [decks.<档>].trainer.pt_favor_rate。用于「评分档手写 + 刷 PT 档搜索」并行取参。
    pub pt_favor_rate: Option<f64>,
    /// D-ARC 阶段 1 分布风险控制配置（默认开启；关闭时走引擎原生快路径）
    #[serde(default)]
    pub darc: DarcConfig,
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
            event: true,
            pt_favor_rate: None,
            darc: DarcConfig::default(),
        }
    }
}

/// 搜索蒸馏权重（独立 `distilled.toml`）：离线搜索终局样本拟合的线性残差
///
/// 与 `[decks.*.trainer.weights]` **不是同一层参数**：weights 是手写 base 的内部换算
/// （属性分 / PT / 羁绊 / 演目），本段是叠加在 base 之上的动作级偏置。
///
/// 支持两代格式：
/// - [`DistilledPolicy::V1`]：缺省 `version` 或 `version = 1`（`groups: [[f64; 3]; 15]`、`board: [[f64; 9]; 2]`）；
/// - [`DistilledPolicy::V2`]：`version = 2` 无量纲特征（`groups: [[f64; 4]; 15]`、`board: [[f64; 10]; 2]`）。
#[derive(Debug, Clone, PartialEq)]
pub enum DistilledPolicy {
    /// v1 有量纲残差权重（兼容 `benchmark/policies/distilled-v1.json`）
    V1 {
        /// 普通训练五轴、稽古五轴、比赛、休息、普通出行、友人出行、治病；
        /// 各行动的三项系数依次对应常数、回合 / 72 和体力 / 100。
        groups: [[f64; 3]; 15],
        /// 训练预览九项特征的常数系数及其与回合 / 72 的交互系数。
        board: [[f64; 9]; 2],
    },
    /// v2 无量纲尺度不变残差权重
    V2 {
        /// 15 动作组 × 4 维无量纲状态特征 `[1.0, turn/77, vital/max_vital, checkpoint_gap]`
        groups: [[f64; 4]; 15],
        /// 2 行 `[const, turn/77]` × 10 维无量纲训练预览特征
        board: [[f64; 10]; 2],
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDistilledPolicy {
    #[serde(default)]
    version: Option<u32>,
    groups: Vec<Vec<f64>>,
    board: Vec<Vec<f64>>,
}

fn parse_matrix<const R: usize, const C: usize>(
    raw: &[Vec<f64>],
    name: &str,
) -> std::result::Result<[[f64; C]; R], String> {
    if raw.len() != R {
        return Err(format!(
            "[distilled] {name} 行数应为 {R}，实得 {}",
            raw.len()
        ));
    }
    let mut out = [[0.0; C]; R];
    for (r, row) in raw.iter().enumerate() {
        if row.len() != C {
            return Err(format!(
                "[distilled] {name}[{r}] 列数应为 {C}，实得 {}",
                row.len()
            ));
        }
        for (c, &v) in row.iter().enumerate() {
            out[r][c] = v;
        }
    }
    Ok(out)
}

impl<'de> serde::Deserialize<'de> for DistilledPolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawDistilledPolicy::deserialize(deserializer)?;
        match raw.version.unwrap_or(1) {
            1 => Ok(Self::V1 {
                groups: parse_matrix::<15, 3>(&raw.groups, "groups")
                    .map_err(serde::de::Error::custom)?,
                board: parse_matrix::<2, 9>(&raw.board, "board")
                    .map_err(serde::de::Error::custom)?,
            }),
            2 => Ok(Self::V2 {
                groups: parse_matrix::<15, 4>(&raw.groups, "groups")
                    .map_err(serde::de::Error::custom)?,
                board: parse_matrix::<2, 10>(&raw.board, "board")
                    .map_err(serde::de::Error::custom)?,
            }),
            other => Err(serde::de::Error::custom(format!(
                "[distilled] 不支持的权重版本 version={other}（仅支持 1 或 2）"
            ))),
        }
    }
}

impl DistilledPolicy {
    /// 返回策略版本号（`1` 或 `2`）
    #[must_use]
    pub fn version(&self) -> u32 {
        match self {
            Self::V1 { .. } => 1,
            Self::V2 { .. } => 2,
        }
    }

    /// 校验：权重必须全部为有限数
    pub fn validate(&self) -> Result<()> {
        let all_finite = match self {
            Self::V1 { groups, board } => {
                groups.iter().flatten().all(|v| v.is_finite())
                    && board.iter().flatten().all(|v| v.is_finite())
            }
            Self::V2 { groups, board } => {
                groups.iter().flatten().all(|v| v.is_finite())
                    && board.iter().flatten().all(|v| v.is_finite())
            }
        };
        ensure!(all_finite, "[distilled] 权重必须全部为有限数");
        Ok(())
    }

    /// 从 TOML 或 JSON 文件读取并校验蒸馏权重（按扩展名判断；缺省尝试 JSON 后回退 TOML）
    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取蒸馏权重失败: {}", path.display()))?;
        let policy: Self = match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => toml::from_str(&text)
                .with_context(|| format!("解析 TOML 蒸馏权重失败: {}", path.display()))?,
            Some("json") => serde_json::from_str(&text)
                .with_context(|| format!("解析 JSON 蒸馏权重失败: {}", path.display()))?,
            _ => serde_json::from_str(&text)
                .or_else(|_| toml::from_str(&text))
                .with_context(|| format!("解析蒸馏权重失败: {}", path.display()))?,
        };
        policy.validate()?;
        Ok(policy)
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

/// 覆盖层：与默认层同构、字段全 `Option`（`None` = 沿用默认层）
///
/// 卡组参数（`[decks.*]`）不提供玩家覆盖；覆盖层只调全局运行设置。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatsuriConfigOverlay {
    /// 育成前状态：给了就**整段替换**
    pre: Option<PreConfig>,
    /// 搜索作用面：给了就**整段替换**
    search: Option<SearchScopeConfig>,
    /// P90 早期重开配置：给了就**整段替换**
    p90: Option<P90Config>,
}

impl OverlayConfig for MatsuriConfig {
    type Overlay = MatsuriConfigOverlay;

    fn apply_overlay(&mut self, overlay: Self::Overlay) {
        if let Some(pre) = overlay.pre {
            self.pre = pre;
        }
        if let Some(search) = overlay.search {
            self.search = search;
        }
        if let Some(p90) = overlay.p90 {
            self.p90 = p90;
        }
    }

    fn validate(&self) -> Result<()> {
        MatsuriConfig::validate(self)
    }
}

impl MatsuriConfig {
    /// 解析 TOML 文本（默认层 + 可选覆盖层；测试 / 内嵌场景复用）
    ///
    /// 解析后把 `deck` 预置为 `[decks.default]`；入口再按实际卡组 `for_deck` 覆盖。
    pub fn parse(base_toml: &str, overlay_toml: Option<&str>) -> Result<Self> {
        let mut config: Self = parse_with_overlay(base_toml, overlay_toml)?;
        config.deck = Arc::new(config.decks.default_params().clone());
        Ok(config)
    }

    /// 载入：默认层文件 + 显式指定的覆盖层文件（给了就必须存在）
    pub fn load(base: impl AsRef<Path>, overlay: Option<&Path>) -> Result<Self> {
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
            let policy = dir.join(DISTILLED_FILE);
            if policy.exists() {
                config.distilled = Some(Self::read_distilled(&policy)?);
            }
        }
        Ok(config)
    }

    /// 读取并校验独立的蒸馏权重文件
    fn read_distilled(path: &Path) -> Result<DistilledPolicy> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取蒸馏权重失败: {}", path.display()))?;
        let policy: DistilledPolicy = toml::from_str(&text)
            .with_context(|| format!("解析蒸馏权重失败: {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    /// 载入：默认层 + **约定覆盖层**（`<dir>/matsuri_config.toml`，存在才合并）
    ///
    /// 与引擎 `Config::load_with_overlay_file` 同语义：覆盖层缺席不报错。
    pub fn load_with_overlay_file(
        base_dir: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> Result<Self> {
        let overlay = dir.as_ref().join(MATSURI_CONFIG_FILE);
        let overlay = overlay.exists().then_some(overlay);
        let mut config = Self::load(
            base_dir.as_ref().join(MATSURI_CONFIG_FILE),
            overlay.as_deref(),
        )?;
        let overlay_policy = dir.as_ref().join(DISTILLED_FILE);
        if overlay_policy.exists() {
            config.distilled = Some(Self::read_distilled(&overlay_policy)?);
        }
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
            .validate()
            .map_err(|msg| anyhow::anyhow!("p90 配置非法: {msg}"))?;
        self.search
            .darc
            .validate()
            .map_err(|msg| anyhow::anyhow!("search.darc 配置非法: {msg}"))?;
        if let Some(policy) = &self.distilled {
            policy.validate()?;
        }
        if let Some(rate) = self.search.pt_favor_rate {
            ensure!(
                rate.is_finite() && rate > 0.0,
                "search.pt_favor_rate 应为正数（当前 {}）",
                rate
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
    fn default() -> Self {
        Self {
            pre: PreConfig::default(),
            search: SearchScopeConfig::default(),
            p90: P90Config::default(),
            distilled: None,
            decks: Arc::new(DeckTable::default()),
            deck: Arc::new(DeckParams::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deck_config::DEFAULT_DECK;

    /// 仓内默认层文本
    fn repo_text() -> String {
        std::fs::read_to_string(crate::testing::data_dir().join(MATSURI_CONFIG_FILE))
            .expect("仓内剧本配置默认层应存在")
    }

    #[test]
    fn parse_repo_default() {
        let cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        let default = MatsuriConfig::default();
        assert_eq!(cfg.pre, default.pre);
        assert_eq!(cfg.search, default.search);
        assert_eq!(cfg.deck, default.deck, "生效参数默认 = 内置 default 档");
        assert_eq!(
            cfg.decks.default_params(),
            &DeckParams::default(),
            "[decks.default] 必须与内置兜底一致"
        );
        for (name, comp) in [
            ("stamina_build", [1, 2, 1, 0, 1]),
            ("wisdom_build", [1, 1, 1, 0, 2]),
        ] {
            let params = cfg
                .decks
                .resolve_name(name)
                .expect("默认层应带耐 / 智独立档");
            assert_eq!(
                cfg.decks.resolve_comp(comp),
                params,
                "{name} 应按构成自动触发"
            );
            assert_eq!(cfg.decks.profile_name(comp), name, "{name} 档名按构成可查");
            assert_ne!(params, &DeckParams::default(), "{name} 不应等同 default");
        }
        assert_eq!(cfg.decks.profile_name([2, 1, 1, 0, 1]), DEFAULT_DECK);
    }

    #[test]
    fn unknown_key_rejected() {
        let bad = repo_text().replace("year2", "year_two");
        let err = MatsuriConfig::parse(&bad, None).unwrap_err();
        assert!(err.to_string().contains("解析默认配置失败"));
    }

    #[test]
    fn overlay_replaces_pre_and_search() {
        let overlay = "[pre]\nqie = \"xiaoqie\"\npositive_thinking = 2\n\
                       [search]\nsearch_n = 1024\nthreads = 8\n\
                       train = false\nadvice = false\nevent = false\n";
        let cfg = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(cfg.pre.qie, Qie::Xiaoqie);
        assert_eq!(cfg.pre.positive_thinking, 2);
        assert_eq!(cfg.search.search_n, 1024);
        assert_eq!(cfg.search.threads, 8, "覆盖层可指定搜索线程数");
        assert!(!cfg.search.train);
        assert_eq!(*cfg.deck, DeckParams::default(), "卡组档不受覆盖层影响");
    }

    /// 卡组参数不给玩家覆盖：覆盖层写 `[trainer]` / `[decks.*]` 应严格报错
    #[test]
    fn deck_overlay_rejected() {
        let bad = "[trainer]\npt_favor_rate = 1.0\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad)).is_err(),
            "覆盖层不应接受 [trainer]"
        );
        let bad = "[decks.foo]\ncomp = [2, 1, 1, 0, 1]\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad)).is_err(),
            "覆盖层不应接受 [decks.*]"
        );
    }

    #[test]
    fn search_scope_overlay_and_unknown_key() {
        let overlay = "[search]\n\
                       search_n = 1024\n\
                       train = false\n\
                       advice = false\n\
                       event = false\n";
        let cfg = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("整段覆盖应可合并");
        assert_eq!(cfg.search.search_n, 1024);
        assert_eq!(
            cfg.search.threads, 0,
            "[search] 整段覆盖时未写 threads 回落为自动"
        );
        assert!(!cfg.search.train);

        let bad_key = repo_text().replace("[search]", "[search]\nunknown = 1");
        assert!(MatsuriConfig::parse(&bad_key, None).is_err());
    }

    /// 搜索内核 PT 偏好：缺省 None（= 手写档同口径）、覆盖层可单点设置、非正数拒绝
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

    /// 蒸馏权重：只认同目录 distilled.toml，配置文本不出现该段
    #[test]
    fn distilled_policy_loads_from_sibling_file() {
        let cfg = MatsuriConfig::load_with_overlay_file(crate::testing::data_dir(), ".")
            .expect("默认层 + 蒸馏文件应可载入");
        let policy = cfg
            .distilled
            .as_ref()
            .expect("data/distilled.toml 应被读取");
        match policy {
            DistilledPolicy::V1 { groups, board } => {
                assert_eq!(groups.len(), 15);
                assert_eq!(board.len(), 2);
                assert_eq!(groups[0][0], 5.180464184710154);
                assert_eq!(board[1][8], 51.23739191561617);
            }
            DistilledPolicy::V2 { groups, board } => {
                assert_eq!(groups.len(), 15);
                assert_eq!(board.len(), 2);
            }
        }

        // 权重不再写进 matsuri_config.toml：覆盖层写 [distilled] 应严格报错
        let bad = "[distilled]\ngroups = []\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad)).is_err(),
            "蒸馏权重只认独立文件，配置段应被拒绝"
        );
    }

    #[test]
    fn distilled_policy_v2_toml_roundtrip_and_nan_rejection() {
        let groups_rows = (0..15)
            .map(|i| format!("  [{}.0, 0.5, -0.25, 1.0],", i))
            .collect::<Vec<_>>()
            .join("\n");
        let board_rows = "  [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0],\n  [-1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0],\n";
        let toml_text =
            format!("version = 2\ngroups = [\n{groups_rows}\n]\nboard = [\n{board_rows}]\n");
        let policy: DistilledPolicy = toml::from_str(&toml_text).expect("合法 v2 TOML 应解析成功");
        assert_eq!(policy.version(), 2);
        policy.validate().expect("有限权重应校验通过");
        match policy {
            DistilledPolicy::V2 { groups, board } => {
                assert_eq!(groups[14][0], 14.0);
                assert_eq!(board[0][9], 10.0);
            }
            DistilledPolicy::V1 { .. } => panic!("应解析为 V2"),
        }

        // NaN / Inf 必须被 validate 拒绝
        let nan_toml = toml_text.replace("10.0", "nan");
        let parsed_nan: DistilledPolicy = toml::from_str(&nan_toml).expect("TOML 允许 nan 字面量");
        assert!(parsed_nan.validate().is_err(), "NaN 权重必须被拒绝");

        let inf_toml = toml_text.replace("10.0", "inf");
        let parsed_inf: DistilledPolicy = toml::from_str(&inf_toml).expect("TOML 允许 inf 字面量");
        assert!(parsed_inf.validate().is_err(), "Inf 权重必须被拒绝");

        // 维度不匹配应报错
        let bad_cols = toml_text.replace("10.0]", "]");
        assert!(toml::from_str::<DistilledPolicy>(&bad_cols).is_err());
    }

    #[test]
    fn for_deck_falls_back_to_default() {
        let cfg = MatsuriConfig::default();
        let resolved = cfg.for_deck([2, 1, 1, 0, 1]);
        assert_eq!(*resolved.deck, DeckParams::default());
        let unknown = cfg.for_deck([1, 2, 1, 0, 1]);
        assert_eq!(*unknown.deck, DeckParams::default());
        assert_eq!(cfg.decks.profile_name([1, 2, 1, 0, 1]), DEFAULT_DECK);
    }

    #[test]
    fn for_profile_selects_default_and_rejects_unknown() {
        let cfg = MatsuriConfig::default();
        let resolved = cfg.for_profile("default").expect("default 档应存在");
        assert_eq!(*resolved.deck, DeckParams::default());
        assert!(cfg.for_profile("missing").is_err(), "未知档应报错");
    }

    #[test]
    fn search_darc_default_overlay_and_validation() {
        let cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        assert!(cfg.search.darc.enabled, "生产默认开启 D-ARC");
        assert_eq!(cfg.search.darc, DarcConfig::default());

        let overlay = "[search]\nsearch_n = 2048\n[search.darc]\nenabled = true\nalpha = 0.20\nlambda_max = 0.40\n";
        let merged = MatsuriConfig::parse(&repo_text(), Some(overlay)).expect("覆盖层应可合并");
        assert_eq!(merged.search.search_n, 2048);
        assert!(merged.search.darc.enabled);
        assert_eq!(merged.search.darc.alpha, 0.20);
        assert_eq!(merged.search.darc.lambda_max, 0.40);
        assert_eq!(merged.search.darc.mu, DarcConfig::default().mu);

        let bad_alpha = "[search.darc]\nalpha = 0.0\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad_alpha)).is_err(),
            "非法 alpha 必须被拒绝"
        );
        let bad_k = "[search.darc]\nk = -1.0\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(bad_k)).is_err(),
            "非正 k 必须被拒绝"
        );
        let unknown_key = "[search.darc]\nfoo = 1\n";
        assert!(
            MatsuriConfig::parse(&repo_text(), Some(unknown_key)).is_err(),
            "未知键必须被拒绝"
        );
    }

    #[test]
    fn search_scheme_default_overlay_and_rejection() {
        let cfg = MatsuriConfig::parse(&repo_text(), None).expect("默认层应可解析");
        assert_eq!(cfg.search.scheme, SearchSchemeKind::Race);
        assert_eq!(cfg.search.search_n, 8192);

        let overlay_sh = "[search]\nscheme = \"sh\"\nsearch_n = 4096\n";
        let merged =
            MatsuriConfig::parse(&repo_text(), Some(overlay_sh)).expect("sh 覆盖层应可合并");
        assert_eq!(merged.search.scheme, SearchSchemeKind::Sh);
        assert_eq!(merged.search.search_n, 4096);

        let overlay_ucb = "[search]\nscheme = \"ucb\"\nsearch_n = 2048\n";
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
