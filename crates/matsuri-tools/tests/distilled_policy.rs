//! 搜索蒸馏档经 bench game 加载的回归覆盖。
//!
//! 断言只锁「关系」（同目录 `distilled_{darc,apex}.toml` == 文件加载、关闭 == 纯手写、零权重 == 纯手写），
//! 不锁具体分数，避免数据 / 版本漂移导致门禁误红。
use std::process::{Command, Output};

fn game(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bench"))
        .current_dir(matsuri_core::testing::repo_root())
        .args(["game", "--games", "1", "--seed", "500000", "--warmup", "0"])
        .args(args)
        .output()
        .expect("运行 bench game")
}

fn score(out: &Output) -> i32 {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.starts_with("500000,"))
        .and_then(|line| line.split(',').nth(1))
        .and_then(|raw| raw.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "缺少基准行：stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
}

#[test]
fn policy_sources_agree_and_switch_off_returns_to_plain() {
    const DEFAULT_POLICY: &str = "data/distilled_apex.toml";
    let inline = game(&["--search-n", "0"]);
    let file_v4 = game(&["--distilled-policy", DEFAULT_POLICY]);
    let plain = game(&["--search-n", "0", "--no-distilled"]);
    for out in [&inline, &file_v4, &plain] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line == "seed,score,pt,turn,elapsed_us"),
            "逐局 CSV 头必须保持不变"
        );
    }
    assert_eq!(
        score(&inline),
        score(&file_v4),
        "同目录 distilled_apex.toml 与文件加载必须同分"
    );
    assert_ne!(
        score(&inline),
        score(&plain),
        "--no-distilled 必须真的关闭蒸馏（防止参数被静默忽略）"
    );
}

#[test]
fn zero_weights_match_plain_trainer() {
    // cargo 为集成测试提供的可写临时目录（不依赖进程 TEMP 环境）
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("distilled_zero");
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let path = dir.join("zero.json");
    let h = matsuri_core::DISTILLED_HIDDEN_DIM;
    let s = matsuri_core::DISTILLED_STATE_DIM;
    let c = matsuri_core::DISTILLED_CAND_DIM;
    let g = matsuri_core::DISTILLED_GROUPS;
    let w_state = vec![vec![0.0_f32; s]; h];
    let w_cand = vec![vec![0.0_f32; c]; h];
    let group_bias = vec![vec![0.0_f32; h]; g];
    let b1 = vec![0.0_f32; h];
    let w2 = vec![0.0_f32; h];
    let payload = serde_json::json!({
        "version": matsuri_core::DISTILLED_VERSION,
        "hidden": h,
        "w_state": w_state,
        "w_cand": w_cand,
        "group_bias": group_bias,
        "b1": b1,
        "w2": w2,
        "b2": 0.0
    });
    std::fs::write(&path, payload.to_string()).expect("写零权重");
    let path_str = path.to_string_lossy().to_string();
    let zero = game(&["--distilled-policy", path_str.as_str()]);
    let plain = game(&["--search-n", "0", "--no-distilled"]);
    assert!(
        zero.status.success(),
        "{}",
        String::from_utf8_lossy(&zero.stderr)
    );
    assert_eq!(score(&zero), score(&plain), "零权重必须退化为纯手写");
}

#[test]
fn conflicting_flags_are_rejected() {
    const POLICY: &str = "data/distilled_darc.toml";
    let search_conflict = game(&["--distilled-policy", POLICY, "--search-n", "64"]);
    assert!(!search_conflict.status.success());
    assert!(String::from_utf8_lossy(&search_conflict.stderr).contains("--distilled-policy"));

    let off_conflict = game(&["--distilled-policy", POLICY, "--no-distilled"]);
    assert!(!off_conflict.status.success());
    assert!(String::from_utf8_lossy(&off_conflict.stderr).contains("--no-distilled"));
}

#[test]
fn external_matsuri_config_falls_back_to_repo_distilled() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ext_matsuri_cfg");
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let _ = std::fs::remove_file(dir.join("distilled_apex.toml"));
    let _ = std::fs::remove_file(dir.join("advice_head_apex.toml"));
    let src = matsuri_core::testing::repo_root().join("data/matsuri_config.toml");
    let ext_cfg = dir.join("matsuri_config.toml");
    std::fs::copy(&src, &ext_cfg).expect("复制 matsuri_config.toml 到临时目录");
    let ext_path = ext_cfg.to_string_lossy().to_string();

    let inline = game(&["--search-n", "0"]);
    let ext = game(&["--search-n", "0", "--matsuri-config", ext_path.as_str()]);
    let plain = game(&["--search-n", "0", "--no-distilled"]);
    let ext_plain = game(&[
        "--search-n",
        "0",
        "--matsuri-config",
        ext_path.as_str(),
        "--no-distilled",
    ]);
    for out in [&inline, &ext, &plain, &ext_plain] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        score(&ext),
        score(&inline),
        "外部 --matsuri-config 无同目录 distilled_apex.toml 时必须回退仓内 data/distilled_apex.toml"
    );
    assert_eq!(
        score(&ext_plain),
        score(&plain),
        "外部 --matsuri-config 配合 --no-distilled 必须仍可显式关闭蒸馏"
    );
}

#[test]
fn darc_config_auto_loads_darc_weights() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ext_darc_cfg");
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let _ = std::fs::remove_file(dir.join("distilled_darc.toml"));
    let _ = std::fs::remove_file(dir.join("advice_head_darc.toml"));
    let base_text = std::fs::read_to_string(
        matsuri_core::testing::repo_root().join("data/matsuri_config.toml"),
    )
    .expect("读默认 matsuri_config.toml")
    .replace("\r\n", "\n");
    let darc_text = base_text
        .replacen(
            "[search.apex]\nenabled = true",
            "[search.apex]\nenabled = false",
            1,
        )
        .replacen(
            "[search.darc]\nenabled = false",
            "[search.darc]\nenabled = true",
            1,
        );
    assert_ne!(darc_text, base_text, "应成功切换为 D-ARC 配置");
    let darc_cfg = dir.join("matsuri_config.toml");
    std::fs::write(&darc_cfg, darc_text).expect("写 D-ARC 配置");
    let darc_path = darc_cfg.to_string_lossy().to_string();

    let darc_auto = game(&["--search-n", "0", "--matsuri-config", darc_path.as_str()]);
    let darc_explicit = game(&[
        "--distilled-policy",
        "data/distilled_darc.toml",
        "--advice-head",
        "data/advice_head_darc.toml",
    ]);
    for out in [&darc_auto, &darc_explicit] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        score(&darc_auto),
        score(&darc_explicit),
        "D-ARC 配置必须自动回退并载入 data/distilled_darc.toml 与 data/advice_head_darc.toml"
    );
}
