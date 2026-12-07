//! Claude Code 插件（`finyard.claude`，设计细节 Q 节）的「claude ↔ 条目、存储、排队、打断、进程」这一块。
//! 不靠核心的插件给插件：Q2 的方法、Q3 的订阅都是 `Agent` 上的函数，事件交给调用方给的 `Sink`。
//! 插件进程将核心转发的 `serve` 调用与订阅转交给本库引擎处理。
pub mod engine;
pub mod items;
pub mod proc;
pub mod store;

pub use engine::{Agent, Config, Err, Log, Reply, Sink, Timing};
