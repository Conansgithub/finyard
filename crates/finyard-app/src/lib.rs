//! finyard GPUI + GPUI Kit 桌面应用壳层。
//!
//! 全部纯业务逻辑（布局树、通知队列、主题令牌、确认框规格、关闭事务、共享内存画布状态机、
//! 声明式视图状态与外部控制协议解析）由 `finyard-shell` 提供；本包负责把它们桥接到 GPUI 窗口、
//! `gpui-kit` 主题与交互组件、系统原生选择器以及虚拟屏零抢焦点启动能力。

pub mod app;
pub mod control;
pub mod decl;
pub mod macos;
pub mod pane;
pub mod theme;
pub mod virtual_display;
pub mod widgets;

pub use app::{CanvasSummary, FinyardApp, ShellOptions};
pub use decl::{CanvasMetrics, CanvasSurface, DeclHost, DeclMetrics, ShmCanvasElement};
pub use finyard_shell::{canvas, layout};
