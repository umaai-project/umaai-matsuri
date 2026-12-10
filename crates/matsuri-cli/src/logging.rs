//! 日志器装配：环境变量覆盖配置级别后交给引擎实现
//!
//! 引擎与剧本的诊断日志（`diag!`，target = `diagnostic`）经 `log` 门面出来后落到这里；
//! 不装日志器时这些记录被静默丢弃（`log` 门面语义）。

use anyhow::Result;

/// 按级别名装日志器（级别名非法即报错，与配置层严格口径一致）
///
/// 环境变量 `MATSURI_LOG_LEVEL` 覆盖配置值——生产默认 `warn`，现场排障时临时提到 `info`。
pub fn init_logger(level_name: &str) -> Result<()> {
    let level_name = std::env::var("MATSURI_LOG_LEVEL").unwrap_or_else(|_| level_name.to_string());
    umaai_cli::logging::init_logger(&level_name)
}
