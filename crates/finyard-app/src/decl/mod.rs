//! 声明式界面渲染与视图交互状态管理（完整覆盖 `finyard_plugin::decl::Kind` 全部 24 种声明式原语，含共享内存像素画布）。
//!
//! 模块职责：
//! - `canvas`：共享内存像素画布渲染器（[`ShmCanvasElement`]）、增量行条带 BGRA8 合成、`cx.drop_image` 零泄漏生命周期、
//!   以及画布焦点、键盘/组合键、中文 IME、鼠标与滚轮转发；
//! - `state`：管理每视图（按 `view: u64` 隔离）的原生单/多行输入框状态（含 IME 组字态防误发守卫与离树草稿双向同步）、
//!   原地编辑态、懒加载 Markdown `TextViewState` 缓存池、`MessageScrollerState` 虚拟化对话流、列表/日志滚动句柄、
//!   画布表面槽位与重聚焦队列；
//! - `render`：将声明式节点树按 55 项 `ThemePalette` 主题令牌渲染为紧凑克制的 GPUI 组件树，并回传全部插件交互事件。

pub mod canvas;
pub mod render;
pub mod state;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use finyard_plugin::decl::Action as DeclAction;
use finyard_shell::canvas::Place;
use finyard_shell::decl_state::DeclViewState;
use finyard_shell::sink::DeclOpenView;
use gpui_kit::{AnyElement, App, Window};

use crate::app::CanvasSummary;
use crate::theme::ThemePalette;

pub use canvas::{CanvasMetrics, CanvasSurface, ShmCanvasElement};
pub use state::{DeclHost, DeclMetrics, InputControl, InputSlot, MarkdownPool, ViewDeclCache};

/// 声明式节点触发交互事件时回流到 `FinyardApp` 的动作类型。
#[derive(Clone, Debug)]
pub enum DeclUiEvent {
    /// 触发节点上的声明式动作（按钮点击、行点击、开关切换、折叠切换、输入提交、原地编辑完成、触底加载更多等）。
    Action {
        pane_id: u64,
        view: u64,
        action: DeclAction,
        /// `text` 原地编辑提交时附带在参数末尾的新文本。
        extra_text: Option<String>,
        /// 是否需要在动作里同步覆盖当前输入框文本（用于提交前确保草稿最新）。
        sync_input: Option<(String, String)>,
    },
    /// 输入框内容变化：先同步离树草稿，若节点有 `change` 动作则一并触发。
    InputChanged {
        pane_id: u64,
        view: u64,
        key: String,
        text: String,
        action: Option<DeclAction>,
    },
    /// 输入框获得焦点：写入 `DeclViewState::note_focus` 以配合 `hold_focus` 与重聚焦仲裁。
    InputFocused { pane_id: u64, view: u64, key: String },
    /// 打开 `Kind::Text` 的原地编辑输入框。
    BeginInlineEdit {
        pane_id: u64,
        view: u64,
        key: String,
        initial: String,
        action: DeclAction,
    },
    /// 取消当前 `Kind::Text` 的原地编辑。
    CancelInlineEdit { view: u64 },
    /// 切换无 `act` 回调的 `Kind::Fold` 本地展开/收起状态。
    ToggleLocalFold { view: u64, key: String, default_open: bool },
    /// 画布局部物理像素矩形及缩放倍率变更，回传 `ShellCommand::CanvasPlace`。
    CanvasPlace {
        pane_id: u64,
        view: u64,
        key: String,
        place: Place,
        scale: f32,
    },
    /// 画布获得或失去 GPUI 焦点，写入 `note_focus` 并在状态变化时通知插件 `focus`。
    CanvasFocus { pane_id: u64, view: u64, key: String, focused: bool },
    /// 画布转发特殊键与控制组合键给插件 `key`。
    CanvasKey {
        pane_id: u64,
        view: u64,
        key: String,
        key_name: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    },
    /// 画布转发普通文本或中文 IME 落字文本给插件 `text`。
    CanvasText { pane_id: u64, view: u64, key: String, text: String },
    /// 画布触发 `⌘C` 复制通道（`ShellCommand::CanvasCopy`）。
    CanvasCopy { pane_id: u64, view: u64, key: String },
    /// 画布触发 `⌘V` 粘贴通道（`ShellCommand::CanvasPaste`）。
    CanvasPaste { pane_id: u64, view: u64, key: String },
    /// 画布转发鼠标按下/抬起/移动（物理像素坐标）。
    CanvasMouse {
        pane_id: u64,
        view: u64,
        key: String,
        kind: &'static str,
        button: i32,
        x: f64,
        y: f64,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    /// 画布转发滚轮滚动（物理像素偏移与坐标）。
    CanvasWheel {
        pane_id: u64,
        view: u64,
        key: String,
        dx: f64,
        dy: f64,
        x: f64,
        y: f64,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    /// 仅触发界面重绘。
    Redraw,
}

pub type DeclEventHandler = Rc<dyn Fn(DeclUiEvent, &mut Window, &mut App)>;

/// 渲染单个分区的声明式视图所需的上下文。
pub struct DeclRenderCtx<'a> {
    pub pane_id: u64,
    pub open: &'a DeclOpenView,
    pub cache: &'a ViewDeclCache,
    pub palette: &'a ThemePalette,
    pub canvas_meta: &'a HashMap<(u64, String), CanvasSummary>,
    pub on_event: DeclEventHandler,
}

/// 渲染单分区声明式界面入口；未收到首帧 `page` 时给出清晰等待提示。
pub fn render_decl_pane(ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    render::render_pane_decl(ctx, window, cx)
}

/// 同步所有活跃分区声明式视图状态并清理已关闭视图的缓存与 GPU 画布纹理。
pub fn sync_all_views(
    host: &mut DeclHost,
    views: &mut [(u64, u64, &mut DeclViewState)],
    focused_pane: u64,
    pending_refocus: &[(u64, String)],
    on_event: &DeclEventHandler,
    window: &mut Window,
    cx: &mut App,
) {
    let mut active = HashSet::with_capacity(views.len());
    for (pane_id, view, decl) in views.iter_mut() {
        active.insert(*view);
        let refocus_key = pending_refocus.iter().rev().find(|(v, _)| v == view).map(|(_, k)| k.as_str());
        let allow_auto_focus = *pane_id == focused_pane;
        host.sync_view(*pane_id, *view, decl, allow_auto_focus, refocus_key, on_event, window, cx);
    }
    host.gc(&active, Some(window), cx);
}
