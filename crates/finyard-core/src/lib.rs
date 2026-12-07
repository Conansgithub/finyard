//! finyard 的核心。不依赖 Slint：界面相关的东西都在 finyard-app。

pub mod home;
pub mod host;
pub mod keeper;
pub mod lock;
pub mod log;
pub mod manifest;
pub mod plugins;
pub mod procinfo;
pub mod reap;
pub mod settings;
pub mod theme;

/// 协议的消息类型和上限（C2–C9），界面要按它们应用插件发来的消息。
pub use finyard_plugin::proto;
