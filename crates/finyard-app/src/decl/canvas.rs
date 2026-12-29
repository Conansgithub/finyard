//! 共享内存像素画布渲染器（[`ShmCanvasElement`]）与画布输入/焦点/IME 治理（[`CanvasSurface`]）。
//!
//! 核心职责：
//! 1. 增量行条带合成与 BGRA8 渲染：为每块画布维护可复用的 BGRA8 像素后备缓冲，收到
//!    [`CanvasFrameCommit`] 时仅把脏行条带经 [`PixelStrip::into_bgra`] 原地翻转并拷入对应行区间，
//!    不整帧重复分配大缓冲；绘制时按 `window.scale_factor()` 1:1 对齐物理像素，保证终端字形锐利不拉伸。
//! 2. Metal 纹理图集零泄漏：每次新 `RenderImage` 替换旧帧，以及画布离树、切换插件、视图关闭或应用退出时，
//!    均显式调用 `cx.drop_image(prev, Some(window))` 归还纹理图集槽位。
//! 3. 动态尺寸同步：在自定义 `Element::prepaint` 中计算物理像素矩形 `(Place, scale_factor)`，
//!    去重后通过 `window.defer` 异步回传 `ShellCommand::CanvasPlace`，避免渲染期重入。
//! 4. 完整输入与中文 IME 治理：独立 `FocusHandle`、`EntityInputHandler`（组字态防误发 + 光标坐标候选框定位）、
//!    全量特殊键与组合控制键（`Ctrl+C/D/Z/L/A/E/K/U/W`、`Alt`、`Tab`/`Esc`/方向键/F1–F12）、
//!    `⌘C`/`⌘V` 剪贴板通道、以及按画布局部物理像素坐标映射的鼠标点击/拖动/移动/滚轮事件。

use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use finyard_shell::canvas::Place;
use finyard_shell::decl_state::PenState;
use finyard_shell::sink::CanvasFrameCommit;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    AnyElement, App, Bounds, Context, Corners, CursorStyle, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, InteractiveElement, IntoElement, KeyBinding, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, NoAction, ParentElement, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent, SharedString, Style, Styled, Subscription,
    TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, point, px, relative, size,
};
use image::{Frame, RgbaImage};
use smallvec::smallvec;

use super::render::decl_element_id;
use super::{DeclEventHandler, DeclUiEvent};
use crate::app::CanvasSummary;
use crate::theme::ThemePalette;

/// 协议规定的单次 `text` 事件最大字符数（超过直接丢弃，见 `docs/decl-ui.md`）。
const MAX_CANVAS_TEXT_CHARS: usize = 1024;
/// 滚轮按“行”滚动时折算到物理像素的行高基数（对应常规终端单行约 20 逻辑像素）。
const WHEEL_LINE_LOGICAL_PX: f64 = 20.0;

/// 控制是否输出画布每帧提交到绘制的诊断跟踪行（仅在显式设置 `FINYARD_CANVAS_TRACE=1` 时开启）。
fn canvas_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| matches!(std::env::var("FINYARD_CANVAS_TRACE").as_deref(), Ok("1" | "true")))
}

/// 画布键盘上下文名：压制外层 `Root` 对 `tab` / `shift-tab` / `cmd-c` / `ctrl-c` 的默认动作拦截。
pub const CANVAS_KEY_CONTEXT: &str = "FinyardCanvas";

/// 注册画布键盘上下文的 `NoAction` 覆写，确保画布聚焦时 `Tab`、`Shift+Tab`、`⌘C`、`Ctrl+C`、`Esc`
/// 完整透传到画布键盘处理器而不被 `gpui-kit` 外层全局快捷键抢走。
pub fn bind_canvas_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", NoAction, Some(CANVAS_KEY_CONTEXT)),
        KeyBinding::new("shift-tab", NoAction, Some(CANVAS_KEY_CONTEXT)),
        KeyBinding::new("cmd-c", NoAction, Some(CANVAS_KEY_CONTEXT)),
        KeyBinding::new("ctrl-c", NoAction, Some(CANVAS_KEY_CONTEXT)),
        KeyBinding::new("escape", NoAction, Some(CANVAS_KEY_CONTEXT)),
    ]);
}

/// 供测试和诊断观测的画布渲染、纹理释放与输入转发统计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CanvasMetrics {
    /// 实际合成提交的帧数。
    pub frames_applied: u64,
    /// 合成的行条带总数。
    pub strips_blitted: u64,
    /// 创建的 `RenderImage` 总数。
    pub images_created: u64,
    /// 通过 `cx.drop_image` 显式释放的 `RenderImage` 总数。
    pub images_dropped: u64,
    /// 后备 BGRA 缓冲重新分配次数（尺寸不变时应保持为 1）。
    pub backing_reallocs: u64,
    /// 向壳层上报画布物理几何变更的去重次数。
    pub geom_reports: u64,
    /// IME 进入/更新组字态的次数。
    pub ime_marks: u64,
    /// IME 落字提交（含普通文本输入通道）的次数。
    pub ime_commits: u64,
    /// 转发到插件的 `key` 事件次数。
    pub keys_sent: u64,
    /// 转发到插件的 `text` 事件次数。
    pub texts_sent: u64,
    /// 转发到插件的 `mouse` 事件次数。
    pub mouse_events_sent: u64,
    /// 转发到插件的 `wheel` 事件次数。
    pub wheel_events_sent: u64,
}

impl CanvasMetrics {
    /// 当前仍驻留在 GPUI 纹理图集中的活跃 `RenderImage` 数（释放完毕应为 0，单画布运行中应 <= 1）。
    pub const fn live_images(&self) -> u64 {
        self.images_created.saturating_sub(self.images_dropped)
    }
}

/// 键盘事件映射结果：严格区分剪贴板快捷键、特殊/控制键、以及交给 IME/文本通道处理的普通字符。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanvasKeyOutcome {
    /// ⌘C：走 `ShellCommand::CanvasCopy`。
    Copy,
    /// ⌘V：走 `ShellCommand::CanvasPaste`。
    Paste,
    /// 发给插件 `key` 事件并阻止向上冒泡。
    SendKey {
        name: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    },
    /// 交给平台/IME 输入通道（普通可打印字符或系统 ⌘ 快捷键），不阻断事件传播。
    PassThrough,
}

/// 按 `docs/decl-ui.md` 与 `finyard-term` 协议将 GPUI `KeyDownEvent` 分类映射。
pub fn map_key_event(ev: &KeyDownEvent) -> CanvasKeyOutcome {
    let ks = &ev.keystroke;
    let m = ks.modifiers;
    let lower = ks.key.to_ascii_lowercase();

    // macOS ⌘ 组合键：仅 ⌘C / ⌘V 走画布剪贴板通道，其余 ⌘ 组合不发给插件。
    if m.platform {
        if !m.control && !m.alt {
            if lower == "c" {
                return CanvasKeyOutcome::Copy;
            }
            if lower == "v" {
                return CanvasKeyOutcome::Paste;
            }
        }
        return CanvasKeyOutcome::PassThrough;
    }

    // 特殊功能键与导航键：无论是否附带 Shift/Ctrl/Alt，一律走 `key` 事件。
    let special = match lower.as_str() {
        "enter" | "return" => Some("enter"),
        "backspace" => Some("backspace"),
        "tab" => Some(if m.shift { "backtab" } else { "tab" }),
        "backtab" => Some("backtab"),
        "escape" | "esc" => Some("escape"),
        "up" => Some("up"),
        "down" => Some("down"),
        "left" => Some("left"),
        "right" => Some("right"),
        "home" => Some("home"),
        "end" => Some("end"),
        "pageup" => Some("pageup"),
        "pagedown" => Some("pagedown"),
        "insert" => Some("insert"),
        "delete" => Some("delete"),
        "f1" => Some("f1"),
        "f2" => Some("f2"),
        "f3" => Some("f3"),
        "f4" => Some("f4"),
        "f5" => Some("f5"),
        "f6" => Some("f6"),
        "f7" => Some("f7"),
        "f8" => Some("f8"),
        "f9" => Some("f9"),
        "f10" => Some("f10"),
        "f11" => Some("f11"),
        "f12" => Some("f12"),
        _ => None,
    };

    if let Some(name) = special {
        return CanvasKeyOutcome::SendKey {
            name: name.to_string(),
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
            meta: false,
        };
    }

    // Ctrl 或 Alt 组合键（如 Ctrl+C / Ctrl+D / Ctrl+Z / Ctrl+L / Ctrl+A/E/K/U/W / Alt+b / Alt+f）。
    if m.control || m.alt {
        let mapped = if lower == "space" {
            Some(" ".to_string())
        } else if ks.key.chars().count() == 1 {
            Some(ks.key.clone())
        } else {
            ks.key_char.as_ref().filter(|s| s.chars().count() == 1).cloned()
        };
        if let Some(name) = mapped {
            return CanvasKeyOutcome::SendKey {
                name,
                ctrl: m.control,
                alt: m.alt,
                shift: m.shift,
                meta: false,
            };
        }
    }

    // 普通可打印字符交给 GPUI `InputHandler`（可无缝衔接中文 IME 组字与落字）。
    CanvasKeyOutcome::PassThrough
}

fn mouse_button_code(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        _ => 3,
    }
}

/// 单块共享内存画布的持久状态实体（同时实现 [`EntityInputHandler`] 支持原生中文 IME）。
pub struct CanvasSurface {
    pane_id: u64,
    view: u64,
    key: String,
    focus_handle: FocusHandle,
    backing_bgra: Vec<u8>,
    width: u32,
    height: u32,
    row_h: u32,
    rows: u32,
    buf: u64,
    seq: u64,
    strip_count: usize,
    image: Option<Arc<RenderImage>>,
    pen: PenState,
    marked_text: Option<String>,
    marked_selected_range: Option<Range<usize>>,
    last_bounds: Option<Bounds<Pixels>>,
    last_place: Option<(Place, f32)>,
    pressed_button: Option<i32>,
    was_focused: bool,
    pending_commit_at: Option<Instant>,
    on_event: DeclEventHandler,
    metrics: Rc<RefCell<CanvasMetrics>>,
    _focus_sub: Subscription,
    _blur_sub: Subscription,
}

impl CanvasSurface {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pane_id: u64,
        view: u64,
        key: String,
        pen: PenState,
        on_event: DeclEventHandler,
        metrics: Rc<RefCell<CanvasMetrics>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let focus_sub = cx.on_focus(&focus_handle, window, |this, window, cx| {
            if !this.was_focused {
                this.was_focused = true;
                this.emit_deferred(
                    DeclUiEvent::CanvasFocus {
                        pane_id: this.pane_id,
                        view: this.view,
                        key: this.key.clone(),
                        focused: true,
                    },
                    window,
                    cx,
                );
            }
        });

        let blur_sub = cx.on_blur(&focus_handle, window, |this, window, cx| {
            this.marked_text = None;
            this.marked_selected_range = None;
            this.pressed_button = None;
            if this.was_focused {
                this.was_focused = false;
                this.emit_deferred(
                    DeclUiEvent::CanvasFocus {
                        pane_id: this.pane_id,
                        view: this.view,
                        key: this.key.clone(),
                        focused: false,
                    },
                    window,
                    cx,
                );
            }
        });

        Self {
            pane_id,
            view,
            key,
            focus_handle,
            backing_bgra: Vec::new(),
            width: 0,
            height: 0,
            row_h: 0,
            rows: 0,
            buf: 0,
            seq: 0,
            strip_count: 0,
            image: None,
            pen,
            marked_text: None,
            marked_selected_range: None,
            last_bounds: None,
            last_place: None,
            pressed_button: None,
            was_focused: false,
            pending_commit_at: None,
            on_event,
            metrics,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    pub fn is_composing(&self) -> bool {
        self.marked_text.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn pen(&self) -> PenState {
        self.pen
    }

    pub fn backing_bgra(&self) -> &[u8] {
        &self.backing_bgra
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn has_image(&self) -> bool {
        self.image.is_some()
    }

    pub fn summary(&self) -> CanvasSummary {
        CanvasSummary {
            width: self.width,
            height: self.height,
            seq: self.seq,
            buf: self.buf,
            strip_count: self.strip_count,
        }
    }

    pub fn sync_meta(&mut self, pane_id: u64, pen: PenState, on_event: DeclEventHandler) {
        self.pane_id = pane_id;
        self.pen = pen;
        self.on_event = on_event;
    }

    /// 显式释放当前持有的 `RenderImage`，确保 Metal 纹理图集零泄漏。
    pub fn release_image(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(prev) = self.image.take() {
            cx.drop_image(prev, window);
            self.metrics.borrow_mut().images_dropped += 1;
        }
    }

    /// 合并一帧来自 `ShellEngine` 的共享内存行条带增量，上传新 `RenderImage` 并立即释放上一帧纹理。
    pub fn apply_commit(&mut self, commit: CanvasFrameCommit, window: &mut Window, cx: &mut Context<Self>) -> CanvasSummary {
        self.apply_commit_with_visibility(commit, true, window, cx)
    }

    /// 按当前可见性合并一帧共享内存行条带增量：
    /// - 始终更新 CPU 后备像素缓冲 `backing_bgra`（保留隐藏标签期间的终端最新画面）；
    /// - 仅当 `upload_gpu == true` 时创建并替换 GPU `RenderImage`；
    /// - 当 `upload_gpu == false` 时立即释放 GPU 纹理，确保隐藏终端标签 `live_images == 0`。
    pub fn apply_commit_with_visibility(&mut self, commit: CanvasFrameCommit, upload_gpu: bool, window: &mut Window, cx: &mut Context<Self>) -> CanvasSummary {
        let (w, h, row_h, rows) = commit.geom;
        if let Some(pen) = commit.pen {
            self.pen = pen;
        }

        if w == 0 || h == 0 {
            self.width = 0;
            self.height = 0;
            self.row_h = row_h;
            self.rows = rows;
            self.buf = commit.buf;
            self.seq = commit.seq;
            self.strip_count = 0;
            self.release_image(Some(window), cx);
            cx.notify();
            return self.summary();
        }

        let Some(total_bytes) = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) else {
            return self.summary();
        };

        let size_changed = self.width != w || self.height != h;
        if size_changed || self.backing_bgra.len() != total_bytes {
            self.backing_bgra.resize(total_bytes, 0);
            self.backing_bgra.fill(0);
            self.metrics.borrow_mut().backing_reallocs += 1;
        } else if commit.is_new_segment {
            self.backing_bgra.fill(0);
        }

        self.width = w;
        self.height = h;
        self.row_h = row_h;
        self.rows = rows;
        self.buf = commit.buf;
        self.seq = commit.seq;
        self.strip_count = commit.strips.len();

        let dst_stride = (w as usize) * 4;
        let mut blitted = 0u64;
        for (row_idx, strip) in commit.strips {
            let strip_w = strip.width;
            let strip_h = strip.height;
            if strip_w == 0 || strip_h == 0 {
                continue;
            }
            let y0 = (row_idx as usize).saturating_mul(row_h as usize);
            if y0 >= h as usize {
                continue;
            }
            let copy_h = (strip_h as usize).min((h as usize) - y0);
            let src_stride = (strip_w as usize) * 4;
            let bgra = strip.into_bgra();

            if strip_w == w {
                let len = copy_h.saturating_mul(dst_stride);
                let dst_off = y0.saturating_mul(dst_stride);
                if len <= bgra.len() && dst_off + len <= self.backing_bgra.len() {
                    self.backing_bgra[dst_off..dst_off + len].copy_from_slice(&bgra[..len]);
                    blitted += 1;
                }
            } else {
                let copy_row_bytes = (strip_w.min(w) as usize) * 4;
                for dy in 0..copy_h {
                    let src_off = dy.saturating_mul(src_stride);
                    let dst_off = (y0 + dy).saturating_mul(dst_stride);
                    if src_off + copy_row_bytes <= bgra.len() && dst_off + copy_row_bytes <= self.backing_bgra.len() {
                        self.backing_bgra[dst_off..dst_off + copy_row_bytes].copy_from_slice(&bgra[src_off..src_off + copy_row_bytes]);
                    }
                }
                blitted += 1;
            }
        }

        if upload_gpu {
            if let Some(rgba_img) = RgbaImage::from_raw(w, h, self.backing_bgra.clone()) {
                let next_img = Arc::new(RenderImage::new(smallvec![Frame::new(rgba_img)]));
                let prev = self.image.replace(next_img);
                {
                    let mut m = self.metrics.borrow_mut();
                    m.frames_applied += 1;
                    m.strips_blitted += blitted;
                    m.images_created += 1;
                }
                if let Some(old_img) = prev {
                    cx.drop_image(old_img, Some(window));
                    self.metrics.borrow_mut().images_dropped += 1;
                }
                self.pending_commit_at = Some(Instant::now());
            }
        } else {
            {
                let mut m = self.metrics.borrow_mut();
                m.frames_applied += 1;
                m.strips_blitted += blitted;
            }
            self.release_image(Some(window), cx);
        }

        cx.notify();
        self.summary()
    }

    /// 隐藏标签切回可见时，从 CPU 后备缓冲 `backing_bgra` 秒级重建 GPU `RenderImage`。
    pub fn ensure_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image.is_some() || self.width == 0 || self.height == 0 {
            return;
        }
        let expected = (self.width as usize).saturating_mul(self.height as usize).saturating_mul(4);
        if self.backing_bgra.len() != expected {
            return;
        }
        if let Some(rgba_img) = RgbaImage::from_raw(self.width, self.height, self.backing_bgra.clone()) {
            let next_img = Arc::new(RenderImage::new(smallvec![Frame::new(rgba_img)]));
            let prev = self.image.replace(next_img);
            self.metrics.borrow_mut().images_created += 1;
            if let Some(old_img) = prev {
                cx.drop_image(old_img, Some(window));
                self.metrics.borrow_mut().images_dropped += 1;
            }
            cx.notify();
        }
    }

    /// 通过 `window.defer` 在当前 GPUI 效应周期末尾派发事件，确保 `CanvasSurface` 的实体租约已归还，
    /// 防止回流到 `FinyardApp::handle_decl_event` -> `sync_decl_views` / `has_focused_canvas` 时发生双租约重入崩溃。
    fn emit_deferred(&self, event: DeclUiEvent, window: &mut Window, cx: &mut App) {
        let on_event = self.on_event.clone();
        window.defer(cx, move |window, cx| {
            on_event(event, window, cx);
        });
    }

    fn note_layout(&mut self, bounds: Bounds<Pixels>, scale: f32, window: &mut Window, cx: &mut App) {
        self.last_bounds = Some(bounds);
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        let place = Place {
            x: (f32::from(bounds.origin.x) * scale).round() as i32,
            y: (f32::from(bounds.origin.y) * scale).round() as i32,
            w: (f32::from(bounds.size.width) * scale).round() as i32,
            h: (f32::from(bounds.size.height) * scale).round() as i32,
        };
        if place.w <= 0 || place.h <= 0 {
            return;
        }
        let unchanged = self
            .last_place
            .is_some_and(|(prev_place, prev_scale)| prev_place == place && (prev_scale - scale).abs() <= 1e-4);
        if unchanged {
            return;
        }
        self.last_place = Some((place, scale));
        self.metrics.borrow_mut().geom_reports += 1;
        self.emit_deferred(
            DeclUiEvent::CanvasPlace {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                place,
                scale,
            },
            window,
            cx,
        );
    }

    fn local_physical_coords(&self, pos: Point<Pixels>, window: &Window) -> (f64, f64) {
        let scale = f64::from(window.scale_factor().max(1.0));
        let origin = self.last_bounds.map_or(point(px(0.0), px(0.0)), |b| b.origin);
        let x = (f64::from(pos.x - origin.x) * scale).max(0.0);
        let y = (f64::from(pos.y - origin.y) * scale).max(0.0);
        (x, y)
    }

    /// 处理画布聚焦时的按键按下事件；返回 `true` 表示事件已消费应阻止冒泡。
    pub fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // 中文 IME 组字期间，不向插件转发按键并阻断冒泡，避免触发外层键位或回退文本插入。
        if self.is_composing() {
            return true;
        }
        match map_key_event(ev) {
            CanvasKeyOutcome::Copy => {
                self.emit_deferred(
                    DeclUiEvent::CanvasCopy {
                        pane_id: self.pane_id,
                        view: self.view,
                        key: self.key.clone(),
                    },
                    window,
                    cx,
                );
                true
            }
            CanvasKeyOutcome::Paste => {
                self.emit_deferred(
                    DeclUiEvent::CanvasPaste {
                        pane_id: self.pane_id,
                        view: self.view,
                        key: self.key.clone(),
                    },
                    window,
                    cx,
                );
                true
            }
            CanvasKeyOutcome::SendKey { name, ctrl, alt, shift, meta } => {
                self.metrics.borrow_mut().keys_sent += 1;
                self.emit_deferred(
                    DeclUiEvent::CanvasKey {
                        pane_id: self.pane_id,
                        view: self.view,
                        key: self.key.clone(),
                        key_name: name,
                        ctrl,
                        alt,
                        shift,
                        meta,
                    },
                    window,
                    cx,
                );
                true
            }
            CanvasKeyOutcome::PassThrough => false,
        }
    }

    pub fn handle_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let button = mouse_button_code(ev.button);
        self.pressed_button = Some(button);
        window.focus(&self.focus_handle, cx);
        let (x, y) = self.local_physical_coords(ev.position, window);
        self.metrics.borrow_mut().mouse_events_sent += 1;
        self.emit_deferred(
            DeclUiEvent::CanvasMouse {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                kind: "down",
                button,
                x,
                y,
                shift: ev.modifiers.shift,
                ctrl: ev.modifiers.control,
                alt: ev.modifiers.alt,
            },
            window,
            cx,
        );
    }

    pub fn handle_mouse_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let button = mouse_button_code(ev.button);
        if self.pressed_button == Some(button) {
            self.pressed_button = None;
        }
        let (x, y) = self.local_physical_coords(ev.position, window);
        self.metrics.borrow_mut().mouse_events_sent += 1;
        self.emit_deferred(
            DeclUiEvent::CanvasMouse {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                kind: "up",
                button,
                x,
                y,
                shift: ev.modifiers.shift,
                ctrl: ev.modifiers.control,
                alt: ev.modifiers.alt,
            },
            window,
            cx,
        );
    }

    pub fn handle_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let btn = if let Some(b) = ev.pressed_button {
            mouse_button_code(b)
        } else if let Some(b) = self.pressed_button {
            b
        } else if self.pen.motion {
            3
        } else {
            return;
        };
        let (x, y) = self.local_physical_coords(ev.position, window);
        self.metrics.borrow_mut().mouse_events_sent += 1;
        self.emit_deferred(
            DeclUiEvent::CanvasMouse {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                kind: "move",
                button: btn,
                x,
                y,
                shift: ev.modifiers.shift,
                ctrl: ev.modifiers.control,
                alt: ev.modifiers.alt,
            },
            window,
            cx,
        );
    }

    pub fn handle_scroll_wheel(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let scale = f64::from(window.scale_factor().max(1.0));
        let (dx, dy) = match ev.delta {
            ScrollDelta::Pixels(p) => (f64::from(p.x) * scale, f64::from(p.y) * scale),
            ScrollDelta::Lines(l) => (f64::from(l.x) * WHEEL_LINE_LOGICAL_PX * scale, f64::from(l.y) * WHEEL_LINE_LOGICAL_PX * scale),
        };
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let (x, y) = self.local_physical_coords(ev.position, window);
        self.metrics.borrow_mut().wheel_events_sent += 1;
        self.emit_deferred(
            DeclUiEvent::CanvasWheel {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                dx,
                dy,
                x,
                y,
                shift: ev.modifiers.shift,
                ctrl: ev.modifiers.control,
                alt: ev.modifiers.alt,
            },
            window,
            cx,
        );
    }

    fn emit_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() || text.chars().count() > MAX_CANVAS_TEXT_CHARS {
            return;
        }
        {
            let mut m = self.metrics.borrow_mut();
            m.ime_commits += 1;
            m.texts_sent += 1;
        }
        self.emit_deferred(
            DeclUiEvent::CanvasText {
                pane_id: self.pane_id,
                view: self.view,
                key: self.key.clone(),
                text: text.to_string(),
            },
            window,
            cx,
        );
    }
}

impl EntityInputHandler for CanvasSurface {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked_text.as_deref().unwrap_or("");
        let utf16: Vec<u16> = marked.encode_utf16().collect();
        let start = range.start.min(utf16.len());
        let end = range.end.min(utf16.len()).max(start);
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&utf16[start..end]))
    }

    fn selected_text_range(&mut self, _ignore_disabled_input: bool, _window: &mut Window, _cx: &mut Context<Self>) -> Option<UTF16Selection> {
        let len = self.marked_text.as_deref().map_or(0, |s| s.encode_utf16().count());
        let range = self.marked_selected_range.clone().unwrap_or(len..len);
        Some(UTF16Selection {
            range: range.start.min(len)..range.end.min(len),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        let marked = self.marked_text.as_deref()?;
        let len = marked.encode_utf16().count();
        (len > 0).then_some(0..len)
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_text.take().is_some() {
            self.marked_selected_range = None;
            cx.notify();
        }
    }

    fn replace_text_in_range(&mut self, _range: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        self.marked_selected_range = None;
        self.emit_text(text, window, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_text.is_empty() {
            self.marked_text = None;
            self.marked_selected_range = None;
        } else {
            let len = new_text.encode_utf16().count();
            self.marked_text = Some(new_text.to_string());
            self.marked_selected_range = new_selected_range.map(|r| r.start.min(len)..r.end.min(len)).or(Some(len..len));
            self.metrics.borrow_mut().ime_marks += 1;
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let scale = window.scale_factor().max(1.0);
        let pen_x = (self.pen.x.max(0) as f32) / scale;
        let pen_y = (self.pen.y.max(0) as f32) / scale;
        let pen_h = ((self.pen.h.max(16) as f32) / scale).max(16.0);
        let origin = point(
            element_bounds.origin.x + px(pen_x.min(f32::from(element_bounds.size.width).max(0.0))),
            element_bounds.origin.y + px(pen_y.min(f32::from(element_bounds.size.height).max(0.0))),
        );
        Some(Bounds::new(origin, size(px(2.0), px(pen_h))))
    }

    fn character_index_for_point(&mut self, _point: Point<Pixels>, _window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        Some(self.marked_text.as_deref().map_or(0, |s| s.encode_utf16().count()))
    }
}

/// 自定义共享内存像素画布 GPUI `Element`：
/// - `prepaint` 负责物理尺寸去重上报与命中盒注册；
/// - `paint` 负责 1:1 物理像素 `window.paint_image`、`EntityInputHandler` 注册及中文 IME 组字浮层绘制。
pub struct ShmCanvasElement {
    id: ElementId,
    surface: Entity<CanvasSurface>,
    fallback_bg: Hsla,
    ime_bg: Hsla,
    ime_fg: Hsla,
    ime_underline: Hsla,
    font_mono: SharedString,
    font_size: Pixels,
}

impl ShmCanvasElement {
    pub fn new(id: ElementId, surface: Entity<CanvasSurface>, palette: &ThemePalette) -> Self {
        Self {
            id,
            surface,
            fallback_bg: palette.desk,
            ime_bg: palette.card,
            ime_fg: palette.text,
            ime_underline: palette.call,
            font_mono: palette.font_mono.clone(),
            font_size: palette.font_size,
        }
    }
}

impl Element for ShmCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let scale = window.scale_factor();
        self.surface.update(cx, |surf, cx| {
            surf.note_layout(bounds, scale, window, cx);
        });
        hitbox
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(CursorStyle::IBeam, hitbox);

        let (focus_handle, image, img_w, img_h, pen, marked) = {
            let surf = self.surface.read(cx);
            (
                surf.focus_handle.clone(),
                surf.image.clone(),
                surf.width,
                surf.height,
                surf.pen,
                surf.marked_text.clone(),
            )
        };

        // 注册原生输入法处理句柄：仅在该画布持有焦点时接管系统 IME 候选框与文本落字。
        window.handle_input(&focus_handle, ElementInputHandler::new(bounds, self.surface.clone()), cx);

        // 先填充兜底底色，确保等待首帧或拖动分屏瞬间无闪烁残影。
        window.paint_quad(fill(bounds, self.fallback_bg));

        // 1:1 物理像素绘制：按 `scale_factor` 换算逻辑目标尺寸，避免缩放变形与字体发虚。
        if let Some(img) = image
            && img_w > 0
            && img_h > 0
        {
            let scale = window.scale_factor().max(1.0);
            let image_bounds = Bounds {
                origin: bounds.origin,
                size: size(px(img_w as f32 / scale), px(img_h as f32 / scale)),
            };
            let _ = window.paint_image(bounds, image_bounds, Corners::all(px(0.0)), img, 0, false);
            if canvas_trace_enabled() {
                self.surface.update(cx, |surf, _| {
                    if let Some(t0) = surf.pending_commit_at.take() {
                        let m = surf.metrics.borrow();
                        eprintln!(
                            "CANVAS_FRAME view={} key={} seq={} us={} created={} dropped={} live={} reallocs={} size={}x{}",
                            surf.view,
                            surf.key,
                            surf.seq,
                            t0.elapsed().as_micros(),
                            m.images_created,
                            m.images_dropped,
                            m.live_images(),
                            m.backing_reallocs,
                            img_w,
                            img_h,
                        );
                    }
                });
            }
        }

        // 中文 IME 组字浮层：在插件上报的终端光标位置直接绘制带下划线的预编辑拼音。
        if let Some(text) = marked
            && !text.is_empty()
        {
            let scale = window.scale_factor().max(1.0);
            let pen_x = (pen.x.max(0) as f32) / scale;
            let pen_y = (pen.y.max(0) as f32) / scale;
            let line_h = ((pen.h.max(16) as f32) / scale).max(f32::from(self.font_size) + 4.0);
            let mut text_style = window.text_style();
            text_style.font_family = self.font_mono.clone();
            text_style.font_size = self.font_size.into();
            let run = TextRun {
                len: text.len(),
                font: text_style.font(),
                color: self.ime_fg,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.5),
                    color: Some(self.ime_underline),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(SharedString::from(text), self.font_size, &[run], None);
            let pad_x = px(4.0);
            let pill_w = (shaped.width + pad_x * 2.0).min(bounds.size.width.max(px(40.0)));
            let origin_x = bounds.origin.x + px(pen_x).min((bounds.size.width - pill_w).max(px(0.0)));
            let origin_y = bounds.origin.y + px(pen_y).min((bounds.size.height - px(line_h)).max(px(0.0)));
            let pill_bounds = Bounds::new(point(origin_x, origin_y), size(pill_w, px(line_h)));
            window.paint_quad(fill(pill_bounds, self.ime_bg));
            let _ = shaped.paint(
                point(origin_x + pad_x, origin_y + px(1.0)),
                px(line_h),
                gpui_kit::TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}

/// 渲染单个 `Kind::Canvas` 声明式节点：外层交互容器挂接焦点/键盘/鼠标/滚轮，内层由 [`ShmCanvasElement`] 绘制像素帧。
pub fn render_canvas_node(
    pane_id: u64,
    canvas_key: &str,
    surface: Option<&Entity<CanvasSurface>>,
    open_size: (u32, u32),
    palette: &ThemePalette,
    canvas_meta: Option<&CanvasSummary>,
    cx: &App,
) -> AnyElement {
    let elem_id = decl_element_id(pane_id, "canvas", canvas_key);

    let Some(surface) = surface.cloned() else {
        let size_line = if let Some(m) = canvas_meta {
            format!("{}×{} px · 帧 #{}", m.width, m.height, m.seq)
        } else {
            format!("画布 {}×{} px · 初始化中", open_size.0, open_size.1)
        };
        return div()
            .id(elem_id)
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(palette.desk)
            .flex()
            .items_center()
            .justify_center()
            .text_size(palette.font_small)
            .text_color(palette.text_3)
            .child(size_line)
            .into_any_element();
    };

    let focus_handle = surface.read(cx).focus_handle().clone();
    let s_key = surface.clone();
    let s_down_l = surface.clone();
    let s_down_m = surface.clone();
    let s_down_r = surface.clone();
    let s_up_l = surface.clone();
    let s_up_m = surface.clone();
    let s_up_r = surface.clone();
    let s_up_out = surface.clone();
    let s_move = surface.clone();
    let s_wheel = surface.clone();

    let inner_id = ElementId::Name(decl_element_id(pane_id, "shm-canvas", canvas_key));
    let shm_el = ShmCanvasElement::new(inner_id, surface.clone(), palette);

    div()
        .id(elem_id)
        .test_support()
        .flex_1()
        .min_h(px(64.0))
        .min_w_0()
        .w_full()
        .h_full()
        .relative()
        .overflow_hidden()
        .key_context(CANVAS_KEY_CONTEXT)
        .track_focus(&focus_handle)
        // 在捕获阶段拦截画布按键，防止 gpui-kit 全局 Tab/Shift-Tab 焦点切换或外层快捷键抢走终端组合键。
        .capture_key_down(move |ev: &KeyDownEvent, window, cx| {
            let handled = s_key.update(cx, |surf, cx| surf.handle_key_down(ev, window, cx));
            if handled {
                cx.stop_propagation();
            }
        })
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            s_down_l.update(cx, |surf, cx| surf.handle_mouse_down(ev, window, cx));
        })
        .on_mouse_down(MouseButton::Middle, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            s_down_m.update(cx, |surf, cx| surf.handle_mouse_down(ev, window, cx));
        })
        .on_mouse_down(MouseButton::Right, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            s_down_r.update(cx, |surf, cx| surf.handle_mouse_down(ev, window, cx));
        })
        .on_mouse_up(MouseButton::Left, move |ev: &MouseUpEvent, window, cx| {
            cx.stop_propagation();
            s_up_l.update(cx, |surf, cx| surf.handle_mouse_up(ev, window, cx));
        })
        .on_mouse_up(MouseButton::Middle, move |ev: &MouseUpEvent, window, cx| {
            cx.stop_propagation();
            s_up_m.update(cx, |surf, cx| surf.handle_mouse_up(ev, window, cx));
        })
        .on_mouse_up(MouseButton::Right, move |ev: &MouseUpEvent, window, cx| {
            cx.stop_propagation();
            s_up_r.update(cx, |surf, cx| surf.handle_mouse_up(ev, window, cx));
        })
        .on_mouse_up_out(MouseButton::Left, move |ev: &MouseUpEvent, window, cx| {
            s_up_out.update(cx, |surf, cx| {
                if surf.pressed_button.is_some() {
                    surf.handle_mouse_up(ev, window, cx);
                }
            });
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
            s_move.update(cx, |surf, cx| surf.handle_mouse_move(ev, window, cx));
        })
        .on_scroll(move |ev: &ScrollEvent, window, cx| {
            cx.stop_propagation();
            s_wheel.update(cx, |surf, cx| surf.handle_scroll_wheel(ev, window, cx));
        })
        .child(shm_el)
        .into_any_element()
}
