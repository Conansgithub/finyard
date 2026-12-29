//! GPUI 固定桌面工作台主应用视图（[`FinyardApp`]）与 [`ShellSink`] 完整实现。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use finyard_core::log::log;
use finyard_core::proto::Level;
use finyard_shell::canvas;
use finyard_shell::closing::Target;
use finyard_shell::confirm::{ConfirmSpec, PickPanel};
use finyard_shell::control::ControlCommand;
use finyard_shell::layout::{Node, Rect, Saver};
use finyard_shell::notice::{NoticeChange, NoticeItem};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{CanvasFrameCommit, ShellCommand, ShellEngine, ShellSink};
use finyard_shell::theme::Theme;
use finyard_shell::workbench::{
    IDLE_STOP_PRESETS_SECS, MainView, SIDEBAR_FOOTER_HEIGHT, SIDEBAR_TOP_HEIGHT, SLOT_CHAT, SLOT_NEEDS, SLOT_SETTINGS_EXAMPLE, SLOT_SETTINGS_PLUGINS,
    SLOT_SIDEBAR, SettingsTab, TERM_HEADER_HEIGHT, TerminalDock, WORKBENCH_DIVIDER_SIZE, WORKBENCH_TOP_BAR_HEIGHT, WorkbenchSaved,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, CursorStyle, FocusHandle, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseMoveEvent, MouseUpEvent, ParentElement, PathPromptOptions, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div,
    px,
};

use crate::control;
use crate::decl::{self, DeclEventHandler, DeclHost, DeclUiEvent};
use crate::pane::{self, SlotAction, SlotRenderCtx};
use crate::theme::{self, ThemePalette};
use crate::widgets;

/// 顶部精简上下文栏高度（逻辑像素，对齐 `finyard_shell::workbench::WORKBENCH_TOP_BAR_HEIGHT`）。
pub const TOP_BAR_HEIGHT: f32 = WORKBENCH_TOP_BAR_HEIGHT;

/// 画布帧元数据摘要（记录最近一次渲染提交的物理像素尺寸、段号、帧序号与条带数）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanvasSummary {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub buf: u64,
    pub strip_count: usize,
}

/// 外部控制协议单条请求：`(命令, 响应发送端)`。
pub type ControlMessage = (ControlCommand, mpsc::Sender<Result<String, String>>);

/// 构造 [`FinyardApp`] 时的运行选项。
#[derive(Default)]
pub struct ShellOptions {
    /// 是否将布局变更防抖落盘到 `layout.json`（测试默认可关闭以避免写磁盘）。
    pub persist_layout: bool,
    /// 是否挂载 `finyard_shell::canvas::set_wake_hook` 实时唤醒通道（生产入口开启）。
    pub enable_canvas_wake: bool,
    /// 外部控制协议命令通道（`FINYARD_CONTROL=1` 时提供）。
    pub control_rx: Option<mpsc::Receiver<ControlMessage>>,
    /// 退出前执行额外清理钩子（例如刷新日志）。
    pub on_quit: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Clone)]
struct SlotCallbacks {
    on_action: pane::SlotActionHandler,
    on_decl_event: DeclEventHandler,
    on_confirm: widgets::ConfirmHandler,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragTarget {
    Sidebar,
    Terminal { lr: bool },
}

struct PickerRequest {
    view: u64,
    req: u64,
    panel: PickPanel,
    title: String,
    cancelled: Arc<AtomicBool>,
}

/// 缓冲式 `ShellSink`：在 `ShellEngine` 可变借用期间安全收集全部 UI 副作用，随后在 `flush_sink` 中一次性提交到 GPUI。
struct PendingSink {
    window_shown: bool,
    clipboard_in: Option<String>,
    clipboard_out: Option<String>,
    layout_changed: bool,
    theme_changed: Option<Theme>,
    notices_changed: Option<NoticeChange>,
    quit_confirm_changed: Option<Option<ConfirmSpec>>,
    schedule_layout_save: bool,
    close_timer: Option<Option<Duration>>,
    resize_timer: Option<Duration>,
    geom_timer: Option<Duration>,
    pump_timer: Option<Duration>,
    request_frame: bool,
    quit_app: bool,
    pickers: Vec<PickerRequest>,
    decl_updates: Vec<(u64, u64)>,
    decl_refocus: Vec<(u64, String)>,
    canvas_commits: Vec<CanvasFrameCommit>,
}

impl PendingSink {
    fn new(window_shown: bool, clipboard_in: Option<String>) -> Self {
        Self {
            window_shown,
            clipboard_in,
            clipboard_out: None,
            layout_changed: false,
            theme_changed: None,
            notices_changed: None,
            quit_confirm_changed: None,
            schedule_layout_save: false,
            close_timer: None,
            resize_timer: None,
            geom_timer: None,
            pump_timer: None,
            request_frame: false,
            quit_app: false,
            pickers: Vec::new(),
            decl_updates: Vec::new(),
            decl_refocus: Vec::new(),
            canvas_commits: Vec::new(),
        }
    }
}

impl ShellSink for PendingSink {
    fn on_layout_changed(&mut self) {
        self.layout_changed = true;
    }

    fn on_theme_changed(&mut self, theme: &Theme) {
        self.theme_changed = Some(theme.clone());
    }

    fn on_notices_changed(&mut self, change: &NoticeChange) {
        self.notices_changed = Some(change.clone());
    }

    fn on_quit_confirm_changed(&mut self, confirm: Option<&ConfirmSpec>) {
        self.quit_confirm_changed = Some(confirm.cloned());
    }

    fn schedule_layout_save(&mut self) {
        self.schedule_layout_save = true;
    }

    fn set_close_timer(&mut self, after: Option<Duration>) {
        self.close_timer = Some(after);
    }

    fn arm_resize_timer(&mut self, after: Duration) {
        self.resize_timer = Some(after);
    }

    fn arm_geom_timer(&mut self, after: Duration) {
        self.geom_timer = Some(after);
    }

    fn arm_pump_timer(&mut self, after: Duration) {
        self.pump_timer = Some(after);
    }

    fn request_frame(&mut self) {
        self.request_frame = true;
    }

    fn window_shown(&self) -> bool {
        self.window_shown
    }

    fn quit_app(&mut self) {
        self.quit_app = true;
    }

    fn open_picker(&mut self, view: u64, req: u64, panel: PickPanel, title: &str, _start: Option<&str>) -> Box<dyn FnOnce()> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        self.pickers.push(PickerRequest {
            view,
            req,
            panel,
            title: title.to_string(),
            cancelled,
        });
        Box::new(move || {
            flag.store(true, Ordering::SeqCst);
        })
    }

    fn on_decl_updated(&mut self, pane: u64, view: u64) {
        self.decl_updates.push((pane, view));
        self.layout_changed = true;
    }

    fn on_decl_refocus(&mut self, view: u64, key: &str) {
        self.decl_refocus.push((view, key.to_string()));
    }

    fn on_canvas_frame(&mut self, commit: CanvasFrameCommit) {
        self.canvas_commits.push(commit);
        self.layout_changed = true;
    }

    fn read_clipboard(&mut self) -> Option<String> {
        self.clipboard_in.clone()
    }

    fn write_clipboard(&mut self, text: &str) {
        self.clipboard_out = Some(text.to_string());
    }
}

/// finyard GPUI 固定桌面工作台主窗口根视图：直接驱动 `finyard_shell::ShellEngine<S>`。
pub struct FinyardApp<S: CoreSession + 'static> {
    pub engine: ShellEngine<S>,
    pub palette: ThemePalette,
    pub decl_host: DeclHost,
    pub notices: Vec<NoticeItem>,
    pub quit_confirm: Option<ConfirmSpec>,
    pub canvas_meta: HashMap<(u64, String), CanvasSummary>,
    pub last_refocus: Option<(u64, String)>,
    focus_handle: FocusHandle,
    window_shown: bool,
    persist_layout: bool,
    saver: Option<Saver>,
    dragging: Option<DragTarget>,
    pump_task: Option<Task<()>>,
    close_task: Option<Task<()>>,
    resize_task: Option<Task<()>>,
    geom_task: Option<Task<()>>,
    save_task: Option<Task<()>>,
    notice_tasks: HashMap<i32, Task<()>>,
    picker_tasks: Vec<Task<()>>,
    _control_task: Option<Task<()>>,
    _wake_task: Option<Task<()>>,
    _bounds_sub: Option<Subscription>,
    frame_in_flight: Option<u64>,
    on_quit: Option<Box<dyn FnOnce() + Send>>,
}

impl<S: CoreSession + 'static> FinyardApp<S> {
    /// 构造固定工作台主视图并接入 `ShellEngine<S>`、55 项主题令牌、窗口关闭拦截、尺寸监听与画布唤醒通道。
    pub fn new(
        root: PathBuf,
        theme: Theme,
        saved: WorkbenchSaved,
        session: Option<S>,
        options: ShellOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let vp = window.viewport_size();
        let win_w = f32::from(vp.width).max(320.0);
        let win_h = f32::from(vp.height).max(240.0);
        let mut init_saved = saved;
        init_saved.window = (win_w, win_h);

        let palette = ThemePalette::from_theme(&theme);
        theme::sync_gpui_kit_theme(&palette, cx);

        let saver = options.persist_layout.then(Saver::start);
        let engine = ShellEngine::new_workbench(root, theme, init_saved);
        decl::canvas::bind_canvas_keys(cx);
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let mut app = Self {
            engine,
            palette,
            decl_host: DeclHost::new(),
            notices: Vec::new(),
            quit_confirm: None,
            canvas_meta: HashMap::new(),
            last_refocus: None,
            focus_handle,
            window_shown: true,
            persist_layout: options.persist_layout,
            saver,
            dragging: None,
            pump_task: None,
            close_task: None,
            resize_task: None,
            geom_task: None,
            save_task: None,
            notice_tasks: HashMap::new(),
            picker_tasks: Vec::new(),
            _control_task: None,
            _wake_task: None,
            _bounds_sub: None,
            frame_in_flight: None,
            on_quit: options.on_quit,
        };

        // 绑定窗口尺寸变化 -> `ShellCommand::ResizeWindow`
        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            let vp = window.viewport_size();
            let w = f32::from(vp.width).max(320.0);
            let h = f32::from(vp.height).max(240.0);
            if (this.engine.window.0 - w).abs() > 0.5 || (this.engine.window.1 - h).abs() > 0.5 {
                let _ = this.run_shell_command(ShellCommand::ResizeWindow { w, h }, window, cx);
            }
        });
        app._bounds_sub = Some(bounds_sub);

        // 绑定窗口关闭拦截 -> `ClosingManager` 退出事务（含已折叠但仍在运行命令的终端保护）
        let weak_close = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak_close
                .update(cx, |this, cx| {
                    if this.engine.shutdown_done {
                        return true;
                    }
                    let _ = this.run_shell_command(ShellCommand::RequestClose(Target::Quit), window, cx);
                    this.engine.shutdown_done
                })
                .unwrap_or(true)
        });

        if options.enable_canvas_wake {
            app.install_canvas_wake_hook(window, cx);
        }

        if let Some(rx) = options.control_rx {
            app.install_control_loop(rx, window, cx);
        }

        if let Some(s) = session {
            let mut sink = app.new_sink(cx);
            app.engine.attach_session(s, &mut sink);
            app.flush_sink(sink, window, cx);
        }

        app
    }

    fn new_sink(&self, cx: &App) -> PendingSink {
        let clip = cx.read_from_clipboard().and_then(|item| item.text());
        PendingSink::new(self.window_shown, clip)
    }

    /// 执行一条 `ShellCommand` 并同步所有 GPUI 副作用。
    pub fn run_shell_command(&mut self, cmd: ShellCommand, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let mut sink = self.new_sink(cx);
        let res = self.engine.handle_command(cmd, &mut sink);
        self.flush_sink(sink, window, cx);
        res
    }

    /// 推送一条通知（直接走 `ShellEngine::push_notice` 与三槽队列）。
    pub fn push_notice(&mut self, from: &str, level: Level, text: &str, window: &mut Window, cx: &mut Context<Self>) -> i32 {
        let mut sink = self.new_sink(cx);
        let key = self.engine.push_notice(from, level, text, &mut sink);
        self.flush_sink(sink, window, cx);
        key
    }

    /// 切换主题：若已连接核心且目标主题插件已登记，则委托核心持久化并广播；否则立即在本地切换内置主题。
    pub fn switch_theme(&mut self, theme_id: &str, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let has_theme_plugin = self.engine.session.is_some() && self.engine.reg.rec(theme_id).is_some();
        if has_theme_plugin {
            self.run_shell_command(ShellCommand::SetTheme(theme_id.to_string()), window, cx)?;
            if theme_id == "finyard.dark" || theme_id == "finyard.light" {
                let target = theme::builtin_theme(theme_id == "finyard.dark");
                self.apply_theme_local(target, cx);
            }
            Ok(())
        } else if theme_id == "finyard.dark" || theme_id == "finyard.light" {
            let target = theme::builtin_theme(theme_id == "finyard.dark");
            self.apply_theme_local(target, cx);
            Ok(())
        } else {
            Err(format!("未知主题：{theme_id}"))
        }
    }

    /// 立即在本地应用一份 55 令牌主题并同步到 `gpui-kit`。
    pub fn apply_theme_local(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.engine.theme = theme.clone();
        self.palette = ThemePalette::from_theme(&theme);
        theme::sync_gpui_kit_theme(&self.palette, cx);
        cx.notify();
    }

    /// 立即运行一轮 `ShellEngine::pump`（含核心事件、心跳、画布与插件消息）。
    pub fn pump_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut sink = self.new_sink(cx);
        self.engine.pump(&mut sink);
        self.flush_sink(sink, window, cx);
    }

    /// 立即结算一轮共享内存画布帧（由 `canvas::set_wake_hook` 直接触发）。
    pub fn pump_canvas_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        canvas::clear_woken();
        let mut sink = self.new_sink(cx);
        self.engine.pump_canvas(&mut sink);
        self.flush_sink(sink, window, cx);
    }

    /// 读取画布渲染、纹理释放与输入转发的聚合统计（供单元测试与运行诊断校验零泄漏）。
    pub fn canvas_metrics(&self) -> decl::CanvasMetrics {
        self.decl_host.canvas_metrics()
    }

    /// 更新窗口可见性标记（影响到位判定）。
    pub fn set_window_shown(&mut self, shown: bool) {
        self.window_shown = shown;
    }

    /// 统一键盘快捷键处理（Esc 取消当前确认框、Enter 触发默认按钮）。
    pub fn handle_key_name(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let active_cf = self.quit_confirm.clone().or_else(|| self.engine.pane_confirm(self.engine.focused).cloned());

        let Some(cf) = active_cf else {
            return false;
        };

        let lower = key.to_ascii_lowercase();
        let chosen = if lower == "escape" || lower == "esc" {
            cf.cancel
        } else if lower == "enter" || lower == "return" {
            cf.default
        } else {
            None
        };

        let Some(btn_idx) = chosen else {
            return false;
        };
        let _ = self.run_shell_command(
            ShellCommand::ConfirmAnswer {
                key: cf.key,
                button: btn_idx as i32,
                had_focus: true,
            },
            window,
            cx,
        );
        true
    }

    /// 立即落盘工作台 `layout.json` v2、显式释放所有 GPU 画布纹理、优雅关闭全部插件进程并退出应用。
    pub fn shutdown_and_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.engine.shutdown_done {
            return;
        }
        self.engine.shutdown_done = true;

        self.decl_host.release_all_canvases(Some(window), cx);

        self.save_layout_now();
        if let Some(saver) = &self.saver
            && !saver.flush(Duration::from_secs(3))
        {
            log("3 秒内排法没存完");
        }

        if let Some(mut session) = self.engine.session.take()
            && !session.shutdown_blocking(Duration::from_secs(5))
        {
            log("5 秒内没等到核心说插件都收完了");
        }

        if let Some(cb) = self.on_quit.take() {
            cb();
        }

        window.remove_window();
        cx.quit();
    }

    fn save_layout_now(&self) {
        if let Some(saver) = &self.saver
            && let Ok(bytes) = serde_json::to_vec(&self.engine.saved_workbench().to_json())
        {
            saver.save(self.engine.root.join("layout.json"), bytes);
        }
    }

    fn install_canvas_wake_hook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        canvas::set_wake_hook(Arc::new(move || tx.try_send(()).is_ok()));
        let rx = Arc::new(Mutex::new(rx));
        let bg = cx.background_executor().clone();
        self._wake_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let rx_clone = rx.clone();
                let woke = bg
                    .spawn(async move {
                        let guard = rx_clone.lock().ok()?;
                        guard.recv().ok()
                    })
                    .await;
                if woke.is_none() {
                    break;
                }
                let alive = this
                    .update_in(cx, |app, window, cx| {
                        app.pump_canvas_now(window, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
    }

    fn install_control_loop(&mut self, rx: mpsc::Receiver<ControlMessage>, window: &mut Window, cx: &mut Context<Self>) {
        let rx = Arc::new(Mutex::new(rx));
        let bg = cx.background_executor().clone();
        self._control_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let rx_clone = rx.clone();
                let next = bg
                    .spawn(async move {
                        let guard = rx_clone.lock().ok()?;
                        guard.recv().ok()
                    })
                    .await;
                let Some((cmd, reply_tx)) = next else {
                    break;
                };
                let outcome = this.update_in(cx, |app, window, cx| control::dispatch(app, cmd, window, cx));
                match outcome {
                    Ok(res) => {
                        let _ = reply_tx.send(res);
                    }
                    Err(_) => {
                        let _ = reply_tx.send(Err("窗口已关闭".into()));
                        break;
                    }
                }
            }
        }));
    }

    fn flush_sink(&mut self, sink: PendingSink, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = sink.clipboard_out {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }

        if let Some(theme) = sink.theme_changed {
            self.palette = ThemePalette::from_theme(&theme);
            theme::sync_gpui_kit_theme(&self.palette, cx);
        }

        if let Some(change) = sink.notices_changed {
            self.apply_notice_change(change, window, cx);
        }

        if let Some(qcf) = sink.quit_confirm_changed {
            let opened = qcf.is_some();
            self.quit_confirm = qcf;
            if opened && self.decl_host.has_focused_canvas(None, window, cx) {
                window.focus(&self.focus_handle, cx);
            }
        }

        let refocus_batch = sink.decl_refocus;
        for (view, key) in &refocus_batch {
            self.last_refocus = Some((*view, key.clone()));
        }

        if !sink.decl_updates.is_empty() || !refocus_batch.is_empty() || sink.layout_changed {
            self.sync_decl_views(&refocus_batch, window, cx);
        }

        // 若当前聚焦槽位正处于确认框拦截态，立即将画布焦点让回根容器，防止画布抢吞 Esc / Enter。
        if let Some(open) = self.engine.open.get(&self.engine.focused)
            && self.engine.pane_confirm(self.engine.focused).is_some()
            && self.decl_host.has_focused_canvas(Some(open.view), window, cx)
        {
            window.focus(&self.focus_handle, cx);
        }

        let visible_views = self.visible_view_ids();

        for commit in sink.canvas_commits {
            let key = (commit.view, commit.name.clone());
            let visible = visible_views.contains(&commit.view);
            let fallback = CanvasSummary {
                width: commit.geom.0,
                height: commit.geom.1,
                seq: commit.seq,
                buf: commit.buf,
                strip_count: commit.strips.len(),
            };
            let summary = self
                .decl_host
                .apply_canvas_commit_for_visibility(commit, visible, window, cx)
                .unwrap_or(fallback);
            self.canvas_meta.insert(key, summary);
        }

        // 显存保护：释放所有隐藏终端标签/非可见视图的 GPU 纹理，切回可见时秒级重绘，保持 live_images <= 1。
        self.decl_host.sync_canvas_visibility(&visible_views, window, cx);

        if sink.schedule_layout_save && self.persist_layout {
            let bg = cx.background_executor().clone();
            self.save_task = Some(cx.spawn_in(window, async move |this, cx| {
                bg.timer(Duration::from_secs(1)).await;
                let _ = this.update(cx, |app, _| {
                    app.save_layout_now();
                });
            }));
        }

        if let Some(close_opt) = sink.close_timer {
            match close_opt {
                Some(after) => {
                    let bg = cx.background_executor().clone();
                    self.close_task = Some(cx.spawn_in(window, async move |this, cx| {
                        bg.timer(after).await;
                        let _ = this.update_in(cx, |app, window, cx| {
                            let mut s = app.new_sink(cx);
                            app.engine.on_close_due(&mut s);
                            app.flush_sink(s, window, cx);
                        });
                    }));
                }
                None => {
                    self.close_task = None;
                }
            }
        }

        if let Some(after) = sink.resize_timer {
            let bg = cx.background_executor().clone();
            self.resize_task = Some(cx.spawn_in(window, async move |this, cx| {
                bg.timer(after).await;
                let _ = this.update(cx, |app, _| {
                    app.engine.flush_resizes();
                });
            }));
        }

        if let Some(after) = sink.geom_timer {
            let bg = cx.background_executor().clone();
            self.geom_task = Some(cx.spawn_in(window, async move |this, cx| {
                bg.timer(after).await;
                let _ = this.update(cx, |app, _| {
                    app.engine.flush_canvas_geoms();
                });
            }));
        }

        if let Some(after) = sink.pump_timer {
            let bg = cx.background_executor().clone();
            self.pump_task = Some(cx.spawn_in(window, async move |this, cx| {
                if !after.is_zero() {
                    bg.timer(after).await;
                }
                let _ = this.update_in(cx, |app, window, cx| {
                    app.pump_now(window, cx);
                });
            }));
        }

        for req in sink.pickers {
            self.launch_native_picker(req, window, cx);
        }

        if sink.request_frame || sink.layout_changed {
            cx.notify();
            window.refresh();
        }

        if sink.request_frame && self.frame_in_flight.is_none() {
            let frame = self.engine.frame_started();
            self.frame_in_flight = Some(frame);
            cx.on_next_frame(window, move |this, window, cx| {
                this.frame_in_flight = None;
                let mut s = this.new_sink(cx);
                this.engine.frame_done(frame, &mut s);
                this.flush_sink(s, window, cx);
            });
        }

        if sink.quit_app {
            self.shutdown_and_quit(window, cx);
        }
    }

    fn visible_view_ids(&self) -> HashSet<u64> {
        let lay = self.engine.arrange_workbench();
        lay.visible_slots
            .iter()
            .filter_map(|(slot, _)| self.engine.open.get(slot).map(|o| o.view))
            .collect()
    }

    fn apply_notice_change(&mut self, change: NoticeChange, window: &mut Window, cx: &mut Context<Self>) {
        self.notices = change.visible;
        let active_keys: Vec<i32> = self.notices.iter().map(|n| n.key).collect();
        self.notice_tasks.retain(|k, _| active_keys.contains(k));

        for (item, delay) in change.newly_shown {
            if let Some(after) = delay {
                let key = item.key;
                let bg = cx.background_executor().clone();
                let task = cx.spawn_in(window, async move |this, cx| {
                    bg.timer(after).await;
                    let _ = this.update_in(cx, |app, window, cx| {
                        let _ = app.run_shell_command(ShellCommand::NoticeClose(key), window, cx);
                    });
                });
                self.notice_tasks.insert(key, task);
            }
        }
        cx.notify();
    }

    fn launch_native_picker(&mut self, req: PickerRequest, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: req.panel.files,
            directories: req.panel.dirs,
            multiple: false,
            prompt: (!req.title.is_empty()).then(|| SharedString::from(req.title)),
        });
        let view = req.view;
        let req_id = req.req;
        let cancelled = req.cancelled;
        let task = cx.spawn_in(window, async move |this, cx| {
            let picked = match rx.await {
                Ok(Ok(Some(mut paths))) => paths.drain(..).next().map(|p| p.to_string_lossy().into_owned()),
                _ => None,
            };
            if cancelled.load(Ordering::SeqCst) {
                return;
            }
            let _ = this.update_in(cx, |app, window, cx| {
                let _ = app.run_shell_command(
                    ShellCommand::PickDone {
                        view,
                        req: req_id,
                        path: picked,
                    },
                    window,
                    cx,
                );
            });
        });
        self.picker_tasks.push(task);
    }

    fn handle_slot_action(&mut self, action: SlotAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            SlotAction::Focus(slot) => {
                let _ = self.run_shell_command(ShellCommand::Focus(slot), window, cx);
            }
            SlotAction::EnableFromSlot { slot, plugin_id } => {
                let _ = self.run_shell_command(ShellCommand::EnableFromPane { pane: slot, plugin_id }, window, cx);
            }
            SlotAction::PluginAction { action, plugin_id } => {
                let _ = self.run_shell_command(ShellCommand::PluginAction { action, plugin_id }, window, cx);
            }
        }
    }

    fn make_decl_event_handler(&self, cx: &Context<Self>) -> DeclEventHandler {
        let weak = cx.weak_entity();
        Rc::new(move |ev, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.handle_decl_event(ev, window, cx);
            });
        })
    }

    /// 同步所有活跃声明式视图的控件槽位（单/多行输入框、共享内存画布、虚拟化消息流、滚动句柄与重聚焦）。
    pub fn sync_decl_views(&mut self, pending_refocus: &[(u64, String)], window: &mut Window, cx: &mut Context<Self>) {
        let on_event = self.make_decl_event_handler(cx);
        let focused_pane = self.engine.focused;
        let mut views: Vec<(u64, u64, &mut finyard_shell::decl_state::DeclViewState)> = self
            .engine
            .open
            .iter_mut()
            .map(|(pane_id, open)| (*pane_id, open.view, &mut open.decl))
            .collect();
        decl::sync_all_views(&mut self.decl_host, &mut views, focused_pane, pending_refocus, &on_event, window, cx);
    }

    /// 处理来自声明式组件的全部交互事件，回传 `ShellEngine` 并保持离树草稿双向一致。
    pub fn handle_decl_event(&mut self, event: DeclUiEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            DeclUiEvent::Action {
                pane_id,
                view,
                action,
                extra_text,
                sync_input,
            } => {
                let mut emitted: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
                if let Some(open) = self.engine.open.get_mut(&pane_id)
                    && open.view == view
                {
                    if let Some((key, text)) = sync_input {
                        open.decl.set_draft_text(&key, text);
                    }
                    open.decl.resolve_action(action, extra_text.as_deref(), |name, args| {
                        emitted.push((name, args));
                        true
                    });
                }
                if extra_text.is_some()
                    && let Some(cache) = self.decl_host.view(view)
                {
                    cache.cancel_inline_edit();
                }
                self.sync_decl_views(&[], window, cx);
                for (name, args) in emitted {
                    let _ = self.run_shell_command(ShellCommand::DeclEvent { view, name, args }, window, cx);
                }
                cx.notify();
            }
            DeclUiEvent::InputChanged {
                pane_id,
                view,
                key,
                text,
                action,
            } => {
                let mut emitted: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
                if let Some(open) = self.engine.open.get_mut(&pane_id)
                    && open.view == view
                {
                    open.decl.set_draft_text(&key, text);
                    if let Some(act) = action {
                        open.decl.resolve_action(act, None, |name, args| {
                            emitted.push((name, args));
                            true
                        });
                    }
                }
                for (name, args) in emitted {
                    let _ = self.run_shell_command(ShellCommand::DeclEvent { view, name, args }, window, cx);
                }
            }
            DeclUiEvent::InputFocused { pane_id, view, key } => {
                if let Some(open) = self.engine.open.get_mut(&pane_id)
                    && open.view == view
                {
                    open.decl.note_focus(&key, true);
                }
                if self.engine.focused != pane_id {
                    let _ = self.run_shell_command(ShellCommand::Focus(pane_id), window, cx);
                }
            }
            DeclUiEvent::BeginInlineEdit {
                pane_id: _,
                view,
                key,
                initial,
                action,
            } => {
                let on_event = self.make_decl_event_handler(cx);
                if let Some(cache) = self.decl_host.view(view) {
                    cache.begin_inline_edit(key, initial, action, on_event, window, cx);
                }
                cx.notify();
            }
            DeclUiEvent::CancelInlineEdit { view } => {
                if let Some(cache) = self.decl_host.view(view)
                    && cache.cancel_inline_edit()
                {
                    cx.notify();
                }
            }
            DeclUiEvent::ToggleLocalFold { view, key, default_open } => {
                if let Some(cache) = self.decl_host.view(view) {
                    cache.toggle_local_fold(&key, default_open);
                    cx.notify();
                }
            }
            DeclUiEvent::CanvasPlace {
                pane_id: _,
                view,
                key,
                place,
                scale,
            } => {
                let _ = self.run_shell_command(ShellCommand::CanvasPlace { view, name: key, place, scale }, window, cx);
            }
            DeclUiEvent::CanvasFocus { pane_id, view, key, focused } => {
                let changed = self
                    .engine
                    .open
                    .get_mut(&pane_id)
                    .filter(|o| o.view == view)
                    .and_then(|o| o.decl.note_focus(&key, focused));
                if focused && self.engine.focused != pane_id {
                    let _ = self.run_shell_command(ShellCommand::Focus(pane_id), window, cx);
                }
                if let Some(on) = changed {
                    let _ = self.run_shell_command(
                        ShellCommand::DeclEvent {
                            view,
                            name: "focus".into(),
                            args: vec![serde_json::Value::Bool(on), serde_json::Value::String(key)],
                        },
                        window,
                        cx,
                    );
                }
            }
            DeclUiEvent::CanvasKey {
                pane_id: _,
                view,
                key,
                key_name,
                ctrl,
                alt,
                shift,
                meta,
            } => {
                let _ = self.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "key".into(),
                        args: vec![
                            serde_json::Value::String(key_name),
                            serde_json::Value::Bool(ctrl),
                            serde_json::Value::Bool(alt),
                            serde_json::Value::Bool(shift),
                            serde_json::Value::Bool(meta),
                            serde_json::Value::String(key),
                        ],
                    },
                    window,
                    cx,
                );
            }
            DeclUiEvent::CanvasText { pane_id: _, view, key, text } => {
                let _ = self.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "text".into(),
                        args: vec![serde_json::Value::String(text), serde_json::Value::String(key)],
                    },
                    window,
                    cx,
                );
            }
            DeclUiEvent::CanvasCopy { pane_id: _, view, key } => {
                let _ = self.run_shell_command(ShellCommand::CanvasCopy { view, key: Some(key) }, window, cx);
            }
            DeclUiEvent::CanvasPaste { pane_id: _, view, key } => {
                let _ = self.run_shell_command(ShellCommand::CanvasPaste { view, key: Some(key) }, window, cx);
            }
            DeclUiEvent::CanvasMouse {
                pane_id,
                view,
                key,
                kind,
                button,
                x,
                y,
                shift,
                ctrl,
                alt,
            } => {
                if kind == "down" && self.engine.focused != pane_id {
                    let _ = self.run_shell_command(ShellCommand::Focus(pane_id), window, cx);
                }
                let _ = self.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "mouse".into(),
                        args: vec![
                            serde_json::Value::String(kind.to_string()),
                            serde_json::json!(button),
                            serde_json::json!(x),
                            serde_json::json!(y),
                            serde_json::Value::Bool(shift),
                            serde_json::Value::Bool(ctrl),
                            serde_json::Value::Bool(alt),
                            serde_json::Value::String(key),
                        ],
                    },
                    window,
                    cx,
                );
            }
            DeclUiEvent::CanvasWheel {
                pane_id: _,
                view,
                key,
                dx,
                dy,
                x,
                y,
                shift,
                ctrl,
                alt,
            } => {
                let _ = self.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "wheel".into(),
                        args: vec![
                            serde_json::json!(dx),
                            serde_json::json!(dy),
                            serde_json::json!(x),
                            serde_json::json!(y),
                            serde_json::Value::Bool(shift),
                            serde_json::Value::Bool(ctrl),
                            serde_json::Value::Bool(alt),
                            serde_json::Value::String(key),
                        ],
                    },
                    window,
                    cx,
                );
            }
            DeclUiEvent::Redraw => {
                cx.notify();
            }
        }
    }

    fn render_slot(&self, slot_id: u64, rect: Rect, bg: Hsla, cbs: &SlotCallbacks, window: &mut Window, cx: &mut App) -> AnyElement {
        let visual = self.engine.pane_visual(slot_id, &rect);
        let plugin_id = self.engine.panes.get(&slot_id).map(String::as_str);
        let open_view = self.engine.open.get(&slot_id);
        let decl_cache = open_view.and_then(|o| self.decl_host.view(o.view));
        let confirm = self.engine.pane_confirm(slot_id);
        pane::render_slot_body(
            SlotRenderCtx {
                slot_id,
                plugin_id,
                visual: visual.as_ref(),
                open_view,
                decl_cache,
                confirm,
                canvas_meta: &self.canvas_meta,
                palette: &self.palette,
                bg,
                on_action: cbs.on_action.clone(),
                on_decl_event: cbs.on_decl_event.clone(),
                on_confirm: cbs.on_confirm.clone(),
            },
            window,
            cx,
        )
    }

    fn render_sidebar(&self, sb_rect: Rect, sb_slot_rect: Rect, cbs: &SlotCallbacks, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.palette;
        let wb = &self.engine.workbench;
        let needs_count = wb.sidebar.pending_needs_count;
        let in_needs = wb.main_view == MainView::NeedsQueue;
        let in_chat = wb.main_view == MainView::WorkspaceChat;
        let in_agents = wb.main_view == MainView::AgentManager;
        let in_settings = matches!(wb.main_view, MainView::Settings(_));

        let needs_btn = div()
            .id("wb-nav-needs")
            .test_support()
            .w_full()
            .h(px(32.0))
            .px(px(10.0))
            .rounded(p.radius_ctl)
            .bg(if in_needs { p.card } else { p.well })
            .border(p.line_width)
            .border_color(if in_needs { p.call } else { p.border })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::NeedsQueue), window, cx);
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(if needs_count > 0 { p.alert } else { p.text_3 }))
                    .child(
                        div()
                            .text_size(p.font_size)
                            .font_weight(if in_needs { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                            .text_color(p.text)
                            .child("待你拍板"),
                    ),
            )
            .when(needs_count > 0, |d| {
                d.child(
                    div()
                        .id("wb-needs-badge")
                        .test_support()
                        .px(px(7.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(p.alert)
                        .text_size(p.font_small)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.on_alert)
                        .child(needs_count.to_string()),
                )
            });

        let top_area = div()
            .h(px(SIDEBAR_TOP_HEIGHT))
            .w_full()
            .px(px(10.0))
            .border_b(p.line_width)
            .border_color(p.border)
            .flex()
            .items_center()
            .flex_shrink_0()
            .child(needs_btn);

        let nav_chat_bar = (!in_chat).then(|| {
            div()
                .id("wb-nav-chat")
                .test_support()
                .mx(px(8.0))
                .mt(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(p.radius_ctl)
                .bg(p.well)
                .border(p.line_width)
                .border_color(p.border)
                .text_size(p.font_small)
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.call)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::WorkspaceChat), window, cx);
                    }),
                )
                .child("← 返回工作区对话")
        });

        let slot_body = self.render_slot(SLOT_SIDEBAR, sb_slot_rect, p.sheet, cbs, window, cx);

        let middle_area = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when_some(nav_chat_bar, |d, bar| d.child(bar))
            .child(div().flex_1().min_h_0().w_full().flex().flex_col().overflow_hidden().child(slot_body));

        let agents_btn = div()
            .id("wb-nav-agents")
            .test_support()
            .flex_1()
            .h(px(32.0))
            .px(px(8.0))
            .rounded(p.radius_ctl)
            .bg(if in_agents { p.card } else { p.sheet })
            .border(p.line_width)
            .border_color(if in_agents { p.call } else { p.border })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::AgentManager), window, cx);
                }),
            )
            .child(
                div()
                    .text_size(p.font_small)
                    .font_weight(if in_agents { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if in_agents { p.call } else { p.text })
                    .child("代理管理"),
            );

        let settings_btn = div()
            .id("wb-nav-settings")
            .test_support()
            .flex_1()
            .h(px(32.0))
            .px(px(8.0))
            .rounded(p.radius_ctl)
            .bg(if in_settings { p.card } else { p.sheet })
            .border(p.line_width)
            .border_color(if in_settings { p.call } else { p.border })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::Settings(SettingsTab::General)), window, cx);
                }),
            )
            .child(
                div()
                    .text_size(p.font_small)
                    .font_weight(if in_settings { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if in_settings { p.call } else { p.text })
                    .child("设置"),
            );

        let footer_area = div()
            .h(px(SIDEBAR_FOOTER_HEIGHT))
            .w_full()
            .px(px(10.0))
            .border_t(p.line_width)
            .border_color(p.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .flex_shrink_0()
            .child(agents_btn)
            .child(settings_btn);

        div()
            .id("wb-sidebar")
            .test_support()
            .w(px(sb_rect.w))
            .h_full()
            .flex_shrink_0()
            .bg(p.sheet)
            .border_r(p.line_width)
            .border_color(p.border)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_area)
            .child(middle_area)
            .child(footer_area)
            .into_any_element()
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = &self.palette;
        let wb = &self.engine.workbench;
        let is_dark = p.dark;
        let next_theme_id = if is_dark { "finyard.light" } else { "finyard.dark" };
        let theme_btn_label = if is_dark { "切浅色" } else { "切深色" };
        let sidebar_btn_label = if wb.sidebar.collapsed { "展开侧栏" } else { "收起侧栏" };

        let ctx_label = match wb.main_view {
            MainView::WorkspaceChat => wb.context.display_title().unwrap_or_else(|| "工作区对话".to_string()),
            other => other.title().to_string(),
        };
        let is_mono_ctx = wb.main_view == MainView::WorkspaceChat && wb.context.display_title().is_some();

        let default_agent = wb.default_backend.clone();
        let has_default = default_agent.is_some();
        let agent_label = match default_agent {
            Some(name) => format!("代理: {name}"),
            None => "未设默认代理".to_string(),
        };

        let term_mode = wb.terminal_dock.mode_key();
        let last_bottom = wb.last_bottom_ratio;
        let last_right = wb.last_right_ratio;

        let seg_btn = |id: &'static str, label: &'static str, active: bool, dock: TerminalDock, cx: &mut Context<Self>| {
            div()
                .id(id)
                .test_support()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(p.radius_ctl)
                .bg(if active { p.ink } else { p.sheet })
                .text_size(p.font_small)
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .text_color(if active { p.on_ink } else { p.text_2 })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        let _ = this.run_shell_command(ShellCommand::SetTerminalDock(dock), window, cx);
                    }),
                )
                .child(label)
        };

        let sidebar_toggle_handler = cx.listener(|this, _, window, cx| {
            window.focus(&this.focus_handle, cx);
            let _ = this.run_shell_command(ShellCommand::ToggleSidebar, window, cx);
        });
        let theme_handler = cx.listener(move |this, _, window, cx| {
            window.focus(&this.focus_handle, cx);
            let _ = this.switch_theme(next_theme_id, window, cx);
        });

        div()
            .id("top-bar")
            .test_support()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            )
            .h(px(WORKBENCH_TOP_BAR_HEIGHT))
            .w_full()
            .px(px(12.0))
            .bg(p.desk)
            .border_b(p.line_width)
            .border_color(p.edge)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        Button::new("wb-sidebar-toggle")
                            .label(sidebar_btn_label)
                            .xsmall()
                            .outline()
                            .on_click(sidebar_toggle_handler),
                    )
                    .child(
                        div()
                            .id("wb-context-title")
                            .test_support()
                            .text_size(p.font_size)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .when(is_mono_ctx, |d| d.font_family(p.font_mono.clone()))
                            .truncate()
                            .child(ctx_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("wb-default-agent")
                            .test_support()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(p.radius_ctl)
                            .bg(p.sheet)
                            .border(p.line_width)
                            .border_color(if has_default { p.border } else { p.border_strong })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.focus_handle, cx);
                                    let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::AgentManager), window, cx);
                                }),
                            )
                            .child(
                                div()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(if has_default { p.call } else { p.border_strong }),
                            )
                            .child(
                                div()
                                    .text_size(p.font_small)
                                    .text_color(if has_default { p.text } else { p.text_2 })
                                    .when(has_default, |d| d.font_family(p.font_mono.clone()))
                                    .child(agent_label),
                            ),
                    )
                    .child(
                        div()
                            .id("wb-term-switch")
                            .test_support()
                            .p(px(2.0))
                            .rounded(p.radius_ctl)
                            .bg(p.sheet)
                            .border(p.line_width)
                            .border_color(p.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.0))
                            .child(seg_btn("wb-term-collapsed", "收起", term_mode == "collapsed", TerminalDock::Collapsed, cx))
                            .child(seg_btn(
                                "wb-term-bottom",
                                "底终端",
                                term_mode == "bottom",
                                TerminalDock::BottomDrawer { ratio: last_bottom },
                                cx,
                            ))
                            .child(seg_btn(
                                "wb-term-right",
                                "右终端",
                                term_mode == "right",
                                TerminalDock::RightSplit { ratio: last_right },
                                cx,
                            )),
                    )
                    .child(Button::new("theme-toggle").label(theme_btn_label).xsmall().outline().on_click(theme_handler)),
            )
    }

    fn render_agent_manager_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.palette;
        let summary = &self.engine.agents_summary;
        let default_name = self.engine.workbench.default_backend.as_deref();
        let acp_state = self.engine.reg.state("finyard.acp");
        let acp_badge = match acp_state {
            "running" => ("运行中", p.call),
            "starting" => ("启动中", p.border_strong),
            "error" => ("异常", p.alert),
            "" => ("未接入核心", p.text_3),
            other => (other, p.text_2),
        };
        let custom_desc = if summary.custom_agents.is_empty() {
            "暂无自定义条目（可通过 agents.json 或 W4 面板添加）".to_string()
        } else {
            summary.custom_agents.join("、")
        };
        let freehand_desc = if summary.freehand_disabled {
            "已在 agents.json 中停用"
        } else {
            "已就绪（末尾普通可选兜底，绝不抢占默认位）"
        };

        div()
            .id("wb-agent-manager-page")
            .test_support()
            .size_full()
            .p(px(24.0))
            .bg(p.sheet_focus)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(p.font_title)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("代理管理"),
                            )
                            .child(
                                div()
                                    .text_size(p.font_size)
                                    .text_color(p.text_2)
                                    .child("所有外部编程代理统一通过 ACP 协议三源平等接入，零内置外部一等公民。"),
                            ),
                    )
                    .child(
                        Button::new("wb-agents-goto-plugins")
                            .label("前往设置查看插件状态")
                            .small()
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::Settings(SettingsTab::Plugins)), window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .p(px(16.0))
                    .rounded(p.radius_card)
                    .bg(p.card)
                    .border(p.line_width)
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(p.font_strong)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("当前代理底座状态（W1 契约摘要）"),
                            )
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(p.radius_ctl)
                                    .bg(p.well)
                                    .text_size(p.font_small)
                                    .text_color(acp_badge.1)
                                    .child(format!("finyard.acp · {}", acp_badge.0)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .py(px(6.0))
                            .border_t(p.line_width)
                            .border_color(p.border)
                            .child(div().text_size(p.font_size).text_color(p.text_2).child("当前默认代理"))
                            .child(
                                div()
                                    .text_size(p.font_size)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if default_name.is_some() { p.call } else { p.text_2 })
                                    .child(default_name.unwrap_or("未设默认代理（严格显式选择，不猜首项）").to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .py(px(6.0))
                            .border_t(p.line_width)
                            .border_color(p.border)
                            .child(div().text_size(p.font_size).text_color(p.text_2).child("本地 agents.json 自定义代理"))
                            .child(div().text_size(p.font_small).font_family(p.font_mono.clone()).text_color(p.text).child(custom_desc)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .py(px(6.0))
                            .border_t(p.line_width)
                            .border_color(p.border)
                            .child(div().text_size(p.font_size).text_color(p.text_2).child("内置兜底 freehand"))
                            .child(div().text_size(p.font_small).text_color(p.text_2).child(freehand_desc)),
                    ),
            )
            .child(
                div()
                    .p(px(16.0))
                    .rounded(p.radius_card)
                    .bg(p.well)
                    .border(p.line_width)
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(p.font_size)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("代理管理完整面板将在 W4 接入"),
                    )
                    .child(
                        div()
                            .text_size(p.font_size)
                            .line_height(p.line_size)
                            .text_color(p.text_2)
                            .child("底层 agent v1.2 协议（catalog / refresh_catalog / install_backend / configure_backend）已就绪；W4 将在此面板接入本机 PATH 一键重扫、官方 ACP 注册表校验安装与自定义代理热重载编辑。"),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.palette;
        let current_theme_id = self.engine.theme.id.as_str();
        let current_idle = self.engine.workbench.idle_stop_secs;

        // 收集内置浅/深主题及已启用的用户主题插件
        let mut themes: Vec<(String, String, String)> = vec![
            ("finyard.light".into(), "内置浅色".into(), "暖纸浅色 55 项令牌".into()),
            ("finyard.dark".into(), "内置深色".into(), "深炭高对比 55 项令牌".into()),
        ];
        for rec in self.engine.reg.recs.values() {
            if rec["kind"].as_str() == Some("theme") && rec["state"].as_str() == Some("enabled") {
                let id = rec["id"].as_str().unwrap_or("");
                if !id.is_empty() && id != "finyard.light" && id != "finyard.dark" {
                    let name = rec["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                    themes.push((id.to_string(), name.to_string(), "已启用用户主题".into()));
                }
            }
        }

        let mut theme_row = div().flex().flex_row().flex_wrap().gap(px(10.0));
        for (tid, title, desc) in themes {
            let active = tid == current_theme_id;
            let tid_click = tid.clone();
            theme_row = theme_row.child(
                div()
                    .id(SharedString::from(format!("settings-theme-{tid}")))
                    .test_support()
                    .w(px(210.0))
                    .p(px(12.0))
                    .rounded(p.radius_card)
                    .bg(if active { p.card } else { p.sheet })
                    .border(if active { p.edge_width } else { p.line_width })
                    .border_color(if active { p.call } else { p.border })
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            let _ = this.switch_theme(&tid_click, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(p.font_size).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(title))
                            .when(active, |d| d.child(div().text_size(p.font_small).text_color(p.call).child("当前"))),
                    )
                    .child(div().text_size(p.font_small).text_color(p.text_2).child(desc))
                    .child(div().text_size(p.font_small).font_family(p.font_mono.clone()).text_color(p.text_3).child(tid)),
            );
        }

        let mut idle_row = div().flex().flex_row().flex_wrap().gap(px(8.0));
        for secs in IDLE_STOP_PRESETS_SECS {
            let mins = secs / 60;
            let active = secs == current_idle;
            let label = if secs == 900 {
                format!("{mins} 分钟（默认）")
            } else {
                format!("{mins} 分钟")
            };
            idle_row = idle_row.child(
                div()
                    .id(SharedString::from(format!("settings-idle-{mins}m")))
                    .test_support()
                    .px(px(14.0))
                    .py(px(8.0))
                    .rounded(p.radius_ctl)
                    .bg(if active { p.ink } else { p.sheet })
                    .border(p.line_width)
                    .border_color(if active { p.ink } else { p.border })
                    .text_size(p.font_size)
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if active { p.on_ink } else { p.text })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            let _ = this.run_shell_command(ShellCommand::SetIdleStopSecs(secs), window, cx);
                        }),
                    )
                    .child(label),
            );
        }

        div()
            .id("wb-settings-general")
            .test_support()
            .size_full()
            .p(px(24.0))
            .bg(p.sheet_focus)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(
                div()
                    .p(px(16.0))
                    .rounded(p.radius_card)
                    .bg(p.card)
                    .border(p.line_width)
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(p.font_strong)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("外观主题"),
                            )
                            .child(
                                div()
                                    .text_size(p.font_small)
                                    .text_color(p.text_2)
                                    .child("即时切换内置浅/深双主题或已启用的用户主题，全部 55 项令牌同步刷新。"),
                            ),
                    )
                    .child(theme_row),
            )
            .child(
                div()
                    .p(px(16.0))
                    .rounded(p.radius_card)
                    .bg(p.card)
                    .border(p.line_width)
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(p.font_strong)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("全局会话空闲回收策略"),
                            )
                            .child(
                                div()
                                    .text_size(p.font_small)
                                    .text_color(p.text_2)
                                    .child("代理会话空闲超过所选时长后自动停止后台进程释放内存；为防止进程泄漏，不设「永不停」档。"),
                            ),
                    )
                    .child(idle_row),
            )
            .into_any_element()
    }

    fn render_settings_page(&self, tab: SettingsTab, stage_rect: Rect, cbs: &SlotCallbacks, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.palette;
        const TAB_BAR_H: f32 = 44.0;

        let tab_btn = |id: &'static str, target: SettingsTab, cx: &mut Context<Self>| {
            let active = tab == target;
            div()
                .id(id)
                .test_support()
                .px(px(12.0))
                .py(px(5.0))
                .rounded(p.radius_ctl)
                .bg(if active { p.ink } else { p.sheet })
                .border(p.line_width)
                .border_color(if active { p.ink } else { p.border })
                .text_size(p.font_small)
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { p.on_ink } else { p.text_2 })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        let _ = this.run_shell_command(ShellCommand::SwitchMainView(MainView::Settings(target)), window, cx);
                    }),
                )
                .child(target.title())
        };

        let tab_bar = div()
            .id("wb-settings-tabs")
            .h(px(TAB_BAR_H))
            .w_full()
            .px(px(16.0))
            .bg(p.sheet)
            .border_b(p.line_width)
            .border_color(p.border)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .flex_shrink_0()
            .child(tab_btn("settings-tab-general", SettingsTab::General, cx))
            .child(tab_btn("settings-tab-plugins", SettingsTab::Plugins, cx))
            .child(tab_btn("settings-tab-example", SettingsTab::Example, cx));

        let slot_rect = Rect {
            x: stage_rect.x,
            y: stage_rect.y + TAB_BAR_H,
            w: stage_rect.w,
            h: (stage_rect.h - TAB_BAR_H).max(80.0),
        };

        let body = match tab {
            SettingsTab::General => self.render_settings_general(cx),
            SettingsTab::Plugins => self.render_slot(SLOT_SETTINGS_PLUGINS, slot_rect, p.sheet_focus, cbs, window, cx),
            SettingsTab::Example => self.render_slot(SLOT_SETTINGS_EXAMPLE, slot_rect, p.sheet_focus, cbs, window, cx),
        };

        div()
            .id("wb-settings-page")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(tab_bar)
            .child(div().flex_1().min_h_0().w_full().flex().flex_col().overflow_hidden().child(body))
            .into_any_element()
    }

    fn render_terminal_dock(&self, term_rect: Rect, term_content_rect: Rect, cbs: &SlotCallbacks, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.palette;
        let wb = &self.engine.workbench;
        let is_bottom = matches!(wb.terminal_dock, TerminalDock::BottomDrawer { .. });
        let flip_dock = if is_bottom {
            TerminalDock::RightSplit { ratio: wb.last_right_ratio }
        } else {
            TerminalDock::BottomDrawer { ratio: wb.last_bottom_ratio }
        };
        let flip_label = if is_bottom { "切右分屏" } else { "切底抽屉" };
        let active_slot = wb.active_term_slot();
        let active_cwd = wb
            .active_term_tab()
            .and_then(|t| t.cwd.as_deref())
            .or(wb.context.cwd.as_deref())
            .map(short_cwd_label);
        let tabs: Vec<(u64, String, bool)> = wb
            .active_term_group()
            .map(|g| g.tabs.iter().enumerate().map(|(i, t)| (t.slot, t.title.clone(), i == g.active)).collect())
            .unwrap_or_default();

        let mut tab_strip = div().flex().flex_row().items_center().gap(px(4.0)).min_w_0();
        for (slot, title, active) in tabs {
            tab_strip = tab_strip.child(
                div()
                    .id(SharedString::from(format!("wb-term-tab-{slot}")))
                    .test_support()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(p.radius_ctl)
                    .bg(if active { p.card } else { p.sheet })
                    .border(p.line_width)
                    .border_color(if active { p.call } else { p.border })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            let _ = this.run_shell_command(ShellCommand::SwitchTerminalTab(slot), window, cx);
                        }),
                    )
                    .child(
                        div()
                            .text_size(p.font_small)
                            .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if active { p.text } else { p.text_2 })
                            .child(title),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("wb-term-tab-close-{slot}")))
                            .test_support()
                            .px(px(3.0))
                            .rounded(px(3.0))
                            .text_size(p.font_small)
                            .text_color(p.text_3)
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    let _ = this.run_shell_command(ShellCommand::CloseTerminalTab(slot), window, cx);
                                }),
                            )
                            .child("×"),
                    ),
            );
        }
        tab_strip = tab_strip.child(
            div()
                .id("wb-term-tab-new")
                .test_support()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(p.radius_ctl)
                .bg(p.sheet)
                .border(p.line_width)
                .border_color(p.border)
                .text_size(p.font_small)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        let _ = this.run_shell_command(ShellCommand::OpenTerminalTab, window, cx);
                    }),
                )
                .child("+"),
        );

        let header = div()
            .id("wb-term-header")
            .test_support()
            .h(px(TERM_HEADER_HEIGHT))
            .w_full()
            .px(px(10.0))
            .bg(p.well)
            .border_b(p.line_width)
            .border_color(p.border)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(tab_strip)
                    .when_some(active_cwd, |d, cwd| {
                        d.child(
                            div()
                                .id("wb-term-cwd")
                                .test_support()
                                .text_size(p.font_small)
                                .font_family(p.font_mono.clone())
                                .text_color(p.text_3)
                                .truncate()
                                .child(cwd),
                        )
                    }),
            )
            .child(
                div()
                    .id("wb-term-guard")
                    .test_support()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(p.radius_ctl)
                    .bg(p.card)
                    .border(p.line_width)
                    .border_color(p.border_strong)
                    .text_size(p.font_small)
                    .text_color(p.text_2)
                    .truncate()
                    .child("仅供你本人操作，输出不会自动发给代理"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .child(
                        Button::new("wb-term-flip")
                            .label(flip_label)
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let _ = this.run_shell_command(ShellCommand::SetTerminalDock(flip_dock), window, cx);
                            })),
                    )
                    .child(
                        Button::new("wb-term-close")
                            .label("收起")
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::Collapsed), window, cx);
                            })),
                    ),
            );

        let body = match active_slot {
            Some(slot) => self.render_slot(slot, term_content_rect, p.sheet, cbs, window, cx),
            None => div().size_full().bg(p.sheet).into_any_element(),
        };

        let mut dock = div()
            .id("wb-term-dock")
            .test_support()
            .bg(p.sheet)
            .flex()
            .flex_col()
            .overflow_hidden()
            .flex_shrink_0();

        dock = if is_bottom {
            dock.w_full().h(px(term_rect.h)).border_t(p.line_width).border_color(p.border)
        } else {
            dock.h_full().w(px(term_rect.w)).border_l(p.line_width).border_color(p.border)
        };

        dock.child(header)
            .child(div().flex_1().min_h_0().w_full().flex().flex_col().overflow_hidden().child(body))
            .into_any_element()
    }

    /// 供测试或探针查询当前树结构（兼容旧辅助方法）。
    pub fn tree(&self) -> &Node {
        &self.engine.tree
    }
}

fn short_cwd_label(cwd: &str) -> String {
    let p = std::path::Path::new(cwd);
    let mut comps: Vec<&str> = p.components().filter_map(|c| c.as_os_str().to_str()).collect();
    if comps.len() <= 2 {
        return cwd.to_string();
    }
    let tail = comps.split_off(comps.len() - 2);
    format!("…/{}", tail.join("/"))
}

impl<S: CoreSession + 'static> Render for FinyardApp<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let needs_sync = self.engine.open.values().any(|open| self.decl_host.view(open.view).is_none());
        if needs_sync {
            self.sync_decl_views(&[], window, cx);
        }

        let p = self.palette.clone();
        let lay = self.engine.arrange_workbench();

        let weak_action = cx.weak_entity();
        let on_slot_action: pane::SlotActionHandler = Rc::new(move |act, window, cx| {
            let _ = weak_action.update(cx, |this, cx| {
                this.handle_slot_action(act, window, cx);
            });
        });

        let on_decl_event = self.make_decl_event_handler(cx);

        let weak_confirm = cx.weak_entity();
        let on_confirm: widgets::ConfirmHandler = Rc::new(move |key, button, window, cx| {
            let _ = weak_confirm.update(cx, |this, cx| {
                let _ = this.run_shell_command(ShellCommand::ConfirmAnswer { key, button, had_focus: true }, window, cx);
            });
        });

        let weak_notice = cx.weak_entity();
        let on_notice_close: widgets::NoticeCloseHandler = Rc::new(move |key, window, cx| {
            let _ = weak_notice.update(cx, |this, cx| {
                let _ = this.run_shell_command(ShellCommand::NoticeClose(key), window, cx);
            });
        });

        let cbs = SlotCallbacks {
            on_action: on_slot_action,
            on_decl_event,
            on_confirm: on_confirm.clone(),
        };

        // 1. 主舞台内容（无铬直出）
        let main_view = self.engine.workbench.main_view;
        let stage_body = match main_view {
            MainView::WorkspaceChat => self.render_slot(SLOT_CHAT, lay.stage_rect, p.sheet_focus, &cbs, window, cx),
            MainView::NeedsQueue => self.render_slot(SLOT_NEEDS, lay.stage_rect, p.sheet_focus, &cbs, window, cx),
            MainView::AgentManager => self.render_agent_manager_page(cx),
            MainView::Settings(tab) => self.render_settings_page(tab, lay.stage_rect, &cbs, window, cx),
        };

        let stage_el = div()
            .id("wb-stage")
            .test_support()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(p.sheet_focus)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(stage_body);

        // 2. 右侧主舞台 + 可展开终端区组合
        let is_right_term = matches!(self.engine.workbench.terminal_dock, TerminalDock::RightSplit { .. });
        let mut workspace = div()
            .id("workspace-canvas")
            .test_support()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .bg(p.sheet_focus)
            .flex()
            .overflow_hidden();
        workspace = if is_right_term { workspace.flex_row() } else { workspace.flex_col() };
        workspace = workspace.child(stage_el);

        if let (Some(term_rect), Some(term_content_rect), Some(term_div)) = (lay.term_rect, lay.term_content_rect, lay.term_divider) {
            let lr = term_div.lr;
            let active_drag = matches!(self.dragging, Some(DragTarget::Terminal { .. }));
            let handle = if lr {
                div()
                    .w(px(2.0))
                    .h(px(32.0))
                    .rounded_full()
                    .bg(if active_drag { p.call } else { p.border_strong })
            } else {
                div()
                    .h(px(2.0))
                    .w(px(32.0))
                    .rounded_full()
                    .bg(if active_drag { p.call } else { p.border_strong })
            };
            let mut div_el = div()
                .id("wb-term-divider")
                .test_support()
                .bg(p.desk)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor(if lr { CursorStyle::ResizeLeftRight } else { CursorStyle::ResizeUpDown })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        window.focus(&this.focus_handle, cx);
                        this.dragging = Some(DragTarget::Terminal { lr });
                        cx.notify();
                    }),
                )
                .child(handle);
            div_el = if lr {
                div_el.w(px(WORKBENCH_DIVIDER_SIZE)).h_full()
            } else {
                div_el.h(px(WORKBENCH_DIVIDER_SIZE)).w_full()
            };

            let term_el = self.render_terminal_dock(term_rect, term_content_rect, &cbs, window, cx);
            workspace = workspace.child(div_el).child(term_el);
        }

        // 3. 右侧整体（精简顶栏 + 主舞台/终端组合区）
        let right_col = div()
            .id("wb-right")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.render_top_bar(cx))
            .child(workspace);

        // 4. 根容器（左侧固定边栏 + 边栏分隔条 + 右侧主工作区）
        let mut root = div()
            .id("finyard-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(p.desk)
            .text_color(p.text)
            .font_family(p.font_family.clone())
            .text_size(p.font_size)
            .flex()
            .flex_row()
            .relative()
            .overflow_hidden()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| match this.dragging {
                Some(DragTarget::Sidebar) => {
                    let _ = this.run_shell_command(ShellCommand::ResizeSidebar(f32::from(ev.position.x)), window, cx);
                }
                Some(DragTarget::Terminal { lr }) => {
                    let pos = if lr { f32::from(ev.position.x) } else { f32::from(ev.position.y) };
                    let _ = this.run_shell_command(ShellCommand::DragTerminalDivider(pos), window, cx);
                }
                None => {}
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, window, cx| {
                    if this.dragging.take().is_some() {
                        let _ = this.run_shell_command(ShellCommand::DragDone, window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.handle_key_name(&ev.keystroke.key, window, cx) {
                    cx.stop_propagation();
                }
            }));

        if let (Some(sb_rect), Some(sb_slot_rect)) = (lay.sidebar_rect, lay.sidebar_slot_rect) {
            let active_sb = matches!(self.dragging, Some(DragTarget::Sidebar));
            let sidebar_el = self.render_sidebar(sb_rect, sb_slot_rect, &cbs, window, cx);
            let sb_divider = div()
                .id("wb-sidebar-divider")
                .test_support()
                .w(px(WORKBENCH_DIVIDER_SIZE))
                .h_full()
                .flex_shrink_0()
                .bg(p.desk)
                .flex()
                .items_center()
                .justify_center()
                .cursor(CursorStyle::ResizeLeftRight)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        window.focus(&this.focus_handle, cx);
                        this.dragging = Some(DragTarget::Sidebar);
                        cx.notify();
                    }),
                )
                .child(div().w(px(2.0)).h(px(32.0)).rounded_full().bg(if active_sb { p.call } else { p.border_strong }));
            root = root.child(sidebar_el).child(sb_divider);
        }

        root = root.child(right_col);

        if let Some(toast_stack) = widgets::render_notices(&self.notices, &p, on_notice_close) {
            root = root.child(toast_stack);
        }

        if let Some(qcf) = &self.quit_confirm {
            root = root.child(widgets::render_confirm_modal(qcf, "quit-confirm", &p, on_confirm));
        }

        root
    }
}
