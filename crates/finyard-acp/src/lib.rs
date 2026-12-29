//! 统一的外部代理插件（`finyard.acp`）：内置 `agy` 与 `freehand`，并通过官方 ACP 注册表或 `agents.json` 按需托管其他外部编程代理，向界面插件提供 `agent` 能力。
//!
//! - [`engine`]：会话引擎，一个线程串行做全部的事。方法、订阅见 `docs/protocol.md` 的「`agent` 能力（v1.1）」；
//! - [`conv`]：一个会话的状态和摘要；
//! - [`driver`]：引擎和代理之间的接口。[`acp`] 是讲 ACP 的那一种，[`freehand`] 就在本插件里跑、直连模型的 API；
//! - [`backend`]：能起哪些代理、怎么起；
//! - [`registry`]：内置以外的代理：官方 ACP 注册表，和人自己写的 `agents.json`；
//! - [`child`]：看管代理进程，停掉它、收光它的后代；
//! - [`link`]：接核心的协调通道，报事实、收交办和答复；
//! - [`store`]：底账。
pub mod acp;
pub mod backend;
pub mod child;
pub mod conv;
pub mod driver;
pub mod engine;
pub mod freehand;
pub mod items;
pub mod link;
pub mod proc;
pub mod registry;
pub mod store;

pub use driver::{Err, Log, Reap};
pub use engine::{Agent, Config, Facts, Order, Reply, Sink, Timing};
pub use link::Link;
