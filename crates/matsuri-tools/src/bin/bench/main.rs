//! 性能测量入口：手写档整局 / 决策链分段 / 搜索固定根 / rollout 阶段拆分
//!
//! 用法（仓根执行，先 cargo build --release --offline -p matsuri-tools）：
//! - bench game --games 20 --seed 61444 --search-n 0  整局耗时 + 终局 CSV（手写档；缺省走配置 search_n=8192）
//! - 手写档默认按配置方案带 `distilled_{darc,apex}.toml` 蒸馏；`--no-distilled` 回到纯手写，`--distilled-policy <path>` 覆盖无搜索权重，`--rollout-distilled <path>` / `--rollout-advice-head <path>` 分别覆盖搜索档 rollout 普通/教诲权重
//! - bench rl-sample --games 1024 --seed 40000000 --temp 200 --out path.rlsamp  并行 Softmax 自博弈轨迹采样（紧凑二进制）
//! - bench rl-advice-sample --games 2048 --seed 40200000 --temp 150 --out path.rladv  教诲窗口并行 Softmax 自博弈轨迹采样（紧凑二进制）
//! - bench luck --games 20 --seed 73200 --search-n 2048 [--apex|--darc] [--assert-darc-deadzone] [--gate]
//!   MCTS 自博弈逐决策 expected_score，输出零漂移与 D-ARC 死区门禁
//! - bench micro --turn 32 --iters 2000            决策链分段 ns/op（含教诲分配热链）
//! - bench root --turn 32 --search-n 512 --repeat 3 固定根 FlatSearch 耗时 + 探针计数
//! - bench root --production --surface train|advice|event|all --turn 32 [--through-turn 40]
//!   固定根调用生产训练员；可用 `--scheme race`、`--darc` / `--no-darc`，每次调用独立复现
//!   可选 `--luck-z <z> [--luck-sigma-rem <s>]` 注入权威运气，用于覆盖正 λ 分支
//! - bench stages --turn 32                        单次 rollout 按阶段机拆分
//! - bench parts --turn 32 --iters 2000            Distribute / 事件管线单点 ns/op
//! - bench flat --turn 32 --rollouts 2048 --threads 24  平铺线程池 rollout（并行上限对照）
//! - bench allocs --turn 32 [--max-per-stage N] [--max-trainer-allocs N]  堆分配计数与红线门禁
//! - bench baseline [--name X] [--trainer ...]     复跑基线门禁（漂移非零退出）
//! - bench gate [--games 64] [--seed 30000000] [--search-n 128]  高收益快门禁（蒸馏正向 / 切单调 / Race+APEX 确定性）
//! - bench diverge --games 32 --seed 40000000 --search-n 512 --out logs/diverge/speed  搜索 vs 手写分歧聚类与终局归因采样
//! - bench advice-diag --games 10 --seed 42000000 --coarse-n 64 --fine-n 256 --out logs/advice_diag/default  全 120 教诲漏剪与 801 锁定诊断
//! - bench advice-coarse-audit --games 4 --truth-n 512 --lambda 0.25  P0-2 教诲两段粗筛 J/均值 Top-1/Top-3 召回率与遗憾离线审计
//! - bench prof <子命令> [原参数] --freq 997 --out SVG  pprof 火焰图 + 自耗时 TopN（需 `--features profile`）
//! - bench ... --matsuri-config <完整配置>  测卡 / 扫参专用：显式载入完整
//!   `matsuri_config.toml`（含 `[decks.*]` 变体），不读仓内默认层；玩家 CLI 不暴露该入口
//!
//! 测量纪律：双方同一 Release 构建、同一数据 / 配置；耗时只声明本机当轮。
//! 日志不装 logger，避免把诊断格式化的成本算进测量。

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::fs::File;
use std::hint::black_box;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use matsuri_core::game::Action;
use matsuri_core::luck::{DecisionInput, DecisionSurface, LuckTracker, P90Config, QuitStatus};
use matsuri_core::{
    ExternalLuck, MatsuriConfig, MatsuriData, MatsuriGame, MatsuriSearchTrainer, MatsuriTrainer,
    Qie, SearchSchemeKind, build_game_with_aptitude,
};
use matsuri_sim::baseline::judge;
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use umaai_core::gamedata::{EventChoice, EventData};
use umaai_core::{Data, Ill};
use umasim::game::{Game, Trainer};
use umasim::search::{FlatSearch, FlatSearchGame, NoTerminal};

/// 仓内数据根（相对仓根）
const DATA_ROOT: &str = "data";

/// 分配计数开关（只在 `bench allocs` 打开；关闭时每次分配多一次 Relaxed 读）
static COUNT_ALLOCS: AtomicBool = AtomicBool::new(false);
/// 累计分配次数
static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
/// 累计分配字节
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

/// 计数分配器：只包一层原子计数，基准测量时关闭
struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT_ALLOCS.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        // SAFETY: 转发给系统分配器，layout 由调用方保证有效
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 指针与 layout 来自匹配的 System.alloc
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNT_ALLOCS.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        // SAFETY: 转发给系统分配器，参数由调用方保证有效
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

/// 一局终局观测
struct Outcome {
    score: i32,
    pt: i32,
    /// 不计入 Hint 折算的实际 PT（skill_pt 字段）
    skill_pt: i32,
    turn: i32,
}

/// 装载数据与配置（每个测量进程一次）
struct Env {
    root: PathBuf,
    engine: umaai::Config,
    data: Arc<MatsuriData>,
    config: MatsuriConfig,
}

impl Env {
    /// 载入数据与配置。
    ///
    /// `--matsuri-config` 是**测卡 / 扫参专用**入口：给了就读显式完整配置，
    /// 不走仓内默认层。玩家终端 / online 不暴露这个入口，`[decks.*]` 的玩家覆盖
    /// 限制仍由 `MatsuriConfigOverlay` 保持。
    fn load(args: &[String]) -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .context("crate 目录上溯两级即仓根")?
            .to_path_buf();
        let data_root = root.join(DATA_ROOT);
        let static_data = Data::init(&data_root).context("引擎静态数据初始化失败")?;
        let mut engine =
            umaai::Config::load_with_overlay_file(&data_root, ".").context("载入引擎配置失败")?;
        if let Some(raw_cards) = parse_arg(args, "--cards") {
            let parsed: Vec<u32> = raw_cards
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.parse::<u32>()
                        .with_context(|| format!("--cards 非法卡号: {s}"))
                })
                .collect::<Result<Vec<_>>>()?;
            anyhow::ensure!(!parsed.is_empty(), "--cards 不能为空");
            engine.sim.cards = parsed;
        }
        let data = Arc::new(
            MatsuriData::load(&data_root)
                .context("载入剧本数据失败")?
                .with_card_skills(static_data),
        );
        let skip_distilled = args
            .iter()
            .any(|arg| arg == "--no-distilled" || arg == "--distilled-policy" || arg == "--policy");
        let skip_advice_head = args
            .iter()
            .any(|arg| arg == "--no-advice-head" || arg == "--advice-head");
        let config = match parse_arg(args, "--matsuri-config") {
            Some(path) => {
                let mut loaded =
                    MatsuriConfig::load_opts(&path, None, skip_distilled, skip_advice_head)
                        .with_context(|| format!("载入剧本配置失败: {path}"))?;
                if !skip_distilled && loaded.distilled.is_none() {
                    let fallback = data_root.join(loaded.distilled_file_name());
                    if fallback.exists() {
                        let policy = matsuri_core::DistilledPolicy::load_file(&fallback)
                            .with_context(|| {
                                format!("回退载入蒸馏权重失败: {}", fallback.display())
                            })?;
                        loaded.distilled = Some(Arc::new(policy));
                    }
                }
                if !skip_advice_head && loaded.advice_head.is_none() {
                    let fallback = data_root.join(loaded.advice_head_file_name());
                    if fallback.exists() {
                        let head =
                            matsuri_core::AdviceHead::load_file(&fallback).with_context(|| {
                                format!("回退载入教诲宏观头失败: {}", fallback.display())
                            })?;
                        loaded.advice_head = Some(Arc::new(head));
                    }
                }
                loaded
            }
            None => MatsuriConfig::load_with_overlay_file_opts(
                &data_root,
                ".",
                skip_distilled,
                skip_advice_head,
            )
            .context("载入剧本配置失败")?,
        };
        let comp = matsuri_core::deck_comp(&engine.sim.cards).context("卡组构成解析失败")?;
        let config = config.for_deck(comp);
        Ok(Self {
            root,
            engine,
            data,
            config,
        })
    }

    fn build(&self, config: &MatsuriConfig) -> Result<MatsuriGame> {
        build_game_with_aptitude(&self.engine, config, self.data.clone())
    }
}

/// 按 Runner 同序推进一局（规则主种子 = seed，决策流 = seed）
fn play(
    env: &Env,
    config: &MatsuriConfig,
    seed: u64,
    trainer: &impl Trainer<MatsuriGame>,
) -> Result<Outcome> {
    play_with_engine(env, &env.engine, config, seed, trainer)
}

/// 同 [`play`]，但允许换引擎配置（基线复跑要按档切马娘）
fn play_with_engine(
    env: &Env,
    engine: &umaai::Config,
    config: &MatsuriConfig,
    seed: u64,
    trainer: &impl Trainer<MatsuriGame>,
) -> Result<Outcome> {
    let mut game = build_game_with_aptitude(engine, config, env.data.clone())?;
    game.record_events = false;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_full_game(trainer, &mut rng)?;
    Ok(Outcome {
        score: game.calc_score()?,
        pt: game.uma().skill_pt,
        skill_pt: game.uma().skill_pt,
        turn: game.turn(),
    })
}

/// 捕获固定决策点（目标回合、至少含一个训练候选）的训练员包装
struct CaptureTrainer {
    inner: MatsuriTrainer,
    target: i32,
    slot: Mutex<Option<(MatsuriGame, Vec<Action>)>>,
}

impl CaptureTrainer {
    fn new(inner: MatsuriTrainer, target: i32) -> Self {
        Self {
            inner,
            target,
            slot: Mutex::new(None),
        }
    }

    fn take(&self) -> Option<(MatsuriGame, Vec<Action>)> {
        self.slot.lock().ok().and_then(|mut slot| slot.take())
    }
}

impl Trainer<MatsuriGame> for CaptureTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        if game.turn() == self.target
            && actions
                .iter()
                .any(|action| matches!(action, Action::Train(_)))
            && let Ok(mut slot) = self.slot.lock()
            && slot.is_none()
        {
            *slot = Some((game.clone(), actions.to_vec()));
        }
        self.inner.select_action(game, actions, rng)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.inner.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.inner.select_event_choice(game, event, choices, rng)
    }
}

/// 空决策训练员：永远选 0，用来把「引擎机制成本」与「训练员决策成本」拆开
struct NoOpTrainer;

impl Trainer<MatsuriGame> for NoOpTrainer {
    fn select_action(
        &self,
        _game: &MatsuriGame,
        _actions: &[Action],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        Ok(0)
    }

    fn select_choice(
        &self,
        _game: &MatsuriGame,
        _choices: &[Vec<EventChoice>],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        Ok(0)
    }

    fn select_event_choice(
        &self,
        _game: &MatsuriGame,
        _event: &EventData,
        _choices: &[Vec<EventChoice>],
        _rng: &mut StdRng,
    ) -> Result<usize> {
        Ok(0)
    }
}

/// 单次 rollout（与 FlatSearch::simulate_common 同序，可注入任意训练员）
fn rollout_with<T: Trainer<MatsuriGame>>(
    game: &MatsuriGame,
    action: &Action,
    seed: u64,
    trainer: &T,
    pt_favor_rate: f64,
) -> Result<f64> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut sim = game.fork_for_rollout(seed);
    sim.apply_root_action(action, &mut rng)?;
    while sim.next() {
        sim.run_stage(trainer, &mut rng)?;
    }
    sim.on_simulation_end(trainer, &mut rng)?;
    sim.search_score(pt_favor_rate)
}

/// 记录每次动作决策耗时的包装训练员（诊断 rollout 内成本分布用）
struct TimingTrainer {
    inner: MatsuriTrainer,
    log: Mutex<Vec<(i32, usize, u64, bool)>>,
}

impl TimingTrainer {
    fn new(inner: MatsuriTrainer) -> Self {
        Self {
            inner,
            log: Mutex::new(Vec::new()),
        }
    }

    fn rows(&self) -> Vec<(i32, usize, u64, bool)> {
        self.log.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl Trainer<MatsuriGame> for TimingTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_) | Action::ChooseFusion(_)));
        let started = Instant::now();
        let chosen = self.inner.select_action(game, actions, rng)?;
        if let Ok(mut log) = self.log.lock() {
            log.push((
                game.turn(),
                actions.len(),
                started.elapsed().as_nanos() as u64,
                is_advice,
            ));
        }
        Ok(chosen)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.inner.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let started = Instant::now();
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        if let Ok(mut log) = self.log.lock() {
            log.push((
                game.turn(),
                choices.len(),
                started.elapsed().as_nanos() as u64,
                false,
            ));
        }
        Ok(chosen)
    }
}

/// 手写推进到目标回合，返回该决策点的局面与候选
fn capture_root(
    env: &Env,
    config: &MatsuriConfig,
    seed: u64,
    turn: i32,
) -> Result<(MatsuriGame, Vec<Action>)> {
    let trainer = CaptureTrainer::new(MatsuriTrainer::new(config.clone()), turn);
    let mut game = env.build(config)?;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&trainer, &mut rng)?;
    while game.next() {
        if let Some(found) = trainer.take() {
            return Ok(found);
        }
        game.run_stage(&trainer, &mut rng)?;
    }
    bail!("手写推进未在 T{turn} 捕获到含训练候选的决策点")
}

/// 每轮迭代的耗时统计（纳秒 / 次）
fn bench<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    let started = Instant::now();
    for _ in 0..iters {
        f();
    }
    started.elapsed().as_nanos() as f64 / iters as f64
}

fn parse_arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn parse_usize(args: &[String], name: &str, default: usize) -> Result<usize> {
    match parse_arg(args, name) {
        Some(raw) => raw.parse().with_context(|| format!("{name} 非法: {raw}")),
        None => Ok(default),
    }
}

fn parse_i32(args: &[String], name: &str, default: i32) -> Result<i32> {
    match parse_arg(args, name) {
        Some(raw) => raw.parse().with_context(|| format!("{name} 非法: {raw}")),
        None => Ok(default),
    }
}

fn parse_f64_opt(args: &[String], name: &str) -> Result<Option<f64>> {
    match parse_arg(args, name) {
        Some(raw) => Ok(Some(
            raw.parse().with_context(|| format!("{name} 非法: {raw}"))?,
        )),
        None => Ok(None),
    }
}

fn parse_u64_opt(args: &[String], name: &str) -> Result<Option<u64>> {
    match parse_arg(args, name) {
        Some(raw) => Ok(Some(
            raw.parse().with_context(|| format!("{name} 非法: {raw}"))?,
        )),
        None => Ok(None),
    }
}

/// 解析探针可选的权威运气注入：给出 --luck-z 才注入，--luck-sigma-rem 跟随
fn parse_external_luck(args: &[String]) -> Result<Option<(f64, Option<f64>)>> {
    let z = parse_f64_opt(args, "--luck-z")?;
    let sigma_rem = parse_f64_opt(args, "--luck-sigma-rem")?;
    match (z, sigma_rem) {
        (None, None) => Ok(None),
        (None, Some(_)) => bail!("--luck-sigma-rem 需要与 --luck-z 同时给出"),
        (Some(z), sigma_rem) => {
            anyhow::ensure!(z.is_finite(), "--luck-z 必须是有限数（当前 {z}）");
            if let Some(sigma_rem) = sigma_rem {
                anyhow::ensure!(
                    sigma_rem.is_finite() && sigma_rem > 0.0,
                    "--luck-sigma-rem 必须是正有限数（当前 {sigma_rem}）"
                );
            }
            Ok(Some((z, sigma_rem)))
        }
    }
}

fn main() -> Result<()> {
    // 诊断开关关闭：diag! 连 format_args 都不执行
    umaai_core::diag::set_enabled(false);
    let args: Vec<String> = std::env::args().collect();
    let command = args.get(1).map(String::as_str).unwrap_or("game");
    let mut env = Env::load(&args)?;
    // 显式卡组档（扫参变体）：缺省按 comp 自动匹配
    if let Some(name) = parse_arg(&args, "--deck-profile") {
        env.config = env.config.for_profile(&name)?;
    }
    // 理想测试固定条件：缺省取 data 默认层，命令行可覆盖（马娘 / 切状态 / 心情盾层数）
    apply_fixture(&mut env, &args)?;
    match command {
        "game" => cmd_game(&env, &args),
        "luck" => cmd_luck(&env, &args),
        "distill" => cmd_distill(&env, &args),
        "rl-sample" => cmd_rl_sample(&env, &args),
        "rl-advice-sample" => cmd_rl_advice_sample(&env, &args),
        "micro" => cmd_micro(&env, &args),
        "root" => cmd_root(&env, &args),
        "trace" => cmd_trace(&env, &args),
        "stages" => cmd_stages(&env, &args),
        "flat" => cmd_flat(&env, &args),
        "parts" => cmd_parts(&env, &args),
        "allocs" => cmd_allocs(&env, &args),
        "baseline" => cmd_baseline(&env, &args),
        "gate" => cmd_gate(&env, &args),
        "diverge" => cmd_diverge(&env, &args),
        "advice-diag" => cmd_advice_diag(&env, &args),
        "advice-coarse-audit" => cmd_advice_coarse_audit(&env, &args),
        #[cfg(feature = "profile")]
        "prof" => prof::cmd_prof(&env, &args),
        other => bail!(
            "未知子命令: {other}（可选 game / luck / distill / rl-sample / rl-advice-sample / diverge / advice-diag / advice-coarse-audit / micro / root / trace / stages / parts / flat / allocs / baseline / gate）"
        ),
    }
}

/// 切状态的显示名（CSV 头用）
fn qie_name(qie: Qie) -> &'static str {
    match qie {
        Qie::None => "none",
        Qie::Xiaoqie => "xiaoqie",
        Qie::Qiezhe => "qiezhe",
    }
}

/// 理想测试固定条件的命令行覆盖：`--uma` / `--qie` / `--shield`
///
/// 缺省取 `data/` 默认层（马娘 105902、小切、心情盾 2 层）。只改本进程内存中的配置，
/// 不写回文件；所有子命令共用同一入口，保证同一次测量里条件一致。
fn apply_fixture(env: &mut Env, args: &[String]) -> Result<()> {
    if let Some(raw) = parse_arg(args, "--uma") {
        env.engine.sim.uma = raw.parse().with_context(|| format!("--uma 非法: {raw}"))?;
    }
    if let Some(raw) = parse_arg(args, "--qie") {
        env.config.pre.qie = match raw.as_str() {
            "none" => Qie::None,
            "xiaoqie" => Qie::Xiaoqie,
            "qiezhe" => Qie::Qiezhe,
            other => bail!("--qie 只能取 none / xiaoqie / qiezhe（收到 {other}）"),
        };
    }
    if let Some(raw) = parse_arg(args, "--shield") {
        env.config.pre.positive_thinking = raw
            .parse()
            .with_context(|| format!("--shield 非法: {raw}"))?;
    }
    Ok(())
}
mod advice;
mod allocs;
mod baseline;
mod distill;
mod diverge;
mod game;
mod luck;
mod micro;
mod production;
#[cfg(feature = "profile")]
mod prof;
mod rl_advice_sample;
mod rl_sample;

use advice::*;
use allocs::*;
use baseline::*;
use distill::*;
use diverge::*;
use game::*;
use luck::*;
use micro::*;
use production::*;
use rl_advice_sample::*;
use rl_sample::*;
