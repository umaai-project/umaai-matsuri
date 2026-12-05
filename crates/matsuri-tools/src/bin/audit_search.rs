//! 一次性测量工具（不入库）：固定根下的搜索分辨率 / 预算分配 / 目标口径
//!
//! 用法（仓根执行）：
//! `RAYON_NUM_THREADS=24 ./target/release/audit_search --turns 10,32,50,65 --seeds 20`
//!
//! 输出 CSV 风格的行，由外层脚本汇总。口径：
//! - `ref,turn,obj,act,i,mean,se,sd`：均匀分配 + 大预算、多根种子平均出的候选真值（两种目标口径）；
//! - `run,turn,N,s,chosen,best,regret_off,regret_prod,gap,indep_se,na,nb,total,cand`：一次生产搜索；
//! - `cand,turn,N,s,i,n,mean,sd,se`：逐候选样本数 / 均分 / 标准差 / 均分标准误；
//! - `pair,turn,N,s,a,b,m,md,paired_se,indep_se`：前两名的配对差（公共序号前缀）；
//! - `alloc,turn,N,s,hist`：UCB / SH 预算分配直方图；
//! - `sh,turn,N,s,rounds,traj,r0_alive,final_alive,flip,a,b,paired_z`：SH 轮次轨迹、早轮误杀、终局翻转与配对 Z；
//! - `cobj,turn,s,tag,chosen,official_of_chosen,official_best`：目标口径对照（官方 1.0 vs 生产）。

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use matsuri_core::game::Action;
use matsuri_core::{
    MatsuriConfig, MatsuriData, MatsuriGame, MatsuriSearchTrainer, MatsuriTrainer,
    SearchSchemeKind, build_game_with_aptitude,
};
use rand::SeedableRng;
use rand::rngs::StdRng;
use umaai_core::Data;
use umaai_core::gamedata::{EventChoice, EventData};
use umasim::game::{Game, Trainer};
use umasim::search::{FlatSearch, NoTerminal, SearchConfig, SearchProbe, SearchScheme};

const DATA_ROOT: &str = "data";
const SH_GROUP_ALIGN: usize = 256;

struct Env {
    engine: umaai::Config,
    data: Arc<MatsuriData>,
    config: MatsuriConfig,
}

impl Env {
    fn load() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .context("crate 目录上溯两级即仓根")?
            .to_path_buf();
        let data_root = root.join(DATA_ROOT);
        Data::init(&data_root).context("引擎静态数据初始化失败")?;
        let engine =
            umaai::Config::load_with_overlay_file(&data_root, ".").context("载入引擎配置失败")?;
        let data = Arc::new(MatsuriData::load(&data_root).context("载入剧本数据失败")?);
        let config =
            MatsuriConfig::load_with_overlay_file(&data_root, ".").context("载入剧本配置失败")?;
        let comp = matsuri_core::deck_comp(&engine.sim.cards).context("卡组构成解析失败")?;
        let config = config.for_deck(comp);
        Ok(Self {
            engine,
            data,
            config,
        })
    }

    fn build(&self, config: &MatsuriConfig) -> Result<MatsuriGame> {
        build_game_with_aptitude(&self.engine, config, self.data.clone())
    }
}

type ActionList = Vec<Action>;

/// 捕获若干目标回合的决策点
struct CaptureTrainer {
    inner: MatsuriTrainer,
    targets: Vec<i32>,
    slots: Mutex<Vec<(i32, MatsuriGame, ActionList)>>,
}

impl CaptureTrainer {
    fn new(inner: MatsuriTrainer, targets: Vec<i32>) -> Self {
        Self {
            inner,
            targets,
            slots: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<(i32, MatsuriGame, ActionList)> {
        match self.slots.lock() {
            Ok(mut slots) => std::mem::take(&mut *slots),
            Err(_) => Vec::new(),
        }
    }
}

impl Trainer<MatsuriGame> for CaptureTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        let turn = game.turn();
        if self.targets.contains(&turn)
            && actions.iter().any(|a| matches!(a, Action::Train(_)))
            && let Ok(mut slots) = self.slots.lock()
            && !slots.iter().any(|(t, _, _)| *t == turn)
        {
            slots.push((turn, game.clone(), actions.to_vec()));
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

fn capture_roots(
    env: &Env,
    config: &MatsuriConfig,
    seed: u64,
    targets: Vec<i32>,
) -> Result<Vec<(i32, MatsuriGame, ActionList)>> {
    let trainer = CaptureTrainer::new(MatsuriTrainer::new(config.clone()), targets.clone());
    let mut game = env.build(config)?;
    game.set_rule_master(seed);
    let mut rng = StdRng::seed_from_u64(seed);
    game.run_stage(&trainer, &mut rng)?;
    while game.next() {
        game.run_stage(&trainer, &mut rng)?;
    }
    let got = trainer.take();
    if got.is_empty() {
        bail!("未捕获任何目标决策点");
    }
    Ok(got)
}

#[allow(clippy::too_many_arguments)]
fn search_once(
    game: &MatsuriGame,
    actions: &[Action],
    config: &MatsuriConfig,
    engine: &SearchConfig,
    n: usize,
    scheme: SearchSchemeKind,
    ucb: bool,
    record: bool,
    pt: f64,
    search_seed: u64,
) -> Result<(umasim::search::SearchOutput<Action>, Option<SearchProbe>)> {
    let mut cfg = engine.clone().with_search_n(n);
    cfg.record_ordered_rollouts = record;
    cfg.pt_favor_rate = pt;
    if scheme == SearchSchemeKind::Race {
        let mut race_cfg = config.clone();
        race_cfg.search.scheme = SearchSchemeKind::Race;
        race_cfg.search.search_n = n;
        race_cfg.search.pt_favor_rate = Some(pt);
        let trainer = MatsuriSearchTrainer::new(race_cfg, cfg)?;
        let mut rng = StdRng::seed_from_u64(search_seed);
        let (out_term, last_probe) = trainer.search_root_with_probe(game, actions, &mut rng)?;
        let mut out = umasim::search::SearchOutput::with_terminals_and_best(
            out_term.actions,
            out_term.action_results,
            vec![umasim::search::NoTerminalStats; actions.len()],
            out_term.radical_factor,
            out_term.best_action_idx,
        )?;
        out.ordered_rollouts = out_term.ordered_rollouts;
        return Ok((out, last_probe));
    }
    match scheme {
        SearchSchemeKind::Ucb => {
            cfg.scheme = SearchScheme::Ucb;
            cfg.use_ucb = ucb;
        }
        SearchSchemeKind::Sh => {
            cfg.scheme = SearchScheme::sh(n);
            cfg.search_group_size = SH_GROUP_ALIGN;
        }
        SearchSchemeKind::Race => unreachable!(),
    }
    let mut rng = StdRng::seed_from_u64(search_seed);
    let probe = Arc::new(Mutex::new(Vec::new()));
    let search = FlatSearch::<MatsuriGame>::new(cfg)
        .with_rollout_trainer(MatsuriTrainer::new(config.clone()))
        .with_parallel(true)
        .with_probe(Arc::clone(&probe));
    let out = search.search::<NoTerminal, _>(game, actions, &mut rng, |_| NoTerminal)?;
    let last_probe = probe.lock().ok().and_then(|mut list| list.pop());
    Ok((out, last_probe))
}

fn parse_scheme(args: &[String]) -> Result<SearchSchemeKind> {
    match args.iter().position(|a| a == "--scheme") {
        Some(i) => {
            let val = args
                .get(i + 1)
                .context("--scheme 缺少值（应为 ucb / sh / race）")?;
            match val.as_str() {
                "ucb" => Ok(SearchSchemeKind::Ucb),
                "sh" => Ok(SearchSchemeKind::Sh),
                "race" => Ok(SearchSchemeKind::Race),
                other => bail!("--scheme 仅支持 ucb / sh / race（当前 {other}）"),
            }
        }
        None => Ok(SearchSchemeKind::Ucb),
    }
}

/// 在共同前缀 `0..min_n` 上找出均分最高的候选下标（无法计算时返回 `fallback`）
fn best_at_min_n(
    ordered: Option<&umasim::search::OrderedRollouts>,
    cand: usize,
    min_n: usize,
    fallback: usize,
) -> usize {
    let Some(ordered) = ordered else {
        return fallback;
    };
    if min_n == 0 {
        return fallback;
    }
    let mut best_idx = fallback;
    let mut best_mean = f64::NEG_INFINITY;
    for i in 0..cand {
        let Some(row) = ordered.per_candidate.get(i) else {
            continue;
        };
        let mut sum = 0.0;
        let mut cnt = 0usize;
        for val in row.iter().take(min_n) {
            if let Some(v) = val
                && v.is_finite()
            {
                sum += *v;
                cnt += 1;
            }
        }
        if cnt > 0 {
            let mean = sum / cnt as f64;
            if mean > best_mean {
                best_mean = mean;
                best_idx = i;
            }
        }
    }
    best_idx
}

fn parse_usize(args: &[String], name: &str, default: usize) -> Result<usize> {
    match args.iter().position(|a| a == name) {
        Some(i) => args
            .get(i + 1)
            .with_context(|| format!("{name} 缺少值"))?
            .parse()
            .with_context(|| format!("{name} 非法")),
        None => Ok(default),
    }
}

fn parse_list(args: &[String], name: &str, default: &str) -> Vec<usize> {
    let raw = args
        .iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| default.to_string());
    raw.split(',')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .collect()
}

fn main() -> Result<()> {
    umaai_core::diag::set_enabled(false);
    let args: Vec<String> = std::env::args().collect();
    let seed = parse_usize(&args, "--seed", 61444)? as u64;
    let seeds = parse_usize(&args, "--seeds", 20)?;
    let ref_n = parse_usize(&args, "--ref-n", 6144)?;
    let ref_roots = parse_usize(&args, "--ref-roots", 4)?;
    let ns = parse_list(&args, "--ns", "512,1024,2048,4096,8192,12288");
    let turns: Vec<i32> = parse_list(&args, "--turns", "32")
        .into_iter()
        .map(|t| t as i32)
        .collect();
    let scheme = parse_scheme(&args)?;
    let scheme_name = match scheme {
        SearchSchemeKind::Ucb => "ucb",
        SearchSchemeKind::Sh => "sh",
        SearchSchemeKind::Race => "race",
    };
    let env = Env::load()?;
    let mut config = env.config.clone();
    config.search.scheme = scheme;
    if args.iter().any(|a| a == "--no-distilled") {
        config.distilled = None;
    }
    let engine = env.engine.search.clone();
    let prod_pt = config.deck.trainer.pt_favor_rate;

    println!(
        "# meta seed={seed} nt={seeds} ref_n={ref_n} ref_roots={ref_roots} prod_pt={prod_pt} scheme={scheme_name} ucb={} group={} cpuct={} exp_sd={}",
        engine.use_ucb,
        if scheme == SearchSchemeKind::Sh {
            SH_GROUP_ALIGN
        } else {
            engine.search_group_size
        },
        engine.search_cpuct,
        engine.expected_search_stdev
    );

    let roots = capture_roots(&env, &config, seed, turns.clone())?;
    for (turn, game, actions) in roots {
        let cand = actions.len().min(32);
        println!("# root turn={turn} candidates={cand}");
        for (i, a) in actions.iter().enumerate().take(cand) {
            println!("act,{turn},{i},\"{a}\"");
        }
        // 两种口径的真值：均匀分配 + 多根种子
        let mut truth = [[0.0f64; 2]; 32];
        let mut truth_sd = [[0.0f64; 2]; 32];
        for (oi, pt) in [1.0f64, prod_pt].into_iter().enumerate() {
            for r in 0..ref_roots {
                let (out, _) = search_once(
                    &game,
                    &actions,
                    &config,
                    &engine,
                    ref_n,
                    SearchSchemeKind::Ucb,
                    false,
                    false,
                    pt,
                    900_000 + r as u64,
                )?;
                for i in 0..cand {
                    truth[i][oi] += out.action_results[i].mean() / ref_roots as f64;
                    truth_sd[i][oi] += out.action_results[i].stdev().powi(2) / ref_roots as f64;
                }
            }
            for i in 0..cand {
                let mean = truth[i][oi];
                let sd = truth_sd[i][oi].sqrt();
                println!(
                    "ref,{turn},{},\"{}\",{i},{mean:.4},{:.4},{sd:.4}",
                    if oi == 0 { "off" } else { "prod" },
                    actions[i],
                    sd / ((ref_n * ref_roots) as f64).sqrt()
                );
            }
        }
        let best_off = (0..cand)
            .max_by(|&a, &b| truth[a][0].total_cmp(&truth[b][0]))
            .unwrap_or(0);
        let mut order_off: Vec<usize> = (0..cand).collect();
        order_off.sort_by(|&a, &b| truth[b][0].total_cmp(&truth[a][0]));
        println!(
            "refbest,{turn},{best_off},{},{:.4},{:.4}",
            order_off[1],
            truth[order_off[0]][0] - truth[order_off[1]][0],
            truth[order_off[0]][0] - truth[order_off[2]][0]
        );

        for &n in &ns {
            let mut sh_r0_elim = 0usize;
            let mut sh_final_elim = 0usize;
            let mut sh_flips = 0usize;
            let mut sh_total_sum = 0usize;
            let mut sh_paired_z_sum = 0.0f64;
            let mut sh_paired_z_cnt = 0usize;

            for s in 0..seeds {
                let record = scheme != SearchSchemeKind::Ucb || n * cand <= 120_000;
                let (out, probe) = search_once(
                    &game,
                    &actions[..cand],
                    &config,
                    &engine,
                    n,
                    scheme,
                    true,
                    record,
                    prod_pt,
                    s as u64,
                )?;
                let chosen = out.best_action_idx;
                let mut counts = vec![0u32; cand];
                let mut means = vec![0.0f64; cand];
                let mut sds = vec![0.0f64; cand];
                for (i, res) in out.action_results.iter().enumerate().take(cand) {
                    counts[i] = res.count();
                    means[i] = res.mean();
                    sds[i] = res.stdev();
                }
                let mut order: Vec<usize> = (0..cand).collect();
                order.sort_by(|&a, &b| means[b].total_cmp(&means[a]));
                let (a, b) = (order[0], order[1]);
                let se_a = sds[a] / (counts[a].max(1) as f64).sqrt();
                let se_b = sds[b] / (counts[b].max(1) as f64).sqrt();
                let indep = (se_a * se_a + se_b * se_b).sqrt();
                let regret_off = truth[best_off][0] - truth[chosen][0];
                let regret_prod = truth[best_off][1] - truth[chosen][1];
                let total_cnt: u32 = counts.iter().sum();
                println!(
                    "run,{turn},{n},{s},{chosen},{best_off},{regret_off:.4},{regret_prod:.4},{:.4},{:.4},{},{},{},{}",
                    means[a] - means[b],
                    indep,
                    counts[a],
                    counts[b],
                    total_cnt,
                    cand
                );
                for i in 0..cand {
                    println!(
                        "cand,{turn},{n},{s},{i},{},{:.4},{:.4},{:.4}",
                        counts[i],
                        means[i],
                        sds[i],
                        sds[i] / (counts[i].max(1) as f64).sqrt()
                    );
                }
                // 分配直方图
                let mut hist: Vec<(u32, usize)> = Vec::new();
                for &c in &counts {
                    match hist.iter_mut().find(|(v, _)| *v == c) {
                        Some((_, k)) => *k += 1,
                        None => hist.push((c, 1)),
                    }
                }
                hist.sort_unstable();
                let body = hist
                    .iter()
                    .map(|(v, k)| format!("{v}x{k}"))
                    .collect::<Vec<_>>()
                    .join("|");
                println!("alloc,{turn},{n},{s},{body}");

                let (pair_a, pair_b) = if scheme == SearchSchemeKind::Sh
                    && let Some(last_round) = probe.as_ref().and_then(|p| p.sh_rounds.last())
                    && last_round.len() >= 2
                {
                    (last_round[0], last_round[1])
                } else {
                    (a, b)
                };
                let mut paired_z = 0.0f64;
                if let Some(ordered) = out.ordered_rollouts.as_ref() {
                    // 保持历史符号 `a − b`：`paired_diff(x, y)` 记 `y − x`，故两臂对调
                    let empty: &[Option<f64>] = &[];
                    let left = ordered
                        .per_candidate
                        .get(pair_b)
                        .map_or(empty, Vec::as_slice);
                    let right = ordered
                        .per_candidate
                        .get(pair_a)
                        .map_or(empty, Vec::as_slice);
                    if let Some(paired) = matsuri_tools::stat::paired_diff(left, right) {
                        if paired.se > 0.0 && paired.mean.is_finite() {
                            paired_z = paired.mean / paired.se;
                            sh_paired_z_sum += paired_z.abs();
                            sh_paired_z_cnt += 1;
                        }
                        println!(
                            "pair,{turn},{n},{s},{pair_a},{pair_b},{},{:.4},{:.4},{indep:.4}",
                            paired.n, paired.mean, paired.se
                        );
                    }
                }

                if matches!(scheme, SearchSchemeKind::Sh | SearchSchemeKind::Race) {
                    let sh_rounds = probe
                        .as_ref()
                        .map(|p| p.sh_rounds.as_slice())
                        .unwrap_or(&[]);
                    let traj = sh_rounds
                        .iter()
                        .map(|r| r.len().to_string())
                        .collect::<Vec<_>>()
                        .join(">");
                    let r0_alive = sh_rounds.first().is_some_and(|r| r.contains(&best_off));
                    let final_alive = sh_rounds.last().is_some_and(|r| r.contains(&best_off));
                    if !r0_alive {
                        sh_r0_elim += 1;
                    }
                    if !final_alive {
                        sh_final_elim += 1;
                    }
                    let min_n = counts.iter().copied().min().unwrap_or(0) as usize;
                    let min_best = best_at_min_n(out.ordered_rollouts.as_ref(), cand, min_n, a);
                    let flipped = chosen != min_best;
                    if flipped {
                        sh_flips += 1;
                    }
                    sh_total_sum += total_cnt as usize;
                    println!(
                        "sh,{turn},{n},{s},{},{traj},{},{},{},{pair_a},{pair_b},{paired_z:.4}",
                        sh_rounds.len(),
                        usize::from(r0_alive),
                        usize::from(final_alive),
                        usize::from(flipped),
                    );
                }
            }

            if matches!(scheme, SearchSchemeKind::Sh | SearchSchemeKind::Race) && seeds > 0 {
                let denom = seeds as f64;
                let avg_pz = if sh_paired_z_cnt > 0 {
                    sh_paired_z_sum / sh_paired_z_cnt as f64
                } else {
                    0.0
                };
                println!(
                    "# sh_summary turn={turn} N={n} seeds={seeds} r0_elim_rate={:.4} final_elim_rate={:.4} flip_rate={:.4} avg_total={:.1} avg_paired_z={avg_pz:.4}",
                    sh_r0_elim as f64 / denom,
                    sh_final_elim as f64 / denom,
                    sh_flips as f64 / denom,
                    sh_total_sum as f64 / denom,
                );
            }
        }

        if args.iter().any(|a| a == "--skip-extra") {
            continue;
        }
        // 等预算对照：均匀分配（每候选 n=总预算/候选数）vs UCB，回答「预算不够还是分配错了」
        for &n in &ns {
            // UCB 的计划总量 ≈ n + (cand-1) × 首组大小；均匀分配用同一总量除以候选数
            let total = n + (cand - 1) * engine.search_group_size;
            let un = (total / cand).max(1);
            for s in 0..seeds.min(12) {
                let (out, _) = search_once(
                    &game,
                    &actions[..cand],
                    &config,
                    &engine,
                    un,
                    SearchSchemeKind::Ucb,
                    false,
                    false,
                    prod_pt,
                    s as u64,
                )?;
                let chosen = out.best_action_idx;
                let mut means = vec![0.0f64; cand];
                let mut sd0 = 0.0f64;
                for (i, res) in out.action_results.iter().enumerate().take(cand) {
                    means[i] = res.mean();
                    sd0 = res.stdev();
                }
                let regret_off = truth[best_off][0] - truth[chosen][0];
                println!("unif,{turn},{n},{s},{un},{chosen},{best_off},{regret_off:.4},{sd0:.4}");
            }
        }

        // 目标口径对照：均匀分配，同根种子，官方 vs 生产
        for s in 0..seeds.min(10) {
            for (tag, pt) in [("off", 1.0f64), ("prod", prod_pt)] {
                let (out, _) = search_once(
                    &game,
                    &actions[..cand],
                    &config,
                    &engine,
                    4096,
                    SearchSchemeKind::Ucb,
                    false,
                    false,
                    pt,
                    s as u64,
                )?;
                let chosen = out.best_action_idx;
                println!(
                    "cobj,{turn},{s},{tag},{chosen},{:.4},{:.4}",
                    truth[chosen][0], truth[best_off][0]
                );
            }
        }
    }
    Ok(())
}
