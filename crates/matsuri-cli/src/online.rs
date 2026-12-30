//! `online` 子命令：真机帧 / 回放 → 逐帧决策（终端面板或 JSON 行）
//!
//! 本文件是**唯一**的在线外壳：参数解析、渲染、循环都在这里；决策逻辑全在 `matsuri-ai`。
//!
//! 用法：
//!
//! ```text
//! matsuri online [--root <游戏根目录>] [--replay <帧目录>] [--trainer matsuri|search]
//!                [--json] [--verify-training]
//! ```
//!
//! - `--root` 缺省读 `MATSURI_ROOT`，再缺省用当前目录（要求含 `.portable`）
//! - `--replay` 走离线回放（读 `game{id}_turn{n}.json`），不给则挂真机目录监听
//! - `--json` 时 stdout **严格**每行一条 JSON，横幅 / 面板 / 日志全走 stderr

use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use matsuri_ai::output::{FinalTurnOutput, OnlineTurnOutput};
use matsuri_ai::{
    DeckProfile, FrameSource, OnlineSession, TrainerKind, TurnKind, connected_payload,
    error_payload, resolve_live_root,
};
use matsuri_core::luck::{LuckP90Snapshot, P90Config, P90Mode, QuitReason, QuitStatus};
use matsuri_core::{
    InheritEvalReport, MatsuriConfig, MatsuriData, SearchCandidate, SearchObjective,
};
use umaai::{Config, FrameKind};
use umaai_cli::render::term;
use umaai_core::Data;

use crate::ai_trace::AiTrace;
use crate::logging;
use crate::panel::{BoardPanel, choice_effect_label, paint};

/// CLI 决策模式（终端面向玩家展示为「凸分模式 / 常规模式」）
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliObjective {
    /// 凸分模式（APEX 指数效用排序，追上限）
    Apex,
    /// 常规模式（D-ARC 分布风险控制，偏稳健）
    Darc,
}

/// CLI 早退档位（相对模式按含遗憾净排位从保护回合线性衰减至终局）
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliP90Mode {
    /// 稳健（25%→0%，默认）
    Conservative,
    /// 均衡（50%→25%）
    Balanced,
    /// 激进（全程 50%）
    Aggressive,
    /// 关闭排位早退（仍保留硬重开）
    Off,
}

/// 在线档参数
#[derive(Debug, Default, clap::Args)]
pub struct Args {
    /// 真机游戏根目录（含 `.portable`）；缺省读 MATSURI_ROOT，再缺省当前目录
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,
    /// 回放目录（逐帧 JSON）；给了就不挂真机监听
    #[arg(long, value_name = "DIR")]
    pub replay: Option<PathBuf>,
    /// 训练员：`matsuri` 手写 / `search` 搜索；缺省按 `[search].search_n` 决定
    #[arg(long, value_name = "TRAINER")]
    pub trainer: Option<String>,
    /// 决策模式：`apex`（凸分模式） / `darc`（常规模式）
    #[arg(long, value_enum)]
    pub objective: Option<CliObjective>,
    /// 早退档位：`conservative`（稳健 25%→0%）/ `balanced`（均衡 50%→25%）/ `aggressive`（激进 50%→50%）/ `off`（关闭）
    #[arg(long = "p90-mode", value_enum)]
    pub p90_mode: Option<CliP90Mode>,
    /// stdout 每行一条 JSON（日志与面板走 stderr）
    #[arg(long)]
    pub json: bool,
    /// 附训练验算表（帧真值 vs 还原态预览）
    #[arg(long = "verify-training")]
    pub verify: bool,
}

/// 装配在线配置：先合并默认层/覆盖层（跳过初载权重），应用 CLI 覆盖后单次载入匹配双头权重并校验
fn resolve_online_config(
    base_dir: &Path,
    overlay_dir: &Path,
    args: &Args,
) -> Result<MatsuriConfig> {
    let mut matsuri_cfg =
        MatsuriConfig::load_with_overlay_file_opts(base_dir, overlay_dir, true, true)
            .context("载入剧本配置失败")?;
    if let Some(objective) = args.objective {
        let target = match objective {
            CliObjective::Apex => SearchObjective::Apex,
            CliObjective::Darc => SearchObjective::Darc,
        };
        matsuri_cfg.set_search_objective(target);
    }
    if let Some(mode) = args.p90_mode {
        match mode {
            CliP90Mode::Off => matsuri_cfg.p90.enabled = false,
            CliP90Mode::Conservative => {
                matsuri_cfg.p90.enabled = true;
                matsuri_cfg.p90.mode = P90Mode::Conservative;
            }
            CliP90Mode::Balanced => {
                matsuri_cfg.p90.enabled = true;
                matsuri_cfg.p90.mode = P90Mode::Balanced;
            }
            CliP90Mode::Aggressive => {
                matsuri_cfg.p90.enabled = true;
                matsuri_cfg.p90.mode = P90Mode::Aggressive;
            }
        }
    }
    matsuri_cfg
        .reload_weights(base_dir, overlay_dir)
        .context("载入搜索权重与校验配置失败")?;
    Ok(matsuri_cfg)
}

/// 在线启动横幅（终端面向玩家统一展示「凸分模式 / 常规模式」与早退档位）
fn startup_banner(trainer: TrainerKind, search_n: usize, cfg: &MatsuriConfig) -> String {
    if !trainer.is_search() {
        return format!("在线档：训练员 matsuri（[search].search_n = {search_n}；0 = 手写）");
    }
    let objective_label = if cfg.search.apex.is_enabled() {
        "凸分模式"
    } else if cfg.search.darc.is_enabled() {
        "常规模式"
    } else {
        "自定义模式"
    };
    let quit_label = if !cfg.p90.enabled {
        "关闭"
    } else {
        match cfg.p90.mode {
            P90Mode::Conservative => "稳健 25%→0%",
            P90Mode::Balanced => "均衡 50%→25%",
            P90Mode::Aggressive => "激进 50%→50%",
        }
    };
    format!(
        "在线档：训练员 search（[search].search_n = {search_n} · {objective_label} · 早退 {quit_label}）"
    )
}

/// 跑在线档
pub fn run(args: Args) -> Result<()> {
    // 配置两份同名不同位：默认层在数据根、覆盖层在当前目录（与离线档同约定）
    let mut cfg = Config::load_with_overlay_file(crate::DATA_ROOT, ".").context("载入配置失败")?;
    logging::init_logger(&cfg.output.log_level).context("初始化日志器失败")?;
    let static_data = Data::init(crate::DATA_ROOT).context("引擎静态数据初始化失败")?;
    let data = Arc::new(
        MatsuriData::load(crate::DATA_ROOT)
            .context("载入剧本数据失败")?
            .with_card_skills(static_data),
    );
    let mut matsuri_cfg =
        resolve_online_config(Path::new(crate::DATA_ROOT), Path::new("."), &args)?;
    crate::apply_search_threads(matsuri_cfg.search.threads);
    // 卡组档不在这里选：会话按帧内实际卡组选档（ai_config 的卡组只用于离线跑局）
    // 在线档与离线档读同一套配置：预算取 `matsuri_config [search].search_n`，
    // 环境变量只作为临时覆盖（`MATSURI_SEARCH_N` / `MATSURI_SEARCH_RADICAL`）。
    let search_n =
        crate::env_parse::<usize>("MATSURI_SEARCH_N")?.unwrap_or(matsuri_cfg.search.search_n);
    matsuri_cfg.search.search_n = search_n;
    if let Some(radical) = crate::env_parse::<f64>("MATSURI_SEARCH_RADICAL")? {
        cfg.search.radical_factor_max = radical;
    }
    // 未显式给 `--trainer` 时按配置决定：`search_n > 0` = 搜索档，`0` = 手写档
    // （与离线 `matsuri` 训练员的默认口径一致）
    let trainer = match args.trainer.as_deref() {
        Some(name) => TrainerKind::parse(name)?,
        None if search_n > 0 => TrainerKind::Search,
        None => TrainerKind::Hand,
    };
    let ai_mode = if trainer.is_search() {
        "search"
    } else {
        "hand"
    };
    if !args.json {
        eprintln!("{}", startup_banner(trainer, search_n, &matsuri_cfg));
    }
    let mut session = OnlineSession::new(&cfg, data, matsuri_cfg, trainer, args.verify)?;

    let mut live_root: Option<PathBuf> = None;
    let mut source = match &args.replay {
        Some(dir) => FrameSource::open_replay(dir)
            .with_context(|| format!("打开回放目录失败：{}", dir.display()))?,
        None => {
            let root = resolve_live_root(args.root.as_deref())?;
            if !args.json {
                eprintln!("监听真机帧目录：{}", umaai::plugin_dir(&root).display());
            }
            live_root = Some(root.clone());
            FrameSource::open_live(&root)?
        }
    };
    let replay = source.is_replay();
    let mut ai_trace = AiTrace::default();

    // 面板：JSON 模式一律关色（stdout 只允许 JSON）；在线档用精简档（不显示演目分配表）
    let color = term::use_color(args.json);
    let panel = BoardPanel::new(color).compact();
    let mut stdout = std::io::stdout();
    if args.json {
        // 启动握手：消费者据此判断「进程已就绪、开始接收帧」
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&connected_payload("matsuri"))?
        )?;
        stdout.flush()?;
    }
    let mut frames = 0usize;
    let mut decisions = 0usize;
    let mut finals = 0usize;
    let mut errors = 0usize;
    // 已报过的 (局号, 生效档)：每局开头 / 换档时报一次
    let mut shown_deck = (None, None);

    loop {
        let timeout = if replay {
            Duration::ZERO
        } else {
            Duration::from_millis(500)
        };
        let frame = match source.next_frame(timeout) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if replay {
                    break;
                }
                continue;
            }
            Err(err) => return Err(err).context("帧通道读取失败"),
        };
        for note in source.drain_notes() {
            eprintln!("通道提示：{note:?}");
        }
        match frame.kind {
            FrameKind::ThisTurn => {
                frames += 1;
                let handled = session.handle_frame_with(&frame.contents, |game, actions| {
                    // 搜索前先显示还原后的局面（JSON 模式不渲染面板）
                    if !args.json {
                        write!(stdout, "{}", panel.render(game, actions, None)?)?;
                        write!(stdout, "{}", search_banner(color))?;
                        stdout.flush()?;
                    }
                    Ok(())
                });
                // 还原失败也照报：便于对照拒绝原因
                let deck = (session.epoch(), session.deck_profile().cloned());
                if deck != shown_deck {
                    if !args.json
                        && let Some(profile) = &deck.1
                    {
                        writeln!(stdout, "{}", paint(&deck_line(profile), Some("96"), color))?;
                    }
                    shown_deck = deck;
                }
                match handled {
                    Ok(output) => {
                        if output.kind == TurnKind::Decision {
                            decisions += 1;
                        }
                        render(&mut stdout, &output, args.json, color)?;
                        report_health(output.turn, session.last_health());
                        if let Some(root) = &live_root {
                            ai_trace.observe(&output);
                            if output.view.turn.turn == output.view.turn.max_turn
                                && let Err(err) =
                                    ai_trace.flush(&output, &umaai::plugin_dir(root), ai_mode)
                            {
                                log::debug!("写 AI 决策标记失败：{err:#}");
                            }
                        }
                    }
                    Err(err) => {
                        // 真机档单帧失败不终止循环（等下一帧）；回放档累计后在结束时报错
                        errors += 1;
                        render_error(&mut stdout, args.json, &err)?;
                    }
                }
            }
            FrameKind::FinalScore => {
                finals += 1;
                match session.handle_final(&frame.contents) {
                    Ok(output) => render_final(&mut stdout, &output, args.json)?,
                    Err(err) => {
                        errors += 1;
                        render_error(&mut stdout, args.json, &err)?;
                    }
                }
            }
        }
    }

    if !args.json {
        eprintln!(
            "结束：处理 {frames} 帧（{decisions} 次决策 / {finals} 张终局帧），失败 {errors} 帧"
        );
    }
    if replay && errors > 0 {
        return Err(anyhow!("回放有 {errors} 帧处理失败"));
    }
    Ok(())
}

/// 生效档行：`卡组 12101 → 档 stamina_build`（构成按 速 / 耐 / 力 / 根 / 智卡数连写）
fn deck_line(profile: &DeckProfile) -> String {
    let comp = profile.comp.map_or_else(
        || "无法识别".to_string(),
        |comp| comp.iter().map(ToString::to_string).collect(),
    );
    format!("卡组 {comp} → 档 {}", profile.name)
}

/// 搜索开始前的分隔线与提示（面板之后、决策之前）
fn search_banner(color: bool) -> String {
    format!(
        "{}\n{}\n",
        paint(&"─".repeat(36), Some("90"), color),
        paint("AI计算中…", Some("96"), color)
    )
}

/// 搜索 rollout 健康度告警（**只走 stderr**，不动 stdout 面板与 JSON 契约）
///
/// 两条"失败"分开报：`failed` 是 rollout 真报错（与自选赛无关）；育成失败
/// （自选赛未达标）是合法终局，只提示样本被拉低。
fn report_health(turn: i32, health: Option<matsuri_core::RolloutHealth>) {
    let Some(health) = health else {
        return;
    };
    if health.is_clean() {
        return;
    }
    if health.failed > 0 {
        eprintln!(
            "警告：T{turn} 搜索有 {} 次 rollout 报错（计划 {} 次），该决策样本不足、排序可能不稳",
            health.failed, health.planned
        );
    }
    let rate = health.max_career_failed_rate();
    if rate > f64::EPSILON {
        eprintln!(
            "警告：T{turn} 搜索样本含育成失败（自选赛未达标）最高 {:.1}%，该候选期望分被拉低（自选赛截止回合属预期）",
            rate * 100.0
        );
    }
}

/// 渲染一帧的输出
fn render(
    stdout: &mut impl Write,
    output: &OnlineTurnOutput,
    json: bool,
    color: bool,
) -> Result<()> {
    if json {
        let payload = output.json_payload();
        writeln!(stdout, "{}", serde_json::to_string(&payload)?)?;
        if let Some(report) = &output.verify {
            // 验算表不能污染 stdout：JSON 模式下走 stderr
            eprint!("{}", render_verify(report));
        }
        stdout.flush()?;
        return Ok(());
    }
    match output.kind {
        TurnKind::Decision => render_decision(stdout, output, color)?,
        TurnKind::Skipped => {
            writeln!(
                stdout,
                "{}",
                paint(
                    &format!(
                        "T{} 跳过：{}",
                        output.turn,
                        output.skip_reason.as_deref().unwrap_or("—")
                    ),
                    Some("33"),
                    color
                )
            )?;
        }
    }
    // 跳过帧已有黄色跳过行说明原因，帧提示只在决策帧输出
    render_notes(stdout, output.kind, &output.notes)?;
    if let Some(report) = &output.verify {
        write!(stdout, "{}", render_verify(report))?;
    }
    stdout.flush()?;
    Ok(())
}

/// 帧提示：跳过帧不打印（黄色跳过行已经给出原因），决策帧照常输出
fn render_notes(stdout: &mut impl Write, kind: TurnKind, notes: &[String]) -> Result<()> {
    if kind != TurnKind::Decision {
        return Ok(());
    }
    for note in notes {
        writeln!(stdout, "  · 帧提示：{note}")?;
    }
    Ok(())
}

/// 决策候选展示上限（首选 + 其余；后续接配置 `[output] decision_top_n`）
const DECISION_TOP_N: usize = 5;

/// 极简决策输出：运气行 + 首选 / Top N（涕分差 + 终局五维 / PT 差）
fn render_decision(stdout: &mut impl Write, output: &OnlineTurnOutput, color: bool) -> Result<()> {
    let Some(record) = &output.record else {
        return Ok(());
    };
    let expected = output.summary.as_ref().map(|summary| {
        (
            summary.expected_score,
            summary.baseline_stdev,
            summary.expected_rank.as_str(),
        )
    });
    if let Some(snap) = &output.luck_p90 {
        render_luck_p90(
            stdout,
            output.turn,
            snap,
            &output.game.config.p90,
            expected,
            color,
        )?;
    }
    if let Some(report) = &output.inherit_eval {
        render_inherit_eval(stdout, report, color)?;
    }
    if let Some(fusion) = record
        .extra
        .as_ref()
        .and_then(|extra| extra.get("fusion"))
        .and_then(|fusion| fusion.as_str())
    {
        // 预设固定融合决策：蓝底亮黄，便于和普通提示区分
        writeln!(
            stdout,
            "{}",
            paint(
                &format!("[回合 {} 融合]{}", output.turn, fusion),
                Some("44;93"),
                color
            )
        )?;
    }
    // 事件决策前先回显「还原出来的事件」与各选项实际效果（帧可能没带 `story`，属性以本地数据为准）
    if record.kind == "event" {
        render_event_detail(stdout, output, color)?;
    }
    let kind = decision_kind_label(&record.kind);
    let top = "41;93";
    if let Some(summary) = &output.summary
        && !summary.candidates.is_empty()
    {
        let Some(chosen) = summary
            .candidates
            .iter()
            .find(|candidate| candidate.index == summary.chosen)
            .or_else(|| summary.candidates.first())
        else {
            return Ok(());
        };
        let display_base = summary.display_score_baseline();
        let chosen_display = summary.display_score(chosen);
        let top_delta = chosen_display - display_base;
        writeln!(
            stdout,
            "[回合 {} {}]{}",
            output.turn,
            kind,
            paint(
                &format!("首选：{} {top_delta:+.0}", chosen.description),
                Some(top),
                color
            )
        )?;
        let mut rest: Vec<&SearchCandidate> = summary
            .candidates
            .iter()
            .filter(|candidate| candidate.index != chosen.index)
            .collect();
        rest.sort_by(|a, b| b.score.total_cmp(&a.score));
        // 同一有效布局（801 硬约束后）只展示一次，避免同分方案占满 Top N
        let mut seen = std::collections::HashSet::new();
        seen.insert(chosen.description.clone());
        let mut rank = 2;
        for candidate in rest {
            if rank > DECISION_TOP_N || !seen.insert(candidate.description.clone()) {
                continue;
            }
            let candidate_display = summary.display_score(candidate);
            let diff = candidate_display - display_base;
            let resolution = resolution(chosen, candidate, summary.score_is_utility);
            let code = candidate_color(
                chosen_display,
                candidate_display,
                resolution,
                candidate.eliminated,
            );
            let line = format!(
                "#{}: {} {diff:+.0} ({})",
                rank,
                candidate.description,
                terminal_delta(candidate, chosen)
            );
            writeln!(stdout, "{}", paint(&line, Some(code), color))?;
            rank += 1;
        }
        return Ok(());
    }
    // 手写档 / 无搜索分：只报首选，不伪造候选分
    writeln!(
        stdout,
        "[回合 {} {}]{}",
        output.turn,
        kind,
        paint(&format!("首选：{}", record.action_desc), Some(top), color)
    )?;
    Ok(())
}

/// 决策类别中文名
fn decision_kind_label(kind: &str) -> &'static str {
    match kind {
        "train" => "训练",
        "race" => "比赛",
        "event" => "事件",
        "advice" => "教诲",
        _ => "决策",
    }
}

/// 事件回显：事件名 / id + 每个选项的实际效果（帧 `story` 有文本时附在「选项N」后）
///
/// 属性一律取**还原出的 `EventData`**（本仓数据），不读帧里的效果文本：插件只透传 id 时
/// 帧文本本来就没有，而两边的数值口径也可能不同。没有选项文本时退化成「选项1 / 选项2」。
fn render_event_detail(
    stdout: &mut impl Write,
    output: &OnlineTurnOutput,
    color: bool,
) -> Result<()> {
    let Some(event) = matsuri_ai::online::pending_event(&output.game) else {
        return Ok(());
    };
    if event.name.is_empty() {
        writeln!(stdout, "[回合 {} 事件]#{}", output.turn, event.id)?;
    } else {
        writeln!(
            stdout,
            "[回合 {} 事件]{} #{}",
            output.turn,
            paint(&event.name, Some("94"), color),
            event.id
        )?;
    }
    for (index, group) in event.choices.iter().enumerate() {
        let text = output
            .story_options
            .get(index)
            .map(String::as_str)
            .unwrap_or_default();
        let text = if text.is_empty() {
            String::new()
        } else {
            format!("（{text}）")
        };
        writeln!(
            stdout,
            "  选项{}{}：{}",
            index + 1,
            text,
            choice_effect_label(group)
        )?;
    }
    Ok(())
}

/// 在线继承事件（T30 / T54）实测算分紧凑摘要行
fn render_inherit_eval(
    stdout: &mut impl Write,
    report: &InheritEvalReport,
    color: bool,
) -> Result<()> {
    let total = report.total_score_delta.round() as i64;
    let total_code = if total < 0 {
        "31"
    } else if total < 300 {
        "33"
    } else if total < 800 {
        "32"
    } else {
        "92"
    };
    let stat_net = report.stat_score_delta.round() as i64;
    let sum_part = report.sum_score_delta.round() as i64;
    let pos_part = report.pos_score_delta.round() as i64;
    let limit_part = report.limit_score_delta.round() as i64;
    let skill_text = match &report.skill {
        Some(skill) => format!(
            "技能 {:+} [+{}技/+{}级]",
            skill.score_delta.round() as i64,
            skill.new_skill_count,
            skill.existing_hints_delta + skill.new_hints_delta,
        ),
        None => "技能 缺失".to_string(),
    };
    writeln!(
        stdout,
        "[回合 {} 继承]总盈亏：{}（五维和 {} vs {:.0}，五维净 {:+} [量{:+}/位{:+}]{}，{}）",
        report.turn,
        paint(&format!("{total:+}"), Some(total_code), color),
        report.five_status_sum,
        report.stat_sum_baseline,
        stat_net,
        sum_part,
        pos_part,
        if report.five_status_limit_delta.iter().any(|&d| d > 0) || limit_part != 0 {
            format!("，上限 {limit_part:+}")
        } else {
            String::new()
        },
        skill_text,
    )?;
    Ok(())
}

/// 将净局势排位 `rank_pct ∈ [0, 1]` 格式化为小白直觉文案：
/// 大于均值显示 `前 X%`，小于均值显示 `后 X%`，均值附近显示 `均值`。
fn format_rank_label(turn: i32, mid_entry: bool, rank_pct: f64) -> String {
    if mid_entry {
        return "需从T0开启".to_string();
    }
    if turn == 0 {
        return "开局".to_string();
    }
    let p = rank_pct.clamp(0.0, 1.0);
    if p > 0.5 {
        let top = (1.0 - p) * 100.0;
        if top >= 49.5 {
            "均值".to_string()
        } else if top < 0.1 {
            "前<0.1%".to_string()
        } else if top < 9.95 {
            format!("前{top:.1}%")
        } else {
            format!("前{top:.0}%")
        }
    } else if p < 0.5 {
        let bot = p * 100.0;
        if bot >= 49.5 {
            "均值".to_string()
        } else if bot < 0.1 {
            "后<0.1%".to_string()
        } else if bot < 9.95 {
            format!("后{bot:.1}%")
        } else {
            format!("后{bot:.0}%")
        }
    } else {
        "均值".to_string()
    }
}

/// 排位文案对应的直觉配色：前 10% 亮绿、>50% 绿、均值默认、后 25%~50% 黄、后 25% 红
fn rank_color(turn: i32, mid_entry: bool, rank_pct: f64) -> Option<&'static str> {
    if mid_entry || turn == 0 {
        return None;
    }
    let p = rank_pct.clamp(0.0, 1.0);
    if p >= 0.90 {
        Some("92")
    } else if p > 0.505 {
        Some("32")
    } else if p >= 0.495 {
        None
    } else if p >= 0.25 {
        Some("33")
    } else {
        Some("31")
    }
}

/// 相对模式排位早退红线文案（用于预警提示）
fn format_threshold_label(threshold: f64) -> String {
    let pct = (threshold * 100.0).clamp(0.0, 100.0);
    if pct >= 49.5 {
        "均值".to_string()
    } else if pct < 10.0 {
        format!("后{pct:.1}%")
    } else {
        format!("后{pct:.0}%")
    }
}

/// 早退档位中文短名
fn p90_mode_cn(mode: P90Mode) -> &'static str {
    match mode {
        P90Mode::Conservative => "稳健",
        P90Mode::Balanced => "均衡",
        P90Mode::Aggressive => "激进",
    }
}

/// 零漂移运气 + 小白排位 + 早退三态提示行
fn render_luck_p90(
    stdout: &mut impl Write,
    turn: i32,
    snap: &LuckP90Snapshot,
    p90: &P90Config,
    expected: Option<(f64, f64, &str)>,
    color: bool,
) -> Result<()> {
    let confirm_turns = p90.confirm_turns;
    let is_absolute = p90.target_score > 0.0;
    let total = snap.total_luck.round() as i64;
    let total_code = if total < 0 {
        "31"
    } else if total < 500 {
        "33"
    } else if total < 1500 {
        "32"
    } else {
        "92"
    };
    let delta = snap
        .delta_luck
        .map_or_else(|| "--".to_string(), |d| format!("{d:+.0}"));
    let skill = snap.total_skill.round() as i64;
    let rank_mid_entry = snap.mid_entry && !is_absolute;
    let rank_label = format_rank_label(turn, rank_mid_entry, snap.luck_rank_pct);
    let rank_painted = paint(
        &rank_label,
        rank_color(turn, rank_mid_entry, snap.luck_rank_pct),
        color,
    );
    let abs_part = if is_absolute {
        format!(
            ", 达标(>={:.1}k) {:.1}%",
            p90.target_score / 1000.0,
            snap.p90_prob * 100.0
        )
    } else {
        String::new()
    };
    let status_part = match snap.quit_status {
        QuitStatus::Ok => String::new(),
        QuitStatus::Warn { streak } => {
            let warn_text = match snap.quit_threshold {
                Some(th) if is_absolute => {
                    format!(
                        "[预警 {streak}/{confirm_turns}：达标率低于 {:.0}%]",
                        th * 100.0
                    )
                }
                Some(th) => format!(
                    "[预警 {streak}/{confirm_turns}：低于{}线 {}]",
                    p90_mode_cn(p90.mode),
                    format_threshold_label(th)
                ),
                None => format!("[预警 {streak}/{confirm_turns}]"),
            };
            format!(" {}", paint(&warn_text, Some("33"), color))
        }
        QuitStatus::Quit { reason } => {
            let detail = match reason {
                QuitReason::HardCareerFailed => "自选赛必败".to_string(),
                QuitReason::HardEventMissed { turn } => format!("T{turn}错失大成功"),
                QuitReason::LowP90Probability { streak } => {
                    if is_absolute {
                        format!("达标率过低({streak}/{confirm_turns})")
                    } else {
                        format!("排位过低({streak}/{confirm_turns})")
                    }
                }
            };
            format!(
                " {}",
                paint(&format!("[建议退出：{detail}]"), Some("93;41"), color)
            )
        }
    };
    let expected = expected
        .filter(|(_, stdev, _)| *stdev > 0.0)
        .map(|(score, stdev, rank)| {
            let score = paint(&format!("{score:.0}"), Some("96"), color);
            let tail = if rank.is_empty() {
                format!("（±{stdev:.0}）")
            } else {
                format!("（±{stdev:.0}，{}）", paint(rank, Some("96"), color))
            };
            format!(", 期望 {score}{tail}")
        })
        .unwrap_or_default();
    writeln!(
        stdout,
        "[回合 {} 运气]手气：{} ({}, 本轮 {}), 操作: {:+}{}{}{}",
        turn,
        rank_painted,
        paint(&format!("{total:+}"), Some(total_code), color),
        paint(&delta, Some("96"), color),
        skill,
        abs_part,
        expected,
        status_part,
    )?;
    Ok(())
}

/// 两候选差的 95% 分辨率（优先使用与展示分同量纲的 CRN 配对标准误，无配对数据时回落独立标准误合成）
fn resolution(chosen: &SearchCandidate, other: &SearchCandidate, score_is_utility: bool) -> f64 {
    if let Some(paired_se) = other.paired_se
        && paired_se.is_finite()
    {
        return 1.96 * paired_se;
    }
    let se = |candidate: &SearchCandidate| {
        if candidate.n <= 1 {
            0.0
        } else {
            let stdev = if score_is_utility {
                candidate.official_stdev
            } else {
                candidate.stdev
            };
            stdev / f64::from(candidate.n).sqrt()
        }
    };
    1.96 * se(chosen).hypot(se(other))
}

/// 候选颜色：
/// - 未淘汰且均值显著高于首选（`behind < -resolution`，D-ARC 翻选稳健备选）：青色 (`36`)
/// - 未淘汰且在配对 95% 分辨率内（`|behind| <= resolution`）：绿色 (`32`)
/// - 其余落后 <500（含已淘汰）：白色 (`37`)
/// - 其余落后 >=500（含已淘汰）：灰色 (`90`)
fn candidate_color(
    chosen_score: f64,
    candidate_score: f64,
    resolution: f64,
    eliminated: bool,
) -> &'static str {
    let behind = chosen_score - candidate_score;
    if !eliminated {
        if behind < -resolution {
            return "36";
        }
        if behind.abs() <= resolution {
            return "32";
        }
    }
    if behind < 500.0 { "37" } else { "90" }
}

/// 相对首选的终局五维 / PT 差
fn terminal_delta(candidate: &SearchCandidate, chosen: &SearchCandidate) -> String {
    const NAMES: [&str; 5] = ["速", "耐", "力", "根", "智"];
    let mut parts: Vec<String> = (0..5)
        .map(|axis| {
            format!(
                "{}{:+}",
                NAMES[axis],
                (candidate.five[axis] - chosen.five[axis]).round() as i64
            )
        })
        .collect();
    parts.push(format!("PT{:+}", (candidate.pt - chosen.pt).round() as i64));
    parts.join(" ")
}

/// 渲染终局帧（`type = final`）
fn render_final(stdout: &mut impl Write, output: &FinalTurnOutput, json: bool) -> Result<()> {
    if json {
        writeln!(stdout, "{}", serde_json::to_string(&output.json_payload())?)?;
    } else if output.accepted {
        writeln!(
            stdout,
            "【终局】T{} 评分 {} 档次 {}",
            output.turn,
            output.score.unwrap_or(0),
            output.rank.as_deref().unwrap_or("—")
        )?;
    } else {
        writeln!(
            stdout,
            "【终局】T{} 未接受：{}",
            output.turn,
            output.reason.as_deref().unwrap_or("—")
        )?;
    }
    stdout.flush()?;
    Ok(())
}

/// 单帧失败：JSON 档一行 `type = error`，人类档一行提示
fn render_error(stdout: &mut impl Write, json: bool, err: &anyhow::Error) -> Result<()> {
    let message = format!("{err:#}");
    if json {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&error_payload(&message))?
        )?;
    } else {
        writeln!(stdout, "帧处理失败：{message}")?;
    }
    stdout.flush()?;
    Ok(())
}

/// 训练验算表（7 项：速 / 耐 / 力 / 根 / 智 / PT / 体力）
fn render_verify(report: &matsuri_ai::TrainingReport) -> String {
    if report.rows.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "  ── 训练验算（帧真值 vs 还原预览；最大偏差 {}）──",
        report.max_abs_delta()
    );
    for row in &report.rows {
        let _ = writeln!(
            out,
            "   {}位{} cmd{} 帧 {:?} 预览 {:?} 差 {:?}",
            row.train,
            if row.keiko { "稽古" } else { "训练" },
            row.command_id,
            row.frame,
            row.preview,
            row.delta
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_rank_label_handles_all_ranges() {
        assert_eq!(format_rank_label(0, false, 0.50), "开局");
        assert_eq!(format_rank_label(20, true, 0.90), "需从T0开启");
        assert_eq!(format_rank_label(20, false, 0.50), "均值");
        assert_eq!(format_rank_label(20, false, 0.502), "均值");
        assert_eq!(format_rank_label(20, false, 0.497), "均值");
        assert_eq!(format_rank_label(20, false, 0.87), "前13%");
        assert_eq!(format_rank_label(20, false, 0.90), "前10%");
        assert_eq!(format_rank_label(20, false, 0.968), "前3.2%");
        assert_eq!(format_rank_label(20, false, 0.9995), "前<0.1%");
        assert_eq!(format_rank_label(20, false, 0.20), "后20%");
        assert_eq!(format_rank_label(20, false, 0.045), "后4.5%");
        assert_eq!(format_rank_label(20, false, 0.0005), "后<0.1%");
    }

    #[test]
    fn resolve_online_config_and_banner_follow_cli_args() {
        let data_dir = matsuri_core::testing::data_dir();
        let empty_overlay =
            std::env::temp_dir().join(format!("matsuri_cli_empty_overlay_{}", std::process::id()));
        std::fs::create_dir_all(&empty_overlay).expect("empty overlay");

        let default_args = Args::default();
        let cfg_default =
            resolve_online_config(&data_dir, &empty_overlay, &default_args).expect("default");
        assert!(cfg_default.search.apex.is_enabled());
        assert_eq!(cfg_default.p90.mode, P90Mode::Conservative);
        assert!(cfg_default.p90.enabled);
        let banner_apex = startup_banner(TrainerKind::Search, 8192, &cfg_default);
        assert!(banner_apex.contains("凸分模式"));
        assert!(banner_apex.contains("早退 稳健 25%→0%"));

        let darc_args = Args {
            objective: Some(CliObjective::Darc),
            p90_mode: Some(CliP90Mode::Balanced),
            ..Args::default()
        };
        let cfg_darc = resolve_online_config(&data_dir, &empty_overlay, &darc_args).expect("darc");
        assert!(!cfg_darc.search.apex.is_enabled());
        assert!(cfg_darc.search.darc.is_enabled());
        assert_eq!(cfg_darc.p90.mode, P90Mode::Balanced);
        let banner_darc = startup_banner(TrainerKind::Search, 8192, &cfg_darc);
        assert!(banner_darc.contains("常规模式"));
        assert!(banner_darc.contains("早退 均衡 50%→25%"));

        let off_args = Args {
            p90_mode: Some(CliP90Mode::Off),
            ..Args::default()
        };
        let cfg_off = resolve_online_config(&data_dir, &empty_overlay, &off_args).expect("off");
        assert!(!cfg_off.p90.enabled);
        assert!(startup_banner(TrainerKind::Search, 8192, &cfg_off).contains("早退 关闭"));
        assert!(!startup_banner(TrainerKind::Hand, 0, &cfg_default).contains("凸分模式"));
        let _ = std::fs::remove_dir_all(&empty_overlay);
    }

    #[test]
    fn render_luck_p90_formats_three_states_and_mid_entry() {
        let rel_cfg = P90Config {
            confirm_turns: 2,
            target_score: 0.0,
            mode: P90Mode::Conservative,
            ..P90Config::default()
        };
        let base = LuckP90Snapshot {
            delta_luck: Some(120.0),
            total_luck: 350.0,
            delta_skill: Some(60.0),
            total_skill: 480.0,
            total_regret: 120.0,
            luck_z: 0.65,
            luck_rank_pct: 0.87,
            p90_prob: 0.234,
            p90_z: 0.73,
            quit_threshold: Some(0.20),
            sigma_rem: 1200.0,
            mid_entry: false,
            quit_status: QuitStatus::Ok,
        };
        let mut out = Vec::new();
        render_luck_p90(
            &mut out,
            20,
            &base,
            &rel_cfg,
            Some((85000.0, 1800.0, "LG9")),
            false,
        )
        .expect("ok");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("手气：前13% (+350, 本轮 +120)"));
        assert!(
            text.contains("操作: +480"),
            "操作行直接展示 total_skill，不得二次减 regret: {text}"
        );
        assert!(!text.contains("Z=") && !text.contains("P90 "));
        assert!(text.contains("期望 85000（±1800，LG9）"));
        assert!(!text.contains("[预警") && !text.contains("[建议退出"));

        // Warn (with threshold hint)
        let warn = LuckP90Snapshot {
            luck_rank_pct: 0.18,
            quit_status: QuitStatus::Warn { streak: 1 },
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 21, &warn, &rel_cfg, None, true).expect("warn");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("后18%"));
        assert!(text.contains("\u{1b}[33m[预警 1/2：低于稳健线 后20%]\u{1b}[0m"));

        // Quit
        let quit = LuckP90Snapshot {
            luck_rank_pct: 0.15,
            quit_status: QuitStatus::Quit {
                reason: QuitReason::LowP90Probability { streak: 2 },
            },
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 22, &quit, &rel_cfg, None, true).expect("quit");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\u{1b}[93;41m[建议退出：排位过低(2/2)]\u{1b}[0m"));

        // Mid-entry degradation in relative mode
        let mid = LuckP90Snapshot {
            mid_entry: true,
            quit_threshold: None,
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 25, &mid, &rel_cfg, None, false).expect("mid");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("手气：需从T0开启"));

        // Absolute target_score > 0: mid_entry 不遮蔽目标达成率，文案显式带目标分
        let abs_cfg = P90Config {
            confirm_turns: 2,
            target_score: 86_500.0,
            ..P90Config::default()
        };
        let abs_quit = LuckP90Snapshot {
            mid_entry: true,
            quit_threshold: Some(0.01),
            quit_status: QuitStatus::Quit {
                reason: QuitReason::LowP90Probability { streak: 2 },
            },
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 25, &abs_quit, &abs_cfg, None, false).expect("abs mid");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("达标(>=86.5k) 23.4%"),
            "绝对目标分文案: {text}"
        );
        assert!(!text.contains("需从T0开启"));
        assert!(text.contains("[建议退出：达标率过低(2/2)]"));
    }
}
