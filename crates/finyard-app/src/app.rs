//! GPUI 主应用视图（[`FinyardApp`]）与 [`ShellSink`] 完整实现。

use std::collections::HashMap;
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
use finyard_shell::layout::{Node, Saved, Saver};
use finyard_shell::notice::{NoticeChange, NoticeItem};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{CanvasFrameCommit, ShellCommand, ShellEngine, ShellSink};
use finyard_shell::theme::Theme;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::Button;
use gpui_kit::{
    App, ClipboardItem, Context, CursorStyle, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathPromptOptions, Render, SharedString, Styled, Subscription, Task, Window, div, px,
};

use crate::control;
use crate::decl::{self, DeclEventHandler, DeclHost, DeclUiEvent};
use crate::pane::{self, PaneAction, PaneRenderCtx};
use crate::theme::{self, ThemePalette};
use crate::widgets;

/// 顶部工作区栏高度（逻辑像素）。
pub const TOP_BAR_HEIGHT: f32 = 38.0;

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

/// finyard GPUI 主窗口根视图：直接驱动 `finyard_shell::ShellEngine<S>`。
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
    dragging_divider: Option<(usize, bool)>,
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
    /// 构造主视图并接入 `ShellEngine<S>`、主题令牌、窗口关闭拦截、尺寸监听与画布唤醒通道。
    pub fn new(root: PathBuf, theme: Theme, saved: Saved, session: Option<S>, options: ShellOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let vp = window.viewport_size();
        let ws_w = f32::from(vp.width).max(320.0);
        let ws_h = (f32::from(vp.height) - TOP_BAR_HEIGHT).max(200.0);
        let mut init_saved = saved;
        init_saved.window = (ws_w, ws_h);

        let palette = ThemePalette::from_theme(&theme);
        theme::sync_gpui_kit_theme(&palette, cx);

        let saver = options.persist_layout.then(Saver::start);
        let engine = ShellEngine::new(root, theme, init_saved);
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
            dragging_divider: None,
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
            let h = (f32::from(vp.height) - TOP_BAR_HEIGHT).max(200.0);
            if (this.engine.window.0 - w).abs() > 0.5 || (this.engine.window.1 - h).abs() > 0.5 {
                let _ = this.run_shell_command(ShellCommand::ResizeWindow { w, h }, window, cx);
            }
        });
        app._bounds_sub = Some(bounds_sub);

        // 绑定窗口关闭拦截 -> `ClosingManager` 退出事务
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

        // 启动期注册共享内存画布唤醒通道（供单元 4 零延迟推帧）
        if options.enable_canvas_wake {
            app.install_canvas_wake_hook(window, cx);
        }

        // 启动外部探针控制协议消费任务（`FINYARD_CONTROL=1`）
        if let Some(rx) = options.control_rx {
            app.install_control_loop(rx, window, cx);
        }

        // 接入核心会话并拉起 `PUMP_EVERY` / `PUMP_BUSY` 驱动循环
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
            // 同步更新本地即时预览，避免等待异步回传时产生闪烁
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
        // 必须先清除 `WOKEN` 标志再抽空完成队列，防止并发新帧错过下一次唤醒。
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

    /// 立即落盘布局、显式释放所有 GPU 画布纹理、优雅关闭全部插件进程并退出应用。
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
            && let Ok(bytes) = serde_json::to_vec(&self.engine.saved().to_json())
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

        // 若当前聚焦分区正处于确认框拦截态，立即将画布焦点让回根容器，防止画布抢吞 Esc / Enter。
        if let Some(open) = self.engine.open.get(&self.engine.focused)
            && self.engine.pane_confirm(self.engine.focused).is_some()
            && self.decl_host.has_focused_canvas(Some(open.view), window, cx)
        {
            window.focus(&self.focus_handle, cx);
        }

        for commit in sink.canvas_commits {
            let key = (commit.view, commit.name.clone());
            let fallback = CanvasSummary {
                width: commit.geom.0,
                height: commit.geom.1,
                seq: commit.seq,
                buf: commit.buf,
                strip_count: commit.strips.len(),
            };
            let summary = self.decl_host.apply_canvas_commit(commit, window, cx).unwrap_or(fallback);
            self.canvas_meta.insert(key, summary);
        }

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

    fn handle_pane_action(&mut self, action: PaneAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            PaneAction::Focus(pane) => {
                let _ = self.run_shell_command(ShellCommand::Focus(pane), window, cx);
            }
            PaneAction::TogglePicker(pane) => {
                if !self.engine.picking.remove(&pane) {
                    self.engine.picking.insert(pane);
                }
                cx.notify();
            }
            PaneAction::PickPlugin { pane, plugin_id } => {
                let cmd = if self.engine.panes.contains_key(&pane) {
                    ShellCommand::RequestClose(Target::Swap(pane, plugin_id))
                } else {
                    ShellCommand::PickPlugin { pane, plugin_id }
                };
                let _ = self.run_shell_command(cmd, window, cx);
            }
            PaneAction::ClearPane(pane) => {
                self.engine.picking.remove(&pane);
                self.engine.panes.remove(&pane);
                cx.notify();
                if self.persist_layout {
                    self.save_layout_now();
                }
            }
            PaneAction::Split { pane, lr } => {
                let _ = self.run_shell_command(ShellCommand::Split { pane, lr }, window, cx);
            }
            PaneAction::Close(pane) => {
                let _ = self.run_shell_command(ShellCommand::RequestClose(Target::Pane(pane)), window, cx);
            }
            PaneAction::EnableFromPane { pane, plugin_id } => {
                let _ = self.run_shell_command(ShellCommand::EnableFromPane { pane, plugin_id }, window, cx);
            }
            PaneAction::PluginAction { action, plugin_id } => {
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
                // `Take` 动作会清空草稿并递增 `loads`，立即单向同步输入框，防止残留旧文。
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

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = &self.palette;
        let pane_count = self.engine.tree.leaves().len();
        let plugin_count = self.engine.reg.recs.len();
        let focused = self.engine.focused;
        let is_dark = self.palette.dark;

        let next_theme_id = if is_dark { "finyard.light" } else { "finyard.dark" };
        let theme_btn_label = if is_dark { "切浅色" } else { "切深色" };

        let split_lr_handler = cx.listener(move |this, _, window, cx| {
            window.focus(&this.focus_handle, cx);
            let f = this.engine.focused;
            let _ = this.run_shell_command(ShellCommand::Split { pane: f, lr: true }, window, cx);
        });
        let split_tb_handler = cx.listener(move |this, _, window, cx| {
            window.focus(&this.focus_handle, cx);
            let f = this.engine.focused;
            let _ = this.run_shell_command(ShellCommand::Split { pane: f, lr: false }, window, cx);
        });
        let theme_handler = cx.listener(move |this, _, window, cx| {
            window.focus(&this.focus_handle, cx);
            let _ = this.switch_theme(next_theme_id, window, cx);
        });

        div()
            .id("top-bar")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            )
            .h(px(TOP_BAR_HEIGHT))
            .w_full()
            .px(px(12.0))
            .bg(p.desk)
            .border_b(p.line_width)
            .border_color(p.edge)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(p.font_strong)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("finyard"),
                    )
                    .child(
                        div()
                            .id("top-status")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(p.radius_ctl)
                            .bg(p.sheet)
                            .border(p.line_width)
                            .border_color(p.border)
                            .text_size(p.font_small)
                            .text_color(p.text_2)
                            .child(format!("分区 {pane_count} · 焦点 #{focused} · 插件 {plugin_count}")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(Button::new("top-split-lr").label("左右分屏").xsmall().outline().on_click(split_lr_handler))
                    .child(Button::new("top-split-tb").label("上下分屏").xsmall().outline().on_click(split_tb_handler))
                    .child(Button::new("theme-toggle").label(theme_btn_label).xsmall().outline().on_click(theme_handler)),
            )
    }

    /// 供测试或探针查询当前树结构。
    pub fn tree(&self) -> &Node {
        &self.engine.tree
    }
}

impl<S: CoreSession + 'static> Render for FinyardApp<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 兜底同步：若测试或外部路径直接修改了 `engine.open` 而未经过 `flush_sink`，确保渲染前视图槽位就绪。
        let needs_sync = self.engine.open.values().any(|open| self.decl_host.view(open.view).is_none());
        if needs_sync {
            self.sync_decl_views(&[], window, cx);
        }

        let p = self.palette.clone();
        let (panes, dividers) = self.engine.arrange();
        let choices = self.engine.reg.choices();

        let weak_action = cx.weak_entity();
        let on_pane_action: pane::PaneActionHandler = Rc::new(move |act, window, cx| {
            let _ = weak_action.update(cx, |this, cx| {
                this.handle_pane_action(act, window, cx);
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

        let mut workspace = div()
            .id("workspace-canvas")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(p.desk)
            .overflow_hidden()
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if let Some((index, lr)) = this.dragging_divider {
                    let pos = if lr {
                        f32::from(ev.position.x)
                    } else {
                        (f32::from(ev.position.y) - TOP_BAR_HEIGHT).max(0.0)
                    };
                    let _ = this.run_shell_command(ShellCommand::Drag { index, pos }, window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, window, cx| {
                    if this.dragging_divider.take().is_some() {
                        let _ = this.run_shell_command(ShellCommand::DragDone, window, cx);
                    }
                }),
            );

        for (pane_id, rect) in &panes {
            let visual = self.engine.pane_visual(*pane_id, rect);
            let plugin_id = self.engine.panes.get(pane_id).map(String::as_str);
            let open_view = self.engine.open.get(pane_id);
            let decl_cache = open_view.and_then(|o| self.decl_host.view(o.view));
            let confirm = self.engine.pane_confirm(*pane_id);
            let pane_el = pane::render_pane(
                PaneRenderCtx {
                    pane_id: *pane_id,
                    rect: *rect,
                    focused: self.engine.focused == *pane_id,
                    picking: self.engine.picking.contains(pane_id),
                    plugin_id,
                    visual: visual.as_ref(),
                    open_view,
                    decl_cache,
                    confirm,
                    choices: &choices,
                    canvas_meta: &self.canvas_meta,
                    palette: &p,
                    on_action: on_pane_action.clone(),
                    on_decl_event: on_decl_event.clone(),
                    on_confirm: on_confirm.clone(),
                },
                window,
                cx,
            );
            workspace = workspace.child(pane_el);
        }

        for (idx, d) in dividers.iter().enumerate() {
            let lr = d.lr;
            let active_drag = self.dragging_divider.is_some_and(|(i, _)| i == idx);
            let cursor = if lr { CursorStyle::ResizeLeftRight } else { CursorStyle::ResizeUpDown };
            let handle_bar = if lr {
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
            workspace = workspace.child(
                div()
                    .id(SharedString::from(format!("divider-{idx}")))
                    .absolute()
                    .left(px(d.rect.x))
                    .top(px(d.rect.y))
                    .w(px(d.rect.w.max(4.0)))
                    .h(px(d.rect.h.max(4.0)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(cursor)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            window.focus(&this.focus_handle, cx);
                            this.dragging_divider = Some((idx, lr));
                            cx.notify();
                        }),
                    )
                    .child(handle_bar),
            );
        }

        let mut root = div()
            .id("finyard-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(p.desk)
            .text_color(p.text)
            .font_family(p.font_family.clone())
            .text_size(p.font_size)
            .flex()
            .flex_col()
            .relative()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.handle_key_name(&ev.keystroke.key, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.render_top_bar(cx))
            .child(workspace);

        if let Some(toast_stack) = widgets::render_notices(&self.notices, &p, on_notice_close) {
            root = root.child(toast_stack);
        }

        if let Some(qcf) = &self.quit_confirm {
            root = root.child(widgets::render_confirm_modal(qcf, "quit-confirm", &p, on_confirm));
        }

        root
    }
}
