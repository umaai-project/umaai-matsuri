//! 零漂移运气追踪与 P90 早期重开：引擎实现的薄层
//!
//! 实现在 [`umaai_core::luck`]（总回合作为构造参数 `total_turns`）；本模块只做再导出，
//! 保持 `matsuri_core::luck::*` 与顶层 re-export 的路径不变。

pub use umaai_core::luck::*;
