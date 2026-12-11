//! 性能测量入口：手写档整局 / 决策链分段 / 搜索固定根 / rollout 阶段拆分
//!
//! 用法（仓根执行，先 cargo build --release --offline -p matsuri-tools）：
//! - bench game --games 20 --seed 61444 --search-n 0  整局耗时 + 终局 CSV（手写档；缺省走配置 search_n=8192）
//! - 手写档默认带 `distilled.toml` 蒸馏；`--no-distilled` 回到纯手写，`--distilled-policy <json>` 覆盖权重
//! - bench luck --games 20 --seed 73200 --search-n 2048 [--assert-darc-deadzone] [--gate]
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
//! - bench gate [--games 64] [--seed 30000000] [--search-n 128]  高收益快门禁（蒸馏正向 / 切单调 / Race+D-ARC 确定性）
//! - bench diverge --games 32 --seed 40000000 --search-n 512 --out logs/diverge/speed  搜索 vs 手写分歧聚类与终局归因采样
//! - bench advice-diag --games 10 --seed 42000000 --coarse-n 64 --fine-n 256 --out logs/advice_diag/default  全 120 教诲漏剪与 801 锁定诊断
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
        let config = match parse_arg(args, "--matsuri-config") {
            Some(path) => {
                let mut loaded = MatsuriConfig::load(&path, None)
                    .with_context(|| format!("载入剧本配置失败: {path}"))?;
                if loaded.distilled.is_none() {
                    let fallback = data_root.join(matsuri_core::config::DISTILLED_FILE);
                    if fallback.exists() {
                        let policy = matsuri_core::DistilledPolicy::load_file(&fallback)
                            .with_context(|| {
                                format!("回退载入蒸馏权重失败: {}", fallback.display())
                            })?;
                        loaded.distilled = Some(Arc::new(policy));
                    }
                }
                if loaded.advice_head.is_none() {
                    let fallback = data_root.join(matsuri_core::ADVICE_HEAD_FILE);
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
            None => MatsuriConfig::load_with_overlay_file(&data_root, ".")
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
        score: game.uma().calc_score()?,
        pt: game.uma().total_pt()?,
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
        #[cfg(feature = "profile")]
        "prof" => prof::cmd_prof(&env, &args),
        other => bail!(
            "未知子命令: {other}（可选 game / luck / distill / diverge / advice-diag / micro / root / trace / stages / parts / flat / allocs / baseline / gate）"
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

/// 基线复跑：`bench baseline [--name a-normal] [--trainer hand|search|both] [--games N]`
///
/// 读仓根 `benchmark/baselines/*.json`，按档内的马娘 / 切状态 / 心情盾 / 搜索参数复跑，再按
/// 合并标准误与相对容差判定。任一档漂移即以非零退出码返回，便于 CI 当门禁用。
fn cmd_baseline(env: &Env, args: &[String]) -> Result<()> {
    let only = parse_arg(args, "--name");
    let games = parse_usize(args, "--games", 0)?;
    let sigma = parse_arg(args, "--sigma")
        .map(|v| v.parse::<f64>())
        .transpose()
        .with_context(|| "--sigma 非法")?
        .unwrap_or(3.0);
    let rel = parse_arg(args, "--rel")
        .map(|v| v.parse::<f64>())
        .transpose()
        .with_context(|| "--rel 非法")?
        .unwrap_or(0.01);
    let want = parse_arg(args, "--trainer").unwrap_or_else(|| "both".to_string());

    let dir = env.root.join("benchmark").join("baselines");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| format!("读取基线目录失败: {}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .filter(|path| path.file_name().and_then(|s| s.to_str()) != Some("README.json"))
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("{} 下没有基线文件", dir.display());
    }

    let mut failed = 0;
    for path in files {
        let case = matsuri_sim::baseline::Case::load(&path)?;
        if only.as_deref().is_some_and(|name| name != case.name) {
            continue;
        }
        println!(
            "# 基线 {} uma={} qie={} shield={}（{}）",
            case.name, case.uma, case.qie, case.shield, case.note
        );
        println!(
            "trainer,search_n,games,score_mean,score_sd,score_delta,score_allow,pt_mean,pt_sd,skill_pt_mean,skill_pt_sd,pt_delta,pt_allow,verdict"
        );
        for record in &case.records {
            let run_search = match want.as_str() {
                "both" => true,
                "search" => record.search_n > 0,
                "hand" | "handwritten" => record.search_n == 0,
                other => bail!("--trainer 只能取 hand / search / both（收到 {other}）"),
            };
            if !run_search {
                continue;
            }
            let n = if games > 0 { games } else { record.games };
            let mut config = env.config.clone();
            config.search.search_n = record.search_n;
            config.pre.qie = match case.qie.as_str() {
                "none" => Qie::None,
                "xiaoqie" => Qie::Xiaoqie,
                "qiezhe" => Qie::Qiezhe,
                other => bail!("基线 {} 的 qie 非法: {other}", case.name),
            };
            config.pre.positive_thinking = case.shield;
            let mut engine = env.engine.clone();
            engine.sim.uma = case.uma;
            let started = Instant::now();
            let samples: Vec<(i32, i32, i32)> = if record.search_n > 0 {
                let trainer = MatsuriSearchTrainer::new(
                    config.clone(),
                    engine.search.clone().with_search_n(record.search_n),
                )?;
                (0..n)
                    .map(|i| {
                        let outcome = play_with_engine(
                            env,
                            &engine,
                            &config,
                            record.seed0 + i as u64,
                            &trainer,
                        )?;
                        Ok((outcome.score, outcome.pt, outcome.skill_pt))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                let trainer = MatsuriTrainer::new(config.clone());
                (0..n)
                    .map(|i| {
                        let outcome = play_with_engine(
                            env,
                            &engine,
                            &config,
                            record.seed0 + i as u64,
                            &trainer,
                        )?;
                        Ok((outcome.score, outcome.pt, outcome.skill_pt))
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            let pairs: Vec<(i32, i32)> = samples.iter().map(|(s, p, _)| (*s, *p)).collect();
            let skills: Vec<f64> = samples.iter().map(|(_, _, k)| f64::from(*k)).collect();
            let verdict = judge(record, &pairs, sigma, rel);
            let score: Vec<f64> = samples.iter().map(|(s, _, _)| f64::from(*s)).collect();
            let pts: Vec<f64> = samples.iter().map(|(_, p, _)| f64::from(*p)).collect();
            println!(
                "{},{},{},{:.1},{:.1},{:+.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:+.1},{:.1},{}（{:.1}s）",
                record.trainer,
                record.search_n,
                n,
                umaai_core::stats::mean(&score),
                umaai_core::stats::stdev(&score),
                verdict.score_delta,
                verdict.score_allow,
                umaai_core::stats::mean(&pts),
                umaai_core::stats::stdev(&pts),
                umaai_core::stats::mean(&skills),
                umaai_core::stats::stdev(&skills),
                verdict.pt_delta,
                verdict.pt_allow,
                if verdict.ok { "OK" } else { "DRIFT" },
                started.elapsed().as_secs_f64()
            );
            if !verdict.ok {
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} 条基线漂移");
    }
    Ok(())
}

/// 统计 `bench game` 搜索模式下各决策面（Train / Advice / Event）的计划 rollout 数与决策次数
struct SearchRolloutCounter {
    inner: MatsuriSearchTrainer,
    scheme: SearchSchemeKind,
    search_n: usize,
    train_calls: AtomicU64,
    train_rollouts: AtomicU64,
    advice_calls: AtomicU64,
    advice_rollouts: AtomicU64,
    fusion_calls: AtomicU64,
    fusion_rollouts: AtomicU64,
    event_calls: AtomicU64,
    event_rollouts: AtomicU64,
    fusion_picks: Mutex<std::collections::BTreeMap<(i32, String), usize>>,
}

impl SearchRolloutCounter {
    fn new(inner: MatsuriSearchTrainer, scheme: SearchSchemeKind, search_n: usize) -> Self {
        Self {
            inner,
            scheme,
            search_n,
            train_calls: AtomicU64::new(0),
            train_rollouts: AtomicU64::new(0),
            advice_calls: AtomicU64::new(0),
            advice_rollouts: AtomicU64::new(0),
            fusion_calls: AtomicU64::new(0),
            fusion_rollouts: AtomicU64::new(0),
            event_calls: AtomicU64::new(0),
            event_rollouts: AtomicU64::new(0),
            fusion_picks: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    fn print_summary(&self, total_games: usize) {
        let g = total_games.max(1) as f64;
        let tc = self.train_calls.load(Ordering::Relaxed);
        let tr = self.train_rollouts.load(Ordering::Relaxed);
        let ac = self.advice_calls.load(Ordering::Relaxed);
        let ar = self.advice_rollouts.load(Ordering::Relaxed);
        let fc = self.fusion_calls.load(Ordering::Relaxed);
        let fr = self.fusion_rollouts.load(Ordering::Relaxed);
        let ec = self.event_calls.load(Ordering::Relaxed);
        let er = self.event_rollouts.load(Ordering::Relaxed);
        let tot = tr + ar + fr + er;
        if fc > 0 {
            println!(
                "# rollouts_per_game={:.1} train={:.1}({:.1}c) advice={:.1}({:.1}c) fusion={:.1}({:.1}c) event={:.1}({:.1}c)",
                tot as f64 / g,
                tr as f64 / g,
                tc as f64 / g,
                ar as f64 / g,
                ac as f64 / g,
                fr as f64 / g,
                fc as f64 / g,
                er as f64 / g,
                ec as f64 / g,
            );
            if let Ok(picks) = self.fusion_picks.lock() {
                for turn in [23, 47] {
                    let mut rows: Vec<(&str, usize)> = picks
                        .iter()
                        .filter(|((t, _), _)| *t == turn)
                        .map(|((_, label), &cnt)| (label.as_str(), cnt))
                        .collect();
                    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                    if !rows.is_empty() {
                        let summary: Vec<String> = rows
                            .into_iter()
                            .take(6)
                            .map(|(lbl, cnt)| format!("{lbl}:{cnt}"))
                            .collect();
                        println!("# fusion_picks T{turn}: {}", summary.join(" | "));
                    }
                }
            }
        } else {
            println!(
                "# rollouts_per_game={:.1} train={:.1}({:.1}c) advice={:.1}({:.1}c) event={:.1}({:.1}c)",
                tot as f64 / g,
                tr as f64 / g,
                tc as f64 / g,
                ar as f64 / g,
                ac as f64 / g,
                er as f64 / g,
                ec as f64 / g,
            );
        }
    }
}

impl Trainer<MatsuriGame> for SearchRolloutCounter {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_)));
        let is_fusion = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::ChooseFusion(_)));
        let res = self.inner.select_action(game, actions, rng)?;
        if is_fusion
            && let Some(Action::ChooseFusion(plan)) = actions.get(res)
            && let Ok(mut picks) = self.fusion_picks.lock()
        {
            *picks.entry((game.turn(), plan.to_string())).or_insert(0) += 1;
        }
        if let Some(health) = self.inner.last_health() {
            if is_fusion {
                self.fusion_calls.fetch_add(1, Ordering::Relaxed);
                self.fusion_rollouts
                    .fetch_add(health.planned as u64, Ordering::Relaxed);
            } else if is_advice {
                self.advice_calls.fetch_add(1, Ordering::Relaxed);
                // UCB 两段教诲 Stage 1 粗筛（<=32 × min(search_n, 256)）未挂入主 probe，此处一并计入
                let extra = if self.scheme == SearchSchemeKind::Ucb && actions.len() > 8 {
                    actions.len().min(32) * self.search_n.min(256)
                } else {
                    0
                };
                self.advice_rollouts
                    .fetch_add((health.planned + extra) as u64, Ordering::Relaxed);
            } else {
                self.train_calls.fetch_add(1, Ordering::Relaxed);
                self.train_rollouts
                    .fetch_add(health.planned as u64, Ordering::Relaxed);
            }
        }
        Ok(res)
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
        let res = self.inner.select_event_choice(game, event, choices, rng)?;
        if let Some(health) = self.inner.last_health() {
            self.event_calls.fetch_add(1, Ordering::Relaxed);
            self.event_rollouts
                .fetch_add(health.planned as u64, Ordering::Relaxed);
        }
        Ok(res)
    }
}

/// 整局：bench game --games 20 --seed 61444 [--search-n 0] [--warmup 1]
fn cmd_game(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 10)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let warmup = parse_usize(args, "--warmup", 1)?;
    let policy_file = parse_arg(args, "--distilled-policy");
    if args.iter().any(|arg| arg == "--distilled-policy") && policy_file.is_none() {
        bail!("--distilled-policy 需要 JSON 权重文件路径");
    }
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    if policy_file.is_some() && no_distilled {
        bail!("--distilled-policy 与 --no-distilled 互斥");
    }
    let default_n = if policy_file.is_some() {
        0
    } else {
        env.config.search.search_n
    };
    let search_n = parse_usize(args, "--search-n", default_n)?;
    if policy_file.is_some() && search_n > 0 {
        bail!("--distilled-policy 仅用于无搜索策略；请省略 --search-n 或设为 0");
    }

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    if let Some(raw_scheme) = parse_arg(args, "--scheme") {
        config.search.scheme = match raw_scheme.as_str() {
            "ucb" => SearchSchemeKind::Ucb,
            "sh" => SearchSchemeKind::Sh,
            "race" => SearchSchemeKind::Race,
            other => bail!("--scheme 仅支持 ucb / sh / race（当前 {other}）"),
        };
    } else if args.iter().any(|arg| arg == "--scheme") {
        bail!("--scheme 缺少值（应为 ucb / sh / race）");
    }
    if args.iter().any(|arg| arg == "--darc") {
        config.search.darc = matsuri_core::DarcConfig::default();
    } else if args.iter().any(|arg| arg == "--no-darc") {
        config.search.darc = matsuri_core::DarcConfig::OFF;
    }
    if args.iter().any(|arg| arg == "--advice-full-race") {
        config.search.advice_full_race = true;
    } else if args.iter().any(|arg| arg == "--no-advice-full-race") {
        config.search.advice_full_race = false;
    }
    if args.iter().any(|arg| arg == "--dynamic-fusion") {
        config.search.dynamic_fusion = true;
    } else if args.iter().any(|arg| arg == "--no-dynamic-fusion") {
        config.search.dynamic_fusion = false;
    }
    if args.iter().any(|arg| arg == "--no-advice-head") {
        config.advice_head = None;
    } else if let Some(path) = parse_arg(args, "--advice-head") {
        config.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            &path,
        ))?));
    }
    if no_distilled {
        config.distilled = None;
    }
    if search_n > 0 {
        let trainer = MatsuriSearchTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
        )?;
        let counted = SearchRolloutCounter::new(trainer, config.search.scheme, search_n);
        run_batch(env, &config, &counted, games, seed, warmup, search_n)?;
        counted.print_summary(games + warmup);
        Ok(())
    } else {
        let mut trainer = MatsuriTrainer::new(config.clone());
        if let Some(path) = policy_file {
            let policy = matsuri_core::DistilledPolicy::load_file(Path::new(&path))?;
            trainer = trainer.with_distilled_policy(policy);
        }
        run_batch(env, &config, &trainer, games, seed, warmup, search_n)
    }
}

/// 批量跑局并打印 CSV + 汇总
fn play_from_template(
    template: &MatsuriGame,
    seed: u64,
    trainer: &impl Trainer<MatsuriGame>,
) -> Result<Outcome> {
    let mut game = template.clone();
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_full_game(trainer, &mut rng)?;
    Ok(Outcome {
        score: game.uma().calc_score()?,
        pt: game.uma().total_pt()?,
        skill_pt: game.uma().skill_pt,
        turn: game.turn(),
    })
}

fn run_batch<T: Trainer<MatsuriGame>>(
    env: &Env,
    config: &MatsuriConfig,
    trainer: &T,
    games: usize,
    seed: u64,
    warmup: usize,
    search_n: usize,
) -> Result<()> {
    let mut template = build_game_with_aptitude(&env.engine, config, env.data.clone())?;
    template.record_events = false;
    for index in 0..warmup {
        let _ = play_from_template(&template, seed + index as u64, trainer)?;
    }
    let mut total = std::time::Duration::ZERO;
    let mut scores = Vec::with_capacity(games);
    let mut pts = Vec::with_capacity(games);
    let mut rows = Vec::with_capacity(games);
    for index in 0..games {
        let run_seed = seed + index as u64;
        let started = Instant::now();
        let outcome = play_from_template(&template, run_seed, trainer)?;
        let elapsed = started.elapsed();
        total += elapsed;
        scores.push(outcome.score);
        pts.push(outcome.pt);
        rows.push(format!(
            "{run_seed},{},{},{},{}",
            outcome.score,
            outcome.pt,
            outcome.turn,
            elapsed.as_micros()
        ));
    }
    let mean_ms = total.as_secs_f64() * 1000.0 / games as f64;
    println!(
        "# search_n={search_n} games={games} seed={seed} uma={} qie={} shield={} root={}",
        env.engine.sim.uma,
        qie_name(config.pre.qie),
        config.pre.positive_thinking,
        env.root.display()
    );
    println!("seed,score,pt,turn,elapsed_us");
    for row in &rows {
        println!("{row}");
    }
    println!(
        "# mean_ms={mean_ms:.4} total_s={:.4} score_mean={:.1} pt_mean={:.1}",
        total.as_secs_f64(),
        scores.iter().sum::<i32>() as f64 / games as f64,
        pts.iter().sum::<i32>() as f64 / games as f64
    );
    Ok(())
}

/// 单次搜索决策的估分与零漂移运气快照
#[derive(Clone)]
struct LuckRow {
    turn: i32,
    surface: &'static str,
    expected: f64,
    /// 实际选中动作的官方评分均值（`SearchCandidate::official_score`）
    selected: f64,
    /// 手写基策动作的官方评分均值（`SearchSummary::hand_index` 对应候选）
    hand: f64,
    /// 本点最优候选的官方评分均值
    best: f64,
    /// 搜索口径的加权基线分（`SearchSummary::baseline`，未扣 PT 项）
    baseline: f64,
    /// 终局官方评分标准差（优先取中选候选 `official_stdev`，否则回落 `baseline_stdev`）
    stdev: f64,
    /// 参与本次搜索的候选数
    candidates: usize,
    /// 累计零漂移运气
    pure_luck_total: f64,
    /// 本步运气增量（首步为 0.0）
    pure_luck_delta: f64,
    /// 累计技术增益
    skill_total: f64,
    /// 标准化运气 Z 值
    luck_z: f64,
    /// P90 可达概率
    p90_prob: f64,
    /// 经解析上界钳制后的剩余不确定度标准差
    sigma_rem: f64,
    /// 三档重开状态标签（`ok` / `warn` / `quit`）
    quit_status: &'static str,
    /// 本次搜索生效的 D-ARC 风险预算（关闭或不可用时为 `0.0`）
    darc_lambda: f64,
    /// 本次搜索 D-ARC 安全门控是否放行（关闭时为 `true`）
    darc_gate_safe: bool,
    /// 本次搜索 D-ARC 是否改变了引擎首选（关闭时为 `false`）
    darc_flipped: bool,
}

fn quit_status_label(status: QuitStatus) -> &'static str {
    match status {
        QuitStatus::Ok => "ok",
        QuitStatus::Warn { .. } => "warn",
        QuitStatus::Quit { .. } => "quit",
    }
}

/// 采集 MCTS 自博弈估分与零漂移运气轨迹的训练员包装（覆盖 Train 与 Advice 决策面）
struct LuckTrainer {
    inner: MatsuriSearchTrainer,
    tracker: Mutex<LuckTracker>,
    rows: Mutex<Vec<LuckRow>>,
    /// 教诲决策（回合, 搜索选中的排列标签）
    advice: Mutex<Vec<(i32, String)>>,
}

impl LuckTrainer {
    fn new(inner: MatsuriSearchTrainer, p90: P90Config) -> Result<Self> {
        let tracker = LuckTracker::new(p90, matsuri_core::MAX_TURN)
            .map_err(|msg| anyhow::anyhow!("初始化 LuckTracker 失败: {msg}"))?;
        Ok(Self {
            inner,
            tracker: Mutex::new(tracker),
            rows: Mutex::new(Vec::new()),
            advice: Mutex::new(Vec::new()),
        })
    }

    fn rows(&self) -> Vec<LuckRow> {
        self.rows
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default()
    }

    /// 教诲决策记录（回合, 搜索选中的排列标签）
    fn advice_rows(&self) -> Vec<(i32, String)> {
        self.advice
            .lock()
            .map(|rows| rows.clone())
            .unwrap_or_default()
    }

    /// 将最近一次搜索（Train / Advice / Event）喂入 `LuckTracker` 并记录明细行
    fn record_search_step(&self, game: &MatsuriGame, surface: DecisionSurface) -> Result<()> {
        let Some(summary) = self.inner.last_search() else {
            return Ok(());
        };
        let chosen_pos = summary
            .candidates
            .iter()
            .position(|candidate| candidate.index == summary.chosen);
        let chosen_cand = chosen_pos.and_then(|pos| summary.candidates.get(pos));
        let hand_cand = summary
            .candidates
            .iter()
            .find(|candidate| candidate.index == summary.hand_index);
        let chosen_official =
            chosen_cand.map_or(summary.expected_score, |candidate| candidate.official_score);
        let actual_official = summary
            .chosen_unbiased_official_score
            .unwrap_or(chosen_official);
        let hand_official = hand_cand.map_or(chosen_official, |candidate| candidate.official_score);
        let raw_best = summary
            .candidates
            .iter()
            .map(|candidate| candidate.official_score)
            .fold(f64::NEG_INFINITY, f64::max);
        let best_official = if raw_best.is_finite() {
            raw_best
        } else {
            chosen_official
        };
        let rollout_stdev = chosen_cand
            .map(|candidate| candidate.official_stdev)
            .filter(|sd| sd.is_finite() && *sd > 0.0)
            .unwrap_or(summary.baseline_stdev);
        let career_failed_rate = self
            .inner
            .last_health()
            .and_then(|health| {
                chosen_pos.and_then(|pos| health.career_failed_rate.get(pos).copied())
            })
            .unwrap_or(0.0);
        let input = DecisionInput {
            turn: game.turn(),
            surface,
            hand_official_score: hand_official,
            best_official_score: best_official,
            rollout_stdev,
            career_failed_rate,
            hard_quit_triggered: false,
        };
        let snap = {
            let mut tracker = self
                .tracker
                .lock()
                .map_err(|_| anyhow::anyhow!("LuckTracker 锁异常"))?;
            tracker
                .step_selfplay(input, actual_official)
                .map_err(|msg| anyhow::anyhow!("LuckTracker 步进失败: {msg}"))?
        };
        let surface_label = match surface {
            DecisionSurface::Train => "train",
            DecisionSurface::Auxiliary => "advice",
            DecisionSurface::Event => "event",
        };
        let (darc_lambda, darc_gate_safe, darc_flipped) = match summary.darc {
            Some(trace) => (trace.lambda, trace.gate.is_safe(), trace.flipped),
            None => (0.0, true, false),
        };
        if let Ok(mut rows) = self.rows.lock() {
            rows.push(LuckRow {
                turn: game.turn(),
                surface: surface_label,
                expected: summary.expected_score,
                selected: actual_official,
                hand: hand_official,
                best: best_official,
                baseline: summary.baseline,
                stdev: rollout_stdev,
                candidates: summary.candidates.len(),
                pure_luck_total: snap.total_luck,
                pure_luck_delta: snap.delta_luck.unwrap_or(0.0),
                skill_total: snap.total_skill,
                luck_z: snap.luck_z,
                p90_prob: snap.p90_prob,
                sigma_rem: snap.sigma_rem,
                quit_status: quit_status_label(snap.quit_status),
                darc_lambda,
                darc_gate_safe,
                darc_flipped,
            });
        }
        Ok(())
    }
}

impl Trainer<MatsuriGame> for LuckTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let advice = actions
            .iter()
            .all(|action| matches!(action, Action::AssignAdvice(_)));
        let chosen = self.inner.select_action(game, actions, rng)?;
        if advice && let Ok(mut list) = self.advice.lock() {
            let label = actions
                .get(chosen)
                .map_or_else(String::new, |action| action.decision_label());
            // 应用后的槽内容（基础 id），可直接写进 [decks.*.advice] 的对应窗口
            let ids = match actions.get(chosen) {
                Some(Action::AssignAdvice(assign)) => {
                    assign.0.map(|src| game.advice_slots()[usize::from(src)])
                }
                _ => [0; 5],
            };
            list.push((
                game.turn(),
                format!(
                    "{label}|{}-{}-{}-{}-{}",
                    ids[0], ids[1], ids[2], ids[3], ids[4]
                ),
            ));
        }
        let surface = if advice {
            DecisionSurface::Auxiliary
        } else {
            DecisionSurface::Train
        };
        self.record_search_step(game, surface)?;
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
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        self.record_search_step(game, DecisionSurface::Event)?;
        Ok(chosen)
    }
}

/// 最小二乘斜率（x = turn，y = expected）
fn ols_slope(rows: &[LuckRow]) -> Option<f64> {
    if rows.len() < 2 {
        return None;
    }
    let n = rows.len() as f64;
    let mean_x = rows.iter().map(|row| f64::from(row.turn)).sum::<f64>() / n;
    let mean_y = rows.iter().map(|row| row.expected).sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for row in rows {
        let dx = f64::from(row.turn) - mean_x;
        sxy += dx * (row.expected - mean_y);
        sxx += dx * dx;
    }
    (sxx > 0.0).then_some(sxy / sxx)
}

/// 独立逐局零漂移门禁统计：基于每局独立 `final_L` 与 `final_L / span`（避免自相关累积和 OLS 低估 SE）
struct ZeroDriftSummary {
    games: usize,
    final_luck_mean: f64,
    final_luck_se: f64,
    final_luck_t: f64,
    slope_mean: f64,
    slope_ci95: f64,
    max_abs_mean: f64,
    max_abs_z: f64,
    worst_turn: i32,
}

fn summarize_zero_drift(
    final_lucks: &[f64],
    game_slopes: &[f64],
    by_turn: &BTreeMap<i32, Vec<f64>>,
) -> Option<ZeroDriftSummary> {
    if final_lucks.len() < 2 || game_slopes.len() < 2 {
        return None;
    }
    let n = final_lucks.len() as f64;
    let final_luck_mean = umaai_core::stats::mean(final_lucks);
    let final_luck_se = umaai_core::stats::stdev(final_lucks) / n.sqrt();
    let final_luck_t = if final_luck_se > 0.0 {
        final_luck_mean / final_luck_se
    } else {
        0.0
    };
    let slope_mean = umaai_core::stats::mean(game_slopes);
    let slope_se = umaai_core::stats::stdev(game_slopes) / (game_slopes.len() as f64).sqrt();
    // 双侧 95% Student-t：自由度按局数−1；单局无法估计斜率方差，退化为正态极限（仅展示）
    let slope_df = game_slopes.len().saturating_sub(1);
    let slope_t = if slope_df == 0 {
        1.96
    } else {
        umaai_core::stats::t_quantile(0.975, slope_df as u32)
    };
    let slope_ci95 = slope_t * slope_se;
    let mut max_abs_mean = 0.0f64;
    let mut max_abs_z = 0.0f64;
    let mut worst_turn = 0i32;
    for (&turn, vals) in by_turn {
        if vals.len() < 2 {
            continue;
        }
        let mean = umaai_core::stats::mean(vals);
        let se = umaai_core::stats::stdev(vals) / (vals.len() as f64).sqrt();
        if mean.abs() > max_abs_mean {
            max_abs_mean = mean.abs();
        }
        if se > 0.0 {
            let z = mean.abs() / se;
            if z > max_abs_z {
                max_abs_z = z;
                worst_turn = turn;
            }
        }
    }
    Some(ZeroDriftSummary {
        games: final_lucks.len(),
        final_luck_mean,
        final_luck_se,
        final_luck_t,
        slope_mean,
        slope_ci95,
        max_abs_mean,
        max_abs_z,
        worst_turn,
    })
}

/// 蒸馏 v3 单候选记录（JSONL 子项）
#[derive(serde::Serialize)]
struct DistillCandRecord {
    group: usize,
    hand_base: f64,
    search_score: f64,
    cand: [f32; matsuri_core::DISTILLED_CAND_DIM],
}

/// 蒸馏 v3 单决策点记录（一行 JSONL）
#[derive(serde::Serialize)]
struct DistillDecisionRecord {
    decision_id: u64,
    seed: u64,
    turn: i32,
    deck_tag: String,
    state: [f32; matsuri_core::DISTILLED_STATE_DIM],
    candidates: Vec<DistillCandRecord>,
}

/// 蒸馏数据采样训练员：以 MCTS 驱动自博弈，并在每个非守门普通训练决策点导出 v3 特征与搜索分
struct DistillTrainer {
    search: MatsuriSearchTrainer,
    hand: MatsuriTrainer,
    deck_tag: String,
    seed: u64,
    next_decision_id: Arc<AtomicU64>,
    records: Mutex<Vec<DistillDecisionRecord>>,
}

impl DistillTrainer {
    fn new(
        config: MatsuriConfig,
        search_cfg: umasim::search::SearchConfig,
        deck_tag: String,
        seed: u64,
        next_decision_id: Arc<AtomicU64>,
    ) -> Result<Self> {
        let mut plain_cfg = config.clone();
        plain_cfg.distilled = None;
        let hand = MatsuriTrainer::new(plain_cfg);
        let search = MatsuriSearchTrainer::new(config, search_cfg)?;
        Ok(Self {
            search,
            hand,
            deck_tag,
            seed,
            next_decision_id,
            records: Mutex::new(Vec::new()),
        })
    }

    fn take_records(&self) -> Vec<DistillDecisionRecord> {
        self.records
            .lock()
            .map(|mut rows| std::mem::take(&mut *rows))
            .unwrap_or_default()
    }
}

impl Trainer<MatsuriGame> for DistillTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_ordinary = self.hand.is_ordinary_decision(game, actions);
        let chosen = self.search.select_action(game, actions, rng)?;
        if is_ordinary && let Some(summary) = self.search.last_search() {
            let feats = self.hand.extract_v3_features(game, actions)?;
            let mut candidates = Vec::with_capacity(feats.len);
            for item in feats.as_slice() {
                if !item.hand_base_score.is_finite() {
                    continue;
                }
                let Some(sc) = summary
                    .candidates
                    .iter()
                    .find(|cand| cand.index == item.action_index)
                else {
                    continue;
                };
                if !sc.score.is_finite() {
                    continue;
                }
                candidates.push(DistillCandRecord {
                    group: item.action_group,
                    hand_base: item.hand_base_score,
                    search_score: sc.score,
                    cand: item.cand,
                });
            }
            if candidates.len() >= 2
                && let Ok(mut records) = self.records.lock()
            {
                let decision_id = self.next_decision_id.fetch_add(1, Ordering::Relaxed);
                records.push(DistillDecisionRecord {
                    decision_id,
                    seed: self.seed,
                    turn: game.turn(),
                    deck_tag: self.deck_tag.clone(),
                    state: feats.state,
                    candidates,
                });
            }
        }
        Ok(chosen)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_event_choice(game, event, choices, rng)
    }
}

/// `bench distill`：多卡组 MCTS 自博弈采样无量纲 v3 特征与搜索评分（JSONL），供 `scripts/fit_distilled.py` 拟合
fn cmd_distill(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 20)?;
    let seed0 = parse_usize(args, "--seed", 30_400_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 1024)?;
    let time_limit_secs = parse_usize(args, "--time-limit-secs", 0)? as u64;
    let no_distilled = args.iter().any(|arg| arg == "--no-distilled");
    let out_path = parse_arg(args, "--out");
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(
        search_n > 0,
        "--search-n 必须大于 0（蒸馏采样需要 MCTS 搜索分）"
    );

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    if no_distilled {
        config.distilled = None;
    }

    let mut out: Box<dyn Write> = match out_path {
        Some(ref path) => {
            let file_path = Path::new(path);
            if let Some(parent) = file_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
            }
            let file = File::create(file_path)
                .with_context(|| format!("创建输出文件失败: {}", file_path.display()))?;
            Box::new(BufWriter::new(file))
        }
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };

    let started = Instant::now();
    let next_decision_id = Arc::new(AtomicU64::new(1));
    let mut completed_games = 0usize;
    let mut total_decisions = 0usize;

    for index in 0..games {
        if time_limit_secs > 0 && started.elapsed().as_secs_f64() >= time_limit_secs as f64 {
            eprintln!(
                "# distill soft_cutoff: {deck_tag} completed {completed_games} games ({total_decisions} decisions) in {:.1}s",
                started.elapsed().as_secs_f64()
            );
            break;
        }
        let seed = seed0 + index as u64;
        let trainer = DistillTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
            deck_tag.clone(),
            seed,
            Arc::clone(&next_decision_id),
        )?;
        let _ = play(env, &config, seed, &trainer)?;
        let records = trainer.take_records();
        for rec in &records {
            serde_json::to_writer(&mut out, rec)?;
            writeln!(out)?;
        }
        out.flush()?;
        total_decisions += records.len();
        completed_games += 1;
    }

    eprintln!(
        "# distill done: deck_tag={deck_tag} games={completed_games} decisions={total_decisions} elapsed={:.1}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// 分歧采样单步记录（覆盖普通决策与守门 ⓪–⑤ 决策）
struct DivergeRow {
    turn: i32,
    vital: i32,
    max_vital: i32,
    motivation: i32,
    checkpoint_gap: i32,
    camp: bool,
    friend_avail: bool,
    ill_fat: bool,
    guardrail: &'static str,
    hand_plain: &'static str,
    hand_distilled: &'static str,
    search_chosen: &'static str,
    delta_q_plain: f64,
    se_plain: f64,
    delta_off_plain: f64,
    plain_elim: bool,
    delta_q_distilled: f64,
    se_distilled: f64,
    delta_off_distilled: f64,
    distilled_elim: bool,
}

/// 单局过程统计（供管线 4 分位归因）
#[derive(Default)]
struct DivergeGameStats {
    cp23_reach_turn: Option<i32>,
    cp47_reach_turn: Option<i32>,
    cp67_reach_turn: Option<i32>,
    cp23_min_lv: Option<i32>,
    cp47_min_lv: Option<i32>,
    cp67_min_lv: Option<i32>,
    pre_camp1_vital: Option<i32>,
    pre_camp2_vital: Option<i32>,
    pre_camp3_vital: Option<i32>,
    vital_near_cap_turns: u32,
    vital_waste_est: i32,
    friend_turns: Vec<i32>,
}

fn action_group_label(action: &Action) -> &'static str {
    match action {
        Action::Train(0) => "TrainSpd",
        Action::Train(1) => "TrainSta",
        Action::Train(2) => "TrainPow",
        Action::Train(3) => "TrainGut",
        Action::Train(4) => "TrainWiz",
        Action::Train(_) => "TrainOther",
        Action::ActTrain(0) => "ActSpd",
        Action::ActTrain(1) => "ActSta",
        Action::ActTrain(2) => "ActPow",
        Action::ActTrain(3) => "ActGut",
        Action::ActTrain(4) => "ActWiz",
        Action::ActTrain(_) => "ActOther",
        Action::Race => "Race",
        Action::Rest => "Rest",
        Action::NormalOuting => "NormalOuting",
        Action::FriendOuting => "FriendOuting",
        Action::Clinic => "Clinic",
        Action::AssignAdvice(_) => "Advice",
        Action::ChooseFusion(_) => "Fusion",
    }
}

fn classify_guardrail(reason: &str) -> &'static str {
    if reason.starts_with("守门·自选比赛补足") {
        "forced_race"
    } else if reason.starts_with("守门·治病优先") {
        "clinic"
    } else if reason.starts_with("守门·合宿全练") {
        "camp_vital"
    } else if reason.starts_with("守门·友人外出截止") {
        "friend_deadline"
    } else if reason.starts_with("守门·体力危险") {
        "low_vital_rest"
    } else if reason.starts_with("守门·心情崩坏") {
        "low_mood_outing"
    } else {
        "none"
    }
}

fn next_checkpoint_gap(game: &MatsuriGame) -> i32 {
    let need = if game.turn() <= 23 {
        3
    } else if game.turn() <= 47 {
        5
    } else if game.turn() <= 67 {
        6
    } else {
        return 0;
    };
    game.acts.level.iter().map(|&lv| (need - lv).max(0)).sum()
}

/// 分歧挖掘训练员：记录每步搜索首选 vs 纯手写 / 带蒸馏手写的 CRN 遗憾与单局节奏指标
struct DivergeTrainer {
    search: MatsuriSearchTrainer,
    hand_plain: MatsuriTrainer,
    hand_distilled: MatsuriTrainer,
    rows: Mutex<Vec<DivergeRow>>,
    stats: Mutex<DivergeGameStats>,
}

impl DivergeTrainer {
    fn new(config: MatsuriConfig, search_cfg: umasim::search::SearchConfig) -> Result<Self> {
        let mut plain_cfg = config.clone();
        plain_cfg.distilled = None;
        let hand_plain = MatsuriTrainer::new(plain_cfg);
        let hand_distilled = MatsuriTrainer::new(config.clone());
        let search = MatsuriSearchTrainer::new(config, search_cfg)?;
        Ok(Self {
            search,
            hand_plain,
            hand_distilled,
            rows: Mutex::new(Vec::new()),
            stats: Mutex::new(DivergeGameStats::default()),
        })
    }

    fn take_outputs(&self) -> (Vec<DivergeRow>, DivergeGameStats) {
        let rows = self
            .rows
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let stats = self
            .stats
            .lock()
            .map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default();
        (rows, stats)
    }

    fn observe_turn(&self, game: &MatsuriGame, chosen: &Action) {
        let Ok(mut st) = self.stats.lock() else {
            return;
        };
        let turn = game.turn();
        let min_lv = game.acts.level.iter().copied().min().unwrap_or(0);
        if st.cp23_reach_turn.is_none() && min_lv >= 3 {
            st.cp23_reach_turn = Some(turn);
        }
        if st.cp47_reach_turn.is_none() && min_lv >= 5 {
            st.cp47_reach_turn = Some(turn);
        }
        if st.cp67_reach_turn.is_none() && min_lv >= 6 {
            st.cp67_reach_turn = Some(turn);
        }
        if turn == 23 {
            st.cp23_min_lv = Some(min_lv);
        } else if turn == 47 {
            st.cp47_min_lv = Some(min_lv);
        } else if turn == 67 {
            st.cp67_min_lv = Some(min_lv);
        }
        let vital = game.uma().vital;
        let max_vital = game.uma().max_vital;
        if turn == 11 && st.pre_camp1_vital.is_none() {
            st.pre_camp1_vital = Some(vital);
        } else if turn == 35 && st.pre_camp2_vital.is_none() {
            st.pre_camp2_vital = Some(vital);
        } else if turn == 59 && st.pre_camp3_vital.is_none() {
            st.pre_camp3_vital = Some(vital);
        }
        if vital >= max_vital - 5 {
            st.vital_near_cap_turns += 1;
        }
        let est_rec = match chosen {
            Action::Rest => 50,
            Action::NormalOuting => 10,
            Action::FriendOuting => 30,
            Action::Clinic => 20,
            _ => 0,
        };
        if est_rec > 0 {
            st.vital_waste_est += (vital + est_rec - max_vital).max(0);
        }
        if matches!(chosen, Action::FriendOuting) {
            st.friend_turns.push(turn);
        }
    }
}

impl Trainer<MatsuriGame> for DivergeTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_) | Action::ChooseFusion(_)));
        let chosen = self.search.select_action(game, actions, rng)?;
        if is_advice {
            return Ok(chosen);
        }
        if let Some(act) = actions.get(chosen) {
            self.observe_turn(game, act);
        }
        if actions.len() < 2 {
            return Ok(chosen);
        }
        let Some(summary) = self.search.last_search() else {
            return Ok(chosen);
        };
        let plain_exp = self.hand_plain.explain_action(game, actions)?;
        let dist_exp = self.hand_distilled.explain_action(game, actions)?;
        let find_cand = |idx: usize| summary.candidates.iter().find(|c| c.index == idx);
        let (Some(c_search), Some(c_plain), Some(c_dist)) = (
            find_cand(chosen),
            find_cand(plain_exp.chosen),
            find_cand(dist_exp.chosen),
        ) else {
            return Ok(chosen);
        };
        let row = DivergeRow {
            turn: game.turn(),
            vital: game.uma().vital,
            max_vital: game.uma().max_vital,
            motivation: game.uma().motivation,
            checkpoint_gap: next_checkpoint_gap(game),
            camp: game.plan.camp_train(game.forced_rest),
            friend_avail: actions.contains(&Action::FriendOuting),
            ill_fat: game.uma().flags.ill.contains(Ill::FAT),
            guardrail: classify_guardrail(&plain_exp.reason),
            hand_plain: action_group_label(&actions[plain_exp.chosen]),
            hand_distilled: action_group_label(&actions[dist_exp.chosen]),
            search_chosen: action_group_label(&actions[chosen]),
            delta_q_plain: c_search.score - c_plain.score,
            se_plain: c_plain.paired_se.unwrap_or(0.0),
            delta_off_plain: c_search.official_score - c_plain.official_score,
            plain_elim: c_plain.eliminated,
            delta_q_distilled: c_search.score - c_dist.score,
            se_distilled: c_dist.paired_se.unwrap_or(0.0),
            delta_off_distilled: c_search.official_score - c_dist.official_score,
            distilled_elim: c_dist.eliminated,
        };
        if let Ok(mut rows) = self.rows.lock() {
            rows.push(row);
        }
        Ok(chosen)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.search.select_event_choice(game, event, choices, rng)
    }
}

/// `bench diverge`：搜索 vs 手写分歧聚类与终局归因采样（落盘 `decisions.csv` + `summary.csv`）
fn cmd_diverge(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 32)?;
    let seed0 = parse_usize(args, "--seed", 40_000_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 512)?;
    let out_dir = parse_arg(args, "--out").unwrap_or_else(|| "logs/diverge".to_string());
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(search_n > 0, "--search-n 必须大于 0");

    let mut config = env.config.clone();
    config.search.search_n = search_n;
    let out_path = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out_path)
        .with_context(|| format!("创建输出目录失败: {}", out_path.display()))?;
    let mut dec_out = BufWriter::new(
        File::create(out_path.join("decisions.csv")).context("创建 decisions.csv 失败")?,
    );
    let mut sum_out = BufWriter::new(
        File::create(out_path.join("summary.csv")).context("创建 summary.csv 失败")?,
    );
    writeln!(
        dec_out,
        "seed,turn,deck_tag,vital,max_vital,motivation,checkpoint_gap,camp,friend_avail,ill_fat,guardrail,hand_plain,hand_distilled,search_chosen,delta_q_plain,se_plain,delta_off_plain,plain_elim,delta_q_distilled,se_distilled,delta_off_distilled,distilled_elim"
    )?;
    writeln!(
        sum_out,
        "seed,deck_tag,score,pt,skill_pt,turn,stat_cap_hits,stat_total,vital_near_cap_turns,vital_waste_est,cp23_reach_turn,cp47_reach_turn,cp67_reach_turn,cp23_min_lv,cp47_min_lv,cp67_min_lv,friend_used,friend_turns,pre_camp1_vital,pre_camp2_vital,pre_camp3_vital"
    )?;

    let started = Instant::now();
    let mut total_rows = 0usize;
    let template = env.build(&config)?;
    for index in 0..games {
        let seed = seed0 + index as u64;
        let trainer = DivergeTrainer::new(
            config.clone(),
            env.engine.search.clone().with_search_n(search_n),
        )?;
        let mut game = template.clone();
        game.record_events = false;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_stage(&trainer, &mut rng)?;
        while game.next() {
            game.run_stage(&trainer, &mut rng)?;
        }
        game.on_simulation_end(&trainer, &mut rng)?;

        let (rows, st) = trainer.take_outputs();
        for r in &rows {
            writeln!(
                dec_out,
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.2},{:.2},{:.2},{},{:.2},{:.2},{:.2},{}",
                seed,
                r.turn,
                deck_tag,
                r.vital,
                r.max_vital,
                r.motivation,
                r.checkpoint_gap,
                u8::from(r.camp),
                u8::from(r.friend_avail),
                u8::from(r.ill_fat),
                r.guardrail,
                r.hand_plain,
                r.hand_distilled,
                r.search_chosen,
                r.delta_q_plain,
                r.se_plain,
                r.delta_off_plain,
                u8::from(r.plain_elim),
                r.delta_q_distilled,
                r.se_distilled,
                r.delta_off_distilled,
                u8::from(r.distilled_elim),
            )?;
        }
        total_rows += rows.len();

        let uma = game.uma();
        let score = uma.calc_score()?;
        let pt = uma.total_pt()?;
        let stat_cap_hits = uma
            .five_status
            .iter()
            .zip(uma.five_status_limit.iter())
            .filter(|&(&v, &lim)| v >= lim)
            .count();
        let stat_total: i32 = uma.five_status.iter().sum();
        let friend_used = game.friend.out_used.iter().filter(|&&u| u).count();
        let friend_turns: String = st
            .friend_turns
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join("|");
        writeln!(
            sum_out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            seed,
            deck_tag,
            score,
            pt,
            uma.skill_pt,
            game.turn(),
            stat_cap_hits,
            stat_total,
            st.vital_near_cap_turns,
            st.vital_waste_est,
            st.cp23_reach_turn.unwrap_or(-1),
            st.cp47_reach_turn.unwrap_or(-1),
            st.cp67_reach_turn.unwrap_or(-1),
            st.cp23_min_lv.unwrap_or(-1),
            st.cp47_min_lv.unwrap_or(-1),
            st.cp67_min_lv.unwrap_or(-1),
            friend_used,
            friend_turns,
            st.pre_camp1_vital.unwrap_or(-1),
            st.pre_camp2_vital.unwrap_or(-1),
            st.pre_camp3_vital.unwrap_or(-1),
        )?;
        dec_out.flush()?;
        sum_out.flush()?;
    }
    eprintln!(
        "# diverge done: deck_tag={deck_tag} games={games} rows={total_rows} elapsed={:.1}s out={}",
        started.elapsed().as_secs_f64(),
        out_path.display()
    );
    Ok(())
}

/// 捕获整局 6 个教诲窗口状态的驱动训练员（搜索驱动以覆盖真实高水平局面）
struct AdviceWindowCapture {
    driver: MatsuriSearchTrainer,
    captured: Mutex<Vec<(usize, i32, MatsuriGame)>>,
}

impl AdviceWindowCapture {
    fn new(config: MatsuriConfig, search_cfg: umasim::search::SearchConfig) -> Result<Self> {
        Ok(Self {
            driver: MatsuriSearchTrainer::new(config, search_cfg)?,
            captured: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<(usize, i32, MatsuriGame)> {
        self.captured
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
}

impl Trainer<MatsuriGame> for AdviceWindowCapture {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let is_advice = !actions.is_empty()
            && actions
                .iter()
                .all(|action| matches!(action, Action::AssignAdvice(_)));
        if is_advice
            && let Some(window) = game.plan.advice_window
            && let Ok(mut buf) = self.captured.lock()
        {
            buf.push((window, game.turn(), game.clone()));
        }
        self.driver.select_action(game, actions, rng)
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.driver.select_choice(game, choices, rng)
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.driver.select_event_choice(game, event, choices, rng)
    }
}

fn eval_advice_candidate_rollouts(
    game: &MatsuriGame,
    assign: matsuri_core::game::advice::AdviceAssignment,
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
) -> Result<(f64, f64)> {
    let mut scores = Vec::with_capacity(rollout_seeds.len());
    let root_action = Action::AssignAdvice(assign);
    for &seed in rollout_seeds {
        let mut sim = game.fork_for_rollout(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        sim.apply_assignment_unconstrained(&assign)?;
        sim.finish_root_stage(&root_action, trainer, &mut rng)?;
        while sim.next() {
            sim.run_stage(trainer, &mut rng)?;
        }
        sim.on_simulation_end(trainer, &mut rng)?;
        scores.push(sim.search_score(pt_favor_rate)?);
    }
    let mean = umaai_core::stats::mean(&scores);
    scores.sort_by(f64::total_cmp);
    let tail_k = ((scores.len() as f64) * 0.15).ceil().max(1.0) as usize;
    let ucvar15 = umaai_core::stats::mean(&scores[scores.len().saturating_sub(tail_k)..]);
    Ok((mean, ucvar15))
}

fn eval_candidates_parallel(
    game: &MatsuriGame,
    cands: &[matsuri_core::game::advice::AdviceAssignment],
    rollout_seeds: &[u64],
    trainer: &MatsuriTrainer,
    pt_favor_rate: f64,
    threads: usize,
) -> Result<Vec<(f64, f64)>> {
    let n = cands.len();
    let workers = threads.clamp(1, n.max(1));
    let chunk = n.div_ceil(workers);
    let mut out = vec![(f64::NEG_INFINITY, f64::NEG_INFINITY); n];
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for (start, slice) in out.chunks_mut(chunk).enumerate() {
            let offset = start * chunk;
            let cand_slice = &cands[offset..offset + slice.len()];
            handles.push(scope.spawn(move || -> Result<()> {
                for (i, &assign) in cand_slice.iter().enumerate() {
                    slice[i] = eval_advice_candidate_rollouts(
                        game,
                        assign,
                        rollout_seeds,
                        trainer,
                        pt_favor_rate,
                    )?;
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join()
                .map_err(|_| anyhow::anyhow!("advice-diag 工作线程 panic"))??;
        }
        Ok(())
    })?;
    Ok(out)
}

/// `bench advice-diag`：全 120 教诲漏剪诊断与 T47/T59 `801` 锁定抽检
fn cmd_advice_diag(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 10)?;
    let seed0 = parse_usize(args, "--seed", 42_000_000)? as u64;
    let driver_n = parse_usize(args, "--driver-n", 128)?;
    let coarse_n = parse_usize(args, "--coarse-n", 64)?;
    let fine_n = parse_usize(args, "--fine-n", 256)?;
    let threads = parse_usize(
        args,
        "--threads",
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(8),
    )?;
    let out_dir =
        parse_arg(args, "--out").unwrap_or_else(|| "logs/advice_diag/default".to_string());
    let export_train = args.iter().any(|arg| arg == "--export-train");
    let no_advice_head = args.iter().any(|arg| arg == "--no-advice-head");
    let advice_head_path = parse_arg(args, "--advice-head");
    let deck_tag = parse_arg(args, "--deck-tag").unwrap_or_else(|| {
        matsuri_core::deck_comp(&env.engine.sim.cards)
            .map(|comp| env.config.decks.profile_name(comp).to_string())
            .unwrap_or_else(|_| matsuri_core::DEFAULT_DECK.to_string())
    });
    anyhow::ensure!(
        coarse_n > 0 && fine_n >= coarse_n,
        "需满足 0 < coarse_n <= fine_n"
    );

    let mut base_cfg = env.config.clone();
    if no_advice_head {
        base_cfg.advice_head = None;
    } else if let Some(ref path) = advice_head_path {
        base_cfg.advice_head = Some(Arc::new(matsuri_core::AdviceHead::load_file(Path::new(
            path,
        ))?));
    }
    let mut driver_cfg = base_cfg.clone();
    driver_cfg.search.search_n = driver_n;
    let rollout_trainer = MatsuriTrainer::new(base_cfg.clone());
    let no_route_trainer = MatsuriTrainer::new(base_cfg.clone()).with_ignore_route_prior(true);
    let pt_favor = base_cfg
        .search
        .pt_favor_rate
        .unwrap_or(base_cfg.deck.trainer.pt_favor_rate);

    let out_path = PathBuf::from(&out_dir);
    std::fs::create_dir_all(&out_path)
        .with_context(|| format!("创建输出目录失败: {}", out_path.display()))?;
    let mut w_out = BufWriter::new(
        File::create(out_path.join("windows.csv")).context("创建 windows.csv 失败")?,
    );
    let mut train_out = if export_train {
        Some(BufWriter::new(
            File::create(out_path.join("train_data.jsonl"))
                .context("创建 train_data.jsonl 失败")?,
        ))
    } else {
        None
    };
    writeln!(
        w_out,
        "seed,deck_tag,window,turn,best120_mean,best120_ucvar,best801_mean,regret_801_lock,regret_top32_route,regret_top16_route,regret_top1_route,rank_best_route,hit32_route,regret_top32_noroute,regret_top16_noroute,regret_top1_noroute,rank_best_noroute,hit32_noroute"
    )?;

    let started = Instant::now();
    let template = env.build(&driver_cfg)?;
    let mut total_windows = 0usize;

    for idx in 0..games {
        let seed = seed0 + idx as u64;
        let capture = AdviceWindowCapture::new(
            driver_cfg.clone(),
            env.engine.search.clone().with_search_n(driver_n),
        )?;
        let mut game = template.clone();
        game.record_events = false;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_stage(&capture, &mut rng)?;
        while game.next() {
            game.run_stage(&capture, &mut rng)?;
        }
        game.on_simulation_end(&capture, &mut rng)?;

        for (window, turn, wgame) in capture.take() {
            let all = wgame.advice_assignments_unconstrained();
            let cands: Vec<_> = all.iter().map(|&(a, _)| a).collect();
            let respects_801: Vec<bool> = all.iter().map(|&(_, ok)| ok).collect();
            let actions: Vec<Action> = cands.iter().copied().map(Action::AssignAdvice).collect();

            // 用现行 assignment_value 分别按「有 route」和「无 route」排序全部 120 排列
            let exp_route = rollout_trainer.explain_action(&wgame, &actions)?;
            let exp_noroute = no_route_trainer.explain_action(&wgame, &actions)?;
            let rank_order = |cands_scores: &[(usize, f64)]| -> Vec<usize> {
                let mut ord: Vec<(usize, f64)> = cands_scores.to_vec();
                ord.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                ord.into_iter().map(|(i, _)| i).collect()
            };
            let order_route = rank_order(&exp_route.candidates);
            let order_noroute = rank_order(&exp_noroute.candidates);

            // 生成共享 CRN 种子池：先全 120 跑 coarse_n，再对联合候选集精评至 fine_n
            let base_seed = seed
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add((window as u64 + 1) * 0xBF58_476D_1CE4_E5B9);
            let fine_seeds: Vec<u64> = (0..fine_n)
                .map(|k| base_seed.wrapping_add((k as u64).wrapping_mul(0x94D0_49BB_1331_11EB)))
                .collect();
            let coarse_res = eval_candidates_parallel(
                &wgame,
                &cands,
                &fine_seeds[..coarse_n],
                &rollout_trainer,
                pt_favor,
                threads,
            )?;

            // 精评集合：coarse mean Top-20 ∪ coarse ucvar Top-8 ∪ 801 锁定 coarse Top-8
            //           ∪ with-route Top-4 & top32 最佳 ∪ no-route Top-4 & top32 最佳
            let mut fine_set = vec![false; cands.len()];
            let mut by_cmean: Vec<usize> = (0..cands.len()).collect();
            by_cmean.sort_by(|&a, &b| coarse_res[b].0.total_cmp(&coarse_res[a].0));
            for &i in by_cmean.iter().take(20) {
                fine_set[i] = true;
            }
            let mut by_cucvar: Vec<usize> = (0..cands.len()).collect();
            by_cucvar.sort_by(|&a, &b| coarse_res[b].1.total_cmp(&coarse_res[a].1));
            for &i in by_cucvar.iter().take(8) {
                fine_set[i] = true;
            }
            for &i in by_cmean.iter().filter(|&&i| respects_801[i]).take(8) {
                fine_set[i] = true;
            }
            for ord in [&order_route, &order_noroute] {
                for &i in ord.iter().take(4) {
                    fine_set[i] = true;
                }
                if let Some(&best_in_32) = ord
                    .iter()
                    .take(32)
                    .max_by(|&&a, &&b| coarse_res[a].0.total_cmp(&coarse_res[b].0))
                {
                    fine_set[best_in_32] = true;
                }
                if let Some(&best_in_16) = ord
                    .iter()
                    .take(16)
                    .max_by(|&&a, &&b| coarse_res[a].0.total_cmp(&coarse_res[b].0))
                {
                    fine_set[best_in_16] = true;
                }
            }

            let fine_indices: Vec<usize> = (0..cands.len()).filter(|&i| fine_set[i]).collect();
            let fine_cands: Vec<_> = fine_indices.iter().map(|&i| cands[i]).collect();
            let fine_res = eval_candidates_parallel(
                &wgame,
                &fine_cands,
                &fine_seeds,
                &rollout_trainer,
                pt_favor,
                threads,
            )?;
            let mut mean_map = vec![f64::NEG_INFINITY; cands.len()];
            let mut ucvar_map = vec![f64::NEG_INFINITY; cands.len()];
            for (pos, &idx_cand) in fine_indices.iter().enumerate() {
                mean_map[idx_cand] = fine_res[pos].0;
                ucvar_map[idx_cand] = fine_res[pos].1;
            }

            let best120_idx = fine_indices
                .iter()
                .copied()
                .max_by(|&a, &b| mean_map[a].total_cmp(&mean_map[b]))
                .unwrap_or(0);
            let best120_mean = mean_map[best120_idx];
            let best120_ucvar = ucvar_map[best120_idx];
            let best801_mean = fine_indices
                .iter()
                .copied()
                .filter(|&i| respects_801[i])
                .map(|i| mean_map[i])
                .fold(f64::NEG_INFINITY, f64::max);
            let regret_801_lock = (best120_mean - best801_mean).max(0.0);

            let eval_subset = |ord: &[usize], k: usize| -> f64 {
                let best_k = ord
                    .iter()
                    .take(k)
                    .map(|&i| mean_map[i])
                    .fold(f64::NEG_INFINITY, f64::max);
                (best120_mean - best_k).max(0.0)
            };
            let rank_of = |ord: &[usize], target: usize| -> usize {
                ord.iter().position(|&i| i == target).map_or(120, |p| p + 1)
            };

            let r32_r = eval_subset(&order_route, 32);
            let r16_r = eval_subset(&order_route, 16);
            let r1_r = (best120_mean - mean_map[order_route[0]]).max(0.0);
            let rk_r = rank_of(&order_route, best120_idx);
            let hit32_r = u8::from(rk_r <= 32);

            let r32_n = eval_subset(&order_noroute, 32);
            let r16_n = eval_subset(&order_noroute, 16);
            let r1_n = (best120_mean - mean_map[order_noroute[0]]).max(0.0);
            let rk_n = rank_of(&order_noroute, best120_idx);
            let hit32_n = u8::from(rk_n <= 32);

            writeln!(
                w_out,
                "{seed},{deck_tag},{window},{turn},{best120_mean:.2},{best120_ucvar:.2},{best801_mean:.2},{regret_801_lock:.2},{r32_r:.2},{r16_r:.2},{r1_r:.2},{rk_r},{hit32_r},{r32_n:.2},{r16_n:.2},{r1_n:.2},{rk_n},{hit32_n}"
            )?;
            if let Some(tout) = train_out.as_mut() {
                let feats = rollout_trainer.extract_advice_slot_features(&wgame)?;
                let q_all: Vec<f64> = (0..cands.len())
                    .map(|i| {
                        if mean_map[i].is_finite() {
                            mean_map[i]
                        } else {
                            coarse_res[i].0
                        }
                    })
                    .collect();
                let perms: Vec<[u8; 5]> = cands.iter().map(|a| a.0).collect();
                let rec = serde_json::json!({
                    "seed": seed,
                    "deck_tag": deck_tag,
                    "window": window,
                    "turn": turn,
                    "feats": feats,
                    "perms": perms,
                    "respects_801": respects_801,
                    "q_mean": q_all,
                });
                writeln!(tout, "{rec}")?;
            }
            total_windows += 1;
        }
        w_out.flush()?;
        if let Some(tout) = train_out.as_mut() {
            tout.flush()?;
        }
    }
    eprintln!(
        "# advice-diag done: deck_tag={deck_tag} games={games} windows={total_windows} elapsed={:.1}s out={}",
        started.elapsed().as_secs_f64(),
        out_path.display()
    );
    Ok(())
}

/// 估分与零漂移运气验证：`bench luck --games 20 --seed 73200 --search-n 2048 [--per-turn] [--time-limit-secs 600] [--out path]`
///
/// 整局用搜索训练员推进，同时记录 Train 与 Advice 决策面的零漂移 TD 运气与 P90 快照；
/// 每完成一局立刻 `flush`，`--time-limit-secs > 0` 时按软截断停开新局并收尾当前局。
fn cmd_luck(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 20)?;
    let seed0 = parse_usize(args, "--seed", 73200)? as u64;
    let search_n = parse_usize(args, "--search-n", env.config.search.search_n)?;
    let time_limit_secs = parse_usize(args, "--time-limit-secs", 0)? as u64;
    let out_path = parse_arg(args, "--out");
    anyhow::ensure!(
        search_n > 0,
        "--search-n 必须大于 0（0 = 手写档，无搜索估分）"
    );
    let mut config = env.config.clone();
    config.search.search_n = search_n;

    let mut out: Box<dyn Write> = match out_path {
        Some(ref path) => {
            let file_path = Path::new(path);
            if let Some(parent) = file_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建输出目录失败: {}", parent.display()))?;
            }
            let file = File::create(file_path)
                .with_context(|| format!("创建输出文件失败: {}", file_path.display()))?;
            Box::new(BufWriter::new(file))
        }
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };

    writeln!(
        out,
        "# games={games} seed0={seed0} search_n={search_n} max_turn={} uma={} cards={:?} time_limit_secs={time_limit_secs}",
        matsuri_core::MAX_TURN,
        env.engine.sim.uma,
        env.engine.sim.cards
    )?;
    let per_turn = args.iter().any(|arg| arg == "--per-turn");
    writeln!(
        out,
        "seed,first_turn,first_E,last_turn,last_E,delta,b,reg_slope,decisions,score,pt,pure_luck_total,skill_total,luck_z,p90_prob,quit_status"
    )?;
    if per_turn {
        writeln!(
            out,
            "# per-turn T,seed,turn,surface,expected,stdev,candidates,baseline,selected,hand,best,pure_luck_total,pure_luck_delta,skill_total,luck_z,p90_prob,sigma_rem,quit_status,darc_lambda,darc_gate_safe,darc_flipped"
        )?;
    }
    out.flush()?;

    let started = Instant::now();
    let mut firsts = Vec::with_capacity(games);
    let mut lasts = Vec::with_capacity(games);
    let mut deltas = Vec::with_capacity(games);
    let mut slopes = Vec::with_capacity(games);
    let mut regs = Vec::with_capacity(games);
    let mut final_lucks = Vec::with_capacity(games);
    let mut game_luck_slopes = Vec::with_capacity(games);
    let mut pure_luck_by_turn: BTreeMap<i32, Vec<f64>> = BTreeMap::new();
    let assert_darc_deadzone = args.iter().any(|arg| arg == "--assert-darc-deadzone");
    let gate = args.iter().any(|arg| arg == "--gate");
    let mut deadzone_decisions = 0usize;
    let mut deadzone_flips = 0usize;
    let mut advice_decisions = 0usize;

    for index in 0..games {
        if time_limit_secs > 0 && started.elapsed().as_secs_f64() >= time_limit_secs as f64 {
            writeln!(
                out,
                "# soft_cutoff reached after {index} games ({:.1}s >= {time_limit_secs}s)",
                started.elapsed().as_secs_f64()
            )?;
            out.flush()?;
            break;
        }
        let seed = seed0 + index as u64;
        let trainer = LuckTrainer::new(
            MatsuriSearchTrainer::new(
                config.clone(),
                env.engine.search.clone().with_search_n(search_n),
            )?
            .with_unbiased_eval_n(256),
            config.p90.clone(),
        )?;
        let mut game = env.build(&config)?;
        game.set_rule_master(seed);
        let mut rng = StdRng::seed_from_u64(seed);
        game.run_full_game(&trainer, &mut rng)?;
        let rows = trainer.rows();
        let train_rows: Vec<LuckRow> = rows
            .iter()
            .filter(|row| row.surface == "train")
            .cloned()
            .collect();
        let Some(first) = train_rows.first() else {
            bail!("seed {seed} 未记录到任何 Train 搜索决策");
        };
        let Some(last) = train_rows.last() else {
            bail!("seed {seed} 未记录到任何 Train 搜索决策");
        };
        let span = last.turn - first.turn;
        anyhow::ensure!(span > 0, "seed {seed} 首末回合相同（T{}）", first.turn);
        let delta = last.expected - first.expected;
        let b = delta / f64::from(span);
        let reg = ols_slope(&train_rows).unwrap_or(0.0);
        let score = game.uma().calc_score()?;
        let pt = game.uma().total_pt()?;
        let final_row = rows.last().unwrap_or(last);
        writeln!(
            out,
            "{seed},{},{:.1},{},{:.1},{:+.1},{:.3},{:.3},{},{score},{pt},{:+.1},{:+.1},{:+.3},{:.4},{}",
            first.turn,
            first.expected,
            last.turn,
            last.expected,
            delta,
            b,
            reg,
            rows.len(),
            final_row.pure_luck_total,
            final_row.skill_total,
            final_row.luck_z,
            final_row.p90_prob,
            final_row.quit_status
        )?;
        let advice_rows = trainer.advice_rows();
        advice_decisions += advice_rows.len();
        for (turn, label) in advice_rows {
            writeln!(out, "A,{seed},{turn},{label}")?;
        }
        for row in &rows {
            if row.luck_z <= config.search.darc.z_cut {
                deadzone_decisions += 1;
                if row.darc_flipped {
                    deadzone_flips += 1;
                }
            }
        }
        for row in &train_rows {
            pure_luck_by_turn
                .entry(row.turn)
                .or_default()
                .push(row.pure_luck_total);
        }
        if per_turn {
            for row in &rows {
                writeln!(
                    out,
                    "T,{seed},{},{},{:.1},{:.1},{},{:.1},{:.1},{:.1},{:.1},{:+.1},{:+.1},{:+.1},{:+.3},{:.4},{:.1},{},{:.4},{},{}",
                    row.turn,
                    row.surface,
                    row.expected,
                    row.stdev,
                    row.candidates,
                    row.baseline,
                    row.selected,
                    row.hand,
                    row.best,
                    row.pure_luck_total,
                    row.pure_luck_delta,
                    row.skill_total,
                    row.luck_z,
                    row.p90_prob,
                    row.sigma_rem,
                    row.quit_status,
                    row.darc_lambda,
                    u8::from(row.darc_gate_safe),
                    u8::from(row.darc_flipped),
                )?;
            }
        }
        out.flush()?;
        firsts.push(first.expected);
        lasts.push(last.expected);
        deltas.push(delta);
        slopes.push(b);
        regs.push(reg);
        final_lucks.push(final_row.pure_luck_total);
        game_luck_slopes.push(final_row.pure_luck_total / f64::from(span));
    }

    let mut report = |name: &str, values: &[f64]| -> Result<()> {
        let mean = umaai_core::stats::mean(values);
        let sd = umaai_core::stats::stdev(values);
        let se = if values.is_empty() {
            0.0
        } else {
            sd / (values.len() as f64).sqrt()
        };
        let ci = 1.96 * se;
        let t = if se > 0.0 { mean / se } else { 0.0 };
        writeln!(
            out,
            "# {name}: mean={mean:.3} sd={sd:.3} se={se:.3} ci95=±{ci:.3} t={t:.2} n={}",
            values.len()
        )?;
        Ok(())
    };
    report("first_E", &firsts)?;
    report("last_E", &lasts)?;
    report("delta", &deltas)?;
    report("b_gap", &slopes)?;
    report("b_regression", &regs)?;
    let mut zero_drift_ok = true;
    if let Some(zd) = summarize_zero_drift(&final_lucks, &game_luck_slopes, &pure_luck_by_turn) {
        let ci_contains_zero =
            (zd.slope_mean - zd.slope_ci95) <= 0.0 && (zd.slope_mean + zd.slope_ci95) >= 0.0;
        let verdict = if ci_contains_zero && zd.final_luck_t.abs() <= 2.0 {
            "PASS"
        } else {
            "WARN"
        };
        zero_drift_ok = verdict == "PASS";
        writeln!(
            out,
            "# zero_drift_gate: games={} final_L={:+.1} se={:.1} t={:+.2} slope={:+.3} ci95=±{:.3} max_abs_mean={:.1} max_abs_z={:.2} worst_turn=T{} verdict={verdict}",
            zd.games,
            zd.final_luck_mean,
            zd.final_luck_se,
            zd.final_luck_t,
            zd.slope_mean,
            zd.slope_ci95,
            zd.max_abs_mean,
            zd.max_abs_z,
            zd.worst_turn
        )?;
    }
    let dz_verdict = if deadzone_flips == 0 { "PASS" } else { "FAIL" };
    writeln!(out, "# advice_decisions: count={advice_decisions}")?;
    writeln!(
        out,
        "# darc_deadzone: decisions={deadzone_decisions} flips={deadzone_flips} z_cut={:.2} verdict={dz_verdict}",
        config.search.darc.z_cut
    )?;
    out.flush()?;
    if (assert_darc_deadzone || gate) && deadzone_flips > 0 {
        bail!(
            "D-ARC 死区门禁失败: luck_z <= {:.2} 出现 {deadzone_flips}/{deadzone_decisions} 次翻转",
            config.search.darc.z_cut
        );
    }
    if gate && !zero_drift_ok {
        bail!("zero_drift_gate 未通过（verdict=WARN）");
    }
    Ok(())
}

/// 决策链分段：bench micro --turn 32 --iters 2000
fn cmd_micro(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let iters = parse_usize(args, "--iters", 2000)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let trainer = MatsuriTrainer::new(config.clone());
    let train_actions: Vec<usize> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Train(train) => Some(usize::from(*train)),
            _ => None,
        })
        .collect();

    println!(
        "# turn={turn} actions={} train_actions={train_actions:?} iters={iters}",
        actions.len()
    );
    let clone_ns = bench(iters, || {
        black_box(black_box(&game).clone());
    });
    println!("clone_whole_game       {clone_ns:10.1}");
    let mut no_log = game.clone();
    no_log.event_log.clear();
    no_log.reset_event_queue();
    let clone_nolog = bench(iters, || {
        black_box(black_box(&no_log).clone());
    });
    println!("clone_no_evlog         {clone_nolog:10.1}");
    let mut no_cfg = game.clone();
    no_cfg.config = MatsuriConfig::default();
    let clone_nocfg = bench(iters, || {
        black_box(black_box(&no_cfg).clone());
    });
    println!("clone_cfg_default      {clone_nocfg:10.1}");
    let mut slim = game.clone();
    slim.event_log.clear();
    slim.reset_event_queue();
    slim.config = MatsuriConfig::default();
    let clone_slim = bench(iters, || {
        black_box(black_box(&slim).clone());
    });
    println!("clone_slim             {clone_slim:10.1}");
    let preview_ns = bench(iters.max(200), || {
        for &train in &train_actions {
            black_box(black_box(&game).preview_training(train, false).ok());
        }
    });
    println!(
        "preview_train_x{}      {preview_ns:10.1}  per_call={:.1}",
        train_actions.len(),
        preview_ns / train_actions.len() as f64
    );
    let keiko_ns = bench(iters.max(200), || {
        for &train in &train_actions {
            black_box(black_box(&game).preview_training(train, true).ok());
        }
    });
    println!(
        "preview_keiko_x{}      {keiko_ns:10.1}  per_call={:.1}",
        train_actions.len(),
        keiko_ns / train_actions.len() as f64
    );
    let resource_ns = bench(iters.max(200), || {
        for action in &actions {
            black_box(black_box(&game).preview_action_resources(action));
        }
    });
    println!(
        "resource_preview_x{}   {resource_ns:10.1}  per_call={:.1}",
        actions.len(),
        resource_ns / actions.len() as f64
    );
    let mut rng = StdRng::seed_from_u64(seed);
    let select_ns = bench(iters.max(200), || {
        black_box(
            trainer
                .select_action(black_box(&game), black_box(&actions), &mut rng)
                .ok(),
        );
    });
    println!("select_action          {select_ns:10.1}");
    let explain_ns = bench(iters.max(200), || {
        black_box(
            trainer
                .explain_action(black_box(&game), black_box(&actions))
                .ok(),
        );
    });
    println!("explain_action         {explain_ns:10.1}  (choose + 全量打分)");
    let pt_favor = game.config.deck.trainer.pt_favor_rate;
    let score_ns = bench(iters, || {
        black_box(game.search_score(pt_favor).ok());
    });
    println!("search_score           {score_ns:10.1}");
    let list_ns = bench(iters.max(200), || {
        black_box(black_box(&game).list_actions().ok());
    });
    println!("list_actions           {list_ns:10.1}");
    if let Some((adv_game, adv_actions)) = capture_advice_root(env, &config, seed, 23)? {
        let adv_iters = (iters / 10).clamp(20, 200);
        let adv_ns = bench(adv_iters, || {
            black_box(
                trainer
                    .select_action(black_box(&adv_game), black_box(&adv_actions), &mut rng)
                    .ok(),
            );
        });
        println!(
            "advice_select_x{:<3}     {adv_ns:10.1}  per_cand={:.1}  (T{})",
            adv_actions.len(),
            adv_ns / adv_actions.len() as f64,
            adv_game.turn()
        );
    }
    Ok(())
}

/// 捕获首个 `turn >= min_turn` 的教诲分配决策点（通过公开 `Trainer` 契约，不泄漏内部方法）
fn capture_advice_root(
    env: &Env,
    config: &MatsuriConfig,
    seed: u64,
    min_turn: i32,
) -> Result<Option<(MatsuriGame, Vec<Action>)>> {
    struct AdviceCapture {
        inner: MatsuriTrainer,
        min_turn: i32,
        slot: Mutex<Option<(MatsuriGame, Vec<Action>)>>,
    }
    impl Trainer<MatsuriGame> for AdviceCapture {
        fn select_action(
            &self,
            game: &MatsuriGame,
            actions: &[Action],
            rng: &mut StdRng,
        ) -> Result<usize> {
            if game.turn() >= self.min_turn
                && actions
                    .iter()
                    .any(|action| matches!(action, Action::AssignAdvice(_)))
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
    let capture = AdviceCapture {
        inner: MatsuriTrainer::new(config.clone()),
        min_turn,
        slot: Mutex::new(None),
    };
    let mut game = env.build(config)?;
    game.record_events = false;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&capture, &mut rng)?;
    while game.next() {
        game.run_stage(&capture, &mut rng)?;
        if capture.slot.lock().ok().is_some_and(|slot| slot.is_some()) {
            break;
        }
    }
    Ok(capture.slot.lock().ok().and_then(|mut slot| slot.take()))
}

/// 只累计决策耗时的包装训练员（原子累加，不逐条记录，热路径开销最小）
struct SumTrainer {
    inner: MatsuriTrainer,
    select_ns: AtomicU64,
    select_n: AtomicU64,
    event_ns: AtomicU64,
    event_n: AtomicU64,
}

impl SumTrainer {
    fn new(inner: MatsuriTrainer) -> Self {
        Self {
            inner,
            select_ns: AtomicU64::new(0),
            select_n: AtomicU64::new(0),
            event_ns: AtomicU64::new(0),
            event_n: AtomicU64::new(0),
        }
    }

    fn add(counter: &AtomicU64, n: &AtomicU64, started: Instant) {
        counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        n.fetch_add(1, Ordering::Relaxed);
    }
}

impl Trainer<MatsuriGame> for SumTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let started = Instant::now();
        let chosen = self.inner.select_action(game, actions, rng)?;
        Self::add(&self.select_ns, &self.select_n, started);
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
        Self::add(&self.event_ns, &self.event_n, started);
        Ok(chosen)
    }
}

/// 平铺并行（std::thread）rollout：bench flat --turn 32 --rollouts 2048 --threads 24
///
/// 与 `root` 的引擎嵌套 rayon 路径对照：同样从固定根跑 total 次 rollout，只把并行
/// 组织换成「一层线程池 × 每线程串行 rollout」，用来判断瓶颈是搜索调度还是工作负载本身。
fn cmd_flat(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let total = parse_usize(args, "--rollouts", 2048)?;
    let threads = parse_usize(args, "--threads", 8)?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let game = Arc::new(game);
    let actions = Arc::new(actions);
    let pt = config.deck.trainer.pt_favor_rate;
    let trainer = Arc::new(MatsuriTrainer::new(config));
    let per = total.div_ceil(threads);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for thread in 0..threads {
        let game = game.clone();
        let actions = actions.clone();
        let trainer = trainer.clone();
        handles.push(std::thread::spawn(move || -> f64 {
            let mut sum = 0.0;
            for k in 0..per {
                let index = (thread * per + k) % actions.len().max(1);
                let rollout_seed = seed.wrapping_add((thread * per + k) as u64);
                if let Ok(score) = rollout_with(&game, &actions[index], rollout_seed, &*trainer, pt)
                {
                    sum += score;
                }
            }
            sum
        }));
    }
    let mut sum = 0.0;
    for handle in handles {
        sum += handle
            .join()
            .map_err(|_| anyhow::anyhow!("rollout 线程 panic"))?;
    }
    let elapsed = started.elapsed();
    println!(
        "# turn={turn} threads={threads} rollouts={} elapsed_ms={:.1} ns_per_rollout={:.0} checksum={sum:.1}",
        per * threads,
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_nanos() as f64 / (per * threads) as f64
    );
    Ok(())
}

/// 统计训练员内部分配的包装训练员（`bench allocs` 用）
struct AllocCountTrainer {
    inner: MatsuriTrainer,
    action: AtomicU64,
    action_n: AtomicU64,
    event: AtomicU64,
    event_n: AtomicU64,
}

impl Trainer<MatsuriGame> for AllocCountTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        let chosen = self.inner.select_action(game, actions, rng)?;
        self.action.fetch_add(
            ALLOC_COUNT.load(Ordering::Relaxed) - before,
            Ordering::Relaxed,
        );
        self.action_n.fetch_add(1, Ordering::Relaxed);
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
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        let chosen = self.inner.select_event_choice(game, event, choices, rng)?;
        self.event.fetch_add(
            ALLOC_COUNT.load(Ordering::Relaxed) - before,
            Ordering::Relaxed,
        );
        self.event_n.fetch_add(1, Ordering::Relaxed);
        Ok(chosen)
    }
}

/// 单次 rollout 的分段成本：耗时 / 分配次数 / 申请字节
#[derive(Clone, Copy, Default)]
struct StageCost {
    us: f64,
    allocs: u64,
    bytes: u64,
}

impl StageCost {
    fn since(before: (u64, u64), started: Instant) -> Self {
        Self {
            us: started.elapsed().as_secs_f64() * 1e6,
            allocs: ALLOC_COUNT.load(Ordering::Relaxed) - before.0,
            bytes: ALLOC_BYTES.load(Ordering::Relaxed) - before.1,
        }
    }
}

/// 分配计数快照（配合 StageCost 取差）
fn alloc_marks() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

/// 单次 rollout 的分配计数：bench allocs --turn 32
fn cmd_allocs(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let action_index = parse_usize(args, "--action", 0)?;
    let max_per_stage = parse_f64_opt(args, "--max-per-stage")?;
    let max_trainer_allocs = parse_u64_opt(args, "--max-trainer-allocs")?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let action = actions.get(action_index).context("动作下标越界")?;
    let trainer = AllocCountTrainer {
        inner: MatsuriTrainer::new(config),
        action: AtomicU64::new(0),
        action_n: AtomicU64::new(0),
        event: AtomicU64::new(0),
        event_n: AtomicU64::new(0),
    };
    let mut rng = StdRng::seed_from_u64(seed);
    // 全程开窗：状态 fork 与根动作也属于单次 rollout 的真实成本，分段单独回报
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    COUNT_ALLOCS.store(true, Ordering::Relaxed);

    let fork_from = alloc_marks();
    let fork_started = Instant::now();
    let mut sim = game.fork_for_rollout(seed);
    let fork = StageCost::since(fork_from, fork_started);

    let root_from = alloc_marks();
    let root_started = Instant::now();
    sim.apply_root_action(action, &mut rng)?;
    let root = StageCost::since(root_from, root_started);

    // 与引擎 simulate_common_extract 同序：根动作后补完阶段（Train 根为空实现）
    let finish_from = alloc_marks();
    let finish_started = Instant::now();
    sim.finish_root_stage(action, &trainer.inner, &mut rng)?;
    let finish = StageCost::since(finish_from, finish_started);

    let sim_from = alloc_marks();
    let started = Instant::now();
    let mut turns = 0usize;
    let mut stage_allocs = [0u64; 5];
    let mut stage_counts = [0u64; 5];
    while sim.next() {
        let index = usize::try_from(sim.stage().get()).unwrap_or(4).min(4);
        let before = ALLOC_COUNT.load(Ordering::Relaxed);
        sim.run_stage(&trainer, &mut rng)?;
        stage_allocs[index] += ALLOC_COUNT.load(Ordering::Relaxed) - before;
        stage_counts[index] += 1;
        turns += 1;
    }
    let end_before = ALLOC_COUNT.load(Ordering::Relaxed);
    sim.on_simulation_end(&trainer, &mut rng)?;
    let end_allocs = ALLOC_COUNT.load(Ordering::Relaxed) - end_before;
    let sim_cost = StageCost::since(sim_from, started);
    COUNT_ALLOCS.store(false, Ordering::Relaxed);
    println!(
        "# per_stage_allocs Begin={} Train={} End={} Distribute={} AfterTrain={} on_end={}",
        stage_allocs[0],
        stage_allocs[1],
        stage_allocs[2],
        stage_allocs[3],
        stage_allocs[4],
        end_allocs
    );
    println!(
        "# per_stage_calls Begin={} Train={} End={} Distribute={} AfterTrain={}",
        stage_counts[0], stage_counts[1], stage_counts[2], stage_counts[3], stage_counts[4]
    );
    let counts = sim_cost.allocs;
    let bytes = sim_cost.bytes;
    let per_stage = counts as f64 / turns.max(1) as f64;
    println!(
        "# split fork_us={:.1} fork_allocs={} fork_bytes={} root_us={:.1} root_allocs={} root_bytes={} finish_us={:.1} finish_allocs={} finish_bytes={} sim_us={:.1} sim_allocs={} sim_bytes={}",
        fork.us,
        fork.allocs,
        fork.bytes,
        root.us,
        root.allocs,
        root.bytes,
        finish.us,
        finish.allocs,
        finish.bytes,
        sim_cost.us,
        sim_cost.allocs,
        sim_cost.bytes
    );
    println!(
        "# turn={turn} stages={turns} elapsed_us={:.1} allocs={counts} bytes={bytes} per_stage_allocs={per_stage:.1}",
        sim_cost.us
    );
    println!(
        "# avg_alloc_bytes={:.1} total_kib={:.1}",
        bytes as f64 / counts.max(1) as f64,
        bytes as f64 / 1024.0
    );
    let trainer_action = trainer.action.load(Ordering::Relaxed);
    let trainer_event = trainer.event.load(Ordering::Relaxed);
    println!(
        "# trainer_allocs action={trainer_action} n={} event={trainer_event} n={}",
        trainer.action_n.load(Ordering::Relaxed),
        trainer.event_n.load(Ordering::Relaxed)
    );
    if let Some(limit) = max_per_stage {
        anyhow::ensure!(
            per_stage <= limit,
            "allocs 门禁失败: per_stage_allocs={per_stage:.2} > 上限 {limit:.2}"
        );
    }
    if let Some(limit) = max_trainer_allocs {
        let total_trainer = trainer_action + trainer_event;
        anyhow::ensure!(
            total_trainer <= limit,
            "allocs 门禁失败: trainer_allocs={total_trainer} > 上限 {limit}"
        );
    }
    Ok(())
}

/// 高收益快门禁：`bench gate [--games 64] [--seed 30000000] [--search-n 128]`
///
/// 校验 3 项确定性/单调性不变量（任一失败非零退出）：
/// 1. 蒸馏正向收益：CRN 配对断言 `distilled > plain`（95% CI 下界 > 0）；
/// 2. 切状态单调性：CRN 配对断言 `qiezhe > xiaoqie > none`（95% CI 下界 > 0）；
/// 3. 生产搜索确定性：默认 `Race + D-ARC` 固定根同种子两跑零 rollout 失败且逐位一致。
fn cmd_gate(env: &Env, args: &[String]) -> Result<()> {
    let games = parse_usize(args, "--games", 64)?;
    let seed0 = parse_usize(args, "--seed", 30_000_000)? as u64;
    let search_n = parse_usize(args, "--search-n", 128)?;
    anyhow::ensure!(games >= 16, "--games 至少 16（当前 {games}）");
    anyhow::ensure!(search_n > 0, "--search-n 必须大于 0");

    let run_hand = |cfg: &MatsuriConfig, n: usize| -> Result<Vec<f64>> {
        let tpl = env.build(cfg)?;
        let trainer = MatsuriTrainer::new(cfg.clone());
        (0..n)
            .map(|i| {
                play_from_template(&tpl, seed0 + i as u64, &trainer).map(|out| f64::from(out.score))
            })
            .collect()
    };

    // 1. 蒸馏正向收益（CRN 配对）
    let cfg_distilled = env.config.clone();
    anyhow::ensure!(
        cfg_distilled.distilled.is_some(),
        "当前配置未载入蒸馏权重，无法验证蒸馏正向收益"
    );
    let mut cfg_plain = cfg_distilled.clone();
    cfg_plain.distilled = None;
    let plain_scores = run_hand(&cfg_plain, games)?;
    let distilled_scores = run_hand(&cfg_distilled, games)?;
    let lift = umaai_core::stats::paired(&plain_scores, &distilled_scores)?;
    println!(
        "[gate] distilled_lift: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        lift.n, lift.mean, lift.ci95, lift.t, lift.wins, lift.losses, lift.ties
    );
    anyhow::ensure!(
        lift.mean - lift.ci95 > 0.0,
        "蒸馏正向收益门禁失败: delta={:+.1} ci95=±{:.1}",
        lift.mean,
        lift.ci95
    );

    // 2. 切状态单调性：none < xiaoqie < qiezhe（CRN 配对）
    let qie_games = (games / 2).max(16);
    let mut cfg_none = env.config.clone();
    cfg_none.pre.qie = Qie::None;
    let mut cfg_xiao = env.config.clone();
    cfg_xiao.pre.qie = Qie::Xiaoqie;
    let mut cfg_qie = env.config.clone();
    cfg_qie.pre.qie = Qie::Qiezhe;
    let s_none = run_hand(&cfg_none, qie_games)?;
    let s_xiao = run_hand(&cfg_xiao, qie_games)?;
    let s_qie = run_hand(&cfg_qie, qie_games)?;
    let d_xn = umaai_core::stats::paired(&s_none, &s_xiao)?;
    let d_qx = umaai_core::stats::paired(&s_xiao, &s_qie)?;
    println!(
        "[gate] qie_xiao_vs_none: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        d_xn.n, d_xn.mean, d_xn.ci95, d_xn.t, d_xn.wins, d_xn.losses, d_xn.ties
    );
    println!(
        "[gate] qie_qiezhe_vs_xiao: n={} delta={:+.1} ci95=±{:.1} t={:+.2} W/L/T={}/{}/{}",
        d_qx.n, d_qx.mean, d_qx.ci95, d_qx.t, d_qx.wins, d_qx.losses, d_qx.ties
    );
    anyhow::ensure!(
        d_xn.mean - d_xn.ci95 > 0.0,
        "小切单调性门禁失败: xiaoqie-none={:+.1} ±{:.1}",
        d_xn.mean,
        d_xn.ci95
    );
    anyhow::ensure!(
        d_qx.mean - d_qx.ci95 > 0.0,
        "切者单调性门禁失败: qiezhe-xiaoqie={:+.1} ±{:.1}",
        d_qx.mean,
        d_qx.ci95
    );

    // 3. 生产搜索 Race + D-ARC 固定根确定性与零 rollout 失败
    let mut search_cfg = env.config.clone();
    search_cfg.search.scheme = SearchSchemeKind::Race;
    search_cfg.search.darc = matsuri_core::DarcConfig::default();
    search_cfg.search.search_n = search_n;
    let (root_game, actions) = capture_root(env, &search_cfg, seed0, 32)?;
    let eng_search = env.engine.search.clone().with_search_n(search_n);
    let t1 = MatsuriSearchTrainer::new(search_cfg.clone(), eng_search.clone())?;
    let t2 = MatsuriSearchTrainer::new(search_cfg, eng_search)?;
    let mut rng1 = StdRng::seed_from_u64(seed0);
    let mut rng2 = StdRng::seed_from_u64(seed0);
    let c1 = t1.select_action(&root_game, &actions, &mut rng1)?;
    let c2 = t2.select_action(&root_game, &actions, &mut rng2)?;
    let h1 = t1.last_health().context("缺少首次搜索健康统计")?;
    let h2 = t2.last_health().context("缺少复跑搜索健康统计")?;
    println!(
        "[gate] race_darc_determinism: turn=32 search_n={search_n} chosen={c1} planned={} failed={}",
        h1.planned, h1.failed
    );
    anyhow::ensure!(
        h1.failed == 0 && h2.failed == 0,
        "Race+D-ARC 搜索出现 rollout 失败: run1={} run2={}",
        h1.failed,
        h2.failed
    );
    anyhow::ensure!(c1 == c2, "Race+D-ARC 同种子决策不一致: {c1} != {c2}");
    anyhow::ensure!(
        t1.last_search() == t2.last_search(),
        "Race+D-ARC 同种子搜索摘要不一致"
    );
    println!("# gate: ALL PASS");
    Ok(())
}

/// rollout 内按阶段拆分：bench stages --turn 32
fn cmd_stages(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let action_index = parse_usize(args, "--action", 0)?;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let action = actions.get(action_index).context("动作下标越界")?;
    let trainer = SumTrainer::new(MatsuriTrainer::new(config.clone()));

    let mut rng = StdRng::seed_from_u64(seed);
    let fork_started = Instant::now();
    let mut sim = game.fork_for_rollout(seed);
    let fork_ns = fork_started.elapsed().as_nanos() as u64;
    let root_started = Instant::now();
    sim.apply_root_action(action, &mut rng)?;
    let root_ns = root_started.elapsed().as_nanos() as u64;
    // 与引擎 simulate_common_extract 同序：根动作后补完阶段（Train 根为空实现）
    let finish_started = Instant::now();
    sim.finish_root_stage(action, &trainer.inner, &mut rng)?;
    let finish_ns = finish_started.elapsed().as_nanos() as u64;

    let mut sums = [0u64; 5];
    let mut counts = [0u64; 5];
    let mut wait_ns = 0u64;
    let mut wait_n = 0u64;
    while {
        let started = Instant::now();
        let more = sim.next();
        wait_ns += started.elapsed().as_nanos() as u64;
        if more {
            wait_n += 1;
        }
        more
    } {
        let id = sim.stage().get();
        let index = usize::try_from(id).unwrap_or(4).min(4);
        let started = Instant::now();
        sim.run_stage(&trainer, &mut rng)?;
        let elapsed = started.elapsed().as_nanos() as u64;
        sums[index] += elapsed;
        counts[index] += 1;
    }
    let end_started = Instant::now();
    sim.on_simulation_end(&trainer, &mut rng)?;
    let end_ns = end_started.elapsed().as_nanos() as u64;

    let total: u64 = sums.iter().sum::<u64>() + fork_ns + root_ns + finish_ns + end_ns;
    let select_ns = trainer.select_ns.load(Ordering::Relaxed);
    let select_n = trainer.select_n.load(Ordering::Relaxed);
    let event_ns = trainer.event_ns.load(Ordering::Relaxed);
    let event_n = trainer.event_n.load(Ordering::Relaxed);
    println!(
        "# turn={turn} seed={seed} action={action} stage_calls={} total_us={:.1}",
        counts.iter().sum::<u64>(),
        total as f64 / 1e3
    );
    println!("stage,Begin,Train,End,Distribute,AfterTrain,next,root,finish,fork,on_end,total");
    let row = |values: &[f64]| {
        values
            .iter()
            .map(|v| format!("{v:.1}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let us = |ns: u64| ns as f64 / 1e3;
    println!(
        "us,{}",
        row(&[
            us(sums[0]),
            us(sums[1]),
            us(sums[2]),
            us(sums[3]),
            us(sums[4]),
            us(wait_ns),
            us(root_ns),
            us(finish_ns),
            us(fork_ns),
            us(end_ns),
            us(total),
        ])
    );
    println!(
        "share%,{}",
        row(&[
            shares(sums[0], total),
            shares(sums[1], total),
            shares(sums[2], total),
            shares(sums[3], total),
            shares(sums[4], total),
            shares(wait_ns, total),
            shares(root_ns, total),
            shares(finish_ns, total),
            shares(fork_ns, total),
            shares(end_ns, total),
            100.0,
        ])
    );
    println!(
        "calls,{},{},{},{},{},{},{},{},{},{},{}",
        counts[0], counts[1], counts[2], counts[3], counts[4], wait_n, 1, 1, 1, 1, 1
    );
    println!(
        "# trainer.action_us={:.1} n={select_n} trainer.event_us={:.1} n={event_n}",
        select_ns as f64 / 1e3,
        event_ns as f64 / 1e3
    );
    Ok(())
}

/// 百分比（分母 0 时返回 0）
fn shares(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

/// 阶段内单点 ns/op：bench parts --turn 32 --iters 2000
fn cmd_parts(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let iters = parse_usize(args, "--iters", 2000)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    println!("# turn={turn} actions={} iters={iters}", actions.len());

    let mut rng = StdRng::seed_from_u64(seed);
    let events_ns = bench(iters, || {
        black_box(black_box(&game).generate_events(&mut rng));
    });
    println!("generate_events        {events_ns:10.1}");

    let mut mutable = game.clone();
    let distribute_ns = bench(iters, || {
        black_box(black_box(&mut mutable).distribute_all(&mut rng).ok());
    });
    println!("distribute_all         {distribute_ns:10.1}");
    let hint_ns = bench(iters, || {
        black_box(black_box(&mut mutable).distribute_hint(&mut rng).ok());
    });
    println!("distribute_hint        {hint_ns:10.1}");
    let list_ns = bench(iters.max(200), || {
        black_box(black_box(&game).list_actions().ok());
    });
    println!("list_actions           {list_ns:10.1}");
    let dist_clone_ns = bench(iters, || {
        let mut copy = black_box(&game).clone();
        black_box(black_box(&mut copy).distribute_all(&mut rng).ok());
    });
    println!(
        "distribute+clone       {dist_clone_ns:10.1}  (clone 参考 {} )",
        bench(iters, || {
            black_box(black_box(&game).clone());
        })
    );
    Ok(())
}

/// rollout 内决策成本分布：bench trace --turn 32
fn cmd_trace(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    let trainer = TimingTrainer::new(MatsuriTrainer::new(config.clone()));
    let mut rng = StdRng::seed_from_u64(seed);
    let mut sim = game.fork_for_rollout(seed);
    sim.apply_root_action(&actions[0], &mut rng)?;
    while sim.next() {
        sim.run_stage(&trainer, &mut rng)?;
    }
    sim.on_simulation_end(&trainer, &mut rng)?;
    let rows = trainer.rows();
    let total: u64 = rows.iter().map(|row| row.2).sum();
    println!(
        "# turn={turn} decision_points={} total_decision_ms={:.3}",
        rows.len(),
        total as f64 / 1e6
    );
    println!("turn,actions,us,advice");
    for (turn, count, ns, advice) in &rows {
        println!("{turn},{count},{:.1},{advice}", *ns as f64 / 1e3);
    }
    Ok(())
}

/// 打印固定根局面的状态摘要（T2 下陷排查用）
fn dump_root_state(game: &MatsuriGame) {
    let view = game.view();
    println!(
        "state turn={} stage={:?} vital={}/{} motivation={} advice_acquired={} slots={:?} fused={:?} kensan={:?}",
        view.turn.turn,
        view.turn.stage,
        view.uma.vital,
        view.uma.max_vital,
        view.uma.motivation,
        view.resources.advice_acquired,
        view.resources.advice_slots,
        view.resources.advice_fused,
        view.resources.kensan_act
    );
    for (train, members) in view.board.distribution.iter().enumerate() {
        let names: Vec<String> = members
            .iter()
            .map(|member| {
                let person = &view.board.persons[member.person];
                let name = person
                    .card_id
                    .map_or_else(|| format!("h{}", person.chara_id), |card| card.to_string());
                if member.shining {
                    format!("{name}*")
                } else {
                    name
                }
            })
            .collect();
        println!("  train{train} n={} [{}]", members.len(), names.join(" "));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RootSurface {
    Train,
    Advice,
    Event,
}

/// 保留现场传入的候选及事件队列游标，不通过在线还原路径重造根局面。
enum ProductionInput {
    Actions(Vec<Action>),
    Event(EventData, Vec<Vec<EventChoice>>),
}

struct ProductionRoot {
    game: MatsuriGame,
    surface: RootSurface,
    input: ProductionInput,
}

struct ProductionCapture {
    inner: MatsuriTrainer,
    turns: std::ops::RangeInclusive<i32>,
    surface: Option<RootSurface>,
    roots: Mutex<Vec<ProductionRoot>>,
}

impl ProductionCapture {
    fn capture(
        &self,
        game: &MatsuriGame,
        surface: RootSurface,
        input: impl FnOnce() -> ProductionInput,
    ) -> Result<()> {
        if self.turns.contains(&game.turn()) && self.surface.is_none_or(|s| s == surface) {
            self.roots
                .lock()
                .map_err(|_| anyhow::anyhow!("根局面捕获锁已中毒"))?
                .push(ProductionRoot {
                    game: game.clone(),
                    surface,
                    input: input(),
                });
        }
        Ok(())
    }
}

impl Trainer<MatsuriGame> for ProductionCapture {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let surface = if actions.iter().all(|a| matches!(a, Action::AssignAdvice(_))) {
            RootSurface::Advice
        } else {
            RootSurface::Train
        };
        self.capture(game, surface, || ProductionInput::Actions(actions.to_vec()))?;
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
        if choices.len() > 1 {
            self.capture(game, RootSurface::Event, || {
                ProductionInput::Event(event.clone(), choices.to_vec())
            })?;
        }
        self.inner.select_event_choice(game, event, choices, rng)
    }
}

/// FNV-1a 对每个槽位编码：1 字节有效标志，Some 再接 f64 位型的小端字节。
fn sample_digest(samples: &[Option<f64>]) -> (usize, u64) {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut empty = 0;
    let mut hash_byte = |byte: u8| {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    };
    for score in samples {
        hash_byte(u8::from(score.is_some()));
        if let Some(value) = score {
            for byte in value.to_bits().to_le_bytes() {
                hash_byte(byte);
            }
        } else {
            empty += 1;
        }
    }
    (empty, hash)
}

fn cmd_production_root(env: &Env, args: &[String]) -> Result<()> {
    let turn = parse_i32(args, "--turn", 32)?;
    let through = parse_i32(args, "--through-turn", turn)?;
    let repeat = parse_usize(args, "--repeat", 3)?;
    let seed = parse_u64_opt(args, "--seed")?.unwrap_or(61444);
    let search_seed = parse_u64_opt(args, "--search-seed")?.unwrap_or(61444);
    let dump_actions = args.iter().any(|arg| arg == "--dump-actions");
    let dump_state = args.iter().any(|arg| arg == "--dump-state");
    anyhow::ensure!(repeat > 0, "--repeat 必须大于 0");
    anyhow::ensure!(through >= turn, "--through-turn 必须大于等于 --turn");
    let surface = match parse_arg(args, "--surface").as_deref() {
        Some("train") => Some(RootSurface::Train),
        Some("advice") => Some(RootSurface::Advice),
        Some("event") => Some(RootSurface::Event),
        Some("all") => None,
        None if !args.iter().any(|a| a == "--surface") => Some(RootSurface::Train),
        _ => bail!("--surface 仅支持 train / advice / event / all"),
    };
    let mut config = env.config.clone();
    config.search.search_n = parse_usize(args, "--search-n", 512)?;
    if let Some(raw) = parse_arg(args, "--scheme") {
        config.search.scheme = match raw.as_str() {
            "ucb" => SearchSchemeKind::Ucb,
            "sh" => SearchSchemeKind::Sh,
            "race" => SearchSchemeKind::Race,
            _ => bail!("--scheme 仅支持 ucb / sh / race（当前 {raw}）"),
        };
    } else if args.iter().any(|arg| arg == "--scheme") {
        bail!("--scheme 缺少值（应为 ucb / sh / race）");
    }
    let darc = args.iter().any(|arg| arg == "--darc");
    let no_darc = args.iter().any(|arg| arg == "--no-darc");
    anyhow::ensure!(!(darc && no_darc), "--darc 与 --no-darc 互斥");
    let darc_override = if darc {
        Some(true)
    } else if no_darc {
        Some(false)
    } else {
        None
    };
    // 值语义覆盖：写入由 DarcConfig 自己完成，调用方拿不到字段本身
    config.search.darc = config.search.darc.with_override(darc_override);
    // 探针可选注入权威运气上下文：只改本次进程的决策侧观测，不写回配置
    let luck = parse_external_luck(args)?;
    anyhow::ensure!(
        config.search.search_n > 0,
        "生产根探针要求 --search-n 大于 0"
    );

    let capture = ProductionCapture {
        inner: MatsuriTrainer::new(config.clone()),
        turns: turn..=through,
        surface,
        roots: Mutex::new(Vec::new()),
    };
    let mut game = env.build(&config)?;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&capture, &mut rng)?;
    while game.next() && game.turn() <= through {
        game.run_stage(&capture, &mut rng)?;
    }
    let roots = capture
        .roots
        .into_inner()
        .map_err(|_| anyhow::anyhow!("根局面捕获锁已中毒"))?;
    anyhow::ensure!(
        !roots.is_empty(),
        "T{turn}..={through} 没有捕获到 {surface:?} 根决策"
    );
    println!(
        "# mode=production seed={seed} search_seed={search_seed} scheme={:?} darc={} search_n={} roots={} parallel={} threads={:?}",
        config.search.scheme,
        config.search.darc.is_enabled(),
        config.search.search_n,
        roots.len(),
        umasim::search::parallel_supported(),
        std::env::var("RAYON_NUM_THREADS").ok()
    );
    if config.search.scheme == SearchSchemeKind::Ucb && config.search.darc.is_enabled() {
        println!(
            "# 提示：--scheme ucb 与 D-ARC 同开会按均匀分配执行（use_ucb=false）；跑 UCB 对照请加 --no-darc"
        );
    }
    if let Some((z, sigma_rem)) = luck {
        println!(
            "# external_luck z={z:.4} sigma_rem={}",
            sigma_rem.map_or_else(|| "none".to_string(), |value| format!("{value:.4}"))
        );
    }
    for (id, root) in roots.iter().enumerate() {
        run_production_root(
            env,
            &config,
            root,
            id,
            search_seed,
            repeat,
            dump_actions,
            dump_state,
            luck,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_production_root(
    env: &Env,
    config: &MatsuriConfig,
    root: &ProductionRoot,
    id: usize,
    search_seed: u64,
    repeat: usize,
    dump_actions: bool,
    dump_state: bool,
    luck: Option<(f64, Option<f64>)>,
) -> Result<()> {
    let candidates = match &root.input {
        ProductionInput::Actions(actions) => actions.len(),
        ProductionInput::Event(_, choices) => choices.len(),
    };
    println!(
        "root={id} turn={} surface={:?} candidates={candidates}",
        root.game.turn(),
        root.surface
    );
    if let ProductionInput::Event(event, _) = &root.input {
        println!(
            "  event_id={} pending={} name={:?}",
            event.id,
            root.game.has_pending_event(),
            event.name
        );
    }
    if dump_state {
        dump_root_state(&root.game);
    }
    for round in 0..repeat {
        // 新实例不继承上一个根或重复轮的离线运气状态。
        let trainer = MatsuriSearchTrainer::new(config.clone(), env.engine.search.clone())?;
        // 注入的权威运气会被决策消费，每轮重新注入；不注入时与默认离线路径完全一致
        if let Some((z, sigma_rem)) = luck {
            trainer.set_external_luck(Some(ExternalLuck::Resolved {
                z_luck: Some(z),
                sigma_rem,
            }));
        }
        let mut rng = StdRng::seed_from_u64(search_seed);
        let started = Instant::now();
        let chosen = match &root.input {
            ProductionInput::Actions(actions) => {
                trainer.select_action(&root.game, actions, &mut rng)?
            }
            ProductionInput::Event(event, choices) => {
                trainer.select_event_choice(&root.game, event, choices, &mut rng)?
            }
        };
        let elapsed = started.elapsed();
        anyhow::ensure!(chosen < candidates, "生产训练员返回越界索引 {chosen}");
        let label = match &root.input {
            ProductionInput::Actions(actions) => actions[chosen].decision_label(),
            ProductionInput::Event(_, _) => format!("选项{}", chosen + 1),
        };
        let summary = trainer.last_search();
        println!(
            "round={round} chosen={chosen} label={label:?} searched={} next_rng={:016x}",
            summary.is_some(),
            rng.next_u64()
        );
        if let Some(health) = trainer.last_health() {
            println!(
                "  main_rollouts planned={} succeeded={} failed={}",
                health.planned, health.succeeded, health.failed
            );
        }
        if let Some(summary) = summary {
            anyhow::ensure!(chosen == summary.chosen, "生产选项与搜索摘要不符");
            println!(
                "  decision hand={} baseline={:?} baseline_stdev={:?} expected_score={:?} unbiased_official={:?} display_baseline={:?} darc={:?}",
                summary.hand_index,
                summary.baseline,
                summary.baseline_stdev,
                summary.expected_score,
                summary.chosen_unbiased_official_score,
                summary.display_baseline,
                summary.darc
            );
            let ordered = trainer.last_ordered();
            if let Some(ordered) = &ordered {
                println!(
                    "  ordered root_seed={} rows={}",
                    ordered.root_seed,
                    ordered.per_candidate.len()
                );
            }
            for (position, cand) in summary.candidates.iter().enumerate() {
                let label = if dump_actions {
                    format!(" label={:?}", cand.description)
                } else {
                    String::new()
                };
                println!(
                    "  cand {} n={} score={:?} stdev={:?} official={:?} official_stdev={:?} career_fail={:?} paired_se={:?} eliminated={}{label}",
                    cand.index,
                    cand.n,
                    cand.score,
                    cand.stdev,
                    cand.official_score,
                    cand.official_stdev,
                    cand.career_failed_rate,
                    cand.paired_se,
                    cand.eliminated
                );
                if let Some(samples) = ordered.as_ref().and_then(|o| o.per_candidate.get(position))
                {
                    let (empty, hash) = sample_digest(samples);
                    println!(
                        "  samples {} slots={} empty={empty} hash={hash:016x}",
                        cand.index,
                        samples.len()
                    );
                }
            }
        }
        println!(
            "cost root={id} round={round} elapsed_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
    }
    Ok(())
}

/// 固定根搜索：默认保留底层 FlatSearch 对照。
fn cmd_root(env: &Env, args: &[String]) -> Result<()> {
    if args.iter().any(|arg| arg == "--production") {
        return cmd_production_root(env, args);
    }
    let turn = parse_i32(args, "--turn", 32)?;
    let search_n = parse_usize(args, "--search-n", 512)?;
    let repeat = parse_usize(args, "--repeat", 3)?;
    let seed = parse_usize(args, "--seed", 61444)? as u64;
    let search_seed = parse_usize(args, "--search-seed", 61444)? as u64;
    let dump_actions = args.iter().any(|arg| arg == "--dump-actions");
    let dump_state = args.iter().any(|arg| arg == "--dump-state");
    let config = env.config.clone();
    let (game, actions) = capture_root(env, &config, seed, turn)?;
    // 与 MatsuriSearchTrainer::new 同口径：内核参数取引擎配置，预算与 PT 偏好取剧本配置
    let mut search_config = env.engine.search.clone().with_search_n(search_n);
    search_config.pt_favor_rate = config
        .search
        .pt_favor_rate
        .unwrap_or(config.deck.trainer.pt_favor_rate);
    println!(
        "# seed={seed} turn={turn} candidates={} search_n={search_n} ucb={} parallel={} threads={:?}",
        actions.len(),
        search_config.use_ucb,
        umasim::search::parallel_supported(),
        std::env::var("RAYON_NUM_THREADS").ok()
    );

    if dump_state {
        dump_root_state(&game);
    }

    let mut best = Vec::new();
    let mut times = Vec::new();
    for round in 0..repeat {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let search = FlatSearch::<MatsuriGame>::new(search_config.clone())
            .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
            .with_parallel(true)
            .with_probe(sink.clone());
        let mut rng = StdRng::seed_from_u64(search_seed);
        let started = Instant::now();
        let out = search.search::<NoTerminal, _>(&game, &actions, &mut rng, |_| NoTerminal)?;
        let elapsed = started.elapsed();
        let probes = sink.lock().map(|v| v.clone()).unwrap_or_default();
        let probe = probes.first().context("探针未记录")?;
        let total = probe.total_planned();
        let failed = probe.total_failed();
        println!(
            "round={round} elapsed_ms={:.3} best={} planned={total} failed={failed} mean={:.1} ns_per_rollout={:.0}",
            elapsed.as_secs_f64() * 1000.0,
            out.best_action_idx,
            out.action_results[out.best_action_idx].weighted_mean(out.radical_factor),
            elapsed.as_nanos() as f64 / total.max(1) as f64
        );
        for (i, result) in out.action_results.iter().enumerate() {
            let label = if dump_actions {
                actions.get(i).map_or_else(String::new, |action| {
                    format!(" label={}", action.decision_label())
                })
            } else {
                String::new()
            };
            println!(
                "  cand {i} n={} mean={:.1} wmean={:.1}{label}",
                result.count(),
                result.mean(),
                result.weighted_mean(out.radical_factor)
            );
        }
        best.push(out.best_action_idx);
        times.push(elapsed.as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "# median_ms={:.3} best_indices={best:?}",
        times[times.len() / 2]
    );

    // 单次 rollout 拆分：根克隆 / 完整一次 rollout
    let rollout_seed = search_seed;
    let fork_ns = bench(200, || {
        black_box(black_box(&game).fork_for_rollout(rollout_seed));
    });
    println!("fork_for_rollout       {fork_ns:10.1}");
    let pt = config.deck.trainer.pt_favor_rate;
    let search = FlatSearch::<MatsuriGame>::new(search_config)
        .with_rollout_trainer(MatsuriTrainer::new(config));
    let rollout_ns = bench(50, || {
        black_box(
            search
                .simulate_common(black_box(&game), black_box(&actions[0]), rollout_seed)
                .ok(),
        );
    });
    println!("simulate_common(seq)   {rollout_ns:10.1}  (单次 rollout，含 fork)");
    let noop_ns = bench(50, || {
        black_box(
            rollout_with(
                black_box(&game),
                black_box(&actions[0]),
                rollout_seed,
                &NoOpTrainer,
                pt,
            )
            .ok(),
        );
    });
    println!("rollout_noop(seq)      {noop_ns:10.1}  (机制成本；差值 = 训练员决策)");
    Ok(())
}

/// `bench prof`：pprof（SIGPROF 采样）包一层现有测量命令，产出 SVG 火焰图 + 自耗时 TopN。
///
/// - 不依赖 `perf_event_open` / root：pprof 走 `setitimer(ITIMER_PROF)` + `SIGPROF`；
///   只采用户态 CPU，内核态时间用 `perf stat` 另看。
/// - 用法：`bench prof flat --turn 32 --rollouts 120000 --threads 16 --freq 997 --out benchmark/_local/perf/flame-flat.svg`。
#[cfg(feature = "profile")]
mod prof {
    use super::*;
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::fs::File;

    /// prof 子命令：剥掉 `prof` 与自身参数后交给原测量命令，前后包一层 pprof
    pub(super) fn cmd_prof(env: &Env, args: &[String]) -> Result<()> {
        let inner = args.get(2).map(String::as_str).context(
            "用法: bench prof <game|micro|root|trace|stages|flat|parts|allocs> [原参数] [--freq HZ] [--out PATH]",
        )?;
        let freq = parse_usize(args, "--freq", 997)?;
        anyhow::ensure!((1..=2000).contains(&freq), "--freq 超出范围 1..=2000");
        let out = parse_arg(args, "--out")
            .unwrap_or_else(|| format!("benchmark/_local/perf/flame-{inner}.svg"));

        // 重建原命令参数：去掉 "prof" 与 --freq / --out，其余 flags 原样保留
        let mut sub: Vec<String> = Vec::with_capacity(args.len());
        sub.push(args[0].clone());
        let mut skip_value = false;
        for arg in args.iter().skip(2) {
            if skip_value {
                skip_value = false;
                continue;
            }
            if arg == "--freq" || arg == "--out" {
                skip_value = true;
                continue;
            }
            sub.push(arg.clone());
        }

        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(freq as i32)
            .blocklist(&["libgcc", "pthread", "vdso"])
            .build()
            .map_err(|err| anyhow::anyhow!("pprof 启动失败: {err}"))?;

        let outcome = match inner {
            "game" => cmd_game(env, &sub),
            "micro" => cmd_micro(env, &sub),
            "root" => cmd_root(env, &sub),
            "trace" => cmd_trace(env, &sub),
            "stages" => cmd_stages(env, &sub),
            "flat" => cmd_flat(env, &sub),
            "parts" => cmd_parts(env, &sub),
            "allocs" => cmd_allocs(env, &sub),
            other => bail!("bench prof: 未知子命令 {other}"),
        };

        let report = guard.report().build();
        drop(guard);
        outcome?;
        let report = report.map_err(|err| anyhow::anyhow!("pprof 报告生成失败: {err}"))?;

        if let Some(parent) = Path::new(&out).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(&out)?;
        report
            .flamegraph(file)
            .map_err(|err| anyhow::anyhow!("火焰图写出失败: {err}"))?;

        // 自耗时 TopN：叶帧聚合（火焰图看调用树，这里看单函数占比）
        let mut self_count: HashMap<String, isize> = HashMap::new();
        let mut total = 0isize;
        for (frames, count) in &report.data {
            total += *count;
            let leaf = frames
                .frames
                .first()
                .and_then(|frame| frame.first())
                .map(|symbol| symbol.name())
                .unwrap_or_else(|| "<unknown>".to_string());
            *self_count.entry(leaf).or_default() += *count;
        }
        let mut rows: Vec<(String, isize)> = self_count.into_iter().collect();
        rows.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));

        let mut text = String::new();
        writeln!(
            text,
            "# pprof freq={freq}Hz samples={total} command={inner} svg={out}"
        )?;
        for (name, count) in rows.iter().take(40) {
            writeln!(
                text,
                "{:6.2}% {:6}  {name}",
                *count as f64 * 100.0 / total.max(1) as f64,
                count
            )?;
        }
        let text_path = Path::new(&out).with_extension("txt");
        std::fs::write(&text_path, text)?;
        println!(
            "# pprof freq={freq}Hz samples={total} svg={out} top={}",
            text_path.display()
        );
        if total == 0 {
            eprintln!("# 警告：0 个样本，加大 --rollouts / --games 或提高 --freq");
        }
        Ok(())
    }
}
