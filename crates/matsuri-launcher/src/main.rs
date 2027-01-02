//! 骏大祭发布启动器：常量注入 + 通用启动器。
//!
//! 菜单、自检、数据/程序更新的实现都在引擎仓 `umaai-launcher`；本 crate 只声明
//! 剧本相关的品牌、可执行文件名、目录布局、更新源与频道表。

use std::process::ExitCode;

use umaai_launcher::{
    AppConfig, BrandConfig, ChannelDest, ChannelGuard, ChannelSpec, ChecksConfig, FramesConfig,
    LauncherConfig, LayoutConfig, OnlineChoiceSpec, OnlineOptionSpec, OnlineSettingKind,
    ProgramConfig, SettingEntry, SettingValue, SourceConfig,
};

/// 搜索策略可选档位（终端统一展示「凸分模式 / 常规模式」）
const STRATEGY_CHOICES: [OnlineChoiceSpec; 2] = [
    OnlineChoiceSpec {
        label: "APEX 凸分（默认，追上限）",
        short_label: "APEX",
        writes: &[
            SettingEntry {
                key: "search.scheme",
                value: SettingValue::Str("race"),
            },
            SettingEntry {
                key: "search.apex.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "search.darc.enabled",
                value: SettingValue::Bool(false),
            },
            SettingEntry {
                key: "search.sau.enabled",
                value: SettingValue::Bool(false),
            },
        ],
        probe: &[
            SettingEntry {
                key: "search.apex.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "search.darc.enabled",
                value: SettingValue::Bool(false),
            },
        ],
    },
    OnlineChoiceSpec {
        label: "D-ARC 常规（求稳）",
        short_label: "D-ARC",
        writes: &[
            SettingEntry {
                key: "search.scheme",
                value: SettingValue::Str("race"),
            },
            SettingEntry {
                key: "search.apex.enabled",
                value: SettingValue::Bool(false),
            },
            SettingEntry {
                key: "search.darc.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "search.sau.enabled",
                value: SettingValue::Bool(false),
            },
        ],
        probe: &[
            SettingEntry {
                key: "search.apex.enabled",
                value: SettingValue::Bool(false),
            },
            SettingEntry {
                key: "search.darc.enabled",
                value: SettingValue::Bool(true),
            },
        ],
    },
];

/// 重开预警档位候选（默认均衡 50%→25%）；label 里同时列出每档的含义
const QUIT_MODE_CHOICES: [OnlineChoiceSpec; 4] = [
    OnlineChoiceSpec {
        label: "稳健：红线 25%→0%，前期落到后 25% 才预警，后期红线更低（几乎不劝退）",
        short_label: "稳健",
        writes: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("conservative"),
            },
        ],
        probe: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("conservative"),
            },
        ],
    },
    OnlineChoiceSpec {
        label: "均衡（默认）：红线 50%→25%，前期低于均值就预警，后期落到后 25% 才预警",
        short_label: "均衡",
        writes: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("balanced"),
            },
        ],
        probe: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("balanced"),
            },
        ],
    },
    OnlineChoiceSpec {
        label: "激进：红线全程 50%，任何时候低于均值就预警，劝退最多",
        short_label: "激进",
        writes: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("aggressive"),
            },
        ],
        probe: &[
            SettingEntry {
                key: "p90.enabled",
                value: SettingValue::Bool(true),
            },
            SettingEntry {
                key: "p90.mode",
                value: SettingValue::Str("aggressive"),
            },
        ],
    },
    OnlineChoiceSpec {
        label: "关闭：不做排位重开预警，仍保留硬重开（自选赛必败、错失关键大成功等）",
        short_label: "关闭",
        writes: &[SettingEntry {
            key: "p90.enabled",
            value: SettingValue::Bool(false),
        }],
        probe: &[SettingEntry {
            key: "p90.enabled",
            value: SettingValue::Bool(false),
        }],
    },
];

/// 运行设置表（写入安装根 matsuri_config.toml 覆盖层；顺序即子菜单顺序）
const ONLINE_OPTIONS: [OnlineOptionSpec; 4] = [
    OnlineOptionSpec {
        label: "搜索策略",
        short: "策略",
        kind: OnlineSettingKind::Choice(&STRATEGY_CHOICES),
    },
    OnlineOptionSpec {
        label: "重开预警档位",
        short: "预警",
        kind: OnlineSettingKind::Choice(&QUIT_MODE_CHOICES),
    },
    OnlineOptionSpec {
        label: "搜索预算",
        short: "预算",
        kind: OnlineSettingKind::Integer {
            key: "search.search_n",
            min: 1,
            max: 10_000_000,
            default: 8192,
            zero_label: "",
        },
    },
    OnlineOptionSpec {
        label: "线程数",
        short: "线程",
        kind: OnlineSettingKind::Integer {
            key: "search.threads",
            min: 0,
            max: 256,
            default: 0,
            zero_label: "自动",
        },
    },
];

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
    online_options: &ONLINE_OPTIONS,
    settings_file: "matsuri_config.toml",
};

fn main() -> ExitCode {
    umaai_launcher::run(&CONFIG)
}
