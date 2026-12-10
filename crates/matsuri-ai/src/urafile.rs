//! 帧来源：真机目录监听与离线回放
//!
//! 实现在引擎 [`umaai::protocol::channel`]（`FrameSource` / `ReplaySource`）；本模块只保留
//! 本剧本的真机根目录环境变量名，并给仓内调用方一个不必重复传常量的入口。

use std::path::{Path, PathBuf};

use anyhow::Result;

pub use umaai::protocol::{FrameSource, ReplaySource};

/// 真机根目录的环境变量（`--root` 未给时读它）
pub const ROOT_ENV: &str = "MATSURI_ROOT";

/// 真机根目录解析：`--root` > `MATSURI_ROOT` > 当前目录（要求含 `.portable`）
pub fn resolve_live_root(explicit: Option<&Path>) -> Result<PathBuf> {
    umaai::protocol::resolve_live_root(ROOT_ENV, explicit)
}
