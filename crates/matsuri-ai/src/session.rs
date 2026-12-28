//! 在线会话装配 + 一帧一决策的主循环
//!
//! **不走 `umaai::Session` 编排**：`Session::step_turn` 的 `build` 只拿得到 `BaseGame`，
//! 路由是 `source == "event" ? 事件 : 训练` 的二分，覆盖不了骏大祭的 `special` 中间态、
//! 同回合重复帧与「等级本帧无值」。这里只复用引擎的 pub 零件：
//! `parse_base_status → to_base_game → set_rule_master → 决策`。
//!
//! 跨帧状态只有三样（都必须逐帧传回）：
//!
//! 1. `prev_levels`：上一帧的有效训练等级（`G12` 基准）；
//! 2. `seen`：已处理帧的内容摘要（`G7` 幂等，同内容只决策一次）；
//! 3. `luck_tracker` / `pending_decision`：零漂移 TD 残差运气与 P90 早期重开状态机（同 `(turn, surface)` 幂等复用）。
//!
//! 三者都按**局号**（`single_mode_chara_id`）隔离：换局自动清空。
//!
//! 卡组档按**帧内 `cardId` 的构成**选（与离线跑局同口径）：构成变化（换局 / 重开）时
//! 重新选档并重建训练员；还原、融合与训练员共用同一份生效配置。
//!
//! **同回合允许多次决策**：真机上玩家可能反复进出同一状态（选完又取消、重进训练屏），
//! 每来一张新帧就重新决策并重新输出，不做「本回合已给过」去重。

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use matsuri_core::game::advice::advice_display_name;
use matsuri_core::game::restore::RestoreInput;
use matsuri_core::luck::{DecisionInput, DecisionSurface, LuckP90Snapshot, LuckTracker};
use matsuri_core::{
    Action, DEFAULT_DECK, ExternalLuck, MatsuriConfig, MatsuriData, MatsuriGame,
    MatsuriSearchTrainer, MatsuriTrainer, RolloutHealth, SearchSummary, Stage, deck_comp,
};
use rand::SeedableRng;
use rand::rngs::StdRng;
use umaai::{BaseParams, FrameOutcome};
use umaai_core::race_grades::{enabled_combinations, merge_by_aptitude};
use umaai_core::{Array5, Array6, Data};
use umasim::game::{Game, SupportCard, Trainer};
use umasim::search::SearchConfig;

use crate::actual_action::PendingDecision;
use crate::final_score::parse_final_score;
use crate::frame::ParsedFrame;
use crate::inherit::InheritTracker;
use crate::online::{self, Route};
use crate::output::{FinalTurnOutput, OnlineTurnOutput, TurnKind, projected_summary};

/// 剧本友人（吾妻）首次点击事件 id（`BaseParams.friend_first_event`；0 = 未知则跳过判定）
pub const FRIEND_FIRST_EVENT: i32 = 809052001;

/// 搜索摘要投到显示分口径：E 与档次都按投影值（终端 / JSON 共用同一份）
fn display_summary(summary: Option<SearchSummary>, turn: i32, bonus: i32) -> Option<SearchSummary> {
    summary.map(|s| projected_summary(&s, turn, bonus))
}

/// 从帧内 `lastAction` 还原同回合最近一次训练位（0–4）
///
/// 仅当动作发生在本回合、接口为 `exec_command`、`commandType == 1`（训练 / 演目排练）
/// 且 `commandId` 映射到有效训练位时返回 `Some(train)`；其余情况（旧插件缺字段、
/// 跨回合残留、休息 / 出行 / 治病 / 比赛 / 事件）一律返回 `None`。
fn last_train_from_frame(frame: &ParsedFrame) -> Option<usize> {
    let last = frame.last_action.as_ref()?;
    if last.turn != Some(frame.status.turn)
        || last.endpoint.as_deref() != Some("exec_command")
        || last.command_type != Some(1)
    {
        return None;
    }
    let command_id = last.command_id?;
    online::command_to_train(command_id).map(|(train, _)| train)
}

/// 比赛表变化提示：启用组合 + 变化回合（最多列 10 个）
fn race_table_note(
    previous: &[i32],
    current: &[i32],
    ground: [i32; 2],
    distance: [i32; 4],
    min_aptitude: i32,
) -> String {
    let enabled = enabled_combinations(ground, distance, min_aptitude);
    let changed: Vec<String> = previous
        .iter()
        .zip(current)
        .enumerate()
        .filter(|(_, (before, after))| before != after)
        .map(|(turn, (before, after))| format!("T{} {before}→{after}", turn + 1))
        .collect();
    let head = changed
        .iter()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    let more = if changed.len() > 10 {
        format!("（共 {} 处）", changed.len())
    } else {
        String::new()
    };
    let enabled = if enabled.is_empty() {
        "无".to_string()
    } else {
        enabled.join("|")
    };
    format!("【比赛表】启用 {enabled}；变化 {head}{more}")
}

/// 训练员档位
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainerKind {
    /// 手写档（快、可解释；JSON 里没有搜索分）
    Hand,
    /// 搜索档（MCTS 预算由剧本配置 `[search].search_n` 决定）
    Search,
}

impl TrainerKind {
    /// 解析命令行取值
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "matsuri" | "hand" => Ok(Self::Hand),
            "search" => Ok(Self::Search),
            other => Err(anyhow!(
                "未知训练员: {other}（在线档可选 matsuri（手写） / search（搜索））"
            )),
        }
    }

    /// 是否带搜索分
    #[must_use]
    pub fn is_search(self) -> bool {
        matches!(self, Self::Search)
    }
}

/// 训练员适配（两个实现都满足 `Trainer<MatsuriGame>`）
enum TrainerChoice {
    /// 手写档（盒子：`MatsuriTrainer` 带一整份配置，直接内联会让枚举差两个数量级）
    Hand(Box<MatsuriTrainer>),
    Search(Box<MatsuriSearchTrainer>),
}

impl TrainerChoice {
    /// 按档位与生效配置装配（搜索档另需引擎搜索内核参数）
    fn build(kind: TrainerKind, config: &MatsuriConfig, search: &SearchConfig) -> Result<Self> {
        Ok(match kind {
            TrainerKind::Hand => Self::Hand(Box::new(MatsuriTrainer::new(config.clone()))),
            TrainerKind::Search => Self::Search(Box::new(
                MatsuriSearchTrainer::new(config.clone(), search.clone())?
                    .with_unbiased_eval_n(256),
            )),
        })
    }

    fn as_dyn(&self) -> &dyn Trainer<MatsuriGame> {
        match self {
            Self::Hand(trainer) => trainer.as_ref(),
            Self::Search(trainer) => trainer.as_ref(),
        }
    }
}

/// 生效卡组档：帧内卡组构成 → `[decks.*]` 档名
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckProfile {
    /// 构成（速 / 耐 / 力 / 根 / 智卡数）；算不出为 `None`（按 default，还原层随后按编成门禁拒绝）
    pub comp: Option<[usize; 5]>,
    /// 档名
    pub name: String,
}

/// 在线会话：装配一次、逐帧喂入
pub struct OnlineSession {
    /// 剧本资产
    data: Arc<MatsuriData>,
    /// 生效剧本配置（含全部 `[decks.*]`；`deck` 为按帧内卡组选定的档）
    config: MatsuriConfig,
    /// 生效卡组档（首帧前为 `None`）
    profile: Option<DeckProfile>,
    /// 训练员档位（换档重建用）
    kind: TrainerKind,
    /// 引擎搜索内核参数（换档重建搜索训练员用）
    search: SearchConfig,
    /// 宿主注入的继承额外属性
    extra_count: Array6,
    /// 比赛等级表（`BaseParams` 借用）
    race_grades: Vec<i32>,
    /// 适性合并用的「场地 × 距离」表（`ai_config [presets.race_grades]` 原样）
    race_tables: BTreeMap<String, Vec<i32>>,
    /// 上一次按适性合并出的等级表（只在变化时提示）
    last_race_grades: Option<Vec<i32>>,
    /// 剧本友人角色 id（0 = 编成里没有友人卡）
    friend_chara_id: u32,
    /// 规则主种子（每帧重建局面都要重注入）
    master: u64,
    /// 训练员
    trainer: TrainerChoice,
    /// 当前局号
    epoch: Option<u64>,
    /// 已处理帧摘要
    seen: HashSet<u64>,
    /// 上一帧有效训练等级（`G12` 基准）
    prev_levels: Option<Array5>,
    /// 是否输出训练验算表
    verify: bool,
    /// 显示分投影每回合加成（来自 `ai_config.toml` `[record].luck_turn_bonus`）
    display_bonus: i32,
    /// 零漂移运气与 P90 早期重开状态机
    luck_tracker: LuckTracker,
    /// 上一次 `Train`/`Advice` 搜索挂起的决策点（下一帧用于回推玩家实际动作）
    pending_decision: Option<PendingDecision>,
    /// 最近一次零漂移运气快照（同 `(turn, surface)` 重复决策时幂等复用）
    last_luck_p90: Option<LuckP90Snapshot>,
    /// 最近一次推进零漂移状态机的 `(turn, surface)`
    last_luck_p90_key: Option<(i32, DecisionSurface)>,
    /// 最近一次推进零漂移状态机的回合（用于 `turn < last_turn` 读档回退保护）
    last_luck_p90_turn: Option<i32>,
    /// 累计 CRN 配对 $\Delta\text{CE}_T$ 操作分（均值 + 右尾上限溢价，用于呈现与记录）
    ce_skill_total: f64,
    /// 最近一次已结算动作的配对 $\Delta\text{CE}_T$ 操作分增量
    last_ce_skill_delta: Option<f64>,
    /// 在线继承事件（T30 / T54）前序末帧快照与同回合幂等评估缓存
    inherit_tracker: InheritTracker,
}

impl OnlineSession {
    /// 装配会话
    ///
    /// `cfg` 提供继承额外属性 / 比赛等级表 / 搜索内核参数；`matsuri_cfg` 提供剧本侧
    /// 配置（含 `[search].search_n` 与全部卡组档，按帧内卡组选档）。两者都由宿主提前载入，
    /// 本层不读文件。训练员先按传入配置装配（启动即校验），首帧再按卡组选档重建。
    pub fn new(
        cfg: &umaai::Config,
        data: Arc<MatsuriData>,
        matsuri_cfg: MatsuriConfig,
        trainer: TrainerKind,
        verify: bool,
    ) -> Result<Self> {
        // 规则主种子：与离线 `Runner` 同源（`cfg.sim.seed`），保证同种子同决策
        let master = cfg.sim.seed;
        let friend_chara_id = cfg
            .sim
            .cards
            .iter()
            .filter_map(|id| SupportCard::new(*id).ok())
            .find(|card| card.card_type >= 5)
            .map_or(0, |card| card.data.chara_id);
        let kind = trainer;
        let trainer = TrainerChoice::build(kind, &matsuri_cfg, &cfg.search)?;
        let luck_tracker = LuckTracker::new(matsuri_cfg.p90.clone(), matsuri_core::MAX_TURN)
            .map_err(|msg| anyhow!("初始化 LuckTracker 失败: {msg}"))?;
        Ok(Self {
            data,
            config: matsuri_cfg,
            profile: None,
            kind,
            search: cfg.search.clone(),
            extra_count: cfg.inherit().extra_count,
            race_grades: cfg.race_grades()?.to_vec(),
            race_tables: cfg.presets.race_grades.clone(),
            last_race_grades: None,
            friend_chara_id,
            master,
            trainer,
            epoch: None,
            seen: HashSet::new(),
            prev_levels: None,
            verify,
            display_bonus: cfg.record.luck_turn_bonus,
            luck_tracker,
            pending_decision: None,
            last_luck_p90: None,
            last_luck_p90_key: None,
            last_luck_p90_turn: None,
            ce_skill_total: 0.0,
            last_ce_skill_delta: None,
            inherit_tracker: InheritTracker::default(),
        })
    }

    /// 当前局号
    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }

    /// 生效卡组档（首帧前为 `None`）
    #[must_use]
    pub fn deck_profile(&self) -> Option<&DeckProfile> {
        self.profile.as_ref()
    }

    /// 处理一帧（**一帧一决策**；不推进局面，不改真机）
    pub fn handle_frame(&mut self, contents: &str) -> Result<OnlineTurnOutput> {
        self.handle_frame_with(contents, |_, _| Ok(()))
    }

    /// 处理一帧，并在搜索前回调还原后的局面与训练候选
    ///
    /// 终端用它在搜索开始前打印面板；回调只读，不改局面。
    pub fn handle_frame_with<F>(
        &mut self,
        contents: &str,
        mut before_search: F,
    ) -> Result<OnlineTurnOutput>
    where
        F: FnMut(&MatsuriGame, &[Action]) -> Result<()>,
    {
        let frame = ParsedFrame::parse(contents)?;
        self.sync_epoch(frame.epoch_key());
        self.sync_deck(&frame.status.card_id)?;
        // 帧内事件选项文本（呈现用；无 `story` 时为空 → 前端退化成「选项N」）
        let story_options: Vec<String> = frame
            .status
            .story
            .as_ref()
            .map(|story| {
                story
                    .choices
                    .iter()
                    .map(|group| {
                        group
                            .first()
                            .map(|choice| choice.option.trim().to_string())
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 帧 → 局面（还原失败即拒绝计算：编成 / 人头 / 分布不合规时抛错，绝不带病出决策）
        let (game, mut notes) = self.restore(&frame)?;
        // 事件帧查不到本地事件数据时路由直接跳过，黄色跳过行已给出原因；
        // 不再追加「storyId 未收录」提示（对账信息在 JSON 的 story_id / reason 里）
        // 本地事件与帧 `story` 的选项数不一致：数值按本地，可能是表过时（提示一下便于补数据）
        if let (Some(story), Some(event)) =
            (frame.status.story.as_ref(), online::pending_event(&game))
            && story.choices.len() != event.choices.len()
        {
            notes.push(format!(
                "事件帧 storyId={} 选项数不一致：帧 {} 组 / 本仓 {} 组（按本仓）",
                event.id,
                story.choices.len(),
                event.choices.len()
            ));
        }
        let view = game.view();
        let turn = game.turn();
        let scenario = "matsuri".to_string();

        // `G7` 幂等：同内容帧只处理一次（真机同回合会重复写同内容）
        if !self.seen.insert(frame.digest) {
            return Ok(OnlineTurnOutput {
                turn,
                epoch: frame.epoch_key(),
                scenario,
                frame_digest: frame.digest,
                story_id: frame.story_id,
                story_options: story_options.clone(),
                kind: TurnKind::Skipped,
                record: None,
                skip_reason: Some("重复帧（内容与已处理帧一致）".to_string()),
                notes: notes.clone(),
                view,
                search_backed: false,
                verify: None,
                game,
                actions: Vec::new(),
                candidate_scores: Vec::new(),
                summary: None,
                luck_p90: None,
                inherit_eval: None,
            });
        }

        // 记录 T29 / T53 末帧快照（含事件/AfterTrain 帧，不受路由分叉遗漏）
        let is_post_action = game.stage == Stage::AfterTrain
            || (frame.source() == "event" && frame.is_after_training());
        self.inherit_tracker.observe_frame(&frame, is_post_action);
        // 同步捕捉同回合 `exec_command` 指令，避免后续事件帧覆盖 `lastAction`
        if let Some(pending) = self.pending_decision.as_mut() {
            pending.observe_last_action(&frame);
        }

        // 过期快照（预览非零但分布全空）不验算：还原态人数恒 0，只会产出假偏差；
        // 预览全零的帧照常验算（`verify_training` 会跳过全零行，产出空表）
        let verify = if self.verify && !online::stale_snapshot(&game, &frame) {
            Some(online::verify_training(&game, &frame.training)?)
        } else {
            None
        };

        let output = match online::route(&game, &frame) {
            Route::Skip(reason) => OnlineTurnOutput {
                turn,
                epoch: frame.epoch_key(),
                scenario,
                frame_digest: frame.digest,
                story_id: frame.story_id,
                story_options: story_options.clone(),
                kind: TurnKind::Skipped,
                record: None,
                skip_reason: Some(reason.to_string()),
                notes: notes.clone(),
                view,
                search_backed: false,
                verify,
                game,
                actions: Vec::new(),
                candidate_scores: Vec::new(),
                summary: None,
                luck_p90: None,
                inherit_eval: None,
            },
            Route::Event => {
                let event = online::pending_event(&game)
                    .ok_or_else(|| anyhow!("路由判定为事件帧，但取不到待选事件"))?;
                // 搜索局面按真实阶段还原：回合初事件 Begin、训练后 AfterTrain、
                // 已结算 End；并把当前事件放进队列，激活事件搜索（决策点帧本队为空）。
                let mut search_game = game.clone();
                search_game.stage = online::event_stage(&game, &frame);
                search_game.set_pending_events(vec![event.clone()]);
                let mut rng =
                    StdRng::seed_from_u64(online::decision_seed(self.master, &game, Route::Event)?);
                let choice = self.trainer.as_dyn().select_event_choice(
                    &search_game,
                    event,
                    &event.choices,
                    &mut rng,
                )?;
                // 搜索档：把本次搜索的选项均分带进记录；手写档保持 `None`（无搜索分）
                let summary = match &self.trainer {
                    TrainerChoice::Search(trainer) => trainer.last_search(),
                    TrainerChoice::Hand(_) => None,
                };
                let summary = display_summary(summary, turn, self.display_bonus);
                let scores: Option<Vec<(usize, f64, u32)>> = summary.as_ref().map(|summary| {
                    summary
                        .candidates
                        .iter()
                        .map(|candidate| {
                            (
                                candidate.index,
                                summary.display_score(candidate),
                                candidate.n,
                            )
                        })
                        .collect()
                });
                let search_backed = scores.is_some();
                let record = online::event_record(event, choice, scores.as_deref());
                OnlineTurnOutput {
                    turn,
                    epoch: frame.epoch_key(),
                    scenario,
                    frame_digest: frame.digest,
                    story_id: frame.story_id,
                    story_options: story_options.clone(),
                    kind: TurnKind::Decision,
                    record: Some(record),
                    skip_reason: None,
                    notes: notes.clone(),
                    view,
                    search_backed,
                    verify,
                    game,
                    actions: Vec::new(),
                    candidate_scores: Vec::new(),
                    summary,
                    luck_p90: None,
                    inherit_eval: None,
                }
            }
            Route::Advice(window) => {
                let mut game = game;
                if !game.advice_acquired() || game.advice_slots() == [0; 5] {
                    if window != 0 {
                        return Ok(OnlineTurnOutput {
                            turn,
                            epoch: frame.epoch_key(),
                            scenario,
                            frame_digest: frame.digest,
                            story_id: frame.story_id,
                            story_options: story_options.clone(),
                            kind: TurnKind::Skipped,
                            record: None,
                            skip_reason: Some("教诲尚未授予，跳过分配".to_string()),
                            notes: notes.clone(),
                            view: game.view(),
                            search_backed: false,
                            verify,
                            game,
                            actions: Vec::new(),
                            candidate_scores: Vec::new(),
                            summary: None,
                            luck_p90: None,
                            inherit_eval: None,
                        });
                    }
                    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
                }
                // T23 / T47：实机融合由玩家自选配对，帧内已融合的部分以帧为准；
                // 只补当前档预设里尚未生效的目标（被抢先融合的 base 自动顶替）
                let fusion_outcome = if game.is_fusion_window(window) {
                    let outcome = game.apply_window_fusion(window)?;
                    for (preset, actual, target) in &outcome.substituted {
                        notes.push(format!(
                            "融合对账：实机已抢先融合 {}，预设 →{} 改由 {} 承接",
                            advice_display_name(*preset),
                            advice_display_name(*target),
                            advice_display_name(*actual)
                        ));
                    }
                    Some(outcome)
                } else {
                    None
                };
                let actions = game.advice_actions();
                if actions.is_empty() {
                    return Ok(OnlineTurnOutput {
                        turn,
                        epoch: frame.epoch_key(),
                        scenario,
                        frame_digest: frame.digest,
                        story_id: frame.story_id,
                        story_options: story_options.clone(),
                        kind: TurnKind::Skipped,
                        record: None,
                        skip_reason: Some("教诲分配候选为空".to_string()),
                        notes: notes.clone(),
                        view: game.view(),
                        search_backed: false,
                        verify,
                        game,
                        actions,
                        candidate_scores: Vec::new(),
                        summary: None,
                        luck_p90: None,
                        inherit_eval: None,
                    });
                }
                let mut rng = StdRng::seed_from_u64(online::decision_seed(
                    self.master,
                    &game,
                    Route::Advice(window),
                )?);
                // 根阶段按窗口表定档（T2 → Begin，T11/T23/T35/T47/T59 → End），
                // 与离线 `begin_tail` / `settle_advice_window` 同源；不看会粘连的
                // `isAfterTraining`。保留 `plan.advice_window` 让落位先验同口径。
                let mut search_game = game.clone();
                search_game.stage = online::advice_stage(&search_game);
                self.prepare_trainer_luck(&frame, DecisionSurface::Auxiliary);
                let select_res =
                    self.trainer
                        .as_dyn()
                        .select_action(&search_game, &actions, &mut rng);
                self.clear_trainer_luck();
                let index = select_res?;
                let raw_summary = match &self.trainer {
                    TrainerChoice::Search(trainer) => trainer.last_search(),
                    TrainerChoice::Hand(_) => None,
                };
                let luck_p90 = self.step_luck_p90(
                    &game,
                    &frame,
                    DecisionSurface::Auxiliary,
                    &actions,
                    raw_summary.as_ref(),
                );
                let summary = display_summary(raw_summary, turn, self.display_bonus);
                let search_backed = summary.is_some();
                let candidate_scores = summary.as_ref().map_or_else(Vec::new, |summary| {
                    summary
                        .candidates
                        .iter()
                        .map(|candidate| (candidate.index, summary.display_score(candidate)))
                        .collect()
                });
                // 展示口径 = 本窗口目标的实际配对（含帧内已融合、本次未再写入的部分）
                let fusion = fusion_outcome.as_ref().and_then(|outcome| {
                    let described: Vec<String> = outcome
                        .effective
                        .iter()
                        .map(|pair| {
                            format!(
                                "{}→{}",
                                advice_display_name(pair.base),
                                advice_display_name(pair.target)
                            )
                        })
                        .collect();
                    (!described.is_empty()).then(|| described.join(" "))
                });
                let record = online::advice_record(
                    &game,
                    &actions,
                    index,
                    summary.as_ref(),
                    fusion.as_deref(),
                );
                let view = game.view();
                OnlineTurnOutput {
                    turn,
                    epoch: frame.epoch_key(),
                    scenario,
                    frame_digest: frame.digest,
                    story_id: frame.story_id,
                    story_options: story_options.clone(),
                    kind: TurnKind::Decision,
                    record: Some(record),
                    skip_reason: None,
                    notes: notes.clone(),
                    view,
                    search_backed,
                    verify,
                    game,
                    actions,
                    candidate_scores,
                    summary,
                    luck_p90,
                    inherit_eval: None,
                }
            }
            Route::Train => {
                // 同回合允许多次决策：每张新帧都重算（玩家可能反复进出同一训练屏）
                let actions = game.list_actions()?;
                before_search(&game, &actions)?;
                let mut rng =
                    StdRng::seed_from_u64(online::decision_seed(self.master, &game, Route::Train)?);
                self.prepare_trainer_luck(&frame, DecisionSurface::Train);
                let select_res = self
                    .trainer
                    .as_dyn()
                    .select_action(&game, &actions, &mut rng);
                self.clear_trainer_luck();
                let index = select_res?;
                // 手写档：解释与实际决策同源（`explain_action` 内部走同一个 `choose_action`）；
                // 搜索档：把最近一次搜索的候选均分 / 样本数带进记录（fallback 时保持无分）
                let (record, candidate_scores, search_backed, summary) = match &self.trainer {
                    TrainerChoice::Hand(trainer) => {
                        let explain = trainer.explain_action(&game, &actions)?;
                        let scores = explain.candidates.clone();
                        let record = online::train_record(
                            &game,
                            &actions,
                            index,
                            Some(online::TrainExplanation {
                                candidates: explain.candidates.as_slice(),
                                counts: None,
                                chosen: explain.chosen,
                                reason: explain.reason.clone(),
                            }),
                        )?;
                        // 手写档的候选分只给面板看；JSON 仍是 `score = 0`（无搜索分）
                        (record, scores, false, None)
                    }
                    TrainerChoice::Search(trainer) => match trainer.last_search() {
                        Some(summary) => {
                            let candidates: Vec<(usize, f64)> = summary
                                .candidates
                                .iter()
                                .map(|candidate| {
                                    (candidate.index, summary.display_score(candidate))
                                })
                                .collect();
                            let counts: Vec<u32> = summary
                                .candidates
                                .iter()
                                .map(|candidate| candidate.n)
                                .collect();
                            let reason = match summary.darc {
                                Some(trace) if trace.flipped => {
                                    format!("搜索（D-ARC λ={:.2}，风险预算切换）", trace.lambda)
                                }
                                _ => "搜索：候选排名加权均分最高".to_string(),
                            };
                            let record = online::train_record(
                                &game,
                                &actions,
                                index,
                                Some(online::TrainExplanation {
                                    candidates: candidates.as_slice(),
                                    counts: Some(counts.as_slice()),
                                    chosen: index,
                                    reason,
                                }),
                            )?;
                            (record, candidates, true, Some(summary))
                        }
                        None => (
                            online::train_record(&game, &actions, index, None)?,
                            Vec::new(),
                            false,
                            None,
                        ),
                    },
                };
                // 在 `step_luck_p90` 消费 `pending_decision` 前先完成 T30 / T54 继承实测评估
                let inherit_eval = if let TrainerChoice::Search(trainer) = &self.trainer {
                    let predicted_prev_five = self
                        .pending_decision
                        .as_ref()
                        .filter(|p| p.turn() == turn - 1 && p.surface() == DecisionSurface::Train)
                        .and_then(|p| {
                            let matched = p.resolve_actual(&frame);
                            p.predicted_five_delta(matched.index)
                        });
                    self.inherit_tracker.get_or_eval(
                        trainer,
                        &game,
                        &frame,
                        self.data.skill_pool(),
                        &self.config.inherit_eval,
                        self.config.score.skill_eval.fallback_base_cost,
                        predicted_prev_five,
                        self.master,
                    )
                } else {
                    None
                };
                let luck_p90 = self.step_luck_p90(
                    &game,
                    &frame,
                    DecisionSurface::Train,
                    &actions,
                    summary.as_ref(),
                );
                let summary = display_summary(summary, turn, self.display_bonus);
                OnlineTurnOutput {
                    turn,
                    epoch: frame.epoch_key(),
                    scenario,
                    frame_digest: frame.digest,
                    story_id: frame.story_id,
                    story_options: story_options.clone(),
                    kind: TurnKind::Decision,
                    record: Some(record),
                    skip_reason: None,
                    notes: notes.clone(),
                    view,
                    search_backed,
                    verify,
                    game,
                    actions,
                    candidate_scores,
                    summary,
                    luck_p90,
                    inherit_eval,
                }
            }
        };
        Ok(output)
    }

    /// 处理终局帧（`game{id}_finalScore.json`）
    ///
    /// 三道闸顺序与引擎一致：**必填解析 → `is_usable` → 局号匹配 → 算分**。
    /// 局号不符 / 数值不可用只拒绝本帧（`accepted = false`），不推进 / 不清会话；
    /// 换局仍由下一张 `load` 帧的 [`Self::sync_epoch`] 处理。
    pub fn handle_final(&mut self, contents: &str) -> Result<FinalTurnOutput> {
        let frame = parse_final_score(contents)?;
        let scenario = "matsuri".to_string();
        let current = self.epoch;
        let epoch = current.unwrap_or_else(|| frame.epoch_key().unwrap_or(0));

        if !frame.is_usable() {
            return Ok(FinalTurnOutput {
                turn: frame.turn,
                epoch,
                scenario,
                accepted: false,
                score: None,
                rank: None,
                reason: Some("终局帧数值不可用（五维或上限全零）".to_string()),
            });
        }
        let Some(current) = current else {
            return Ok(FinalTurnOutput {
                turn: frame.turn,
                epoch,
                scenario,
                accepted: false,
                score: None,
                rank: None,
                reason: Some("本会话尚未建立局号，无法匹配终局帧".to_string()),
            });
        };
        if !frame.matches_epoch(current) {
            return Ok(FinalTurnOutput {
                turn: frame.turn,
                epoch,
                scenario,
                accepted: false,
                score: None,
                rank: None,
                reason: Some(format!("局号不匹配（当前 {current}）")),
            });
        }
        Ok(FinalTurnOutput {
            turn: frame.turn,
            epoch,
            scenario,
            accepted: true,
            score: Some(frame.calc_score()?),
            rank: Some(frame.rank_name()?),
            reason: None,
        })
    }

    /// 只还原一帧局面（不做决策；eval / 回放用）
    ///
    /// 与在线同一条还原路径（帧解析 → `MatsuriGame::restore`）。单帧即可作为
    /// 「从该回合往后算」的起点：搜索自己会 rollout 到终局，不需要整局逐帧回放。
    pub fn replay_frame(&mut self, contents: &str) -> Result<MatsuriGame> {
        let frame = ParsedFrame::parse(contents)?;
        self.sync_epoch(frame.epoch_key());
        self.sync_deck(&frame.status.card_id)?;
        let (game, _notes) = self.restore(&frame)?;
        Ok(game)
    }

    /// 最近一次搜索的 rollout 健康度（在线告警用；手写档恒 `None`）
    #[must_use]
    pub fn last_health(&self) -> Option<RolloutHealth> {
        match &self.trainer {
            TrainerChoice::Hand(_) => None,
            TrainerChoice::Search(trainer) => trainer.last_health(),
        }
    }

    /// 帧 → 局面
    fn restore(&mut self, frame: &ParsedFrame) -> Result<(MatsuriGame, Vec<String>)> {
        ensure_local_cards(&frame.status.card_id)?;
        let params = self.params();
        let FrameOutcome {
            game: mut base,
            notes,
        } = frame.status.to_base_game(&params)?;
        // 引擎 `apply_key_events` 会把含首次点击且未解锁的友人阶段覆写回 `BeforeUnlock`；
        // 帧端显式回报 `friend_stage >= 3`（离开）时保留 `Away`，防止误回退。
        if frame.status.friend_stage >= 3
            && base.friend.out_state != umasim::game::FriendOutState::AfterUnlock
        {
            base.friend.out_state = umasim::game::FriendOutState::Away;
        }
        // 入口阶段：本帧带决策面（人头已落位或预览非零）就按 `Train` 还原。
        // 真机 `isAfterTraining` 会「粘」在后续帧上（6311 T7 两帧都为 true，其中 `turn7_2`
        // 是完整训练屏），只看它会把可决策回合误判成 `AfterTrain` 而整天不给建议。
        let stage = if has_decision_surface(frame) || !frame.is_after_training() {
            Stage::Train
        } else {
            Stage::AfterTrain
        };
        let mut game = MatsuriGame::restore(
            RestoreInput {
                base,
                festa: &frame.festa,
                stage,
                frame_persons: &frame.status.persons,
                prev_train_levels: self.prev_levels,
                noncard_friendship: Some((
                    frame.status.friendship_noncard_yayoi,
                    frame.status.friendship_noncard_reporter,
                )),
                chara_effects: &frame.chara_effects,
                story_id: frame.story_id,
                skill_hints: frame.skill_hints.as_ref(),
                last_train: last_train_from_frame(frame),
            },
            Arc::clone(&self.data),
            self.config.clone(),
        )?;
        // 每帧重建局面 → 每帧都要重注入规则主种子（引擎 `Session::step_turn` 同口径）
        game.set_rule_master(self.master);
        // `G12` 基准：记下**还原后**的有效等级（不是帧原值），保证跨帧链条自洽
        self.prev_levels = Some(std::array::from_fn(|train| game.train_level(train) as i32));
        // 引擎 `FrameOutcome.notes` 原样带给宿主（例如「事件数值不完整，该事件未入队」）
        let mut notes = notes
            .iter()
            .map(|note| format!("{note:?}"))
            .collect::<Vec<_>>();
        self.apply_race_aptitudes(frame, &mut game, &mut notes)?;
        Ok((game, notes))
    }

    /// 按帧适性合并比赛等级表；帧未给适性时保持默认表（回退 standard）
    ///
    /// 继承会提升适性，所以每帧重算；合并结果与上一帧不同才写一条提示。
    fn apply_race_aptitudes(
        &mut self,
        frame: &ParsedFrame,
        game: &mut MatsuriGame,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        if frame.proper_ground.len() != 2 || frame.proper_distance.len() != 4 {
            return Ok(());
        }
        let ground = [frame.proper_ground[0], frame.proper_ground[1]];
        let distance = [
            frame.proper_distance[0],
            frame.proper_distance[1],
            frame.proper_distance[2],
            frame.proper_distance[3],
        ];
        let min_aptitude = self.config.deck.trainer.min_race_aptitude;
        let merged = merge_by_aptitude(&self.race_tables, ground, distance, min_aptitude);
        game.set_race_grades(merged.clone())?;
        if let Some(previous) = self.last_race_grades.as_deref()
            && previous != merged.as_slice()
        {
            notes.push(race_table_note(
                previous,
                &merged,
                ground,
                distance,
                min_aptitude,
            ));
        }
        self.last_race_grades = Some(merged);
        Ok(())
    }

    /// 局号变化 → 清空跨帧基准（换局 / 重开）
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch == Some(epoch) {
            return;
        }
        self.epoch = Some(epoch);
        self.seen.clear();
        self.prev_levels = None;
        self.reset_luck_p90();
    }

    /// 重置零漂移运气与 P90 早期重开状态机（换局或同局读档回退时调用）
    fn reset_luck_p90(&mut self) {
        self.luck_tracker.reset();
        self.pending_decision = None;
        self.last_luck_p90 = None;
        self.last_luck_p90_key = None;
        self.last_luck_p90_turn = None;
        self.ce_skill_total = 0.0;
        self.last_ce_skill_delta = None;
        self.inherit_tracker.reset();
    }

    /// 构造本帧传给搜索档 D-ARC 的只读权威运气上下文（不修改 `self.luck_tracker`）
    fn build_external_luck(&self, frame: &ParsedFrame, surface: DecisionSurface) -> ExternalLuck {
        if self.last_luck_p90_key == Some((frame.status.turn, surface)) {
            return ExternalLuck::Resolved {
                z_luck: self.luck_tracker.z_luck(),
                sigma_rem: self.luck_tracker.sigma_rem(),
            };
        }
        let mut preview = self.luck_tracker.clone();
        if self
            .last_luck_p90_turn
            .is_some_and(|prev| frame.status.turn < prev)
        {
            preview.reset();
        } else if let Some(pending) = &self.pending_decision {
            let matched = pending.resolve_actual(frame);
            if let Some(actual) = pending.to_actual_choice_input(matched) {
                let _ = preview.record_actual(actual);
            }
        }
        ExternalLuck::Preview(preview)
    }

    /// 为搜索档 D-ARC 注入本帧零滞后权威运气上下文
    fn prepare_trainer_luck(&self, frame: &ParsedFrame, surface: DecisionSurface) {
        let TrainerChoice::Search(trainer) = &self.trainer else {
            return;
        };
        if !self.config.search.darc.enabled {
            return;
        }
        trainer.set_external_luck(Some(self.build_external_luck(frame, surface)));
    }

    /// 清空搜索训练员上的临时外部运气上下文（防止串帧泄漏）
    fn clear_trainer_luck(&self) {
        if let TrainerChoice::Search(trainer) = &self.trainer {
            trainer.set_external_luck(None);
        }
    }

    /// 推进在线零漂移运气与 P90 早期重开状态机（仅 `Train`/`Advice` 搜索帧进入）
    ///
    /// - 同局读档回退（`turn < last_luck_p90_turn`）自动清空状态，避免读档分数跳变污染运气；
    /// - 同 `(turn, surface)` 重复决策幂等复用上次快照；
    /// - 单动作强制回合（`summary == None`）不覆盖 `pending_decision`，自然跨回合桥接。
    fn step_luck_p90(
        &mut self,
        game: &MatsuriGame,
        frame: &ParsedFrame,
        surface: DecisionSurface,
        actions: &[Action],
        raw_summary: Option<&SearchSummary>,
    ) -> Option<LuckP90Snapshot> {
        let summary = raw_summary?;
        let turn = frame.status.turn;
        if self.last_luck_p90_turn.is_some_and(|prev| turn < prev) {
            self.reset_luck_p90();
        }
        if self.last_luck_p90_key == Some((turn, surface)) {
            // 同 `(turn, surface)` 重复帧（如 T23/T47 融合过程的多张 special 帧）不重复推进
            // `luck_tracker`，但必须刷新 `pending_decision` 到最新一次搜索快照，
            // 避免下一回合仍拿过期的首帧方案做实际动作回推。
            self.pending_decision = Some(PendingDecision::from_decision(
                game, frame, surface, actions, summary,
            ));
            return self.last_luck_p90;
        }
        if let Some(pending) = self.pending_decision.take() {
            let matched = pending.resolve_actual(frame);
            if let Some(delta_ce) = pending.skill_delta(matched) {
                self.ce_skill_total += delta_ce;
                self.last_ce_skill_delta = Some(delta_ce);
            }
            if let Some(actual) = pending.to_actual_choice_input(matched) {
                let _ = self.luck_tracker.record_actual(actual);
            }
        }
        let chosen_cand = summary
            .candidates
            .iter()
            .find(|c| c.index == summary.chosen);
        let hand_cand = summary
            .candidates
            .iter()
            .find(|c| c.index == summary.hand_index);
        let hand_official_score = hand_cand.map_or(summary.expected_score, |c| c.official_score);
        let best_official_score = chosen_cand
            .map(|c| c.official_score)
            .filter(|score| score.is_finite())
            .unwrap_or(summary.expected_score);
        let rollout_stdev = chosen_cand
            .map(|c| c.official_stdev)
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .unwrap_or(summary.baseline_stdev);
        let career_failed_rate = chosen_cand.map_or(0.0, |c| c.career_failed_rate);
        // `festa.check_points` 语义（`festa.rs:102`）：1 = 成功（错失大成功），2 = 大成功，0 = 未结算
        let hard_quit_triggered = frame
            .festa
            .check_points
            .as_ref()
            .is_some_and(|cps| cps.iter().any(|cp| cp.result_type == 1));
        let input = DecisionInput {
            turn,
            surface,
            hand_official_score,
            best_official_score,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered,
        };
        let mut snap = self.luck_tracker.observe_decision(input).ok()?;
        snap.total_skill = self.ce_skill_total;
        snap.delta_skill = self.last_ce_skill_delta;
        self.last_luck_p90 = Some(snap);
        self.last_luck_p90_key = Some((turn, surface));
        self.last_luck_p90_turn = Some(turn);
        self.pending_decision = Some(PendingDecision::from_decision(
            game, frame, surface, actions, summary,
        ));
        Some(snap)
    }

    /// 帧内卡组构成变化 → 重新选档并重建训练员（同构成直接返回）
    ///
    /// 不跟局号绑定：缺 `single_mode_chara_id` 时局号退化为马娘 ID，同马娘换卡组也要换档。
    /// 构成算不出时按 default，还原层随后按编成门禁拒绝本帧并给出具体原因。
    fn sync_deck(&mut self, cards: &[u32]) -> Result<()> {
        let comp = deck_comp(cards).ok();
        if self
            .profile
            .as_ref()
            .is_some_and(|profile| profile.comp == comp)
        {
            return Ok(());
        }
        let name = comp
            .map_or(DEFAULT_DECK, |comp| self.config.decks.profile_name(comp))
            .to_string();
        let config = self.config.for_profile(&name)?;
        self.trainer = TrainerChoice::build(self.kind, &config, &self.search)?;
        self.config = config;
        self.profile = Some(DeckProfile { comp, name });
        Ok(())
    }

    /// 宿主注入参数（协议不发的量）
    fn params(&self) -> BaseParams<'_> {
        BaseParams {
            extra_count: self.extra_count,
            race_grades: &self.race_grades,
            friend_chara_id: self.friend_chara_id,
            friend_first_event: FRIEND_FIRST_EVENT,
        }
    }
}

/// 帧内卡组必须都能在**本地卡表**里解出来
///
/// 小黑板与 AI 的数据各自更新：新卡有「AI 先有、小黑板还没有」的情形——那只是插件
/// `charaId` 留 0，还原层按本地卡表补上即可；反过来 AI 侧落后就没法建局面，
/// 这类失败要给玩家可执行的处置（更新 AI 数据），而不是一句字段错误。
fn ensure_local_cards(cards: &[u32]) -> Result<()> {
    for id in cards {
        if SupportCard::new(*id).is_err() {
            bail!("帧内支援卡 {id} 不在本地卡表（无法计算）：请更新 AI 数据后重试，或等待上游更新");
        }
    }
    Ok(())
}

/// 本帧是否带决策面：有人头落位（`>= 0`，`-1` 是占位）或任一训练预览非零
///
/// 事件帧 / 结算中间帧两者皆空；载入快照只有预览没有分布——后者仍算有面，
/// 由 [`online::stale_snapshot`] 单独拦下。
fn has_decision_surface(frame: &ParsedFrame) -> bool {
    let placed = frame
        .status
        .person_distribution
        .iter()
        .flatten()
        .any(|cell| *cell >= 0);
    placed
        || frame
            .training
            .values()
            .any(|row| row.total().iter().any(|value| *value != 0))
}

/// 初始化并返回指定数据根的静态数据；同一数据根复用已加载实例。
pub fn ensure_data(data_root: impl AsRef<std::path::Path>) -> Result<&'static Data> {
    Data::init(data_root).context("引擎静态数据初始化失败")
}

#[cfg(test)]
mod tests {
    use matsuri_core::testing::data_dir;

    use super::*;

    /// 会话装配（数据根 = 仓内 `data/`，手写档）
    fn session() -> OnlineSession {
        let root = data_dir();
        let static_data = ensure_data(&root).expect("引擎静态数据");
        let cfg = umaai::Config::load_with_overlay_file(&root, ".").expect("引擎配置");
        let matsuri_cfg = MatsuriConfig::load_with_overlay_file(&root, ".").expect("剧本配置");
        let data = Arc::new(
            MatsuriData::load(&root)
                .expect("剧本数据")
                .with_card_skills(static_data),
        );
        OnlineSession::new(&cfg, data, matsuri_cfg, TrainerKind::Hand, false).expect("装配会话")
    }

    /// 选档跟随帧内卡组：21101 / 12101 / 11102 各命中本档并可来回切换；构成算不出按 default
    #[test]
    fn deck_profile_follows_frame_cards() {
        let mut session = session();
        let decks = Arc::clone(&session.config.decks);
        let stamina: &[u32] = &[303114, 303074, 303004, 303224, 303194, 303234];
        let wisdom: &[u32] = &[303114, 303044, 303224, 303194, 302384, 303234];
        let speed: &[u32] = &[303174, 303114, 303004, 303224, 303204, 303234];
        let empty: &[u32] = &[];
        let cases = [
            (stamina, Some([1, 2, 1, 0, 1]), "stamina_build"),
            (wisdom, Some([1, 1, 1, 0, 2]), "wisdom_build"),
            (speed, Some([2, 1, 1, 0, 1]), DEFAULT_DECK),
            (stamina, Some([1, 2, 1, 0, 1]), "stamina_build"),
            (empty, None, DEFAULT_DECK),
        ];
        for (cards, comp, name) in cases {
            session.sync_deck(cards).expect("选档");
            let expected = DeckProfile {
                comp,
                name: name.to_string(),
            };
            assert_eq!(session.deck_profile(), Some(&expected));
            assert_eq!(
                session.config.deck.as_ref(),
                decks.resolve_name(name).expect("档应存在"),
                "{name}：还原 / 融合 / 训练员共用生效档"
            );
        }
    }

    /// 在线决策流派生契约：同帧幂等、同回合事件/训练/教诲三面隔离、跨回合隔离、不同事件隔离
    #[test]
    fn online_decision_seed_isolates_surfaces_and_turns() -> Result<()> {
        let mut game = matsuri_core::testing::sample_game();
        game.turn = 47;
        let make_event = |id: u32| umaai_core::gamedata::EventData {
            id,
            player_select: true,
            choices: vec![vec![Default::default()], vec![Default::default()]],
            ..Default::default()
        };
        game.base.unresolved_events = vec![make_event(900_001)];

        let master = 61_444;
        let ev1 = online::decision_seed(master, &game, Route::Event)?;
        let ev1_repeat = online::decision_seed(master, &game, Route::Event)?;
        let train_t47 = online::decision_seed(master, &game, Route::Train)?;
        let advice_t47 = online::decision_seed(master, &game, Route::Advice(4))?;

        game.base.unresolved_events = vec![make_event(900_002)];
        let ev2 = online::decision_seed(master, &game, Route::Event)?;

        game.turn = 48;
        let train_t48 = online::decision_seed(master, &game, Route::Train)?;

        assert_eq!(ev1, ev1_repeat, "同帧同路由必须派生同一决策流");
        assert_ne!(ev1, train_t47, "事件面与训练面不得共用决策流");
        assert_ne!(ev1, advice_t47, "事件面与教诲面不得共用决策流");
        assert_ne!(train_t47, advice_t47, "训练面与教诲面不得共用决策流");
        assert_ne!(ev1, ev2, "不同事件 id 不得共用决策流");
        assert_ne!(train_t47, train_t48, "不同回合不得共用决策流");
        Ok(())
    }

    /// 本地卡表缺卡（AI 数据落后于游戏版本）→ 拒绝并要玩家更新，而不是报字段错
    #[test]
    fn unknown_card_asks_for_update() {
        ensure_data(data_dir()).expect("引擎静态数据");
        ensure_local_cards(&[303114, 303234]).expect("帧内真机卡都应在本地卡表里");
        let err = ensure_local_cards(&[303234, 999994]).expect_err("本地没有的卡必须拒绝");
        let message = format!("{err:#}");
        assert!(
            message.contains("999994"),
            "报错要带上出问题的卡：{message}"
        );
        assert!(message.contains("更新"), "要给可执行的处置：{message}");
    }

    /// 零漂移状态机：跨强制赛桥接、读档回退重置（turn < last_turn）与中途介入降级
    #[test]
    fn luck_p90_resets_on_rollback_and_bridges_forced_turns() {
        let data_root = data_dir();
        let static_data = ensure_data(&data_root).expect("静态数据");
        let engine_cfg = umaai::Config::load_with_overlay_file(&data_root, ".").expect("engine");
        let data = Arc::new(
            MatsuriData::load(&data_root)
                .expect("data")
                .with_card_skills(static_data),
        );
        let config = MatsuriConfig::load_with_overlay_file(&data_root, ".").expect("config");
        let mut session = OnlineSession::new(&engine_cfg, data, config, TrainerKind::Hand, false)
            .expect("session");
        let game = matsuri_core::testing::sample_game();
        let actions = vec![Action::Train(0), Action::Rest];

        let mk_frame = |turn: i32, train0_cnt: i32| {
            let mut f = ParsedFrame {
                status: umaai::BaseStatus::default(),
                festa: matsuri_core::game::festa::FestaState::default(),
                training: std::collections::BTreeMap::new(),
                digest: turn as u64,
                chara_effects: Vec::new(),
                story_id: None,
                proper_ground: Vec::new(),
                proper_distance: Vec::new(),
                skill_hints: None,
                last_action: None,
            };
            f.status.turn = turn;
            f.status.train_level_count[0] = train0_cnt;
            f
        };
        let mk_summary = |hand_q: f64, chosen_q: f64| SearchSummary {
            candidates: vec![
                matsuri_core::SearchCandidate {
                    index: 0,
                    description: "速".to_string(),
                    score: chosen_q,
                    stdev: 1200.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: chosen_q,
                    official_stdev: 1200.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: None,
                    eliminated: false,
                },
                matsuri_core::SearchCandidate {
                    index: 1,
                    description: "休".to_string(),
                    score: hand_q,
                    stdev: 1200.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: hand_q,
                    official_stdev: 1200.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: None,
                    eliminated: false,
                },
            ],
            chosen: 0,
            hand_index: 1,
            chosen_unbiased_official_score: Some(chosen_q),
            baseline: chosen_q,
            baseline_stdev: 1200.0,
            expected_score: chosen_q,
            expected_rank: String::new(),
            display_baseline: None,
            darc: None,
            score_is_utility: false,
        };

        // 1. T0 首次观测 -> mid_entry = false
        let f0 = mk_frame(0, 0);
        let s0 = mk_summary(80_000.0, 80_100.0);
        let snap0 = session
            .step_luck_p90(&game, &f0, DecisionSurface::Train, &actions, Some(&s0))
            .expect("t0");
        assert!(!snap0.mid_entry);
        assert_eq!(snap0.delta_luck, None);

        // 2. T1 单动作强制回合（summary = None）-> 不覆盖 pending_decision
        let f1 = mk_frame(1, 1);
        assert!(
            session
                .step_luck_p90(&game, &f1, DecisionSurface::Train, &actions, None)
                .is_none()
        );

        // 3. T2 观测：跨过 T1 桥接，delta_luck = 80_400 - 80_100 = +300
        let f2 = mk_frame(2, 1);
        let s2 = mk_summary(80_400.0, 80_500.0);
        let snap2 = session
            .step_luck_p90(&game, &f2, DecisionSurface::Train, &actions, Some(&s2))
            .expect("t2");
        assert_eq!(snap2.delta_luck, Some(300.0));
        assert!((snap2.total_luck - 300.0).abs() < 1e-9);

        // 4. 读档回退（T1 < T2）：重置状态机且因首回合 turn=1 > 0 标记 mid_entry = true
        let f_back = mk_frame(1, 0);
        let s_back = mk_summary(79_000.0, 79_000.0);
        let snap_back = session
            .step_luck_p90(
                &game,
                &f_back,
                DecisionSurface::Train,
                &actions,
                Some(&s_back),
            )
            .expect("rollback");
        assert!(snap_back.mid_entry, "回退至 T1>0 应按中途介入降级");
        assert_eq!(snap_back.delta_luck, None, "读档回退不应把旧分差记为运气");
        assert_eq!(snap_back.total_luck, 0.0);
        assert_eq!(snap_back.total_skill, 0.0);
    }

    /// 配对 CE 操作分替换展示快照中的 `total_skill`，不影响 `total_luck`，且读档回退清零
    #[test]
    fn luck_p90_reports_paired_ce_skill_without_affecting_pure_luck() {
        let data_root = data_dir();
        let static_data = ensure_data(&data_root).expect("静态数据");
        let engine_cfg = umaai::Config::load_with_overlay_file(&data_root, ".").expect("engine");
        let data = Arc::new(
            MatsuriData::load(&data_root)
                .expect("data")
                .with_card_skills(static_data),
        );
        let config = MatsuriConfig::load_with_overlay_file(&data_root, ".").expect("config");
        let mut session = OnlineSession::new(&engine_cfg, data, config, TrainerKind::Hand, false)
            .expect("session");
        let game = matsuri_core::testing::sample_game();
        let actions = vec![Action::Train(0), Action::Rest];

        let mk_frame = |turn: i32, train0_cnt: i32| {
            let mut f = ParsedFrame {
                status: umaai::BaseStatus::default(),
                festa: matsuri_core::game::festa::FestaState::default(),
                training: std::collections::BTreeMap::new(),
                digest: turn as u64,
                chara_effects: Vec::new(),
                story_id: None,
                proper_ground: Vec::new(),
                proper_distance: Vec::new(),
                skill_hints: None,
                last_action: None,
            };
            f.status.turn = turn;
            f.status.train_level_count[0] = train0_cnt;
            f
        };
        // APEX 选了均分略低（-40）但上限更高的动作（ce_delta_vs_hand = +110）
        let s0 = SearchSummary {
            candidates: vec![
                matsuri_core::SearchCandidate {
                    index: 0,
                    description: "速".to_string(),
                    score: 1.0,
                    stdev: 1200.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: 79_960.0,
                    official_stdev: 1200.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: Some(110.0),
                    eliminated: false,
                },
                matsuri_core::SearchCandidate {
                    index: 1,
                    description: "休".to_string(),
                    score: 0.9,
                    stdev: 1000.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: 80_000.0,
                    official_stdev: 1000.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: Some(0.0),
                    eliminated: false,
                },
            ],
            chosen: 0,
            hand_index: 1,
            chosen_unbiased_official_score: Some(79_960.0),
            baseline: 1.0,
            baseline_stdev: 1200.0,
            expected_score: 79_980.0,
            expected_rank: String::new(),
            display_baseline: None,
            darc: None,
            score_is_utility: true,
        };
        let snap0 = session
            .step_luck_p90(
                &game,
                &mk_frame(0, 0),
                DecisionSurface::Train,
                &actions,
                Some(&s0),
            )
            .expect("t0");
        assert_eq!(snap0.total_skill, 0.0);

        let snap1 = session
            .step_luck_p90(
                &game,
                &mk_frame(1, 1),
                DecisionSurface::Train,
                &actions,
                Some(&s0),
            )
            .expect("t1");
        assert!((snap1.total_luck - 40.0).abs() < 1e-9, "纯运气保持官方分差");
        assert!(
            (snap1.total_skill - 110.0).abs() < 1e-9,
            "操作分应按配对 ΔCE_T 显示 +110 而非 -40"
        );
        assert_eq!(snap1.delta_skill, Some(110.0));
    }

    /// 在线 D-ARC 门控注入：玩家偏离 AI 一选后，preview 必须经 `actual_action` 修正，
    /// 且同 `(turn, surface)` 重复帧幂等退化为 `ExternalLuck::Resolved`。
    #[test]
    fn online_session_injects_authoritative_luck_into_darc() {
        let data_root = data_dir();
        let static_data = ensure_data(&data_root).expect("静态数据");
        let engine_cfg = umaai::Config::load_with_overlay_file(&data_root, ".").expect("engine");
        let data = Arc::new(
            MatsuriData::load(&data_root)
                .expect("data")
                .with_card_skills(static_data),
        );
        let mut config = MatsuriConfig::load_with_overlay_file(&data_root, ".").expect("config");
        config.search.search_n = 4;
        config.search.apex.enabled = false;
        config.search.darc.enabled = true;
        let mut session = OnlineSession::new(&engine_cfg, data, config, TrainerKind::Search, false)
            .expect("session");
        let game = matsuri_core::testing::sample_game();
        let actions = vec![Action::Train(0), Action::Train(2)];

        let mk_frame = |turn: i32, train2_cnt: i32| {
            let mut f = ParsedFrame {
                status: umaai::BaseStatus::default(),
                festa: matsuri_core::game::festa::FestaState::default(),
                training: std::collections::BTreeMap::new(),
                digest: turn as u64,
                chara_effects: Vec::new(),
                story_id: None,
                proper_ground: Vec::new(),
                proper_distance: Vec::new(),
                skill_hints: None,
                last_action: None,
            };
            f.status.turn = turn;
            f.status.train_level_count[2] = train2_cnt;
            f
        };
        let mk_summary = |chosen_q: f64, alt_q: f64| SearchSummary {
            candidates: vec![
                matsuri_core::SearchCandidate {
                    index: 0,
                    description: "速".to_string(),
                    score: chosen_q,
                    stdev: 1200.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: chosen_q,
                    official_stdev: 1200.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: None,
                    eliminated: false,
                },
                matsuri_core::SearchCandidate {
                    index: 1,
                    description: "力".to_string(),
                    score: alt_q,
                    stdev: 1200.0,
                    n: 64,
                    five: [0.0; 5],
                    pt: 0.0,
                    official_score: alt_q,
                    official_stdev: 1200.0,
                    career_failed_rate: 0.0,
                    paired_se: None,
                    ce_delta_vs_hand: None,
                    eliminated: false,
                },
            ],
            chosen: 0,
            hand_index: 1,
            chosen_unbiased_official_score: Some(chosen_q),
            baseline: chosen_q,
            baseline_stdev: 1200.0,
            expected_score: chosen_q,
            expected_rank: String::new(),
            display_baseline: None,
            darc: None,
            score_is_utility: false,
        };

        // T0: AI 推荐 Train(0) (Q=81000)，次选 Train(2) (Q=80000)
        let f0 = mk_frame(0, 0);
        let s0 = mk_summary(81_000.0, 80_000.0);
        session
            .step_luck_p90(&game, &f0, DecisionSurface::Train, &actions, Some(&s0))
            .expect("t0");

        // 同 (T0, Train) 重复帧 -> 必须幂等退化为 ExternalLuck::Resolved
        match session.build_external_luck(&f0, DecisionSurface::Train) {
            ExternalLuck::Resolved { z_luck, sigma_rem } => {
                assert_eq!(z_luck, session.luck_tracker.z_luck());
                assert_eq!(sigma_rem, session.luck_tracker.sigma_rem());
            }
            ExternalLuck::Preview(_) => panic!("重复 (turn, surface) 帧应返回 Resolved"),
        }

        // T1: 玩家偏离 AI 一选，实际执行了 Train(2) (train_level_count[2] = 1)
        let f1 = mk_frame(1, 1);
        let ctx = session.build_external_luck(&f1, DecisionSurface::Train);
        assert!(
            session.pending_decision.is_some(),
            "build_external_luck 不得修改权威 pending_decision"
        );
        let ExternalLuck::Preview(mut preview) = ctx else {
            panic!("新回合应返回 ExternalLuck::Preview");
        };
        let snap = preview
            .observe_decision(DecisionInput {
                turn: 1,
                surface: DecisionSurface::Train,
                hand_official_score: 80_500.0,
                best_official_score: 80_500.0,
                rollout_stdev: 1200.0,
                career_failed_rate: 0.0,
                hard_quit_triggered: false,
            })
            .expect("preview observe");
        // 按实际执行的 Train(2) (80_000) 结算：delta_luck = +500，regret = 1000
        // （若误按 AI 一选 81_000 结算则会变成 -500）
        assert_eq!(snap.delta_luck, Some(500.0));
        assert!((snap.total_luck - 500.0).abs() < 1e-9);
        assert!((snap.total_regret - 1000.0).abs() < 1e-9);
        assert!(snap.luck_z > 0.0);

        // 端到端验证 prepare_trainer_luck -> select_action -> clear_trainer_luck
        let mut search_game = game.clone();
        search_game.turn = 1;
        search_game.stage = Stage::Train;
        search_game.base.distribution = vec![Vec::new(); 5];
        search_game.set_rule_master(42);
        let real_actions = search_game.list_actions().expect("actions");
        session.prepare_trainer_luck(&f1, DecisionSurface::Train);
        let mut rng = StdRng::seed_from_u64(42);
        let res = session
            .trainer
            .as_dyn()
            .select_action(&search_game, &real_actions, &mut rng);
        session.clear_trainer_luck();
        res.expect("search with injected luck");
        let TrainerChoice::Search(trainer) = &session.trainer else {
            unreachable!()
        };
        let trace = trainer
            .last_search()
            .expect("summary")
            .darc
            .expect("darc trace");
        assert!(
            trace.z_luck.is_some(),
            "注入的权威 Preview 应产出本回合实时 z_luck"
        );
    }

    /// `lastAction → last_train`：仅同回合 `exec_command` 训练/稽古生效；跨回合与非训练安全返回 `None`
    #[test]
    fn last_train_from_frame_respects_turn_and_command_type() {
        use crate::frame::LastActionFrame;

        let mk = |turn: i32, last_action: Option<LastActionFrame>| {
            let mut f = ParsedFrame {
                status: umaai::BaseStatus::default(),
                festa: matsuri_core::game::festa::FestaState::default(),
                training: std::collections::BTreeMap::new(),
                digest: 0,
                chara_effects: Vec::new(),
                story_id: None,
                proper_ground: Vec::new(),
                proper_distance: Vec::new(),
                skill_hints: None,
                last_action,
            };
            f.status.turn = turn;
            f
        };

        // 同回合普通智训练（106 → 4）
        let f_wit = mk(
            56,
            Some(LastActionFrame {
                turn: Some(56),
                endpoint: Some("exec_command".to_string()),
                command_type: Some(1),
                command_id: Some(106),
            }),
        );
        assert_eq!(last_train_from_frame(&f_wit), Some(4));

        // 同回合力演目稽古（5103 → 2）
        let f_keiko = mk(
            26,
            Some(LastActionFrame {
                turn: Some(26),
                endpoint: Some("exec_command".to_string()),
                command_type: Some(1),
                command_id: Some(5103),
            }),
        );
        assert_eq!(last_train_from_frame(&f_keiko), Some(2));

        // 跨回合残留 → 忽略
        let f_stale = mk(
            57,
            Some(LastActionFrame {
                turn: Some(56),
                endpoint: Some("exec_command".to_string()),
                command_type: Some(1),
                command_id: Some(106),
            }),
        );
        assert_eq!(last_train_from_frame(&f_stale), None);

        // 同回合休息（commandType = 3, commandId = 0）→ 忽略
        let f_rest = mk(
            1,
            Some(LastActionFrame {
                turn: Some(1),
                endpoint: Some("exec_command".to_string()),
                command_type: Some(3),
                command_id: Some(0),
            }),
        );
        assert_eq!(last_train_from_frame(&f_rest), None);

        // 同回合治病（commandType = 7, commandId = 701）→ 忽略
        let f_clinic = mk(
            5,
            Some(LastActionFrame {
                turn: Some(5),
                endpoint: Some("exec_command".to_string()),
                command_type: Some(7),
                command_id: Some(701),
            }),
        );
        assert_eq!(last_train_from_frame(&f_clinic), None);

        // 缺失 → None
        assert_eq!(last_train_from_frame(&mk(56, None)), None);
    }

    /// 帧回报 `friend_stage >= 3`（离开）时，即使 `keyEvents` 含首次点击也不应被拉回 `BeforeUnlock`
    #[test]
    fn restore_preserves_friend_stage_away_over_key_events() -> Result<()> {
        let mut session = session();
        let sample = matsuri_core::testing::sample_game();
        let mut status = umaai::BaseStatus {
            scenario_id: 15,
            uma_id: sample.uma().uma_id,
            turn: 1,
            vital: 100,
            max_vital: 100,
            motivation: 3,
            five_status: [200; 5],
            five_status_limit: [1200; 5],
            card_id: vec![303174, 303114, 303004, 303224, 303204, 303234],
            friend_stage: 3,
            key_events: vec![FRIEND_FIRST_EVENT],
            ..Default::default()
        };
        status.person_distribution = vec![vec![-1; 5]; 5];
        let frame = ParsedFrame {
            status,
            festa: matsuri_core::game::festa::FestaState::default(),
            training: std::collections::BTreeMap::new(),
            digest: 1,
            chara_effects: Vec::new(),
            story_id: None,
            proper_ground: Vec::new(),
            proper_distance: Vec::new(),
            skill_hints: None,
            last_action: None,
        };
        let (game, _notes) = session.restore(&frame)?;
        assert_eq!(
            game.base.friend.out_state,
            umasim::game::FriendOutState::Away,
            "friend_stage >= 3 时应保留 Away，不应被 keyEvents 覆写回 BeforeUnlock"
        );
        Ok(())
    }
}
