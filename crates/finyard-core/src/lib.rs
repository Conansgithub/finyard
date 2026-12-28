//! finyard 的核心层：纯逻辑与进程管理，不依赖任何 GUI 框架，界面逻辑全部位于 `finyard-app`。

mod cmd;
pub mod coord;
pub mod home;
pub mod host;
pub mod keeper;
pub mod lock;
pub mod log;
pub mod manifest;
pub mod memory;
pub mod plugins;
pub mod procinfo;
pub mod reap;
pub mod settings;
pub mod theme;
mod track;
pub mod worktree;

/// 协议的消息类型和上限（C2–C9）、声明式界面的树，界面要按它们应用插件发来的消息。
pub use finyard_plugin::{decl, proto};
