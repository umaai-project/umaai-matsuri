//! pprof 剖面子命令（拆分自 `bench`；仅 `profile` feature）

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
