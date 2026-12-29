//! 统一的外部代理插件（`finyard.acp`）：零一等公民架构，所有外部编程代理通过本机 `PATH` 自动探测、官方 ACP 注册表与本地 `agents.json` 三源平等接入；
//! 内置纯 Rust `freehand` 仅作为列表末尾的普通可选兜底（`builtin_fallback`），绝不抢占默认位。
//!
//! - [`engine`]：会话引擎，一个线程串行做全部的事。方法、订阅见 `docs/protocol.md` 的「`agent` 能力（v1.2）」；
//! - [`conv`]：一个会话的状态和摘要；
//! - [`driver`]：引擎和代理之间的接口。[`acp`] 是讲 ACP 的那一种，[`freehand`] 就在本插件里跑、直连模型的 API；
//! - [`backend`]：三源平等代理目录与启动配置；
//! - [`registry`]：官方 ACP 注册表（安全缓存 + SHA-256 校验安装）与本地 `agents.json`；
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
