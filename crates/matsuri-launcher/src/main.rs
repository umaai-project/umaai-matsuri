//! 骏大祭发布启动器：常量注入 + 通用启动器。
//!
//! 菜单、自检、数据/程序更新的实现都在引擎仓 `umaai-launcher`；本 crate 只声明
//! 剧本相关的品牌、可执行文件名、目录布局、更新源与频道表。

use std::process::ExitCode;

use umaai_launcher::{
    AppConfig, BrandConfig, ChannelDest, ChannelGuard, ChannelSpec, ChecksConfig, FramesConfig,
    LauncherConfig, LayoutConfig, ProgramConfig, SourceConfig,
};

/// 数据侧频道表（顺序即菜单与自检顺序）
const CHANNELS: [ChannelSpec; 3] = [
    ChannelSpec {
        id: "ai_data",
        label: "AI 数据",
        dest: ChannelDest::Data,
        guard: ChannelGuard::ExactSet(&["umaDB.json", "cardDB.json", "text_data_dict.json"]),
        schema_gated: true,
        local_version: None,
    },
    ChannelSpec {
        id: "ura_data",
        label: "小黑板数据",
        dest: ChannelDest::Portable,
        guard: ChannelGuard::RootExt(".br"),
        schema_gated: false,
        local_version: None,
    },
    ChannelSpec {
        id: "ura_plugins",
        label: "小黑板插件",
        dest: ChannelDest::Portable,
        guard: ChannelGuard::SubdirZip {
            dir: "Plugins",
            ext: ".zip",
            root_files: &["version.json"],
        },
        schema_gated: false,
        local_version: Some("version.json"),
    },
];

/// 程序更新包内文件白名单（字典序；清单必须与它严格相等）
const PROGRAM_FILES: [&str; 12] = [
    "bin/matsuri.exe",
    "data/advice_head_apex.toml",
    "data/advice_head_darc.toml",
    "data/ai_config.toml",
    "data/constants.json",
    "data/distilled_apex.toml",
    "data/distilled_darc.toml",
    "data/events.json",
    "data/manifest.json",
    "data/matsuri_config.toml",
    "data/scenario_matsuri.json",
    "matsuri-ai.exe",
];

/// 剧本配置（编译期常量注入）
const CONFIG: LauncherConfig = LauncherConfig {
    brand: BrandConfig {
        window_title: "骏大祭 AI",
        header_title: "骏大祭 AI · 駿大祭編",
        version: env!("CARGO_PKG_VERSION"),
    },
    app: AppConfig {
        launcher_exe_stem: "matsuri-ai",
        core_exe_stem: "matsuri",
        core_dir: "bin",
        companion_exe_stem: "UmamusumeResponseAnalyzer",
        online_subcommand: "online",
    },
    layout: LayoutConfig {
        data_dir: "data",
        portable_dir: ".portable",
        plugin_parent: "PluginData",
        plugin_name: "SendGameStatusPlugin",
    },
    frames: FramesConfig {
        this_turn: "thisTurn.json",
        final_score_suffix: "_finalScore.json",
        game_prefix: "game",
    },
    checks: ChecksConfig {
        disable_env: "MATSURI_NO_UPDATE_CHECK",
        fresh_secs: 120,
        connect_timeout_secs: 5,
        total_timeout_secs: 8,
        detail_chars: 28,
    },
    source: SourceConfig {
        base_url: "https://cdn2.viktorlab.cn/uma",
        headers: &[("Referer", "https://viktorlab.cn")],
    },
    channels: &CHANNELS,
    schema_manifest: "data/manifest.json",
    program: ProgramConfig {
        channel: "program",
        protocol: 1,
        files: &PROGRAM_FILES,
        launcher_rel: "matsuri-ai.exe",
        core_rel: "bin/matsuri.exe",
        thumbprints: &["327CCE93FC7AAA25CD88CADD5C7280B9FFA58E92"],
        updated_env: "MATSURI_UPDATED",
        work_root: ".umaai-update",
        temp_dir: "program",
    },
};

fn main() -> ExitCode {
    umaai_launcher::run(&CONFIG)
}
