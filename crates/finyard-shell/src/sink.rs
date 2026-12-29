//! 壳层视图输出接口（[`ShellSink`]）、输入命令（[`ShellCommand`]）与纯声明式壳层协调器（[`ShellEngine`]）。
//!
//! GPUI 壳（单元 2–4）与未来 Web 壳可直接持有 `ShellEngine<LocalSession>`，实现 [`ShellSink`] 后
//! 即可复用全部布局、通知、主题、确认框、关闭事务、共享内存画布与声明式插件调度逻辑。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use finyard_core::home::SetAside;
use finyard_core::host::{self, Request};
use finyard_core::log::log;
use finyard_core::plugins::{Action, Event};
use finyard_core::proto::{HOST_CONTEXT_CB, HostMsg, Level, Limits, ListOp, PluginMsg};
use serde_json::{Value as J, json};

use crate::canvas::{self, BoardState, GeomAction, PixelStrip, Place};
use crate::closing::{ClosingAction, ClosingManager, Opened, Target};
use crate::confirm::{ConfirmPending, ConfirmSpec, EnableAsk, MAX_BUTTONS, PickPanel, PickPending, panel_for};
use crate::decl_state::{DeclViewState, PenState};
use crate::layout::{self, Divider, Node, Rect, Saved};
use crate::notice::{NoticeChange, NoticeQueue};
use crate::session::CoreSession;
use crate::theme::{self, Theme};
use crate::wire::{self, BUDGET, BUSY_FOR, ErrNote, OpenArrivalInfo, PUMP_BUSY, PUMP_EVERY, PaneVisual, PluginRegistry, TICK_EVERY, Warned};
use crate::workbench::{
    self, ActiveContext, AgentSummary, MainView, PLUGIN_CHAT, PLUGIN_WORKSPACES, SIDEBAR_MIN_WIDTH, SLOT_AGENTS, SLOT_CHAT, SLOT_NEEDS, SLOT_SIDEBAR,
    TERM_BOTTOM_DEFAULT_RATIO, TerminalDock, WorkbenchLayout, WorkbenchSaved, WorkbenchState,
};

/// 壳层统一输入命令：界面回调与外部控制协议共用。
#[derive(Clone, Debug, PartialEq)]
pub enum ShellCommand {
    Split { pane: u64, lr: bool },
    Close { pane: u64 },
    RequestClose(Target),
    Focus(u64),
    FocusAt { x: f32, y: f32 },
    Drag { index: usize, pos: f32 },
    DragDone,
    ResizeWindow { w: f32, h: f32 },
    PickPlugin { pane: u64, plugin_id: String },
    PluginAction { action: Action, plugin_id: String },
    EnableFromPane { pane: u64, plugin_id: String },
    SetTheme(String),
    ConfirmAnswer { key: i32, button: i32, had_focus: bool },
    PickDone { view: u64, req: u64, path: Option<String> },
    NoticeClose(i32),
    CanvasPlace { view: u64, name: String, place: Place, scale: f32 },
    CanvasCopy { view: u64, key: Option<String> },
    CanvasPaste { view: u64, key: Option<String> },
    DeclEvent { view: u64, name: String, args: Vec<J> },
    // 固定桌面工作台专属命令（W2）
    SwitchMainView(MainView),
    SetTerminalDock(TerminalDock),
    ResizeSidebar(f32),
    ToggleSidebar,
    SetSidebarCollapsed(bool),
    DragTerminalDivider(f32),
    SelectContext(ActiveContext),
    UpdateNeedsCount(u64),
    SetIdleStopSecs(u64),
    SetDefaultBackend(Option<String>),
    // W3 按工作区隔离的多标签终端命令
    OpenTerminalTab,
    SwitchTerminalTab(u64),
    CloseTerminalTab(u64),
}

/// 画布像素条带帧交付载荷（供 GPUI 将 RGBA/BGRA 像素上传到对应纹理）。
#[derive(Debug)]
pub struct CanvasFrameCommit {
    pub view: u64,
    pub name: String,
    pub buf: u64,
    pub seq: u64,
    pub is_new_segment: bool,
    pub geom: (u32, u32, u32, u32),
    pub strips: Vec<(u32, PixelStrip)>,
    pub pen: Option<PenState>,
}

/// 壳层向具体 GUI 框架（GPUI）发出的渲染与平台副作用边界。
pub trait ShellSink {
    /// 布局、分区标题栏、插件状态或确认框发生变化，需要重新同步视图。
    fn on_layout_changed(&mut self);
    /// 主题已更新（含 55 项 token）。
    fn on_theme_changed(&mut self, theme: &Theme);
    /// 通知条队列发生变更（含需新装定时器的通知与当前可见的最多 3 条）。
    fn on_notices_changed(&mut self, change: &NoticeChange);
    /// 窗口级退出确认框显示或关闭。
    fn on_quit_confirm_changed(&mut self, confirm: Option<&ConfirmSpec>);
    /// 排法变更，需要 1 秒防抖落盘。
    fn schedule_layout_save(&mut self);
    /// 关闭事务需要一次性超时定时器（`on_close_due`），传 `None` 表示取消。
    fn set_close_timer(&mut self, after: Option<Duration>);
    /// 视图尺寸合并定时器（`flush_resizes`）。
    fn arm_resize_timer(&mut self, after: Duration);
    /// 画布几何合并定时器（`flush_canvas_geoms`）。
    fn arm_geom_timer(&mut self, after: Duration);
    /// 主循环下一次 `pump` 调度延时。
    fn arm_pump_timer(&mut self, after: Duration);
    /// 请求渲染一帧（用于呈帧与到位推进）。
    fn request_frame(&mut self);
    /// 窗口当前是否可见（不可见时到位不等待呈帧）。
    fn window_shown(&self) -> bool;
    /// 请求退出应用事件循环。
    fn quit_app(&mut self);
    /// 打开系统文件/目录选择框；返回撤框回调。
    fn open_picker(&mut self, view: u64, req: u64, panel: PickPanel, title: &str, start: Option<&str>) -> Box<dyn FnOnce()>;
    /// 声明式视图树或消息流更新。
    fn on_decl_updated(&mut self, pane: u64, view: u64);
    /// 确认框关闭后把焦点还给指定声明式视图的节点（空串代表视图根）。
    fn on_decl_refocus(&mut self, view: u64, key: &str);
    /// 共享内存画布新帧结算完成，交付像素条带给渲染层上传纹理。
    fn on_canvas_frame(&mut self, commit: CanvasFrameCommit);
    /// 读系统剪贴板。
    fn read_clipboard(&mut self) -> Option<String>;
    /// 写系统剪贴板。
    fn write_clipboard(&mut self, text: &str);
}

/// 纯声明式视图在 `ShellEngine` 中的运行态。
pub struct DeclOpenView {
    pub view: u64,
    pub id: String,
    pub generation: u64,
    pub size: (u32, u32),
    pub decl: DeclViewState,
    pub boards: HashMap<String, BoardState>,
    pub bytes: HashMap<String, usize>,
    pub rows: HashMap<String, Vec<(usize, u64)>>,
    pub ready: bool,
    pub ready_after: Option<u64>,
    pub presented: bool,
    pub opened_at: u64,
    pub copy: Option<(u64, Instant)>,
}

/// 面向全声明式 GUI 壳的纯 Rust 壳层状态机。
pub struct ShellEngine<S: CoreSession> {
    pub root: PathBuf,
    pub workbench_mode: bool,
    pub workbench: WorkbenchState,
    pub agents_summary: AgentSummary,
    pub tree: Node,
    pub focused: u64,
    pub next_pane: u64,
    pub layout_id: String,
    pub window: (f32, f32),
    pub theme: Theme,
    pub panes: BTreeMap<u64, String>,
    pub picking: BTreeSet<u64>,
    pub notes: NoticeQueue,
    pub session: Option<S>,
    pub reg: PluginRegistry,
    pub ui_mins: HashMap<String, (f32, f32)>,
    pub open: HashMap<u64, DeclOpenView>,
    pub arrival: HashMap<String, u64>,
    pub recover_panes: HashMap<String, BTreeSet<u64>>,
    pub warned: HashMap<String, Warned>,
    pub confirms: HashMap<u64, ConfirmPending>,
    pub picks: HashMap<u64, PickPending>,
    pub asks: HashMap<u64, EnableAsk>,
    pub err_notes: HashMap<String, i32>,
    pub closing: ClosingManager,
    notified: HashMap<(String, u64), VecDeque<Instant>>,
    resize_pending: BTreeSet<u64>,
    next_confirm: i32,
    next_token: u64,
    frames: u64,
    last_tick: Instant,
    last_msg: Instant,
    day: (i32, i32),
    pub shutdown_done: bool,
}

impl<S: CoreSession> ShellEngine<S> {
    pub fn new(root: PathBuf, theme: Theme, saved: Saved) -> Self {
        let agents_summary = workbench::read_agents_summary(&root);
        let wb = WorkbenchState {
            default_backend: agents_summary.default_backend.clone(),
            ..Default::default()
        };
        Self {
            root,
            workbench_mode: false,
            workbench: wb,
            agents_summary,
            tree: saved.tree,
            focused: saved.focused,
            next_pane: saved.next_pane,
            layout_id: saved.id,
            window: saved.window,
            theme,
            panes: saved.panes,
            picking: BTreeSet::new(),
            notes: NoticeQueue::new(),
            session: None,
            reg: PluginRegistry::new(),
            ui_mins: HashMap::new(),
            open: HashMap::new(),
            arrival: HashMap::new(),
            recover_panes: HashMap::new(),
            warned: HashMap::new(),
            confirms: HashMap::new(),
            picks: HashMap::new(),
            asks: HashMap::new(),
            err_notes: HashMap::new(),
            closing: ClosingManager::new(),
            notified: HashMap::new(),
            resize_pending: BTreeSet::new(),
            next_confirm: 1,
            next_token: 0,
            frames: 0,
            last_tick: Instant::now(),
            last_msg: Instant::now(),
            day: finyard_core::procinfo::local_day(wire::unix_ms()),
            shutdown_done: false,
        }
    }

    /// 构造固定桌面工作台模式的 `ShellEngine`（W2 标准入口）。
    pub fn new_workbench(root: PathBuf, theme: Theme, saved: WorkbenchSaved) -> Self {
        let agents_summary = workbench::read_agents_summary(&root);
        let mut wb = WorkbenchState::from_saved(&saved);
        wb.default_backend = agents_summary.default_backend.clone();
        let panes = wb.desired_slots();
        let focused = wb.main_view.stage_slot().unwrap_or(SLOT_CHAT);
        Self {
            root,
            workbench_mode: true,
            workbench: wb,
            agents_summary,
            tree: Node::Leaf(SLOT_CHAT),
            focused,
            next_pane: workbench::SLOT_TERM_BASE,
            layout_id: saved.id,
            window: saved.window,
            theme,
            panes,
            picking: BTreeSet::new(),
            notes: NoticeQueue::new(),
            session: None,
            reg: PluginRegistry::new(),
            ui_mins: HashMap::new(),
            open: HashMap::new(),
            arrival: HashMap::new(),
            recover_panes: HashMap::new(),
            warned: HashMap::new(),
            confirms: HashMap::new(),
            picks: HashMap::new(),
            asks: HashMap::new(),
            err_notes: HashMap::new(),
            closing: ClosingManager::new(),
            notified: HashMap::new(),
            resize_pending: BTreeSet::new(),
            next_confirm: 1,
            next_token: 0,
            frames: 0,
            last_tick: Instant::now(),
            last_msg: Instant::now(),
            day: finyard_core::procinfo::local_day(wire::unix_ms()),
            shutdown_done: false,
        }
    }

    pub fn attach_session(&mut self, session: S, sink: &mut dyn ShellSink) {
        self.session = Some(session);
        sink.arm_pump_timer(PUMP_EVERY);
    }

    pub fn gap(&self) -> f32 {
        self.theme.number("divider-width")
    }

    pub fn area(&self) -> Rect {
        if self.workbench_mode {
            Rect {
                x: 0.0,
                y: 0.0,
                w: self.window.0.max(320.0),
                h: self.window.1.max(240.0),
            }
        } else {
            theme::pane_area(&self.theme, self.window)
        }
    }

    /// 固定工作台几何排版（计算左侧边栏、精简顶栏、主舞台、可展开终端区及全部可见逻辑槽位矩形）。
    pub fn arrange_workbench(&self) -> WorkbenchLayout {
        self.workbench.arrange(self.window)
    }

    pub fn arrange(&self) -> (Vec<(u64, Rect)>, Vec<Divider>) {
        if self.workbench_mode {
            let lay = self.arrange_workbench();
            (lay.visible_slots, lay.dividers)
        } else {
            self.tree.arrange(self.area(), self.gap())
        }
    }

    pub fn content_size(&self, pane: u64) -> (u32, u32) {
        if self.workbench_mode {
            let lay = self.arrange_workbench();
            if let Some((_, r)) = lay.visible_slots.iter().find(|(id, _)| *id == pane) {
                return (r.w.max(0.0).round() as u32, r.h.max(0.0).round() as u32);
            }
            // 后台常驻或已折叠保活的槽位（如 SLOT_NEEDS、隐藏工作区终端槽位）返回非零兜底尺寸，
            // 防止插件收到 0x0 尺寸而停摆。
            if WorkbenchState::is_term_slot(pane) {
                return (lay.stage_rect.w.max(320.0).round() as u32, 260);
            }
            return (lay.stage_rect.w.max(320.0).round() as u32, lay.stage_rect.h.max(240.0).round() as u32);
        }
        let (panes, _) = self.arrange();
        panes
            .iter()
            .find(|(id, _)| *id == pane)
            .map_or((0, 0), |(_, r)| theme::content_size(&self.theme, r))
    }

    /// 导出可持久化的布局快照（旧版 v1 结构，供兼容测试使用）。
    pub fn saved(&self) -> Saved {
        let leaves = self.tree.leaves();
        Saved {
            window: self.window,
            tree: self.tree.clone(),
            focused: self.focused,
            panes: self.panes.iter().filter(|(p, _)| leaves.contains(p)).map(|(p, id)| (*p, id.clone())).collect(),
            id: self.layout_id.clone(),
            next_pane: self.next_pane,
        }
    }

    /// 导出固定工作台 `layout.json` v2 持久化快照。
    pub fn saved_workbench(&self) -> WorkbenchSaved {
        self.workbench.to_saved(self.window, self.layout_id.clone())
    }

    /// 重新只读扫描 `agents.json` 摘要（不修改文件、绝不猜首项）。
    pub fn refresh_agents_summary(&mut self) {
        self.agents_summary = workbench::read_agents_summary(&self.root);
        self.workbench.default_backend = self.agents_summary.default_backend.clone();
    }

    /// 计算某个放着插件的槽位/分区的展示模型（12 态卡片规则）。
    pub fn pane_visual(&self, pane: u64, r: &Rect) -> Option<PaneVisual> {
        let pid = self.panes.get(&pane)?;
        let mut min = self.ui_mins.get(pid).copied().unwrap_or((0.0, 0.0));
        if self.workbench_mode && pane == SLOT_SIDEBAR {
            // 左侧固定边栏宽 200..=420px，避免旧插件清单的宽栏 min_width 把侧栏误判为“分区太小”
            min.0 = min.0.min(SIDEBAR_MIN_WIDTH);
            min.1 = min.1.min(160.0);
        }
        Some(wire::plugin_pane_visual(
            pid,
            self.reg.rec(pid),
            self.reg.scanned,
            self.open.contains_key(&pane),
            min,
            false,
            &[],
            r.w,
            r.h,
            wire::unix_ms(),
        ))
    }

    fn sync_workbench_slots(&mut self, sink: &mut dyn ShellSink) {
        if !self.workbench_mode {
            return;
        }
        let desired = self.workbench.desired_slots();
        self.panes.retain(|slot, _| desired.contains_key(slot));
        for (slot, pid) in desired {
            self.panes.entry(slot).or_insert(pid);
        }
        self.sync_views(sink);
        self.note_resizes(sink);
        sink.on_layout_changed();
    }

    fn sidebar_context_json(&self) -> J {
        json!({
            "mode": "sidebar",
            "active_wt": self.workbench.context.wt_id,
            "active_conv": self.workbench.context.conv,
            "cwd": self.workbench.context.cwd,
        })
    }

    fn chat_context_json(&self, action: &str, provider_conv: Option<(&str, &str)>) -> J {
        let mut obj = json!({
            "mode": "workbench",
            "action": action,
            "repo_root": self.workbench.context.repo_root,
            "wt_id": self.workbench.context.wt_id,
            "cwd": self.workbench.context.cwd,
            "branch": self.workbench.context.branch,
            "conv": self.workbench.context.conv,
            "active_agent": self.workbench.context.active_agent,
        });
        if let Some((provider, conv)) = provider_conv {
            obj["provider"] = json!(provider);
            obj["conv_id"] = json!(conv);
        }
        obj
    }

    fn initial_view_context(&self, pane: u64) -> Option<J> {
        if !self.workbench_mode {
            return None;
        }
        if pane == SLOT_SIDEBAR {
            return Some(self.sidebar_context_json());
        }
        if pane == SLOT_CHAT {
            return Some(self.chat_context_json("init", None));
        }
        if pane == SLOT_AGENTS {
            return Some(json!({ "mode": "agents" }));
        }
        if WorkbenchState::is_term_slot(pane) {
            let (group_key, cwd) = self
                .workbench
                .term_tab_info(pane)
                .map(|(k, tab)| (k.to_string(), tab.cwd.clone()))
                .unwrap_or_else(|| (self.workbench.active_term_group_key(), self.workbench.context.cwd.clone()));
            return Some(json!({
                "wt_id": group_key,
                "cwd": cwd,
            }));
        }
        None
    }

    fn send_host_context(&self, pane: u64, payload: J) {
        let Some(o) = self.open.get(&pane) else { return };
        if self.reg.gens.get(&o.id) != Some(&o.generation) {
            return;
        }
        if let Some(s) = &self.session {
            s.send(
                &o.id,
                o.generation,
                &HostMsg::Cb {
                    view: o.view,
                    name: HOST_CONTEXT_CB.into(),
                    args: vec![payload],
                },
            );
        }
    }

    fn apply_context_navigation(&mut self, action: &str, ctx: ActiveContext, provider_conv: Option<(String, String)>, sink: &mut dyn ShellSink) {
        self.workbench.select_context(ctx);
        self.workbench.switch_main_view(MainView::WorkspaceChat);
        self.sync_workbench_slots(sink);
        let pc_ref = provider_conv.as_ref().map(|(p, c)| (p.as_str(), c.as_str()));
        self.send_host_context(SLOT_CHAT, self.chat_context_json(action, pc_ref));
        self.send_host_context(SLOT_SIDEBAR, self.sidebar_context_json());
        self.focus(SLOT_CHAT, sink);
        sink.on_layout_changed();
    }

    fn handle_plugin_navigate(&mut self, id: &str, action: &str, payload: J, sink: &mut dyn ShellSink) {
        if !self.workbench_mode || (id != PLUGIN_WORKSPACES && id != PLUGIN_CHAT) {
            return;
        }
        let str_opt = |k: &str| payload.get(k).and_then(J::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        match action {
            "select_workspace" => {
                let ctx = ActiveContext {
                    repo_root: str_opt("repo_root"),
                    wt_id: str_opt("wt_id"),
                    cwd: str_opt("cwd"),
                    branch: str_opt("branch"),
                    conv: str_opt("conv"),
                    active_agent: str_opt("active_agent").or_else(|| self.workbench.context.active_agent.clone()),
                };
                self.apply_context_navigation("select_workspace", ctx, None, sink);
            }
            "open_conv" => {
                let provider = str_opt("provider");
                let conv_id = str_opt("conv");
                let conv_key = match (&provider, &conv_id) {
                    (Some(p), Some(c)) => Some(format!("{p}/{c}")),
                    _ => conv_id.clone(),
                };
                let ctx = ActiveContext {
                    repo_root: str_opt("repo_root").or_else(|| self.workbench.context.repo_root.clone()),
                    wt_id: str_opt("wt_id").or_else(|| self.workbench.context.wt_id.clone()),
                    cwd: str_opt("cwd").or_else(|| self.workbench.context.cwd.clone()),
                    branch: str_opt("branch").or_else(|| self.workbench.context.branch.clone()),
                    conv: conv_key,
                    active_agent: str_opt("active_agent"),
                };
                let pc = provider.zip(conv_id);
                self.apply_context_navigation("open_conv", ctx, pc, sink);
            }
            "new_conv" => {
                let ctx = ActiveContext {
                    repo_root: str_opt("repo_root").or_else(|| self.workbench.context.repo_root.clone()),
                    wt_id: str_opt("wt_id").or_else(|| self.workbench.context.wt_id.clone()),
                    cwd: str_opt("cwd").or_else(|| self.workbench.context.cwd.clone()),
                    branch: str_opt("branch").or_else(|| self.workbench.context.branch.clone()),
                    conv: None,
                    active_agent: str_opt("active_agent"),
                };
                self.apply_context_navigation("new_conv", ctx, None, sink);
            }
            "workspace_removed" => {
                let removed_wt = str_opt("wt_id");
                if removed_wt.is_some() && self.workbench.context.wt_id == removed_wt {
                    self.workbench.context = ActiveContext::default();
                    self.send_host_context(SLOT_CHAT, self.chat_context_json("workspace_cleared", None));
                    self.send_host_context(SLOT_SIDEBAR, self.sidebar_context_json());
                    sink.on_layout_changed();
                }
            }
            "open_agents" => {
                self.workbench.switch_main_view(MainView::AgentManager);
                self.refresh_agents_summary();
                self.sync_workbench_slots(sink);
                self.send_host_context(SLOT_AGENTS, json!({ "mode": "agents", "action": "refresh_view" }));
                self.focus(SLOT_AGENTS, sink);
                sink.schedule_layout_save();
            }
            "default_backend_changed" => {
                let def = str_opt("default_backend");
                self.agents_summary = workbench::read_agents_summary(&self.root);
                self.workbench.default_backend = def;
                sink.on_layout_changed();
            }
            "idle_policy_synced" => {
                if let Some(secs) = payload.get("idle_stop_secs").and_then(J::as_u64)
                    && workbench::IDLE_STOP_PRESETS_SECS.contains(&secs)
                    && self.workbench.idle_stop_secs != secs
                {
                    self.workbench.idle_stop_secs = secs;
                    sink.on_layout_changed();
                    sink.schedule_layout_save();
                }
            }
            "open_settings_plugins" => {
                self.workbench.switch_main_view(MainView::Settings(workbench::SettingsTab::Plugins));
                self.sync_workbench_slots(sink);
                sink.schedule_layout_save();
            }
            _ => {}
        }
    }

    /// 该分区上当前需要优先展示的确认框（关闭事务 > 插件确认框 > 分区启用确认框）。
    pub fn pane_confirm(&self, pane: u64) -> Option<&ConfirmSpec> {
        let plugin = self.open.get(&pane).and_then(|o| self.confirms.get(&o.view));
        self.closing.pane_cf(pane).or(plugin.map(|p| &p.spec)).or(self.asks.get(&pane).map(|a| &a.spec))
    }

    /// 执行一条壳层命令。
    pub fn handle_command(&mut self, cmd: ShellCommand, sink: &mut dyn ShellSink) -> Result<(), String> {
        match cmd {
            ShellCommand::Split { pane, lr } => {
                if self.workbench_mode {
                    return Err("固定工作台模式不支持自由分屏".into());
                }
                if !self.split(pane, lr, sink) {
                    return Err("切不了".into());
                }
            }
            ShellCommand::Close { pane } => {
                if self.workbench_mode {
                    return Err("固定工作台模式不支持关闭自由分屏".into());
                }
                if !self.close_pane(pane, sink) {
                    return Err("没有这块".into());
                }
            }
            ShellCommand::RequestClose(target) => self.request_close(target, sink),
            ShellCommand::Focus(pane) => self.focus(pane, sink),
            ShellCommand::FocusAt { x, y } => {
                let (panes, _) = self.arrange();
                if let Some((id, _)) = panes.iter().find(|(_, r)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h) {
                    self.focus(*id, sink);
                }
            }
            ShellCommand::Drag { index, pos } => {
                if self.workbench_mode {
                    let lay = self.arrange_workbench();
                    let sidebar_idx = lay.sidebar_divider.is_some();
                    if sidebar_idx && index == 0 {
                        self.workbench.resize_sidebar(pos);
                        self.note_resizes(sink);
                        sink.on_layout_changed();
                    } else if lay.term_divider.is_some() {
                        let term_idx = usize::from(sidebar_idx);
                        if index == term_idx && self.workbench.drag_terminal_divider(self.window, pos) {
                            self.note_resizes(sink);
                            sink.on_layout_changed();
                        }
                    }
                    return Ok(());
                }
                let (area, gap) = (self.area(), self.gap());
                let mins: BTreeMap<u64, (f32, f32)> = self.panes.iter().filter_map(|(p, id)| Some((*p, *self.ui_mins.get(id)?))).collect();
                let leaf = |p: u64| {
                    let m = mins.get(&p).copied().unwrap_or((0.0, 0.0));
                    (m.0.max(layout::MIN_W), m.1.max(layout::MIN_H))
                };
                if self.tree.drag(area, gap, index, pos, &leaf) {
                    self.note_resizes(sink);
                    sink.on_layout_changed();
                }
            }
            ShellCommand::DragDone => sink.schedule_layout_save(),
            ShellCommand::ResizeWindow { w, h } => {
                self.window = (w, h);
                self.note_resizes(sink);
                sink.on_layout_changed();
                sink.schedule_layout_save();
            }
            ShellCommand::PickPlugin { pane, plugin_id } => {
                if self.workbench_mode {
                    return Err("固定工作台模式不支持每格切换插件".into());
                }
                self.pick_plugin(pane, &plugin_id, sink)?;
            }
            ShellCommand::PluginAction { action, plugin_id } => {
                if let Some(s) = &self.session {
                    s.act(action, &plugin_id);
                }
            }
            ShellCommand::EnableFromPane { pane, plugin_id } => self.enable_from_pane(pane, &plugin_id, sink),
            ShellCommand::SetTheme(id) => {
                if let Some(s) = &self.session {
                    s.set_theme(&id);
                }
            }
            ShellCommand::ConfirmAnswer { key, button, had_focus } => self.confirm_answer(key, button, had_focus, sink),
            ShellCommand::PickDone { view, req, path } => {
                self.pick_done(view, req, path);
            }
            ShellCommand::NoticeClose(key) => {
                if let Some(change) = self.notes.close(key) {
                    sink.on_notices_changed(&change);
                }
            }
            ShellCommand::CanvasPlace { view, name, place, scale } => self.canvas_place(view, &name, place, scale, sink),
            ShellCommand::CanvasCopy { view, key } => self.canvas_copy(view, key.as_deref()),
            ShellCommand::CanvasPaste { view, key } => self.canvas_paste(view, key.as_deref(), sink),
            ShellCommand::DeclEvent { view, name, args } => self.emit_decl_event(view, name, args),
            ShellCommand::SwitchMainView(view) => {
                self.workbench.switch_main_view(view);
                if matches!(view, MainView::AgentManager) {
                    self.refresh_agents_summary();
                }
                self.sync_workbench_slots(sink);
                if matches!(view, MainView::AgentManager) {
                    self.send_host_context(SLOT_AGENTS, json!({ "mode": "agents", "action": "refresh_view" }));
                }
                if let Some(slot) = view.stage_slot() {
                    self.focus(slot, sink);
                }
                sink.schedule_layout_save();
            }
            ShellCommand::SetTerminalDock(dock) => {
                let was_open = self.workbench.terminal_dock.is_open();
                self.workbench.set_terminal_dock(dock);
                self.sync_workbench_slots(sink);
                if self.workbench.terminal_dock.is_open() {
                    if let Some(slot) = self.workbench.active_term_slot() {
                        self.focus(slot, sink);
                    }
                } else if was_open && WorkbenchState::is_term_slot(self.focused) {
                    let fallback = self.workbench.main_view.stage_slot().unwrap_or(SLOT_CHAT);
                    self.focus(fallback, sink);
                }
                sink.schedule_layout_save();
            }
            ShellCommand::OpenTerminalTab => {
                let was_open = self.workbench.terminal_dock.is_open();
                let had_tabs = self.workbench.active_term_group().is_some_and(|g| !g.tabs.is_empty());
                if !was_open {
                    let ratio = self.workbench.last_bottom_ratio.clamp(workbench::TERM_RATIO_MIN, workbench::TERM_RATIO_MAX);
                    let dock = TerminalDock::BottomDrawer {
                        ratio: if ratio.is_finite() { ratio } else { TERM_BOTTOM_DEFAULT_RATIO },
                    };
                    self.workbench.set_terminal_dock(dock);
                    if had_tabs {
                        self.workbench.open_term_tab(None);
                    }
                } else {
                    self.workbench.open_term_tab(None);
                }
                self.sync_workbench_slots(sink);
                if let Some(slot) = self.workbench.active_term_slot() {
                    self.focus(slot, sink);
                }
                sink.schedule_layout_save();
            }
            ShellCommand::SwitchTerminalTab(slot) => {
                if !self.workbench.switch_term_tab(slot) {
                    return Err(format!("找不到终端标签槽位 {slot}"));
                }
                self.sync_workbench_slots(sink);
                self.focus(slot, sink);
            }
            ShellCommand::CloseTerminalTab(slot) => {
                if self.workbench.term_tab_info(slot).is_none() {
                    return Err(format!("找不到终端标签槽位 {slot}"));
                }
                self.request_close(Target::Pane(slot), sink);
            }
            ShellCommand::ResizeSidebar(width) => {
                self.workbench.resize_sidebar(width);
                self.note_resizes(sink);
                sink.on_layout_changed();
            }
            ShellCommand::ToggleSidebar => {
                self.workbench.toggle_sidebar();
                self.note_resizes(sink);
                sink.on_layout_changed();
                sink.schedule_layout_save();
            }
            ShellCommand::SetSidebarCollapsed(collapsed) => {
                self.workbench.set_sidebar_collapsed(collapsed);
                self.note_resizes(sink);
                sink.on_layout_changed();
                sink.schedule_layout_save();
            }
            ShellCommand::DragTerminalDivider(pos) => {
                if self.workbench.drag_terminal_divider(self.window, pos) {
                    self.note_resizes(sink);
                    sink.on_layout_changed();
                }
            }
            ShellCommand::SelectContext(ctx) => {
                self.apply_context_navigation("select_workspace", ctx, None, sink);
            }
            ShellCommand::UpdateNeedsCount(n) => {
                if self.workbench.sidebar.pending_needs_count != n {
                    self.workbench.sidebar.pending_needs_count = n;
                    sink.on_layout_changed();
                }
            }
            ShellCommand::SetIdleStopSecs(secs) => {
                if workbench::IDLE_STOP_PRESETS_SECS.contains(&secs) {
                    self.workbench.idle_stop_secs = secs;
                    self.send_host_context(
                        SLOT_CHAT,
                        json!({
                            "mode": "workbench",
                            "action": "set_idle_stop",
                            "idle_stop_secs": secs,
                        }),
                    );
                    sink.on_layout_changed();
                    sink.schedule_layout_save();
                }
            }
            ShellCommand::SetDefaultBackend(backend) => {
                self.workbench.default_backend = backend;
                sink.on_layout_changed();
            }
        }
        Ok(())
    }

    pub fn push_notice(&mut self, from: &str, level: Level, text: &str, sink: &mut dyn ShellSink) -> i32 {
        let (key, change) = self.notes.push(from, level, text);
        sink.on_notices_changed(&change);
        key
    }

    pub fn split(&mut self, id: u64, lr: bool, sink: &mut dyn ShellSink) -> bool {
        if !self.tree.can_split(self.area(), self.gap(), id, lr) {
            return false;
        }
        let Some(new) = layout::alloc_pane(self.next_pane, &self.tree) else {
            self.push_notice("finyard", Level::Warn, "分区号用完了，不能再开新的分区。", sink);
            return false;
        };
        if !self.tree.split(id, new, lr) {
            return false;
        }
        self.next_pane = new + 1;
        self.note_resizes(sink);
        sink.on_layout_changed();
        sink.schedule_layout_save();
        true
    }

    pub fn close_pane(&mut self, id: u64, sink: &mut dyn ShellSink) -> bool {
        if !self.tree.leaves().contains(&id) {
            return false;
        }
        let last = self.tree == Node::Leaf(id);
        let fresh = if last {
            let Some(n) = layout::alloc_pane(self.next_pane, &self.tree) else {
                self.push_notice("finyard", Level::Warn, "分区号用完了，不能再开新的分区。", sink);
                return false;
            };
            n
        } else {
            0
        };
        self.panes.remove(&id);
        self.picking.remove(&id);
        self.sync_views(sink);
        match self.tree.remove(id) {
            Some(next) => {
                if self.focused == id {
                    self.focused = next;
                }
            }
            None => {
                self.tree = Node::Leaf(fresh);
                self.focused = fresh;
                self.next_pane = fresh + 1;
            }
        }
        self.note_resizes(sink);
        sink.on_layout_changed();
        sink.schedule_layout_save();
        true
    }

    pub fn focus(&mut self, id: u64, sink: &mut dyn ShellSink) {
        let allowed = if self.workbench_mode {
            self.panes.contains_key(&id) || self.open.contains_key(&id)
        } else {
            self.tree.leaves().contains(&id)
        };
        if id != self.focused && allowed {
            self.focused = id;
            for (p, o) in self.open.iter_mut() {
                if *p != id {
                    o.copy = None;
                }
            }
            sink.on_layout_changed();
            if !self.workbench_mode {
                sink.schedule_layout_save();
            }
        }
    }

    pub fn pick_plugin(&mut self, pane: u64, pid: &str, sink: &mut dyn ShellSink) -> Result<(), String> {
        if !self.tree.leaves().contains(&pane) {
            return Err(format!("没有分区 {pane}"));
        }
        if !theme::valid_id(pid) {
            return Err(format!("id 不合规则：{pid}"));
        }
        self.picking.remove(&pane);
        self.panes.insert(pane, pid.to_string());
        self.sync_views(sink);
        self.note_resizes(sink);
        sink.on_layout_changed();
        sink.schedule_layout_save();
        Ok(())
    }

    /// 主循环一轮：拉核心事件、250ms tick、结算画布帧、按 4ms 预算应用插件消息。
    pub fn pump(&mut self, sink: &mut dyn ShellSink) {
        if self.session.is_none() {
            return;
        }
        if self.last_tick.elapsed() >= TICK_EVERY {
            self.last_tick = Instant::now();
            if let Some(s) = &self.session {
                s.tick();
            }
            let day = finyard_core::procinfo::local_day(wire::unix_ms());
            if std::mem::replace(&mut self.day, day) != day {
                sink.on_layout_changed();
            }
        }
        self.drain_events(sink);
        self.pump_canvas(sink);

        let start = Instant::now();
        let mut n = 0usize;
        let mut more = false;
        loop {
            if start.elapsed() >= BUDGET {
                more = true;
                break;
            }
            let Some((id, generation, msg)) = self.session.as_ref().and_then(|s| s.pop_msg()) else {
                break;
            };
            if self.reg.gens.get(&id) != Some(&generation) {
                self.drain_events(sink);
            }
            self.apply_msg(&id, generation, msg, sink);
            n += 1;
        }
        if !self.arrival.is_empty() && !sink.window_shown() {
            self.check_arrival(None);
        }
        if n > 0 {
            self.last_msg = Instant::now();
        }
        let busy = self.last_msg.elapsed() < BUSY_FOR;
        sink.arm_pump_timer(if more {
            Duration::ZERO
        } else if busy {
            PUMP_BUSY
        } else {
            PUMP_EVERY
        });
    }

    fn drain_events(&mut self, sink: &mut dyn ShellSink) {
        while let Some(e) = self.session.as_mut().and_then(|s| s.try_recv_event()) {
            self.handle_event(e, sink);
        }
    }

    fn handle_event(&mut self, e: Event, sink: &mut dyn ShellSink) {
        match e {
            Event::Host(host::Event::Handshake {
                id,
                generation,
                dir,
                close_check,
                ..
            }) => {
                if close_check {
                    self.reg.close_checks.insert(id.clone(), generation);
                } else {
                    self.reg.close_checks.remove(&id);
                }
                self.reg.gens.insert(id.clone(), generation);
                self.reg.gen_dirs.insert(id.clone(), dir.clone());
                if let Ok(Some(part)) = finyard_core::manifest::ui_part(&dir) {
                    self.ui_mins.insert(id.clone(), (part.min_width, part.min_height));
                }
                if self.panes.values().any(|p| *p == id) {
                    self.arrival.insert(id.clone(), generation);
                } else if let Some(s) = &self.session {
                    s.request(Request::Arrived {
                        id: id.clone(),
                        generation,
                        at: Instant::now(),
                    });
                }
                self.sync_views(sink);
            }
            Event::Host(host::Event::GenEnd { id, generation, .. }) => {
                if self.warned.get(&id).is_some_and(|w| w.generation == generation) {
                    self.warned.remove(&id);
                }
                if self.reg.gens.get(&id) == Some(&generation) {
                    self.reg.gens.remove(&id);
                    let held: BTreeSet<u64> = self
                        .open
                        .iter()
                        .filter(|(_, o)| o.id == id && o.generation == generation)
                        .map(|(p, _)| *p)
                        .collect();
                    self.recover_panes.insert(id.clone(), held);
                }
                if self.arrival.get(&id) == Some(&generation) {
                    self.arrival.remove(&id);
                }
                self.sync_views(sink);
            }
            Event::Host(host::Event::ShutdownDone) => self.shutdown_done = true,
            Event::Host(_) => {}
            Event::Changed(v) => {
                let key = v["key"].as_str().unwrap_or("").to_string();
                let was = self.reg.recs.get(&key).and_then(|r| r["state"].as_str()).unwrap_or("").to_string();
                let now = if v["removed"] == true { "" } else { v["state"].as_str().unwrap_or("") };
                let note = wire::err_note(&was, now);
                let name = match v["name"].as_str() {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => v["dir"].as_str().unwrap_or("").to_string(),
                };
                let reason = v["reason"].as_str().unwrap_or("").to_string();
                if v["removed"] == true {
                    self.reg.recs.remove(&key);
                } else {
                    self.reg.recs.insert(key.clone(), v);
                }
                self.prune_asks();
                sink.on_layout_changed();
                self.error_notice(&key, note, &name, &reason, sink);
            }
            Event::Theme(t) => {
                self.theme = t;
                sink.on_theme_changed(&self.theme);
                sink.on_layout_changed();
            }
            Event::NeedUi { id, dir, ask } => {
                let res = match finyard_core::manifest::ui_part(&dir) {
                    Ok(Some(part)) => {
                        self.ui_mins.insert(id.clone(), (part.min_width, part.min_height));
                        match part.ui {
                            finyard_core::manifest::Ui::Decl => Ok(()),
                            finyard_core::manifest::Ui::Slint(_) => Err("当前壳层仅支持声明式界面".into()),
                        }
                    }
                    Ok(None) => Ok(()),
                    Err(e) => Err(format!("plugin.toml：{e}")),
                };
                if let Some(s) = &self.session {
                    s.ui_result(&id, ask, res);
                }
            }
            Event::Scan(_) => {
                if !self.reg.scanned {
                    self.reg.scanned = true;
                    sink.on_layout_changed();
                }
            }
            Event::SettingsBad(SetAside::Moved(p)) => {
                self.push_notice(
                    "finyard",
                    Level::Error,
                    &format!(
                        "设置文件 settings.json 读不出来，原文件改名为 {}。这次用默认设置，插件要重新启用。",
                        p.display()
                    ),
                    sink,
                );
            }
            Event::SettingsBad(SetAside::Stuck(why)) => {
                self.push_notice(
                    "finyard",
                    Level::Error,
                    &format!(
                        "设置文件 settings.json（在 {} 里）读不出来，也没能改名留底（{why}）。这次用默认设置，这次运行不改它，换主题、启用、停用都会失败。",
                        self.root.display()
                    ),
                    sink,
                );
            }
            Event::ThemeMissing(id) => {
                self.push_notice("finyard", Level::Warn, &format!("设置里的主题 {id} 找不到，现在用的是内置浅色。"), sink);
            }
            Event::Refused { what: "enable_copy", id, why } => {
                let name = self.reg.plugin_name(&id);
                self.push_notice("finyard", Level::Error, &format!("{name}：启用没成。{why}"), sink);
            }
            Event::Refused { what, id, why } => log(&format!("{what} {id} 没做成：{why}")),
            Event::Watch(w) => log(&format!("插件目录监听：{w:?}")),
            Event::NeedsCount(n) => {
                let count = n as u64;
                if self.workbench.sidebar.pending_needs_count != count {
                    self.workbench.sidebar.pending_needs_count = count;
                    sink.on_layout_changed();
                }
            }
        }
    }

    fn sync_views(&mut self, sink: &mut dyn ShellSink) {
        let mut close = Vec::new();
        for (pane, o) in &self.open {
            if self.panes.get(pane) != Some(&o.id) || self.reg.gens.get(&o.id) != Some(&o.generation) {
                close.push(*pane);
            }
        }
        let mut open_todo = Vec::new();
        for (pane, id) in &self.panes {
            let Some(g) = self.reg.gens.get(id).copied() else { continue };
            if self.open.get(pane).is_some_and(|o| o.id == *id && o.generation == g) {
                continue;
            }
            open_todo.push((*pane, id.clone(), g));
        }
        if close.is_empty() && open_todo.is_empty() {
            return;
        }
        for pane in close {
            let Some(o) = self.open.remove(&pane) else { continue };
            let alive = self.reg.gens.get(&o.id) == Some(&o.generation);
            if let Some(p) = self.confirms.remove(&o.view)
                && alive
                && p.generation == o.generation
                && let Some(s) = &self.session
            {
                s.send(
                    &p.id,
                    p.generation,
                    &HostMsg::ConfirmResult {
                        req: p.req,
                        answer: None,
                        reason: Some("view_closed".into()),
                    },
                );
            }
            if let Some(p) = self.picks.remove(&o.view) {
                if alive
                    && p.generation == o.generation
                    && let Some(s) = &self.session
                {
                    s.send(
                        &p.id,
                        p.generation,
                        &HostMsg::PickResult {
                            req: p.req,
                            path: None,
                            reason: Some("view_closed".into()),
                        },
                    );
                }
                (p.withdraw)();
            }
            if alive && let Some(s) = &self.session {
                s.send(&o.id, o.generation, &HostMsg::ViewClose { view: o.view });
            }
            canvas::close_view(o.view);
            for b in o.boards.values() {
                b.retire_all(self.frames);
            }
        }
        for (pane, id, generation) in open_todo {
            let size = self.content_size(pane);
            let view = wire::next_view();
            let context = self.initial_view_context(pane);
            let _ = canvas::open_view(&id, generation, view, &[]);
            if let Some(s) = &self.session {
                s.send(
                    &id,
                    generation,
                    &HostMsg::ViewOpen {
                        view,
                        w: size.0,
                        h: size.1,
                        pane: Some(format!("{}-{pane}", self.layout_id)),
                        context,
                    },
                );
            }
            self.open.insert(
                pane,
                DeclOpenView {
                    view,
                    id,
                    generation,
                    size,
                    decl: DeclViewState::new(),
                    boards: HashMap::new(),
                    bytes: HashMap::new(),
                    rows: HashMap::new(),
                    ready: false,
                    ready_after: None,
                    presented: false,
                    opened_at: self.frames,
                    copy: None,
                },
            );
        }
        sink.on_layout_changed();
        sink.request_frame();
    }

    fn apply_msg(&mut self, id: &str, generation: u64, m: PluginMsg, sink: &mut dyn ShellSink) {
        if self.reg.gens.get(id) != Some(&generation) {
            return;
        }
        let view = match &m {
            PluginMsg::Ui { view, .. }
            | PluginMsg::List { view, .. }
            | PluginMsg::ViewReady { view }
            | PluginMsg::Confirm { view, .. }
            | PluginMsg::Pick { view, .. }
            | PluginMsg::CanvasSize { view, .. }
            | PluginMsg::Clip { view, .. }
            | PluginMsg::CloseGuard { view, .. } => *view,
            PluginMsg::Notify { level, text } => {
                let (level, text) = (*level, text.clone());
                self.plugin_notice(id, generation, level, &text, sink);
                return;
            }
            PluginMsg::Navigate { action, payload } => {
                let (action, payload) = (action.clone(), payload.clone());
                self.handle_plugin_navigate(id, &action, payload, sink);
                return;
            }
            _ => return,
        };
        let Some(pane) = self.open.iter().find(|(_, o)| o.view == view).map(|(p, _)| *p) else {
            self.reply_no_view(id, generation, view, &m);
            return;
        };
        if self.open[&pane].id != id || self.open[&pane].generation != generation {
            self.reply_no_view(id, generation, view, &m);
            return;
        }
        match m {
            PluginMsg::ViewReady { .. } => {
                self.open.get_mut(&pane).expect("刚找到").ready = true;
                self.check_ready(pane, sink);
            }
            PluginMsg::Ui { root, .. } => {
                let (bytes, max) = (wire::jlen(&root) as u64, Limits::DEFAULT.value_bytes);
                if bytes > max {
                    self.warn_bad(id, generation, view, wire::range_err("ui", format!("{bytes} 字节，超过 {max}")));
                    return;
                }
                let res = self.open.get_mut(&pane).expect("刚找到").decl.apply_tree(&root);
                match res {
                    Ok(eff) => {
                        if self.workbench_mode
                            && pane == SLOT_NEEDS
                            && let Some(badge_n) = workbench::extract_needs_badge(&root)
                            && self.workbench.sidebar.pending_needs_count != badge_n
                        {
                            self.workbench.sidebar.pending_needs_count = badge_n;
                            sink.on_layout_changed();
                        }
                        let o = self.open.get_mut(&pane).expect("刚找到");
                        let fk = o.decl.feed_key().map(str::to_string);
                        o.rows.retain(|k, _| Some(k) == fk.as_ref());
                        o.bytes.retain(|k, _| Some(k) == fk.as_ref());
                        self.sync_boards(pane, sink);
                        for p in eff.problems {
                            self.warn_bad(id, generation, view, (p.code, p.at, p.why));
                        }
                        if let Some(key) = eff.lost_canvas_focus {
                            self.emit_decl_event(view, "focus".into(), vec![false.into(), key.into()]);
                        }
                        for act in eff.offered_actions {
                            let mut emitted = None;
                            if let Some(o) = self.open.get_mut(&pane) {
                                o.decl.resolve_action(act, None, |n, a| {
                                    emitted = Some((n, a));
                                    true
                                });
                            }
                            if let Some((n, a)) = emitted {
                                self.emit_decl_event(view, n, a);
                            }
                        }
                        sink.on_decl_updated(pane, view);
                    }
                    Err(why) => self.warn_bad(id, generation, view, wire::type_err("ui", why)),
                }
            }
            PluginMsg::List { name, op, .. } => {
                let o = self.open.get_mut(&pane).expect("刚找到");
                if o.decl.feed_key() != Some(name.as_str()) {
                    self.warn_bad(id, generation, view, wire::type_err(&name, "树里没有这段消息流"));
                    return;
                }
                let one = |r: &J| (wire::jlen(r), finyard_core::decl::count(r) as u64 - 1);
                let mut rows = o.rows.get(&name).cloned().unwrap_or_default();
                match &op {
                    ListOp::Reset { reset } => rows = reset.iter().map(one).collect(),
                    ListOp::Row { row, value } => match rows.get_mut(*row as usize) {
                        Some(r) => *r = one(value),
                        None => {
                            let len = rows.len();
                            self.warn_bad(id, generation, view, wire::range_err(&name, format!("第 {row} 行越界，现在 {len} 行")));
                            return;
                        }
                    },
                    ListOp::Append { append } => rows.extend(append.iter().map(one)),
                }
                if let Err(bad) = wire::check_list(&name, wire::list_rows(&rows), wire::list_bytes(&rows), 0, &Limits::DEFAULT) {
                    self.warn_bad(id, generation, view, bad);
                    return;
                }
                match o.decl.apply_feed(&name, &op) {
                    Ok(eff) => {
                        o.bytes.insert(name.clone(), wire::list_bytes(&rows));
                        o.rows.insert(name.clone(), rows);
                        for p in eff.problems {
                            self.warn_bad(id, generation, view, (p.code, p.at, p.why));
                        }
                        sink.on_decl_updated(pane, view);
                    }
                    Err(why) => self.warn_bad(id, generation, view, wire::type_err(&name, why)),
                }
            }
            PluginMsg::CanvasSize { name, req, w, h, row_h, .. } => {
                self.canvas_size(id, generation, pane, view, &name, req, w, h, row_h, sink);
            }
            PluginMsg::Clip { token, text, .. } => {
                let ok = self
                    .open
                    .get(&pane)
                    .is_some_and(|o| canvas::copy_token_valid(o.copy, token, pane == self.focused, Instant::now()));
                if !ok {
                    if let Some(s) = &self.session {
                        s.send(
                            id,
                            generation,
                            &HostMsg::Warn {
                                code: "denied".into(),
                                view: Some(view),
                                name: None,
                            },
                        );
                    }
                    return;
                }
                if let Some(o) = self.open.get_mut(&pane) {
                    o.copy = None;
                }
                sink.write_clipboard(&text);
            }
            PluginMsg::CloseGuard { req, text, state, unknown, .. } => {
                let gens = self.reg.gens.clone();
                let names = self.reg.display_names();
                let open = &self.open;
                let mut next_cf = self.next_confirm;
                let action = self.closing.on_guard(
                    id,
                    generation,
                    view,
                    req,
                    text,
                    state,
                    unknown,
                    &gens,
                    &names,
                    |panes| snap_open(open, panes),
                    || {
                        let k = next_cf;
                        next_cf += 1;
                        k
                    },
                    |_, _, _| {},
                );
                self.next_confirm = next_cf;
                self.apply_closing_action(action, sink);
            }
            PluginMsg::Confirm {
                req,
                title,
                text,
                buttons,
                danger,
                cancel,
                ..
            } => {
                self.open_confirm(id, generation, pane, view, req, &title, &text, &buttons, danger, cancel, sink);
            }
            PluginMsg::Pick { req, kind, title, start, .. } => {
                self.open_pick(id, generation, view, req, &kind, &title, start.as_deref(), sink);
            }
            _ => {}
        }
    }

    fn reply_no_view(&self, id: &str, generation: u64, view: u64, m: &PluginMsg) {
        let Some(s) = &self.session else { return };
        match m {
            PluginMsg::Confirm { req, .. } => s.send(
                id,
                generation,
                &HostMsg::ConfirmResult {
                    req: *req,
                    answer: None,
                    reason: Some("view_closed".into()),
                },
            ),
            PluginMsg::Pick { req, .. } => s.send(
                id,
                generation,
                &HostMsg::PickResult {
                    req: *req,
                    path: None,
                    reason: Some("view_closed".into()),
                },
            ),
            PluginMsg::CanvasSize { req, name, .. } => s.send(id, generation, &canvas::buf_err_msg(view, name, *req, "bad", "视图没开着")),
            PluginMsg::Clip { .. } => s.send(
                id,
                generation,
                &HostMsg::Warn {
                    code: "denied".into(),
                    view: Some(view),
                    name: None,
                },
            ),
            _ => {}
        }
    }

    fn sync_boards(&mut self, pane: u64, sink: &mut dyn ShellSink) {
        let Some(o) = self.open.get_mut(&pane) else { return };
        let view = o.view;
        let now = o.decl.canvases();
        o.boards.retain(|n, b| {
            let keep = now.iter().any(|(k, _, _)| k == n);
            if !keep {
                canvas::drop_board(view, n);
                b.retire_all(self.frames);
            }
            keep
        });
        for (n, _, here) in now {
            if !o.boards.contains_key(&n) {
                let Some(m) = canvas::add_board(view, &n) else { continue };
                o.boards.insert(n.clone(), BoardState::new(m));
            }
            if let Some(b) = o.boards.get_mut(&n) {
                b.shown_in_tree = here;
                if !here {
                    b.place = None;
                }
            }
        }
        self.check_ready(pane, sink);
    }

    #[allow(clippy::too_many_arguments)]
    fn canvas_size(&mut self, id: &str, generation: u64, pane: u64, view: u64, name: &str, req: u64, w: u32, h: u32, row_h: u32, sink: &mut dyn ShellSink) {
        let Some(o) = self.open.get_mut(&pane) else { return };
        let Some(b) = o.boards.get_mut(name) else {
            if let Some(s) = &self.session {
                s.send(id, generation, &canvas::buf_err_msg(view, name, req, "bad", "name 不是这个界面里的画布"));
            }
            return;
        };
        let rows = match canvas::validate_size(w, h, row_h) {
            Ok(r) => r,
            Err(why) => {
                let first = !b.bad;
                b.bad = true;
                if let Some(s) = &self.session {
                    s.send(id, generation, &canvas::buf_err_msg(view, name, req, "bad", &why));
                }
                if first {
                    let from = self.reg.plugin_name(id);
                    self.push_notice(&from, Level::Warn, canvas::TOO_BIG, sink);
                }
                self.check_ready(pane, sink);
                return;
            }
        };
        if !b.allow_size_request(Instant::now()) {
            if let Some(s) = &self.session {
                s.send(id, generation, &canvas::buf_err_msg(view, name, req, "busy", "这块画布一秒里要段太多次"));
            }
            return;
        }
        let s_new = canvas::seg_len(w, row_h, rows).unwrap_or(u64::MAX);
        let s_old = canvas::current(view, name).map_or(0, |s| s.len());
        let peak = canvas::peak(s_old, s_new);
        let mine = canvas::accounted(Some(id), Some(&b.meter));
        let all = canvas::accounted(None, Some(&b.meter));
        if peak + mine > canvas::PLUGIN_BUDGET || peak + all > canvas::TOTAL_BUDGET {
            if let Some(s) = &self.session {
                s.send(id, generation, &canvas::buf_err_msg(view, name, req, "busy", "画布用的内存超了"));
            }
            return;
        }
        let (seg, fd) = match canvas::Seg::create(w, h, row_h, &b.meter) {
            Ok(x) => x,
            Err(_) => {
                if let Some(s) = &self.session {
                    s.send(id, generation, &canvas::buf_err_msg(view, name, req, "busy", "建不了共享内存"));
                }
                return;
            }
        };
        let buf = seg.buf;
        canvas::add_seg(view, name, seg);
        let msg = HostMsg::CanvasBuf {
            view,
            name: name.to_string(),
            req,
            buf: Some(buf),
            w: Some(w),
            h: Some(h),
            row_h: Some(row_h),
            rows: Some(rows),
            err: None,
            text: None,
        };
        let sent = self
            .session
            .as_ref()
            .ok_or_else(|| std::io::Error::other("无会话"))
            .and_then(|s| s.send_fd(id, generation, &msg, fd.as_fd()));
        drop(fd);
        match sent {
            Ok(()) => {
                canvas::make_current(view, name, buf);
                b.ok_current = false;
                b.bad = false;
            }
            Err(_) => {
                canvas::drop_seg(view, name, buf);
                if let Some(s) = &self.session {
                    s.send(id, generation, &canvas::buf_err_msg(view, name, req, "busy", "递不过去"));
                }
            }
        }
    }

    pub fn pump_canvas(&mut self, sink: &mut dyn ShellSink) {
        let start = Instant::now();
        while start.elapsed() < BUDGET {
            let Some(d) = canvas::take_done() else { return };
            self.settle_canvas(d, sink);
        }
    }

    fn settle_canvas(&mut self, d: canvas::Done, sink: &mut dyn ShellSink) {
        let canvas::Done {
            job,
            images,
            bytes,
            meter,
            geom,
            ..
        } = d;
        let (view, buf, seq, name) = (job.view, job.buf, job.seq, job.name.clone());
        let reject = |why: &str| {
            meter.sub_img(bytes);
            canvas::settled(view, &name);
            job.held.send(&canvas::ack(view, &name, buf, seq, Some(why)));
        };
        if self.reg.gens.get(&job.id) != Some(&job.generation) || !job.held.alive() {
            meter.sub_img(bytes);
            canvas::settled(view, &name);
            canvas::gen_ended(view, buf, seq);
            return;
        }
        let Some(pane) = self
            .open
            .iter()
            .find(|(_, o)| o.view == view && o.id == job.id && o.generation == job.generation)
            .map(|(p, _)| *p)
        else {
            reject("closed");
            return;
        };
        if canvas::current(view, &name).is_none_or(|s| s.buf != buf) {
            reject("stale");
            return;
        }
        let o = self.open.get_mut(&pane).expect("刚找到");
        if !o.decl.set_pen(&name, &job.set) {
            reject("bad");
            return;
        }
        let pen = o.decl.canvases().into_iter().find(|(k, _, _)| k == &name).map(|(_, p, _)| p);
        let Some(b) = o.boards.get_mut(&name) else {
            reject("bad");
            return;
        };
        let (w, h, row_h, rows) = geom;
        let is_new_segment = b.shown != Some(buf);
        if is_new_segment {
            let old: u64 = b.shown_bytes.iter().sum();
            canvas::retire(self.frames, old, &b.meter);
            let mut per = vec![0u64; rows as usize];
            for (r, strip) in &images {
                if let Some(slot) = per.get_mut(*r as usize) {
                    *slot = strip.byte_len();
                }
            }
            let _ = (w, h, row_h);
            b.shown = Some(buf);
            b.shown_bytes = per;
        } else {
            for (r, strip) in &images {
                let i = *r as usize;
                if let Some(slot) = b.shown_bytes.get_mut(i) {
                    canvas::retire(self.frames, *slot, &b.meter);
                    *slot = strip.byte_len();
                }
            }
        }
        b.ok_current = true;
        b.bad = false;
        canvas::settled(view, &name);
        job.held.send(&canvas::ack(view, &name, buf, seq, None));
        sink.on_canvas_frame(CanvasFrameCommit {
            view,
            name,
            buf,
            seq,
            is_new_segment,
            geom,
            strips: images,
            pen,
        });
        self.check_ready(pane, sink);
        sink.request_frame();
    }

    fn canvas_place(&mut self, view: u64, key: &str, place: Place, scale: f32, sink: &mut dyn ShellSink) {
        let Some((_, o)) = self.open.iter_mut().find(|(_, o)| o.view == view) else {
            return;
        };
        let Some(b) = o.boards.get_mut(key) else { return };
        b.place = b.shown_in_tree.then_some(place);
        match b.note_geom(place.w, place.h, scale) {
            GeomAction::Ignore => {}
            GeomAction::SendNow(g) => {
                if let Some(s) = &self.session {
                    s.send(&o.id, o.generation, &canvas::geom_msg(view, key, g));
                }
            }
            GeomAction::ScheduleMerge => sink.arm_geom_timer(canvas::GEOM_MERGE),
        }
    }

    pub fn flush_canvas_geoms(&mut self) {
        let Some(s) = &self.session else { return };
        for o in self.open.values_mut() {
            if self.reg.gens.get(&o.id) != Some(&o.generation) {
                continue;
            }
            for (n, b) in o.boards.iter_mut() {
                if let Some(g) = b.take_pending_geom() {
                    s.send(&o.id, o.generation, &canvas::geom_msg(o.view, n, g));
                }
            }
        }
    }

    fn canvas_copy(&mut self, view: u64, key: Option<&str>) {
        let Some((pane, o)) = self.open.iter_mut().find(|(_, o)| o.view == view) else {
            return;
        };
        if *pane != self.focused || self.reg.gens.get(&o.id) != Some(&o.generation) {
            return;
        }
        if let Some(k) = key
            && !o.boards.contains_key(k)
        {
            return;
        }
        self.next_token += 1;
        let token = self.next_token;
        o.copy = Some((token, Instant::now()));
        if let Some(s) = &self.session {
            s.send(
                &o.id,
                o.generation,
                &HostMsg::Cb {
                    view,
                    name: "copy".into(),
                    args: [J::from(token)].into_iter().chain(key.map(J::from)).collect(),
                },
            );
        }
    }

    fn canvas_paste(&mut self, view: u64, key: Option<&str>, sink: &mut dyn ShellSink) {
        let Some((pane, o)) = self.open.iter().find(|(_, o)| o.view == view) else {
            return;
        };
        if *pane != self.focused || self.reg.gens.get(&o.id) != Some(&o.generation) {
            return;
        }
        if let Some(k) = key
            && !o.boards.contains_key(k)
        {
            return;
        }
        let Some(text) = sink.read_clipboard() else { return };
        let msg = HostMsg::Cb {
            view,
            name: "paste".into(),
            args: [J::String(text)].into_iter().chain(key.map(J::from)).collect(),
        };
        let len = serde_json::to_string(&msg).map_or(usize::MAX, |s| s.len() + 1);
        if len > canvas::PASTE_LINE {
            self.push_notice("finyard", Level::Warn, "粘贴的内容太长，没贴进去", sink);
            return;
        }
        if let Some(s) = &self.session {
            s.send(&o.id, o.generation, &msg);
        }
    }

    fn emit_decl_event(&mut self, view: u64, name: String, mut args: Vec<J>) {
        let Some((pane, o)) = self.open.iter_mut().find(|(_, o)| o.view == view) else {
            return;
        };
        let pane = *pane;
        let (id, generation) = (o.id.clone(), o.generation);
        if self.reg.state(&id) == "unresponsive" {
            if let Some(s) = &self.session {
                s.cb_dropped(&id, generation);
            }
            return;
        }
        if args.iter().any(J::is_object) {
            if pane != self.focused || self.reg.gens.get(&id) != Some(&generation) {
                return;
            }
            self.next_token += 1;
            let token = self.next_token;
            o.copy = Some((token, Instant::now()));
            args.iter_mut().filter(|a| a.is_object()).for_each(|a| *a = token.into());
        }
        let msg = HostMsg::Cb { view, name, args };
        let bytes = serde_json::to_vec(&msg).map_or(usize::MAX, |b| b.len() + 1);
        if bytes as u64 > Limits::DEFAULT.host_line_bytes {
            let HostMsg::Cb { name, .. } = msg else { return };
            self.warn_bad(
                &id,
                generation,
                view,
                wire::range_err(&name, format!("一个事件有 {bytes} 字节，超了上限，没发")),
            );
            return;
        }
        if let Some(s) = &self.session {
            s.send(&id, generation, &msg);
        }
    }

    fn warn_bad(&mut self, id: &str, generation: u64, view: u64, (code, raw_name, _why): wire::Bad) {
        if let Some(name) = wire::check_warn_rate(&mut self.warned, id, generation, &raw_name, Instant::now())
            && let Some(s) = &self.session
        {
            s.send(
                id,
                generation,
                &HostMsg::Warn {
                    code: code.into(),
                    view: Some(view),
                    name,
                },
            );
        }
    }

    fn plugin_notice(&mut self, id: &str, generation: u64, level: Level, text: &str, sink: &mut dyn ShellSink) {
        let from = self.reg.plugin_name(id);
        if !wire::allow_plugin_notify(&mut self.notified, id, generation, Instant::now()) {
            if let Some(s) = &self.session {
                s.send(
                    id,
                    generation,
                    &HostMsg::Warn {
                        code: "busy".into(),
                        view: None,
                        name: None,
                    },
                );
            }
            return;
        }
        self.push_notice(&from, level, text, sink);
    }

    fn error_notice(&mut self, key: &str, what: ErrNote, name: &str, reason: &str, sink: &mut dyn ShellSink) {
        match what {
            ErrNote::Keep => {}
            ErrNote::Show => {
                let updated = self.err_notes.get(key).copied().and_then(|k| self.notes.retext(k, reason));
                if let Some(change) = updated {
                    sink.on_notices_changed(&change);
                } else {
                    let k = self.push_notice(name, Level::Error, reason, sink);
                    self.err_notes.insert(key.to_string(), k);
                }
            }
            ErrNote::Close => {
                if let Some(k) = self.err_notes.remove(key)
                    && let Some(change) = self.notes.close(k)
                {
                    sink.on_notices_changed(&change);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_confirm(
        &mut self,
        id: &str,
        generation: u64,
        pane: u64,
        view: u64,
        req: u64,
        title: &str,
        text: &str,
        buttons: &[String],
        danger: Option<u32>,
        cancel: Option<u32>,
        sink: &mut dyn ShellSink,
    ) {
        if self.confirms.contains_key(&view) {
            if let Some(s) = &self.session {
                s.send(
                    id,
                    generation,
                    &HostMsg::ConfirmResult {
                        req,
                        answer: None,
                        reason: Some("busy".into()),
                    },
                );
            }
            return;
        }
        if buttons.is_empty() || buttons.len() > MAX_BUTTONS {
            if let Some(s) = &self.session {
                s.send(
                    id,
                    generation,
                    &HostMsg::ConfirmResult {
                        req,
                        answer: None,
                        reason: Some("invalid".into()),
                    },
                );
                s.send(
                    id,
                    generation,
                    &HostMsg::Warn {
                        code: "type".into(),
                        view: None,
                        name: None,
                    },
                );
            }
            return;
        }
        let from = self.reg.plugin_name(id);
        let key = self.next_confirm;
        self.next_confirm += 1;
        let spec = ConfirmSpec::build(key, &from, title, text, buttons, danger, cancel);
        if let Some(o) = self.open.get_mut(&pane) {
            o.decl.hold_focus();
        }
        self.confirms.insert(
            view,
            ConfirmPending {
                id: id.to_string(),
                generation,
                req,
                spec,
            },
        );
        sink.on_layout_changed();
    }

    fn enable_from_pane(&mut self, pane: u64, pid: &str, sink: &mut dyn ShellSink) {
        let Some(r) = self.reg.rec(pid) else { return };
        let (Some(title), Some(text)) = (r["ask"]["title"].as_str(), r["ask"]["text"].as_str()) else {
            if let Some(s) = &self.session {
                s.act(Action::Enable, pid);
            }
            return;
        };
        if self.asks.contains_key(&pane) {
            return;
        }
        let copy = r["copy"].as_str().unwrap_or("").to_string();
        let buttons = ["启用".to_string(), "取消".to_string()];
        let key = self.next_confirm;
        self.next_confirm += 1;
        let spec = ConfirmSpec::build(key, "finyard", title, text, &buttons, None, Some(1));
        self.asks.insert(
            pane,
            EnableAsk {
                id: pid.to_string(),
                copy,
                spec,
            },
        );
        sink.on_layout_changed();
    }

    fn prune_asks(&mut self) {
        let panes = &self.panes;
        let reg = &self.reg;
        self.asks.retain(|p, a| {
            let enabled = matches!(reg.state(&a.id), "starting" | "running" | "unresponsive" | "error" | "enabled");
            panes.get(p) == Some(&a.id) && !enabled
        });
    }

    fn confirm_answer(&mut self, key: i32, button: i32, had_focus: bool, sink: &mut dyn ShellSink) {
        let gens = self.reg.gens.clone();
        let open = &self.open;
        if let Some(action) = self.closing.on_answer(key, button, Instant::now(), &gens, |p| snap_open(open, p)) {
            self.apply_closing_action(action, sink);
            return;
        }
        if let Some(pane) = self.asks.iter().find(|(_, a)| a.spec.key == key).map(|(p, _)| *p) {
            let a = self.asks.remove(&pane).expect("刚找到");
            if button == 0
                && let Some(s) = &self.session
            {
                s.enable_copy(&a.id, &a.copy);
            }
            sink.on_layout_changed();
            return;
        }
        let Some(view) = self.confirms.iter().find(|(_, p)| p.spec.key == key).map(|(v, _)| *v) else {
            return;
        };
        if self.reg.state(&self.confirms[&view].id) == "unresponsive" {
            return;
        }
        let p = self.confirms.remove(&view).expect("刚找到");
        let pane = self
            .open
            .iter()
            .find(|(_, o)| o.view == view && o.generation == p.generation && o.id == p.id)
            .map(|(pane, _)| *pane);
        let alive = self.reg.gens.get(&p.id) == Some(&p.generation) && pane.is_some();
        if alive
            && button >= 0
            && (button as usize) < p.spec.buttons.len()
            && let Some(s) = &self.session
        {
            s.send(
                &p.id,
                p.generation,
                &HostMsg::ConfirmResult {
                    req: p.req,
                    answer: Some(button as u32),
                    reason: None,
                },
            );
        }
        sink.on_layout_changed();
        if let Some(pane) = pane
            && let Some(o) = self.open.get_mut(&pane)
        {
            if alive && had_focus {
                let focus_key = o.decl.take_refocus();
                sink.on_decl_refocus(view, &focus_key);
            } else {
                o.decl.drop_held_focus();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_pick(&mut self, id: &str, generation: u64, view: u64, req: u64, kind: &str, title: &str, start: Option<&str>, sink: &mut dyn ShellSink) {
        if self.picks.contains_key(&view) {
            if let Some(s) = &self.session {
                s.send(
                    id,
                    generation,
                    &HostMsg::PickResult {
                        req,
                        path: None,
                        reason: Some("busy".into()),
                    },
                );
            }
            return;
        }
        let Some(panel) = panel_for(kind) else {
            if let Some(s) = &self.session {
                s.send(
                    id,
                    generation,
                    &HostMsg::PickResult {
                        req,
                        path: None,
                        reason: Some("invalid".into()),
                    },
                );
            }
            return;
        };
        let title = crate::notice::clip(title, 200);
        let withdraw = sink.open_picker(view, req, panel, &title, start);
        self.picks.insert(
            view,
            PickPending {
                id: id.to_string(),
                generation,
                req,
                withdraw,
            },
        );
    }

    pub fn pick_done(&mut self, view: u64, req: u64, path: Option<String>) -> bool {
        if self.picks.get(&view).is_none_or(|p| p.req != req) {
            return false;
        }
        let p = self.picks.remove(&view).expect("刚找到");
        drop(p.withdraw);
        if self.reg.gens.get(&p.id) != Some(&p.generation) {
            return false;
        }
        let reason = path.is_none().then_some("cancel".to_string());
        if let Some(s) = &self.session {
            s.send(&p.id, p.generation, &HostMsg::PickResult { req: p.req, path, reason });
        }
        true
    }

    // ---------------- 关闭事务 ----------------

    fn close_panes(&self, t: &Target) -> Vec<u64> {
        match t {
            Target::Pane(p) | Target::Swap(p, _) => vec![*p],
            Target::Quit => {
                if self.workbench_mode {
                    let mut all: BTreeSet<u64> = self.panes.keys().copied().collect();
                    all.extend(self.open.keys().copied());
                    all.into_iter().collect()
                } else {
                    self.tree.leaves()
                }
            }
        }
    }

    fn close_snap(&self, panes: &[u64]) -> Vec<(u64, Opened)> {
        snap_open(&self.open, panes)
    }

    pub fn request_close(&mut self, target: Target, sink: &mut dyn ShellSink) {
        if self.session.is_none() {
            self.commit_close(target, sink);
            return;
        }
        let panes = self.close_panes(&target);
        let snap = self.close_snap(&panes);
        let gens = &self.reg.gens;
        let checks = &self.reg.close_checks;
        let action = self
            .closing
            .begin(target, snap, Instant::now(), |id, g| gens.get(id) == Some(&g) && checks.get(id) == Some(&g));
        self.apply_closing_action(action, sink);
    }

    pub fn on_close_due(&mut self, sink: &mut dyn ShellSink) {
        let gens = self.reg.gens.clone();
        let names = self.reg.display_names();
        let open = &self.open;
        let mut next_cf = self.next_confirm;
        let action = self.closing.on_due(
            Instant::now(),
            &gens,
            &names,
            |p| snap_open(open, p),
            || {
                let k = next_cf;
                next_cf += 1;
                k
            },
            |_, _, _| {},
        );
        self.next_confirm = next_cf;
        self.apply_closing_action(action, sink);
    }

    fn apply_closing_action(&mut self, action: ClosingAction, sink: &mut dyn ShellSink) {
        match action {
            ClosingAction::None => {}
            ClosingAction::Commit(t) => {
                sink.set_close_timer(None);
                sink.on_quit_confirm_changed(None);
                sink.on_layout_changed();
                self.commit_close(t, sink);
            }
            ClosingAction::SendChecks {
                checks, wait, clear_dialog, ..
            } => {
                if let Some(s) = &self.session {
                    for c in checks {
                        s.send(&c.id, c.generation, &HostMsg::CloseCheck { view: c.view, req: c.req });
                    }
                }
                if clear_dialog {
                    sink.on_quit_confirm_changed(None);
                    sink.on_layout_changed();
                }
                sink.set_close_timer(Some(wait));
            }
            ClosingAction::Rearm(d) => sink.set_close_timer(Some(d)),
            ClosingAction::ShowDialog { pane, spec } => {
                sink.set_close_timer(None);
                if pane.is_none() {
                    sink.on_quit_confirm_changed(Some(&spec));
                }
                sink.on_layout_changed();
            }
            ClosingAction::Ended { .. } => {
                sink.set_close_timer(None);
                sink.on_quit_confirm_changed(None);
                sink.on_layout_changed();
            }
            ClosingAction::Restart(t) => {
                sink.set_close_timer(None);
                sink.on_quit_confirm_changed(None);
                sink.on_layout_changed();
                self.request_close(t, sink);
            }
        }
    }

    fn commit_close(&mut self, t: Target, sink: &mut dyn ShellSink) {
        match t {
            Target::Pane(p) => {
                if self.workbench_mode && WorkbenchState::is_term_slot(p) {
                    let _ = self.workbench.remove_term_tab(p);
                    self.panes.remove(&p);
                    if self.workbench.active_term_slot().is_none() {
                        self.workbench.terminal_dock = TerminalDock::Collapsed;
                        if self.focused == p {
                            let fallback = self.workbench.main_view.stage_slot().unwrap_or(SLOT_CHAT);
                            self.focus(fallback, sink);
                        }
                    } else if self.focused == p
                        && let Some(next_slot) = self.workbench.active_term_slot()
                    {
                        self.focus(next_slot, sink);
                    }
                    self.sync_workbench_slots(sink);
                    sink.schedule_layout_save();
                } else {
                    self.close_pane(p, sink);
                }
            }
            Target::Swap(p, pid) => {
                let _ = self.pick_plugin(p, &pid, sink);
            }
            Target::Quit => sink.quit_app(),
        }
    }

    // ---------------- 尺寸合并与呈帧到位 ----------------

    fn note_resizes(&mut self, sink: &mut dyn ShellSink) {
        let panes: Vec<u64> = self.open.keys().copied().collect();
        let mut any = false;
        for p in panes {
            let s = self.content_size(p);
            if self.open.get(&p).is_some_and(|o| o.size != s) {
                self.resize_pending.insert(p);
                any = true;
            }
        }
        if any {
            sink.arm_resize_timer(wire::RESIZE_MERGE);
        }
    }

    pub fn flush_resizes(&mut self) {
        let pending: Vec<u64> = std::mem::take(&mut self.resize_pending).into_iter().collect();
        let sizes: Vec<(u64, (u32, u32))> = pending.iter().map(|p| (*p, self.content_size(*p))).collect();
        let Some(s) = &self.session else { return };
        for (p, sz) in sizes {
            let Some(o) = self.open.get_mut(&p) else { continue };
            if o.size != sz && self.reg.gens.get(&o.id) == Some(&o.generation) {
                o.size = sz;
                s.send(
                    &o.id,
                    o.generation,
                    &HostMsg::ViewResize {
                        view: o.view,
                        w: sz.0,
                        h: sz.1,
                    },
                );
            }
        }
    }

    fn check_ready(&mut self, pane: u64, sink: &mut dyn ShellSink) {
        let (panes, _) = self.arrange();
        let shown = if let Some((id, r)) = panes.iter().find(|(id, _)| *id == pane) {
            self.pane_visual(*id, r).is_some_and(|v| v.ui_code == 1)
        } else if self.workbench_mode {
            // 后台常驻或已折叠保活的槽位（如 SLOT_NEEDS、收起的 SLOT_TERM）用主舞台矩形校验运行态，
            // 避免因当前不在前台可见列表而卡住 Arrived 上报。
            let fallback = self.arrange_workbench().stage_rect;
            self.pane_visual(pane, &fallback).is_some_and(|v| v.ui_code == 1)
        } else {
            false
        };
        let Some(o) = self.open.get_mut(&pane) else { return };
        let canvases = o.boards.values().all(|b| b.settled_once());
        if o.ready && canvases && o.ready_after.is_none() && shown {
            o.ready_after = Some(self.frames);
            sink.request_frame();
        }
    }

    pub fn frame_started(&mut self) -> u64 {
        self.frames += 1;
        self.frames
    }

    pub fn frame_done(&mut self, frame: u64, sink: &mut dyn ShellSink) {
        let panes: Vec<u64> = self.open.keys().copied().collect();
        for p in panes {
            self.check_ready(p, sink);
        }
        for o in self.open.values_mut() {
            if !o.presented
                && let Some(after) = o.ready_after
                && frame > after
                && self.reg.gens.get(&o.id) == Some(&o.generation)
            {
                o.presented = true;
            }
        }
        self.check_arrival(Some(frame));
        canvas::frame_done(frame);
    }

    fn check_arrival(&mut self, frame: Option<u64>) {
        if self.arrival.is_empty() {
            return;
        }
        let (rects, _) = self.arrange();
        let narrow: BTreeSet<u64> = rects
            .iter()
            .filter(|(p, r)| self.open.contains_key(p) && self.pane_visual(*p, r).is_some_and(|v| v.ui_code == 3))
            .map(|(p, _)| *p)
            .collect();
        let open_info: HashMap<u64, OpenArrivalInfo> = self
            .open
            .iter()
            .map(|(p, o)| {
                (
                    *p,
                    OpenArrivalInfo {
                        generation: o.generation,
                        presented: o.presented,
                        ready: o.ready_after.is_some(),
                        opened_at: o.opened_at,
                    },
                )
            })
            .collect();
        let arrived = wire::collect_arrived(&self.arrival, &self.recover_panes, &self.panes, &open_info, &narrow, frame);
        for (pid, g) in arrived {
            self.arrival.remove(&pid);
            self.recover_panes.remove(&pid);
            if let Some(s) = &self.session {
                s.request(Request::Arrived {
                    id: pid,
                    generation: g,
                    at: Instant::now(),
                });
            }
        }
    }
}

fn snap_open(open: &HashMap<u64, DeclOpenView>, panes: &[u64]) -> Vec<(u64, Opened)> {
    panes.iter().map(|p| (*p, open.get(p).map(|o| (o.view, o.id.clone(), o.generation)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::os::fd::BorrowedFd;
    use std::path::Path;

    struct MockSession {
        theme: Theme,
        events: VecDeque<Event>,
        msgs: RefCell<VecDeque<(String, u64, PluginMsg)>>,
        sent: RefCell<Vec<(String, u64, HostMsg)>>,
        requests: RefCell<Vec<Request>>,
    }

    impl MockSession {
        fn new() -> Self {
            Self {
                theme: Theme::builtin_light(),
                events: VecDeque::new(),
                msgs: RefCell::new(VecDeque::new()),
                sent: RefCell::new(Vec::new()),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl CoreSession for MockSession {
        fn theme(&self) -> &Theme {
            &self.theme
        }
        fn try_recv_event(&mut self) -> Option<Event> {
            self.events.pop_front()
        }
        fn recv_event_timeout(&mut self, _: Duration) -> Option<Event> {
            self.events.pop_front()
        }
        fn pop_msg(&self) -> Option<(String, u64, PluginMsg)> {
            self.msgs.borrow_mut().pop_front()
        }
        fn tick(&self) {}
        fn request(&self, req: Request) {
            self.requests.borrow_mut().push(req);
        }
        fn send(&self, id: &str, generation: u64, msg: &HostMsg) {
            self.sent.borrow_mut().push((id.to_string(), generation, msg.clone()));
        }
        fn send_fd(&self, _: &str, _: u64, _: &HostMsg, _: BorrowedFd<'_>) -> std::io::Result<()> {
            Ok(())
        }
        fn cb_dropped(&self, _: &str, _: u64) {}
        fn set_canvas_hook(&self, _: finyard_core::host::CanvasHook) {}
        fn act(&self, _: Action, _: &str) {}
        fn enable_copy(&self, _: &str, _: &str) {}
        fn set_theme(&self, _: &str) {}
        fn ui_result(&self, _: &str, _: u64, _: Result<(), String>) {}
        fn ui_failed(&self, _: &str, _: u64, _: &str) {}
        fn slint_allowed(&self, _: &Path) -> bool {
            false
        }
        fn shutdown(&mut self) {}
    }

    #[derive(Default)]
    struct MockSink {
        layout_changes: usize,
        decl_updates: usize,
        refocused: Vec<(u64, String)>,
        notices: Vec<NoticeChange>,
        quit_requested: bool,
    }

    impl ShellSink for MockSink {
        fn on_layout_changed(&mut self) {
            self.layout_changes += 1;
        }
        fn on_theme_changed(&mut self, _: &Theme) {}
        fn on_notices_changed(&mut self, change: &NoticeChange) {
            self.notices.push(change.clone());
        }
        fn on_quit_confirm_changed(&mut self, _: Option<&ConfirmSpec>) {}
        fn schedule_layout_save(&mut self) {}
        fn set_close_timer(&mut self, _: Option<Duration>) {}
        fn arm_resize_timer(&mut self, _: Duration) {}
        fn arm_geom_timer(&mut self, _: Duration) {}
        fn arm_pump_timer(&mut self, _: Duration) {}
        fn request_frame(&mut self) {}
        fn window_shown(&self) -> bool {
            true
        }
        fn quit_app(&mut self) {
            self.quit_requested = true;
        }
        fn open_picker(&mut self, _: u64, _: u64, _: PickPanel, _: &str, _: Option<&str>) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }
        fn on_decl_updated(&mut self, _: u64, _: u64) {
            self.decl_updates += 1;
        }
        fn on_decl_refocus(&mut self, view: u64, key: &str) {
            self.refocused.push((view, key.to_string()));
        }
        fn on_canvas_frame(&mut self, _: CanvasFrameCommit) {}
        fn read_clipboard(&mut self) -> Option<String> {
            None
        }
        fn write_clipboard(&mut self, _: &str) {}
    }

    #[test]
    fn engine_drives_decl_plugin_confirm_and_arrival_without_gui() {
        let mut saved = Saved::default();
        saved.panes.insert(0, "finyard.chat".into());
        let mut engine = ShellEngine::new(PathBuf::from("/tmp"), Theme::builtin_light(), saved);
        let mut session = MockSession::new();
        session.events.push_back(Event::Changed(json!({
            "key": "b/chat",
            "id": "finyard.chat",
            "name": "对话",
            "kind": "ui",
            "state": "running",
            "generation": 1
        })));
        session.events.push_back(Event::Host(host::Event::Handshake {
            id: "finyard.chat".into(),
            generation: 1,
            dir: PathBuf::from("/nonexistent"),
            close_check: false,
            ms: 0.0,
        }));

        let mut sink = MockSink::default();
        engine.attach_session(session, &mut sink);
        engine.pump(&mut sink);

        // 握手后自动打开视图并发送 ViewOpen
        let view = engine.open[&0].view;
        assert_eq!(engine.open[&0].id, "finyard.chat");
        assert!(
            engine
                .session
                .as_ref()
                .unwrap()
                .sent
                .borrow()
                .iter()
                .any(|(_, _, m)| matches!(m, HostMsg::ViewOpen { view: v, .. } if *v == view))
        );

        // 插件下发声明式树 + 确认框 + ViewReady
        {
            let msgs = &engine.session.as_ref().unwrap().msgs;
            msgs.borrow_mut().push_back((
                "finyard.chat".into(),
                1,
                PluginMsg::Ui {
                    view,
                    root: json!({"type": "page", "children": [{"type": "input", "key": "prompt", "value": "hi"}]}),
                },
            ));
            msgs.borrow_mut().push_back(("finyard.chat".into(), 1, PluginMsg::ViewReady { view }));
        }
        engine.pump(&mut sink);
        assert_eq!(sink.decl_updates, 1);

        // 模拟输入框有焦点后弹出确认框，确认后焦点精准交还给 "prompt"
        engine.open.get_mut(&0).unwrap().decl.note_focus("prompt", true);
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.chat".into(),
            1,
            PluginMsg::Confirm {
                view,
                req: 7,
                title: "允许？".into(),
                text: "执行命令".into(),
                buttons: vec!["允许".into(), "取消".into()],
                danger: None,
                cancel: Some(1),
            },
        ));
        engine.pump(&mut sink);
        let cf_key = engine.pane_confirm(0).unwrap().key;
        engine
            .handle_command(
                ShellCommand::ConfirmAnswer {
                    key: cf_key,
                    button: 0,
                    had_focus: true,
                },
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.refocused, vec![(view, "prompt".into())]);

        // 呈帧后向核心报告 Arrived
        let f1 = engine.frame_started();
        engine.frame_done(f1, &mut sink);
        assert!(engine.arrival.is_empty());
        assert!(
            engine
                .session
                .as_ref()
                .unwrap()
                .requests
                .borrow()
                .iter()
                .any(|r| matches!(r, Request::Arrived { id, generation: 1, .. } if id == "finyard.chat"))
        );
    }

    #[test]
    fn engine_handles_split_focus_theme_notice_and_quit_guard() {
        let mut saved = Saved::default();
        saved.panes.insert(0, "finyard.term".into());
        let mut engine = ShellEngine::new(PathBuf::from("/tmp"), Theme::builtin_light(), saved);
        let mut session = MockSession::new();
        session.events.push_back(Event::Changed(json!({
            "key": "b/term",
            "id": "finyard.term",
            "name": "终端",
            "kind": "ui",
            "state": "running",
            "generation": 1
        })));
        session.events.push_back(Event::Host(host::Event::Handshake {
            id: "finyard.term".into(),
            generation: 1,
            dir: PathBuf::from("/nonexistent"),
            close_check: true,
            ms: 0.0,
        }));
        let mut sink = MockSink::default();
        engine.attach_session(session, &mut sink);
        engine.pump(&mut sink);

        // 切分分区并切换焦点
        engine.handle_command(ShellCommand::Split { pane: 0, lr: true }, &mut sink).unwrap();
        assert_eq!(engine.tree.leaves(), vec![0, 1]);
        engine.handle_command(ShellCommand::Focus(1), &mut sink).unwrap();
        assert_eq!(engine.focused, 1);

        // 带 close_check 的插件：点关闭先发 CloseCheck，不直接关闭
        engine.handle_command(ShellCommand::RequestClose(Target::Pane(0)), &mut sink).unwrap();
        assert!(engine.closing.is_open());
        let req = engine
            .session
            .as_ref()
            .unwrap()
            .sent
            .borrow()
            .iter()
            .find_map(|(_, _, m)| match m {
                HostMsg::CloseCheck { req, .. } => Some(*req),
                _ => None,
            })
            .expect("应发送 CloseCheck");
        let view = engine.open[&0].view;
        // 插件回 null → 直接提交关闭分区 0，焦点留在分区 1
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.term".into(),
            1,
            PluginMsg::CloseGuard {
                view,
                req,
                text: None,
                state: None,
                unknown: false,
            },
        ));
        engine.pump(&mut sink);
        assert!(!engine.closing.is_open());
        assert_eq!(engine.tree.leaves(), vec![1]);
    }

    #[test]
    fn workbench_engine_keeps_collapsed_term_alive_and_syncs_needs_badge() {
        use crate::workbench::{SLOT_SETTINGS_EXAMPLE, SLOT_SETTINGS_PLUGINS, SettingsTab};

        let mut engine = ShellEngine::new_workbench(PathBuf::from("/tmp"), Theme::builtin_light(), WorkbenchSaved::default());
        assert!(engine.workbench_mode);
        assert_eq!(engine.workbench.main_view, MainView::WorkspaceChat);
        assert!(engine.panes.contains_key(&SLOT_SIDEBAR));
        assert!(engine.panes.contains_key(&SLOT_CHAT));
        assert!(engine.panes.contains_key(&SLOT_NEEDS));
        assert!(!engine.panes.contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!engine.panes.contains_key(&SLOT_SETTINGS_EXAMPLE));

        let mut session = MockSession::new();
        for (key, id, close_check) in [
            ("b/ws", "finyard.workspaces", false),
            ("b/chat", "finyard.chat", false),
            ("b/needs", "finyard.needs", false),
            ("b/term", "finyard.term", true),
            ("b/mgr", "finyard.manager", false),
            ("b/ex", "finyard.example", false),
        ] {
            session.events.push_back(Event::Changed(json!({
                "key": key,
                "id": id,
                "name": id,
                "kind": "ui",
                "state": "running",
                "generation": 1
            })));
            session.events.push_back(Event::Host(host::Event::Handshake {
                id: id.into(),
                generation: 1,
                dir: PathBuf::from("/nonexistent"),
                close_check,
                ms: 0.0,
            }));
        }

        let mut sink = MockSink::default();
        engine.attach_session(session, &mut sink);
        engine.pump(&mut sink);

        // 1. 固定工作台拒绝旧式自由分屏命令
        assert!(engine.handle_command(ShellCommand::Split { pane: SLOT_CHAT, lr: true }, &mut sink).is_err());

        // 2. 红点双路同步：核心 Event::NeedsCount 与 SLOT_NEEDS 声明式树头徽标均生效
        let needs_view = engine.open[&SLOT_NEEDS].view;
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.needs".into(),
            1,
            PluginMsg::Ui {
                view: needs_view,
                root: json!({
                    "type": "page",
                    "children": [
                        { "type": "header", "text": "待处理", "badge": "4" }
                    ]
                }),
            },
        ));
        engine.pump(&mut sink);
        assert_eq!(engine.workbench.sidebar.pending_needs_count, 4);

        engine.handle_event(Event::NeedsCount(2), &mut sink);
        assert_eq!(engine.workbench.sidebar.pending_needs_count, 2);

        // 3. 展开终端 -> SLOT_TERM_BASE 自动打开；收起终端 -> 隐藏但不发送 ViewClose，退出仍发 CloseCheck 保护前台进程
        engine
            .handle_command(ShellCommand::SetTerminalDock(TerminalDock::BottomDrawer { ratio: 0.35 }), &mut sink)
            .unwrap();
        let term_slot = engine.workbench.active_term_slot().expect("展开终端应分配首个标签槽位");
        assert!(engine.open.contains_key(&term_slot));
        let term_view = engine.open[&term_slot].view;

        engine
            .handle_command(ShellCommand::SetTerminalDock(TerminalDock::Collapsed), &mut sink)
            .unwrap();
        assert!(engine.open.contains_key(&term_slot), "收起终端绝不能杀死或关闭终端标签视图");
        assert!(
            !engine
                .session
                .as_ref()
                .unwrap()
                .sent
                .borrow()
                .iter()
                .any(|(_, _, m)| matches!(m, HostMsg::ViewClose { view } if *view == term_view)),
            "收起终端不应发送 ViewClose"
        );

        // 请求退出：即使终端已收起，仍向保活终端槽位发送 CloseCheck
        engine.handle_command(ShellCommand::RequestClose(Target::Quit), &mut sink).unwrap();
        assert!(engine.closing.is_open());
        assert!(
            engine
                .session
                .as_ref()
                .unwrap()
                .sent
                .borrow()
                .iter()
                .any(|(id, _, m)| id == "finyard.term" && matches!(m, HostMsg::CloseCheck { view, .. } if *view == term_view)),
            "终端折叠态下退出必须仍受 close_check 保护"
        );

        // 4. 设置子页按需打开插件管理与示例
        engine
            .handle_command(ShellCommand::SwitchMainView(MainView::Settings(SettingsTab::Plugins)), &mut sink)
            .unwrap();
        assert!(engine.open.contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!engine.open.contains_key(&SLOT_SETTINGS_EXAMPLE));

        engine
            .handle_command(ShellCommand::SwitchMainView(MainView::Settings(SettingsTab::Example)), &mut sink)
            .unwrap();
        assert!(engine.open.contains_key(&SLOT_SETTINGS_EXAMPLE));
    }

    #[test]
    fn workbench_w3_navigate_per_worktree_tabs_and_close_check_guard() {
        let mut engine = ShellEngine::new_workbench(PathBuf::from("/tmp"), Theme::builtin_light(), WorkbenchSaved::default());
        let mut session = MockSession::new();
        for (key, id, close_check) in [
            ("b/ws", "finyard.workspaces", false),
            ("b/chat", "finyard.chat", false),
            ("b/needs", "finyard.needs", false),
            ("b/term", "finyard.term", true),
        ] {
            session.events.push_back(Event::Changed(json!({
                "key": key,
                "id": id,
                "name": id,
                "kind": "ui",
                "state": "running",
                "generation": 1
            })));
            session.events.push_back(Event::Host(host::Event::Handshake {
                id: id.into(),
                generation: 1,
                dir: PathBuf::from("/nonexistent"),
                close_check,
                ms: 0.0,
            }));
        }
        let mut sink = MockSink::default();
        engine.attach_session(session, &mut sink);
        engine.pump(&mut sink);

        // 1. 首次 ViewOpen 应给侧栏发 mode=sidebar，给主对话发 mode=workbench
        {
            let sent = engine.session.as_ref().unwrap().sent.borrow();
            assert!(
                sent.iter()
                    .any(|(id, _, m)| id == "finyard.workspaces" && matches!(m, HostMsg::ViewOpen { context: Some(ctx), .. } if ctx["mode"] == "sidebar"))
            );
            assert!(
                sent.iter()
                    .any(|(id, _, m)| id == "finyard.chat" && matches!(m, HostMsg::ViewOpen { context: Some(ctx), .. } if ctx["mode"] == "workbench"))
            );
        }

        // 2. 侧栏发出 PluginMsg::Navigate(select_workspace) -> 更新上下文、发 _host_context、展开终端按 cwd 建标签
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.workspaces".into(),
            1,
            PluginMsg::Navigate {
                action: "select_workspace".into(),
                payload: json!({
                    "repo_root": "/tmp/demo-repo",
                    "wt_id": "wt-alpha",
                    "cwd": "/tmp/demo-repo",
                    "branch": "main",
                }),
            },
        ));
        engine.pump(&mut sink);
        assert_eq!(engine.workbench.context.wt_id.as_deref(), Some("wt-alpha"));
        assert_eq!(engine.workbench.context.display_title().as_deref(), Some("demo-repo · main"));
        assert!(engine.session.as_ref().unwrap().sent.borrow().iter().any(|(id, _, m)| {
            id == "finyard.chat" && matches!(m, HostMsg::Cb { name, args, .. } if name == HOST_CONTEXT_CB && args[0]["wt_id"] == "wt-alpha")
        }));

        // 展开终端并在 wt-alpha 新建第 2 个标签
        engine
            .handle_command(ShellCommand::SetTerminalDock(TerminalDock::BottomDrawer { ratio: 0.35 }), &mut sink)
            .unwrap();
        let a1 = engine.workbench.active_term_slot().unwrap();
        engine.handle_command(ShellCommand::OpenTerminalTab, &mut sink).unwrap();
        let a2 = engine.workbench.active_term_slot().unwrap();
        assert_ne!(a1, a2);
        assert!(engine.open.contains_key(&a1) && engine.open.contains_key(&a2));

        // 3. 切到 wt-beta -> 自动为 wt-beta 开独立终端槽位并携带 cwd，wt-alpha 的两个终端后台保活不发 ViewClose
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.workspaces".into(),
            1,
            PluginMsg::Navigate {
                action: "select_workspace".into(),
                payload: json!({
                    "repo_root": "/tmp/demo-repo",
                    "wt_id": "wt-beta",
                    "cwd": "/tmp/demo-beta",
                    "branch": "feat/beta",
                }),
            },
        ));
        engine.pump(&mut sink);
        let b1 = engine.workbench.active_term_slot().unwrap();
        assert_ne!(b1, a1);
        assert_ne!(b1, a2);
        assert!(engine.open.contains_key(&a1) && engine.open.contains_key(&a2) && engine.open.contains_key(&b1));
        {
            let sent = engine.session.as_ref().unwrap().sent.borrow();
            let b1_view = engine.open[&b1].view;
            assert!(sent.iter().any(|(id, _, m)| id == "finyard.term"
                && matches!(m, HostMsg::ViewOpen { view, context: Some(ctx), .. } if *view == b1_view && ctx["cwd"] == "/tmp/demo-beta")));
        }

        // 4. 关闭单标签 b1 -> 先发 CloseCheck，有前台命令弹确认框，用户点「关闭」才发 ViewClose 并移除槽位
        let b1_view = engine.open[&b1].view;
        engine.handle_command(ShellCommand::CloseTerminalTab(b1), &mut sink).unwrap();
        assert!(engine.closing.is_open());
        let req = engine
            .session
            .as_ref()
            .unwrap()
            .sent
            .borrow()
            .iter()
            .rev()
            .find_map(|(_, _, m)| match m {
                HostMsg::CloseCheck { view, req } if *view == b1_view => Some(*req),
                _ => None,
            })
            .expect("关闭终端标签必须先发 CloseCheck");
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.term".into(),
            1,
            PluginMsg::CloseGuard {
                view: b1_view,
                req,
                text: Some("里面还在跑 sleep，关掉会结束它。".into()),
                state: Some("s1-99".into()),
                unknown: false,
            },
        ));
        engine.pump(&mut sink);
        let cf = engine.pane_confirm(b1).expect("有前台命令时应弹出确认框").clone();
        // 先点取消(1) -> 保留标签
        engine
            .handle_command(
                ShellCommand::ConfirmAnswer {
                    key: cf.key,
                    button: 1,
                    had_focus: true,
                },
                &mut sink,
            )
            .unwrap();
        assert!(engine.open.contains_key(&b1));

        // 再次关 b1 并回空（无前台命令）-> 立即提交移除 b1
        engine.handle_command(ShellCommand::CloseTerminalTab(b1), &mut sink).unwrap();
        let req2 = engine
            .session
            .as_ref()
            .unwrap()
            .sent
            .borrow()
            .iter()
            .rev()
            .find_map(|(_, _, m)| match m {
                HostMsg::CloseCheck { view, req } if *view == b1_view => Some(*req),
                _ => None,
            })
            .unwrap();
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.term".into(),
            1,
            PluginMsg::CloseGuard {
                view: b1_view,
                req: req2,
                text: None,
                state: None,
                unknown: false,
            },
        ));
        engine.pump(&mut sink);
        assert!(!engine.open.contains_key(&b1));
        assert!(engine.open.contains_key(&a1) && engine.open.contains_key(&a2));

        // 5. 整窗退出 -> 仍向后台保活的 wt-alpha 全部终端槽位（a1、a2）发送 CloseCheck
        let a1_view = engine.open[&a1].view;
        let a2_view = engine.open[&a2].view;
        engine.handle_command(ShellCommand::RequestClose(Target::Quit), &mut sink).unwrap();
        let sent = engine.session.as_ref().unwrap().sent.borrow();
        assert!(sent.iter().any(|(_, _, m)| matches!(m, HostMsg::CloseCheck { view, .. } if *view == a1_view)));
        assert!(sent.iter().any(|(_, _, m)| matches!(m, HostMsg::CloseCheck { view, .. } if *view == a2_view)));
    }

    #[test]
    fn workbench_w4_agent_manager_slot_default_sync_and_idle_policy_hot_link() {
        let mut engine = ShellEngine::new_workbench(PathBuf::from("/tmp/fy-w4-test"), Theme::builtin_light(), WorkbenchSaved::default());
        let mut session = MockSession::new();
        for (key, pid) in [("b/ws", "finyard.workspaces"), ("b/chat", "finyard.chat"), ("b/needs", "finyard.needs")] {
            session.events.push_back(Event::Changed(json!({
                "key": key,
                "id": pid,
                "name": pid,
                "kind": "ui",
                "state": "running",
                "generation": 1
            })));
            session.events.push_back(Event::Host(host::Event::Handshake {
                id: pid.into(),
                generation: 1,
                dir: PathBuf::from("/nonexistent"),
                close_check: false,
                ms: 0.0,
            }));
        }
        let mut sink = MockSink::default();
        engine.attach_session(session, &mut sink);
        engine.pump(&mut sink);

        // 1. 初始首屏不应预开 SLOT_AGENTS；切入 AgentManager 后按需打开并注入 context.mode == "agents"
        assert!(!engine.open.contains_key(&SLOT_AGENTS));
        engine.handle_command(ShellCommand::SwitchMainView(MainView::AgentManager), &mut sink).unwrap();
        assert!(engine.open.contains_key(&SLOT_AGENTS));
        {
            let ag_view = engine.open[&SLOT_AGENTS].view;
            let sent = engine.session.as_ref().unwrap().sent.borrow();
            assert!(sent.iter().any(|(id, _, m)| id == "finyard.workspaces"
                && matches!(m, HostMsg::ViewOpen { view, context: Some(ctx), .. } if *view == ag_view && ctx["mode"] == "agents")));
        }

        // 2. 插件发 default_backend_changed -> 主壳顶栏 default_backend 即时同步与清空
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.workspaces".into(),
            1,
            PluginMsg::Navigate {
                action: "default_backend_changed".into(),
                payload: json!({ "default_backend": "w4-demo" }),
            },
        ));
        engine.pump(&mut sink);
        assert_eq!(engine.workbench.default_backend.as_deref(), Some("w4-demo"));

        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.workspaces".into(),
            1,
            PluginMsg::Navigate {
                action: "default_backend_changed".into(),
                payload: json!({ "default_backend": J::Null }),
            },
        ));
        engine.pump(&mut sink);
        assert_eq!(engine.workbench.default_backend, None);

        // 3. 设置空闲回收档位 -> 主壳更新并经 _host_context 下发给 finyard.chat 热调用 set_policy
        engine.handle_command(ShellCommand::SetIdleStopSecs(1800), &mut sink).unwrap();
        assert_eq!(engine.workbench.idle_stop_secs, 1800);
        {
            let sent = engine.session.as_ref().unwrap().sent.borrow();
            assert!(sent.iter().any(|(id, _, m)| {
                id == "finyard.chat"
                    && matches!(m, HostMsg::Cb { name, args, .. }
                        if name == HOST_CONTEXT_CB && args[0]["action"] == "set_idle_stop" && args[0]["idle_stop_secs"] == 1800)
            }));
        }

        // 4. finyard.chat 回传 idle_policy_synced -> 同步壳层空闲档位
        engine.session.as_ref().unwrap().msgs.borrow_mut().push_back((
            "finyard.chat".into(),
            1,
            PluginMsg::Navigate {
                action: "idle_policy_synced".into(),
                payload: json!({ "idle_stop_secs": 3600 }),
            },
        ));
        engine.pump(&mut sink);
        assert_eq!(engine.workbench.idle_stop_secs, 3600);
    }
}
