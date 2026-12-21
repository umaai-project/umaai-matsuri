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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use matsuri_ai::output::{FinalTurnOutput, OnlineTurnOutput};
use matsuri_ai::{
    DeckProfile, FrameSource, OnlineSession, TrainerKind, TurnKind, connected_payload,
    error_payload, resolve_live_root,
};
use matsuri_core::luck::{LuckP90Snapshot, P90Config, QuitReason, QuitStatus};
use matsuri_core::{MatsuriConfig, MatsuriData, SearchCandidate};
use umaai::{Config, FrameKind};
use umaai_cli::render::term;
use umaai_core::Data;

use crate::ai_trace::AiTrace;
use crate::logging;
use crate::panel::{BoardPanel, choice_effect_label, paint};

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
    /// stdout 每行一条 JSON（日志与面板走 stderr）
    #[arg(long)]
    pub json: bool,
    /// 附训练验算表（帧真值 vs 还原态预览）
    #[arg(long = "verify-training")]
    pub verify: bool,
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
        MatsuriConfig::load_with_overlay_file(crate::DATA_ROOT, ".").context("载入剧本配置失败")?;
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
        eprintln!(
            "在线档：训练员 {}（[search].search_n = {search_n}；0 = 手写）",
            if trainer.is_search() {
                "search"
            } else {
                "matsuri"
            }
        );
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

/// 零漂移运气 + P90 早期重开三态提示行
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
    let p90_part = if is_absolute {
        format!(
            "达标(>={:.1}k) {:.1}%",
            p90.target_score / 1000.0,
            snap.p90_prob * 100.0
        )
    } else if snap.mid_entry {
        "P90需从T0开启".to_string()
    } else {
        format!("P90 {:.1}%", snap.p90_prob * 100.0)
    };
    let status_part = match snap.quit_status {
        QuitStatus::Ok => String::new(),
        QuitStatus::Warn { streak } => format!(
            " {}",
            paint(
                &format!("[预警 {streak}/{confirm_turns}]"),
                Some("33"),
                color
            )
        ),
        QuitStatus::Quit { reason } => {
            let detail = match reason {
                QuitReason::HardCareerFailed => "自选赛必败".to_string(),
                QuitReason::HardEventMissed { turn } => format!("T{turn}错失大成功"),
                QuitReason::LowP90Probability { streak } => {
                    if is_absolute {
                        format!("达标率过低({streak}/{confirm_turns})")
                    } else {
                        format!("P90过低({streak}/{confirm_turns})")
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
            format!(", 期望 {score} {tail}")
        })
        .unwrap_or_default();
    writeln!(
        stdout,
        "[回合 {} 运气]纯运气：{} (Z={:+.2}), 本轮: {}, 操作: {:+}, {}{}{}",
        turn,
        paint(&format!("{total:+}"), Some(total_code), color),
        snap.luck_z,
        paint(&delta, Some("96"), color),
        skill,
        p90_part,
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
    use super::{
        DeckProfile, OnlineTurnOutput, SearchCandidate, TurnKind, candidate_color, deck_line,
        render_decision, render_notes, resolution,
    };

    /// 生效档行：构成按五类卡数连写；算不出时标「无法识别」
    #[test]
    fn deck_line_shows_comp_and_profile() {
        let profile = DeckProfile {
            comp: Some([1, 2, 1, 0, 1]),
            name: "stamina_build".to_string(),
        };
        assert_eq!(deck_line(&profile), "卡组 12101 → 档 stamina_build");
        let unknown = DeckProfile {
            comp: None,
            name: "default".to_string(),
        };
        assert_eq!(deck_line(&unknown), "卡组 无法识别 → 档 default");
    }

    /// 跳过帧已有黄色跳过行：帧提示只在决策帧输出
    #[test]
    fn render_notes_only_on_decision() {
        let notes = vec![
            "EventSkipped { id: 501099715 }".to_string(),
            "storyId 未收录".to_string(),
        ];
        let mut skipped = Vec::new();
        render_notes(&mut skipped, TurnKind::Skipped, &notes).expect("渲染帧提示");
        assert!(
            String::from_utf8(skipped).expect("utf8").is_empty(),
            "跳过帧不应再打印帧提示"
        );

        let mut decision = Vec::new();
        render_notes(&mut decision, TurnKind::Decision, &notes).expect("渲染帧提示");
        assert_eq!(
            String::from_utf8(decision).expect("utf8"),
            "  · 帧提示：EventSkipped { id: 501099715 }\n  · 帧提示：storyId 未收录\n"
        );
    }

    #[test]
    fn candidate_color_four_tiers_and_eliminated_guard() {
        // 未淘汰四色分支
        assert_eq!(
            candidate_color(1000.0, 1100.0, 60.0, false),
            "36",
            "未淘汰且均值显著高于首选应标青"
        );
        assert_eq!(
            candidate_color(1000.0, 1050.0, 60.0, false),
            "32",
            "未淘汰且高出但在分辨率内应标绿"
        );
        assert_eq!(
            candidate_color(1000.0, 950.0, 60.0, false),
            "32",
            "未淘汰且落后但在分辨率内应标绿"
        );
        assert_eq!(
            candidate_color(1000.0, 700.0, 50.0, false),
            "37",
            "落后 <500 白色"
        );
        assert_eq!(
            candidate_color(1000.0, 400.0, 50.0, false),
            "90",
            "落后 >=500 灰色"
        );
        assert_eq!(
            candidate_color(1000.0, 500.0, 50.0, false),
            "90",
            "边界 500 归灰"
        );

        // 已淘汰禁绿禁青：即使落在分辨率内或均值更高也只走白/灰
        assert_eq!(
            candidate_color(1000.0, 960.0, 60.0, true),
            "37",
            "已淘汰落在分辨率内必须禁绿归白"
        );
        assert_eq!(
            candidate_color(1000.0, 1100.0, 60.0, true),
            "37",
            "已淘汰均值更高亦不得标青"
        );
        assert_eq!(
            candidate_color(1000.0, 450.0, 60.0, true),
            "90",
            "已淘汰且落后 >=500 归灰"
        );
    }

    #[test]
    fn resolution_prefers_paired_se_and_falls_back_to_unpaired() {
        let mk = |stdev: f64, n: u32, paired_se: Option<f64>| SearchCandidate {
            index: 0,
            description: "x".to_string(),
            score: 80_000.0,
            stdev,
            n,
            five: [0.0; 5],
            pt: 0.0,
            official_score: 80_000.0,
            official_stdev: stdev,
            career_failed_rate: 0.0,
            paired_se,
            eliminated: false,
        };
        let chosen = mk(1600.0, 64, None);
        let paired = mk(1600.0, 64, Some(25.0));
        assert!(
            (resolution(&chosen, &paired, false) - 1.96 * 25.0).abs() < 1e-9,
            "有有限 paired_se 时优先使用 1.96 * paired_se"
        );

        let unpaired = mk(1600.0, 64, None);
        let expected_unpaired = 1.96 * 200.0_f64.hypot(200.0);
        assert!(
            (resolution(&chosen, &unpaired, false) - expected_unpaired).abs() < 1e-9,
            "无 paired_se 时回落独立标准误合成"
        );

        let non_finite = mk(1600.0, 64, Some(f64::NAN));
        assert!(
            (resolution(&chosen, &non_finite, false) - expected_unpaired).abs() < 1e-9,
            "非有限 paired_se 回落独立标准误合成"
        );
    }

    #[test]
    fn render_decision_uses_display_baseline_for_events() {
        use matsuri_core::SearchSummary;

        let mk_cand = |index: usize, desc: &str, score: f64| SearchCandidate {
            index,
            description: desc.to_string(),
            score,
            stdev: 1000.0,
            n: 128,
            five: [0.0; 5],
            pt: 0.0,
            official_score: score,
            official_stdev: 1000.0,
            career_failed_rate: 0.0,
            paired_se: Some(20.0),
            eliminated: false,
        };
        let mk_output =
            |chosen_score: f64, other_score: f64, baseline: f64, display_baseline: Option<f64>| {
                let game = matsuri_core::testing::sample_game();
                let view = game.view();
                let record = umaai::DecisionRecord {
                    kind: "event".to_string(),
                    action_index: 0,
                    action_desc: "选项1".to_string(),
                    candidates: Vec::new(),
                    extra: None,
                };
                let summary = SearchSummary {
                    candidates: vec![
                        mk_cand(0, "选项1", chosen_score),
                        mk_cand(1, "选项2", other_score),
                    ],
                    chosen: 0,
                    hand_index: 0,
                    chosen_unbiased_official_score: None,
                    baseline,
                    baseline_stdev: 1000.0,
                    expected_score: chosen_score,
                    expected_rank: "LG9".to_string(),
                    display_baseline,
                    darc: None,
                    score_is_utility: false,
                };
                OnlineTurnOutput {
                    turn: 15,
                    epoch: 1,
                    scenario: "matsuri".to_string(),
                    frame_digest: 1,
                    story_id: None,
                    story_options: Vec::new(),
                    kind: TurnKind::Decision,
                    record: Some(record),
                    skip_reason: None,
                    notes: Vec::new(),
                    view,
                    search_backed: true,
                    verify: None,
                    game,
                    actions: Vec::new(),
                    candidate_scores: Vec::new(),
                    summary: Some(summary),
                    luck_p90: None,
                }
            };

        // 正收益事件：以 display_baseline (no-op) 为 0 锚点，首选与次选均呈正值且保持真实分差 200
        let pos = mk_output(80_300.0, 80_100.0, 80_200.0, Some(80_000.0));
        let mut out = Vec::new();
        render_decision(&mut out, &pos, false).expect("render pos");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("首选：选项1 +300"), "正收益首选: {text}");
        assert!(text.contains("#2: 选项2 +100"), "正收益次选: {text}");

        // 纯负面事件：首选与次选均呈负值且保持真实分差 200
        let neg = mk_output(79_900.0, 79_700.0, 79_800.0, Some(80_000.0));
        let mut out = Vec::new();
        render_decision(&mut out, &neg, false).expect("render neg");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("首选：选项1 -100"), "负收益首选: {text}");
        assert!(text.contains("#2: 选项2 -300"), "负收益次选: {text}");

        // 无 display_baseline 时回落 summary.baseline
        let fallback = mk_output(80_300.0, 80_100.0, 80_200.0, None);
        let mut out = Vec::new();
        render_decision(&mut out, &fallback, false).expect("render fallback");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("首选：选项1 +100"), "回落基线首选: {text}");
        assert!(text.contains("#2: 选项2 -100"), "回落基线次选: {text}");
    }

    #[test]
    fn render_decision_uses_official_scores_in_sau_mode() {
        use matsuri_core::SearchSummary;

        let mk_cand = |index: usize, desc: &str, utility: f64, official: f64| SearchCandidate {
            index,
            description: desc.to_string(),
            score: utility,
            stdev: 0.5,
            n: 128,
            five: [0.0; 5],
            pt: 0.0,
            official_score: official,
            official_stdev: 1000.0,
            career_failed_rate: 0.0,
            paired_se: None,
            eliminated: false,
        };
        let game = matsuri_core::testing::sample_game();
        let view = game.view();
        let record = umaai::DecisionRecord {
            kind: "event".to_string(),
            action_index: 0,
            action_desc: "选项1".to_string(),
            candidates: Vec::new(),
            extra: None,
        };
        let summary = SearchSummary {
            candidates: vec![
                mk_cand(0, "选项1", 120.0, 80_200.0),
                mk_cand(1, "选项2", 110.0, 80_100.0),
            ],
            chosen: 0,
            hand_index: 0,
            chosen_unbiased_official_score: None,
            baseline: 115.0,
            baseline_stdev: 1000.0,
            expected_score: 80_150.0,
            expected_rank: "LG9".to_string(),
            display_baseline: None,
            darc: None,
            score_is_utility: true,
        };
        let output = OnlineTurnOutput {
            turn: 15,
            epoch: 1,
            scenario: "matsuri".to_string(),
            frame_digest: 1,
            story_id: None,
            story_options: Vec::new(),
            kind: TurnKind::Decision,
            record: Some(record),
            skip_reason: None,
            notes: Vec::new(),
            view,
            search_backed: true,
            verify: None,
            game,
            actions: Vec::new(),
            candidate_scores: Vec::new(),
            summary: Some(summary),
            luck_p90: None,
        };
        let mut out = Vec::new();
        render_decision(&mut out, &output, false).expect("render sau");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("首选：选项1 +50"),
            "SAU 首选按官方分差: {text}"
        );
        assert!(text.contains("#2: 选项2 -50"), "SAU 次选按官方分差: {text}");
    }

    #[test]
    fn render_luck_p90_formats_three_states_and_mid_entry() {
        use super::{LuckP90Snapshot, P90Config, QuitReason, QuitStatus, render_luck_p90};
        let rel_cfg = P90Config {
            confirm_turns: 2,
            target_score: 0.0,
            ..P90Config::default()
        };
        let base = LuckP90Snapshot {
            delta_luck: Some(120.0),
            total_luck: 350.0,
            delta_skill: Some(60.0),
            total_skill: 480.0,
            total_regret: 120.0,
            luck_z: 0.65,
            p90_prob: 0.234,
            p90_z: 0.73,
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
        assert!(text.contains("纯运气：+350 (Z=+0.65)"));
        assert!(
            text.contains("操作: +480"),
            "操作行直接展示 total_skill，不得二次减 regret: {text}"
        );
        assert!(!text.contains("技巧:"));
        assert!(text.contains("P90 23.4%"));
        assert!(!text.contains("[预警") && !text.contains("[建议退出"));

        // Warn
        let warn = LuckP90Snapshot {
            quit_status: QuitStatus::Warn { streak: 1 },
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 21, &warn, &rel_cfg, None, true).expect("warn");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\u{1b}[33m[预警 1/2]\u{1b}[0m"));

        // Quit
        let quit = LuckP90Snapshot {
            quit_status: QuitStatus::Quit {
                reason: QuitReason::LowP90Probability { streak: 2 },
            },
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 22, &quit, &rel_cfg, None, true).expect("quit");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\u{1b}[93;41m[建议退出：P90过低(2/2)]\u{1b}[0m"));

        // Mid-entry degradation in relative mode
        let mid = LuckP90Snapshot {
            mid_entry: true,
            ..base
        };
        let mut out = Vec::new();
        render_luck_p90(&mut out, 25, &mid, &rel_cfg, None, false).expect("mid");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("P90需从T0开启"));

        // Absolute target_score > 0: mid_entry 不应遮蔽目标达成率，文案显式带目标分
        let abs_cfg = P90Config {
            confirm_turns: 2,
            target_score: 86_500.0,
            ..P90Config::default()
        };
        let abs_quit = LuckP90Snapshot {
            mid_entry: true,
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
        assert!(!text.contains("P90需从T0开启"));
        assert!(text.contains("[建议退出：达标率过低(2/2)]"));
    }

    #[test]
    fn resolution_uses_paired_se_in_apex_and_falls_back_in_sau() {
        let mk = |official_stdev: f64, paired_se: Option<f64>| SearchCandidate {
            index: 0,
            description: String::new(),
            score: 1.0,
            stdev: 0.2,
            n: 100,
            five: [0.0; 5],
            pt: 0.0,
            official_score: 85_000.0,
            official_stdev,
            career_failed_rate: 0.0,
            paired_se,
            eliminated: false,
        };
        let chosen = mk(1000.0, None);
        // APEX（pt=1.0）有官方分 paired_se 时优先使用 CRN 配对分辨率
        let apex_other = mk(1000.0, Some(45.0));
        let res_apex = super::resolution(&chosen, &apex_other, true);
        assert!((res_apex - 1.96 * 45.0).abs() < 1e-9);

        // SAU 等不可逆效用模式 paired_se=None 时回落 official_stdev 独立合成（不用效用 stdev）
        let sau_other = mk(1000.0, None);
        let res_sau = super::resolution(&chosen, &sau_other, true);
        let expected_ind = 1.96 * (100.0_f64).hypot(100.0);
        assert!((res_sau - expected_ind).abs() < 1e-9);
    }
}
