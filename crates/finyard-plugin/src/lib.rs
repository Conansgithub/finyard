//! 主程序和插件之间的协议（`proto`），和给 Rust 插件用的小库（`App`、`Ctx`、`Sender`）。
//!
//! 主程序只用 `proto` 和 `decl`（声明式界面）。说明见 `docs/protocol.md`、`docs/decl-ui.md`。

pub mod agent;
pub mod chan;
pub mod decl;
pub mod proto;
mod sdk;
pub mod surface;

pub use proto::PROTOCOL;
pub use sdk::*;
pub use serde_json;
