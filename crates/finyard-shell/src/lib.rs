//! `finyard-shell`：与具体 GUI 框架无关的纯 Rust 壳层业务逻辑。
//!
//! 职责范围：
//! - [`theme`]：主题 55 项 token 清单、颜色分解与分区几何计算；
//! - [`layout`]：二元切分布局树、`layout.json` 持久化与后台原子落盘线程；
//! - [`notice`]：3 槽 Toast 通知条队列状态机；
//! - [`confirm`]：确认框规格、分区启用确认与文件/目录选择框规则；
//! - [`closing`]：关闭事务状态机（点 ×、换插件、退出 finyard 共用）；
//! - [`canvas`]：共享内存像素画布（`shm_open`+`mmap`、原子读拷贝线程、内存账、RGBA/BGRA 像素条带、唤醒派发器与几何/凭条状态）；
//! - [`decl_state`]：声明式界面与消息流纯状态机（32 条离树草稿、`seq`/`offer`、滚位、焦点保存/恢复与画布光标校验）；
//! - [`wire`]：插件表与代际跟踪、限流、12 态分区卡片推导、到位判定与配额校验；
//! - [`control`]：外部探针控制协议解析、标准输入循环与输出格式化；
//! - [`workbench`]：固定桌面工作台状态机、固定槽位表、`layout.json` v2 与 v1 平滑迁移；
//! - [`session`]：[`CoreSession`](session::CoreSession) 会话边界与同进程 [`LocalSession`](session::LocalSession);
//! - [`sink`]：[`ShellSink`](sink::ShellSink) 输出接口、[`ShellCommand`](sink::ShellCommand) 与声明式壳层协调器 [`ShellEngine`](sink::ShellEngine)。

pub mod canvas;
pub mod closing;
pub mod confirm;
pub mod control;
pub mod decl_state;
pub mod layout;
pub mod notice;
pub mod session;
pub mod sink;
pub mod theme;
pub mod wire;
pub mod workbench;

pub use session::{CoreSession, LocalSession};
pub use sink::{CanvasFrameCommit, ShellCommand, ShellEngine, ShellSink};
