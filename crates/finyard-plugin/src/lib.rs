//! 主程序和插件之间的协议（`proto`），和给 Rust 插件用的小库（`App`、`Ctx`、`Sender`）。
//!
//! 主程序只用 `proto`。说明见 `docs/protocol.md`。

pub mod proto;
mod sdk;

pub use proto::PROTOCOL;
pub use sdk::*;
pub use serde_json;
