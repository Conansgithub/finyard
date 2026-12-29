//! 固定桌面工作台纯逻辑状态机（零 GUI 依赖）。
//!
//! 负责：
//! - 固定逻辑槽位（`SLOT_*`）与默认/按需打开策略，复用 `ShellEngine::open` 的声明式生命周期；
//! - 主视图导航（[`MainView`]）、侧边栏状态（[`SidebarState`]）、终端停靠模式（[`TerminalDock`]）
//!   与当前工作区上下文（[`ActiveContext`]）；
//! - 几何排版（[`WorkbenchState::arrange`]）与 `layout.json` v2 持久化及旧版 v1 平滑迁移；
//! - 只读解析 `finyard.acp` 的 `agents.json` 摘要（严格遵循显式默认代理语义，绝不猜测首项）。

use std::collections::BTreeMap;
use std::path::Path;

use finyard_core::home;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::layout::{self, Divider, Rect};

/// 左侧固定边栏：工作区/会话树（`finyard.workspaces`）。
pub const SLOT_SIDEBAR: u64 = 1;
/// 右侧主对话流（`finyard.chat`）。
pub const SLOT_CHAT: u64 = 2;
/// 全局「待你拍板」队列（`finyard.needs`，后台常驻打开以实时同步红点）。
pub const SLOT_NEEDS: u64 = 3;
/// 工作区伴随终端区（`finyard.term`，展开后保活，收起不杀进程）。
pub const SLOT_TERM: u64 = 4;
/// 预留「代理管理」槽位（W4 正式填充）。
pub const SLOT_AGENTS: u64 = 5;
/// 收拢在「设置 → 插件管理」中的 `finyard.manager`（按需打开）。
pub const SLOT_SETTINGS_PLUGINS: u64 = 6;
/// 收拢在「设置 → 示例与调试」中的 `finyard.example`（仅点开时按需打开）。
pub const SLOT_SETTINGS_EXAMPLE: u64 = 7;
/// 按工作区扩展多终端标签的槽位起始编号（每个新建标签从 100 递增分配）。
pub const SLOT_TERM_BASE: u64 = 100;
/// 尚未绑定具体工作区时的默认终端标签组键。
pub const DEFAULT_TERM_GROUP: &str = "__default__";

/// 单个终端标签的元数据（槽位号、标签名、绑定目录）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermTab {
    pub slot: u64,
    pub title: String,
    pub cwd: Option<String>,
}

/// 单个工作区（按 `wt_id` 隔离）的终端标签组。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeTermGroup {
    pub tabs: Vec<TermTab>,
    pub active: usize,
    #[serde(default)]
    pub next_label: usize,
}

impl WorktreeTermGroup {
    pub fn active_tab(&self) -> Option<&TermTab> {
        self.tabs.get(self.active).or_else(|| self.tabs.first())
    }

    pub fn active_slot(&self) -> Option<u64> {
        self.active_tab().map(|t| t.slot)
    }
}

pub const PLUGIN_WORKSPACES: &str = "finyard.workspaces";
pub const PLUGIN_CHAT: &str = "finyard.chat";
pub const PLUGIN_NEEDS: &str = "finyard.needs";
pub const PLUGIN_TERM: &str = "finyard.term";
pub const PLUGIN_MANAGER: &str = "finyard.manager";
pub const PLUGIN_EXAMPLE: &str = "finyard.example";

/// 侧边栏默认宽度与拖拽夹紧区间（逻辑像素）。
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 264.0;
pub const SIDEBAR_MIN_WIDTH: f32 = 200.0;
pub const SIDEBAR_MAX_WIDTH: f32 = 420.0;

/// 侧边栏顶部「待你拍板」入口与底部「代理管理 / 设置」固底区的固定高度（逻辑像素）。
pub const SIDEBAR_TOP_HEIGHT: f32 = 46.0;
pub const SIDEBAR_FOOTER_HEIGHT: f32 = 48.0;

/// 右侧精简上下文顶栏高度（逻辑像素）。
pub const WORKBENCH_TOP_BAR_HEIGHT: f32 = 40.0;
/// 终端停靠区头栏高度（逻辑像素）。
pub const TERM_HEADER_HEIGHT: f32 = 34.0;
/// 侧边栏与终端停靠区的拖拽分隔条宽度/高度（逻辑像素）。
pub const WORKBENCH_DIVIDER_SIZE: f32 = 6.0;

/// 终端停靠比例默认值与合理夹紧区间（防止挤扁主舞台或终端）。
pub const TERM_BOTTOM_DEFAULT_RATIO: f32 = 0.34;
pub const TERM_RIGHT_DEFAULT_RATIO: f32 = 0.38;
pub const TERM_RATIO_MIN: f32 = 0.20;
pub const TERM_RATIO_MAX: f32 = 0.65;

/// 主舞台与终端停靠区的最小可见尺寸（逻辑像素）。
pub const STAGE_MIN_W: f32 = 280.0;
pub const STAGE_MIN_H: f32 = 180.0;
pub const TERM_MIN_W: f32 = 240.0;
pub const TERM_MIN_H: f32 = 140.0;

/// 全局空闲回收默认秒数（15 分钟）与标准 4 档预设（5 / 15 / 30 / 60 分钟，无“永不停”档）。
pub const IDLE_STOP_DEFAULT_SECS: u64 = 900;
pub const IDLE_STOP_PRESETS_SECS: [u64; 4] = [300, 900, 1800, 3600];

/// 设置页子标签。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsTab {
    #[default]
    General,
    Plugins,
    Example,
}

impl SettingsTab {
    pub const fn as_str(self) -> &'static str {
        match self {
            SettingsTab::General => "general",
            SettingsTab::Plugins => "plugins",
            SettingsTab::Example => "example",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            SettingsTab::General => "常规与回收",
            SettingsTab::Plugins => "插件管理",
            SettingsTab::Example => "示例与调试",
        }
    }
}

/// 右侧主舞台当前视图。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MainView {
    #[default]
    WorkspaceChat,
    NeedsQueue,
    AgentManager,
    Settings(SettingsTab),
}

impl MainView {
    /// 序列化与控制协议统一标识符。
    pub const fn key(self) -> &'static str {
        match self {
            MainView::WorkspaceChat => "workspace_chat",
            MainView::NeedsQueue => "needs_queue",
            MainView::AgentManager => "agent_manager",
            MainView::Settings(SettingsTab::General) => "settings:general",
            MainView::Settings(SettingsTab::Plugins) => "settings:plugins",
            MainView::Settings(SettingsTab::Example) => "settings:example",
        }
    }

    /// 兼容短名与标准键解析（用于控制协议与持久化读取）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chat" | "workspace_chat" | "workspace" => Some(MainView::WorkspaceChat),
            "needs" | "needs_queue" => Some(MainView::NeedsQueue),
            "agents" | "agent_manager" => Some(MainView::AgentManager),
            "settings" | "settings:general" | "general" => Some(MainView::Settings(SettingsTab::General)),
            "settings:plugins" | "plugins" => Some(MainView::Settings(SettingsTab::Plugins)),
            "settings:example" | "example" => Some(MainView::Settings(SettingsTab::Example)),
            _ => None,
        }
    }

    /// 顶栏中文展示标题。
    pub const fn title(self) -> &'static str {
        match self {
            MainView::WorkspaceChat => "工作区对话",
            MainView::NeedsQueue => "待你拍板",
            MainView::AgentManager => "代理管理",
            MainView::Settings(SettingsTab::General) => "设置 · 常规与回收",
            MainView::Settings(SettingsTab::Plugins) => "设置 · 插件管理",
            MainView::Settings(SettingsTab::Example) => "设置 · 示例与调试",
        }
    }

    /// 当前主视图直接承载的声明式逻辑槽位（常规设置由壳层原生绘制，返回 `None`）。
    pub const fn stage_slot(self) -> Option<u64> {
        match self {
            MainView::WorkspaceChat => Some(SLOT_CHAT),
            MainView::NeedsQueue => Some(SLOT_NEEDS),
            MainView::AgentManager => Some(SLOT_AGENTS),
            MainView::Settings(SettingsTab::General) => None,
            MainView::Settings(SettingsTab::Plugins) => Some(SLOT_SETTINGS_PLUGINS),
            MainView::Settings(SettingsTab::Example) => Some(SLOT_SETTINGS_EXAMPLE),
        }
    }
}

/// 终端停靠模式。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum TerminalDock {
    #[default]
    Collapsed,
    BottomDrawer {
        ratio: f32,
    },
    RightSplit {
        ratio: f32,
    },
}

impl TerminalDock {
    pub fn clamp_ratio(ratio: f32, fallback: f32) -> f32 {
        if ratio.is_finite() {
            ratio.clamp(TERM_RATIO_MIN, TERM_RATIO_MAX)
        } else {
            fallback
        }
    }

    pub fn clamped(self) -> Self {
        match self {
            TerminalDock::Collapsed => TerminalDock::Collapsed,
            TerminalDock::BottomDrawer { ratio } => TerminalDock::BottomDrawer {
                ratio: Self::clamp_ratio(ratio, TERM_BOTTOM_DEFAULT_RATIO),
            },
            TerminalDock::RightSplit { ratio } => TerminalDock::RightSplit {
                ratio: Self::clamp_ratio(ratio, TERM_RIGHT_DEFAULT_RATIO),
            },
        }
    }

    pub const fn is_open(self) -> bool {
        !matches!(self, TerminalDock::Collapsed)
    }

    pub const fn mode_key(self) -> &'static str {
        match self {
            TerminalDock::Collapsed => "collapsed",
            TerminalDock::BottomDrawer { .. } => "bottom",
            TerminalDock::RightSplit { .. } => "right",
        }
    }

    pub fn ratio(self) -> Option<f32> {
        match self {
            TerminalDock::Collapsed => None,
            TerminalDock::BottomDrawer { ratio } | TerminalDock::RightSplit { ratio } => Some(ratio),
        }
    }
}

/// 当前选中的工作区与会话上下文（为 W3 跨槽位联动与顶栏上下文条预留完整字段）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveContext {
    pub repo_root: Option<String>,
    pub wt_id: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub conv: Option<String>,
    pub active_agent: Option<String>,
}

impl ActiveContext {
    /// 生成顶栏简洁上下文标题；未绑定工作区时返回 `None`，由调用方回退到当前视图标题。
    pub fn display_title(&self) -> Option<String> {
        let base = self
            .repo_root
            .as_deref()
            .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.cwd
                    .as_deref()
                    .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                    .filter(|s| !s.is_empty())
            })
            .or(self.wt_id.as_deref().filter(|s| !s.is_empty()));

        match (base, self.branch.as_deref().filter(|s| !s.is_empty())) {
            (Some(name), Some(br)) => Some(format!("{name} · {br}")),
            (Some(name), None) => Some(name.to_string()),
            (None, Some(br)) => Some(br.to_string()),
            (None, None) => None,
        }
    }
}

/// 左侧固定边栏状态。
#[derive(Clone, Debug, PartialEq)]
pub struct SidebarState {
    pub width: f32,
    pub collapsed: bool,
    pub pending_needs_count: u64,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            width: SIDEBAR_DEFAULT_WIDTH,
            collapsed: false,
            pending_needs_count: 0,
        }
    }
}

impl SidebarState {
    pub fn clamp_width(width: f32) -> f32 {
        if width.is_finite() {
            width.clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
        } else {
            SIDEBAR_DEFAULT_WIDTH
        }
    }
}

/// 只读解析 `<root>/data/finyard.acp/agents.json` 得到的摘要（绝不修改文件、绝不猜默认首项）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentSummary {
    /// 仅当 `agents.json` 明确写了非空字符串 `default_backend` 时为 `Some`，严格遵守 `explicit-guide`。
    pub default_backend: Option<String>,
    /// 用户在 `agents.json` 中显式列出的自定义外部代理 ID 列表。
    pub custom_agents: Vec<String>,
    /// 用户是否在 `agents.json` 中显式停用了内置兜底 `freehand`。
    pub freehand_disabled: bool,
    /// `agents.json` 文件是否存在且成功解析。
    pub config_exists: bool,
}

/// 从 `<root>/data/finyard.acp/agents.json` 只读提取代理摘要。
pub fn read_agents_summary(root: &Path) -> AgentSummary {
    let path = root.join("data").join("finyard.acp").join("agents.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return AgentSummary::default();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return AgentSummary::default();
    };
    let default_backend = v
        .get("default_backend")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut custom_agents = Vec::new();
    let mut freehand_disabled = false;
    if let Some(arr) = v.get("agents").and_then(Value::as_array) {
        for item in arr {
            let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if id == "freehand" {
                freehand_disabled = !enabled;
            } else {
                custom_agents.push(id.to_string());
            }
        }
    }

    AgentSummary {
        default_backend,
        custom_agents,
        freehand_disabled,
        config_exists: true,
    }
}

/// 根据 `SLOT_NEEDS` 的 `PluginMsg::Ui` 声明式根节点提取 `header.badge` 红点数字（与核心事件互补）。
pub fn extract_needs_badge(root: &Value) -> Option<u64> {
    if root.get("type").and_then(Value::as_str) == Some("header") {
        let badge = root.get("badge").and_then(Value::as_str).unwrap_or("").trim();
        if badge.is_empty() {
            return Some(0);
        }
        return badge.parse::<u64>().ok();
    }
    if let Some(children) = root.get("children").and_then(Value::as_array) {
        for child in children {
            if let Some(n) = extract_needs_badge(child) {
                return Some(n);
            }
        }
    }
    None
}

/// 槽位对应的内置插件 ID（`SLOT_AGENTS` 复用 `finyard.workspaces` 声明式视图，不新增第 9 个进程）。
pub const fn slot_plugin_id(slot: u64) -> Option<&'static str> {
    match slot {
        SLOT_SIDEBAR => Some(PLUGIN_WORKSPACES),
        SLOT_CHAT => Some(PLUGIN_CHAT),
        SLOT_NEEDS => Some(PLUGIN_NEEDS),
        SLOT_TERM => Some(PLUGIN_TERM),
        SLOT_AGENTS => Some(PLUGIN_WORKSPACES),
        SLOT_SETTINGS_PLUGINS => Some(PLUGIN_MANAGER),
        SLOT_SETTINGS_EXAMPLE => Some(PLUGIN_EXAMPLE),
        s if s >= SLOT_TERM_BASE => Some(PLUGIN_TERM),
        _ => None,
    }
}

/// 固定工作台单次排版计算结果（全部坐标以全窗口左上角为 `(0, 0)`，单位为逻辑像素）。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkbenchLayout {
    pub window: Rect,
    pub sidebar_rect: Option<Rect>,
    pub sidebar_slot_rect: Option<Rect>,
    pub sidebar_divider: Option<Divider>,
    pub right_rect: Rect,
    pub top_bar_rect: Rect,
    pub content_rect: Rect,
    pub stage_rect: Rect,
    pub term_rect: Option<Rect>,
    pub term_content_rect: Option<Rect>,
    pub term_divider: Option<Divider>,
    /// 当前可见并应向 GPUI 占位绘制的声明式槽位及其内容矩形。
    pub visible_slots: Vec<(u64, Rect)>,
    /// 可拖拽分隔条列表（最多 2 条：侧边栏右缘、终端分隔条）。
    pub dividers: Vec<Divider>,
}

/// 固定工作台完整运行时状态。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkbenchState {
    pub main_view: MainView,
    pub terminal_dock: TerminalDock,
    pub sidebar: SidebarState,
    pub context: ActiveContext,
    /// 按工作区 `wt_id` 隔离的多终端标签组（无激活工作区时键为 `DEFAULT_TERM_GROUP`）。
    pub worktree_terms: BTreeMap<String, WorktreeTermGroup>,
    /// 下一个分配给新建终端标签的槽位号（从 `SLOT_TERM_BASE = 100` 递增）。
    pub next_term_slot: u64,
    /// 记录最近一次展开终端时使用的比例，供再次展开或切位复用。
    pub last_bottom_ratio: f32,
    pub last_right_ratio: f32,
    /// 终端一旦打开过，后续切到 `Collapsed` 也保持已建标签槽位存活不杀伪终端进程。
    pub term_ever_opened: bool,
    /// 「代理管理」是否已按需打开（复用 `finyard.workspaces` 的 `SLOT_AGENTS` 声明式视图）。
    pub agents_opened: bool,
    /// 「设置 → 插件管理」是否已按需打开。
    pub settings_plugins_opened: bool,
    /// 「设置 → 示例与调试」是否已按需打开（仅点开时创建视图）。
    pub settings_example_opened: bool,
    /// 全局空闲回收预设秒数（默认 900s = 15 分钟）。
    pub idle_stop_secs: u64,
    /// 显式默认代理名（严格只认显式设置，绝不猜测首项）。
    pub default_backend: Option<String>,
}

impl Default for WorkbenchState {
    fn default() -> Self {
        Self {
            main_view: MainView::WorkspaceChat,
            terminal_dock: TerminalDock::Collapsed,
            sidebar: SidebarState::default(),
            context: ActiveContext::default(),
            worktree_terms: BTreeMap::new(),
            next_term_slot: SLOT_TERM_BASE,
            last_bottom_ratio: TERM_BOTTOM_DEFAULT_RATIO,
            last_right_ratio: TERM_RIGHT_DEFAULT_RATIO,
            term_ever_opened: false,
            agents_opened: false,
            settings_plugins_opened: false,
            settings_example_opened: false,
            idle_stop_secs: IDLE_STOP_DEFAULT_SECS,
            default_backend: None,
        }
    }
}

impl WorkbenchState {
    /// 判断某逻辑槽位是否属于终端槽位（含兼容槽位 `SLOT_TERM` 与多标签槽位 `SLOT_TERM_BASE..`）。
    pub const fn is_term_slot(slot: u64) -> bool {
        slot == SLOT_TERM || slot >= SLOT_TERM_BASE
    }

    /// 从持久化快照构造运行态，自动按需标记已激活槽位。
    pub fn from_saved(saved: &WorkbenchSaved) -> Self {
        let mut st = Self {
            main_view: saved.main_view,
            terminal_dock: saved.terminal_dock.clamped(),
            sidebar: SidebarState {
                width: SidebarState::clamp_width(saved.sidebar_width),
                collapsed: saved.sidebar_collapsed,
                pending_needs_count: 0,
            },
            context: ActiveContext::default(),
            worktree_terms: BTreeMap::new(),
            next_term_slot: SLOT_TERM_BASE,
            last_bottom_ratio: match saved.terminal_dock {
                TerminalDock::BottomDrawer { ratio } => TerminalDock::clamp_ratio(ratio, TERM_BOTTOM_DEFAULT_RATIO),
                _ => TERM_BOTTOM_DEFAULT_RATIO,
            },
            last_right_ratio: match saved.terminal_dock {
                TerminalDock::RightSplit { ratio } => TerminalDock::clamp_ratio(ratio, TERM_RIGHT_DEFAULT_RATIO),
                _ => TERM_RIGHT_DEFAULT_RATIO,
            },
            term_ever_opened: saved.terminal_dock.is_open(),
            agents_opened: saved.main_view == MainView::AgentManager,
            settings_plugins_opened: saved.main_view == MainView::Settings(SettingsTab::Plugins),
            settings_example_opened: saved.main_view == MainView::Settings(SettingsTab::Example),
            idle_stop_secs: normalize_idle_stop(saved.idle_stop_secs),
            default_backend: None,
        };
        if st.terminal_dock.is_open() {
            st.ensure_active_term_tab();
        }
        st.mark_view_opened(saved.main_view);
        st
    }

    /// 当前激活工作区对应的终端标签组键。
    pub fn active_term_group_key(&self) -> String {
        self.context
            .wt_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_TERM_GROUP)
            .to_string()
    }

    pub fn active_term_group(&self) -> Option<&WorktreeTermGroup> {
        let key = self.active_term_group_key();
        self.worktree_terms.get(&key)
    }

    /// 当前工作区组的活跃终端标签（如有）。
    pub fn active_term_tab(&self) -> Option<&TermTab> {
        self.active_term_group().and_then(WorktreeTermGroup::active_tab)
    }

    /// 当前工作区组的活跃终端槽位号（如有）。
    pub fn active_term_slot(&self) -> Option<u64> {
        self.active_term_tab().map(|t| t.slot)
    }

    /// 查找指定槽位号对应的 `(group_key, TermTab)`。
    pub fn term_tab_info(&self, slot: u64) -> Option<(&str, &TermTab)> {
        for (key, grp) in &self.worktree_terms {
            if let Some(tab) = grp.tabs.iter().find(|t| t.slot == slot) {
                return Some((key.as_str(), tab));
            }
        }
        None
    }

    /// 列出全部工作区中所有保活的终端槽位号。
    pub fn all_term_slots(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for grp in self.worktree_terms.values() {
            for tab in &grp.tabs {
                out.push(tab.slot);
            }
        }
        out
    }

    /// 确保当前工作区组至少有 1 个终端标签；若为空则自动新建并绑定当前 `context.cwd`。
    pub fn ensure_active_term_tab(&mut self) -> u64 {
        let key = self.active_term_group_key();
        if let Some(slot) = self.worktree_terms.get(&key).and_then(WorktreeTermGroup::active_slot) {
            self.term_ever_opened = true;
            return slot;
        }
        self.open_term_tab(None).slot
    }

    /// 在当前工作区组新建一个同目录终端标签，切换到新标签并返回其描述。
    pub fn open_term_tab(&mut self, cwd: Option<String>) -> TermTab {
        let key = self.active_term_group_key();
        let slot = self.next_term_slot;
        self.next_term_slot = self.next_term_slot.saturating_add(1);
        let bound_cwd = cwd.or_else(|| self.context.cwd.clone());
        let grp = self.worktree_terms.entry(key).or_default();
        grp.next_label += 1;
        let title = format!("终端 {}", grp.next_label);
        let tab = TermTab { slot, title, cwd: bound_cwd };
        grp.tabs.push(tab.clone());
        grp.active = grp.tabs.len() - 1;
        self.term_ever_opened = true;
        tab
    }

    /// 在当前工作区组（或跨组定位）切换到指定终端标签槽位。
    pub fn switch_term_tab(&mut self, slot: u64) -> bool {
        let key = self.active_term_group_key();
        if let Some(grp) = self.worktree_terms.get_mut(&key)
            && let Some(idx) = grp.tabs.iter().position(|t| t.slot == slot)
        {
            grp.active = idx;
            return true;
        }
        for grp in self.worktree_terms.values_mut() {
            if let Some(idx) = grp.tabs.iter().position(|t| t.slot == slot) {
                grp.active = idx;
                return true;
            }
        }
        false
    }

    /// 在关闭确认通过后移除指定终端标签；返回 `(所属组键, 被删标签)`。
    pub fn remove_term_tab(&mut self, slot: u64) -> Option<(String, TermTab)> {
        let mut hit_key = None;
        for (key, grp) in &self.worktree_terms {
            if grp.tabs.iter().any(|t| t.slot == slot) {
                hit_key = Some(key.clone());
                break;
            }
        }
        let key = hit_key?;
        let grp = self.worktree_terms.get_mut(&key)?;
        let pos = grp.tabs.iter().position(|t| t.slot == slot)?;
        let removed = grp.tabs.remove(pos);
        if grp.tabs.is_empty() {
            grp.active = 0;
        } else if grp.active >= grp.tabs.len() {
            grp.active = grp.tabs.len() - 1;
        }
        Some((key, removed))
    }

    /// 切换当前工作区上下文：若终端已展开，自动切换到目标工作区的终端标签组（其余工作区终端后台保活）。
    pub fn select_context(&mut self, ctx: ActiveContext) {
        self.context = ctx;
        if self.terminal_dock.is_open() {
            self.ensure_active_term_tab();
        }
    }

    pub fn mark_view_opened(&mut self, view: MainView) {
        match view {
            MainView::AgentManager => self.agents_opened = true,
            MainView::Settings(SettingsTab::Plugins) => self.settings_plugins_opened = true,
            MainView::Settings(SettingsTab::Example) => self.settings_example_opened = true,
            _ => {}
        }
    }

    pub fn switch_main_view(&mut self, view: MainView) {
        self.main_view = view;
        self.mark_view_opened(view);
    }

    pub fn set_terminal_dock(&mut self, dock: TerminalDock) {
        let clamped = dock.clamped();
        match clamped {
            TerminalDock::Collapsed => {}
            TerminalDock::BottomDrawer { ratio } => {
                self.last_bottom_ratio = ratio;
                self.ensure_active_term_tab();
            }
            TerminalDock::RightSplit { ratio } => {
                self.last_right_ratio = ratio;
                self.ensure_active_term_tab();
            }
        }
        self.terminal_dock = clamped;
    }

    pub fn resize_sidebar(&mut self, width: f32) {
        self.sidebar.width = SidebarState::clamp_width(width);
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar.collapsed = !self.sidebar.collapsed;
    }

    pub fn set_sidebar_collapsed(&mut self, collapsed: bool) {
        self.sidebar.collapsed = collapsed;
    }

    /// 计算当前应当由 `ShellEngine::panes` 维护的活跃逻辑槽位表（包含常驻后台与全部工作区保活终端）。
    ///
    /// - 首次启动默认打开：`SLOT_SIDEBAR`（工作区树）、`SLOT_CHAT`（主对话流）、`SLOT_NEEDS`（后台红点监听）；
    /// - 绝不默认打开 `finyard.manager` 或 `finyard.example`；
    /// - 按工作区隔离的所有已开终端标签槽位（`SLOT_TERM_BASE..`）均保留在集合中，切换工作区或收起终端不发 `ViewClose`、不杀 PTY。
    pub fn desired_slots(&self) -> BTreeMap<u64, String> {
        let mut map = BTreeMap::new();
        map.insert(SLOT_SIDEBAR, PLUGIN_WORKSPACES.to_string());
        map.insert(SLOT_CHAT, PLUGIN_CHAT.to_string());
        map.insert(SLOT_NEEDS, PLUGIN_NEEDS.to_string());
        for grp in self.worktree_terms.values() {
            for tab in &grp.tabs {
                map.insert(tab.slot, PLUGIN_TERM.to_string());
            }
        }
        if self.agents_opened || self.main_view == MainView::AgentManager {
            map.insert(SLOT_AGENTS, PLUGIN_WORKSPACES.to_string());
        }
        if self.settings_plugins_opened || self.main_view == MainView::Settings(SettingsTab::Plugins) {
            map.insert(SLOT_SETTINGS_PLUGINS, PLUGIN_MANAGER.to_string());
        }
        if self.settings_example_opened || self.main_view == MainView::Settings(SettingsTab::Example) {
            map.insert(SLOT_SETTINGS_EXAMPLE, PLUGIN_EXAMPLE.to_string());
        }
        map
    }

    /// 根据全窗口逻辑尺寸计算每个区域及可见槽位的精确几何矩形。
    pub fn arrange(&self, window_size: (f32, f32)) -> WorkbenchLayout {
        let win_w = window_size.0.max(320.0);
        let win_h = window_size.1.max(240.0);
        let window = Rect {
            x: 0.0,
            y: 0.0,
            w: win_w,
            h: win_h,
        };

        let mut dividers = Vec::new();
        let (sidebar_rect, sidebar_slot_rect, sidebar_divider, right_x) = if self.sidebar.collapsed {
            (None, None, None, 0.0)
        } else {
            let max_sb = (win_w - STAGE_MIN_W - WORKBENCH_DIVIDER_SIZE).max(SIDEBAR_MIN_WIDTH);
            let sb_w = SidebarState::clamp_width(self.sidebar.width).min(max_sb).round();
            let sb_rect = Rect {
                x: 0.0,
                y: 0.0,
                w: sb_w,
                h: win_h,
            };
            let slot_h = (win_h - SIDEBAR_TOP_HEIGHT - SIDEBAR_FOOTER_HEIGHT).max(80.0);
            let sb_slot = Rect {
                x: 0.0,
                y: SIDEBAR_TOP_HEIGHT,
                w: sb_w,
                h: slot_h,
            };
            let sb_div = Divider {
                rect: Rect {
                    x: sb_w,
                    y: 0.0,
                    w: WORKBENCH_DIVIDER_SIZE,
                    h: win_h,
                },
                lr: true,
            };
            dividers.push(sb_div);
            (Some(sb_rect), Some(sb_slot), Some(sb_div), sb_w + WORKBENCH_DIVIDER_SIZE)
        };

        let right_w = (win_w - right_x).max(160.0);
        let right_rect = Rect {
            x: right_x,
            y: 0.0,
            w: right_w,
            h: win_h,
        };
        let top_bar_rect = Rect {
            x: right_x,
            y: 0.0,
            w: right_w,
            h: WORKBENCH_TOP_BAR_HEIGHT,
        };
        let content_rect = Rect {
            x: right_x,
            y: WORKBENCH_TOP_BAR_HEIGHT,
            w: right_w,
            h: (win_h - WORKBENCH_TOP_BAR_HEIGHT).max(120.0),
        };

        let (stage_rect, term_rect, term_content_rect, term_divider) = match self.terminal_dock.clamped() {
            TerminalDock::Collapsed => (content_rect, None, None, None),
            TerminalDock::BottomDrawer { ratio } => {
                let avail = (content_rect.h - WORKBENCH_DIVIDER_SIZE).max(80.0);
                let mut term_h = (avail * ratio).round();
                if avail >= STAGE_MIN_H + TERM_MIN_H {
                    term_h = term_h.clamp(TERM_MIN_H, avail - STAGE_MIN_H);
                } else {
                    term_h = term_h.clamp(40.0, (avail - 40.0).max(40.0));
                }
                let stage_h = (avail - term_h).max(40.0);
                let stage = Rect {
                    x: content_rect.x,
                    y: content_rect.y,
                    w: content_rect.w,
                    h: stage_h,
                };
                let div = Divider {
                    rect: Rect {
                        x: content_rect.x,
                        y: content_rect.y + stage_h,
                        w: content_rect.w,
                        h: WORKBENCH_DIVIDER_SIZE,
                    },
                    lr: false,
                };
                let term = Rect {
                    x: content_rect.x,
                    y: content_rect.y + stage_h + WORKBENCH_DIVIDER_SIZE,
                    w: content_rect.w,
                    h: term_h,
                };
                let term_content = Rect {
                    x: term.x,
                    y: term.y + TERM_HEADER_HEIGHT,
                    w: term.w,
                    h: (term.h - TERM_HEADER_HEIGHT).max(40.0),
                };
                dividers.push(div);
                (stage, Some(term), Some(term_content), Some(div))
            }
            TerminalDock::RightSplit { ratio } => {
                let avail = (content_rect.w - WORKBENCH_DIVIDER_SIZE).max(80.0);
                let mut term_w = (avail * ratio).round();
                if avail >= STAGE_MIN_W + TERM_MIN_W {
                    term_w = term_w.clamp(TERM_MIN_W, avail - STAGE_MIN_W);
                } else {
                    term_w = term_w.clamp(80.0, (avail - 80.0).max(80.0));
                }
                let stage_w = (avail - term_w).max(80.0);
                let stage = Rect {
                    x: content_rect.x,
                    y: content_rect.y,
                    w: stage_w,
                    h: content_rect.h,
                };
                let div = Divider {
                    rect: Rect {
                        x: content_rect.x + stage_w,
                        y: content_rect.y,
                        w: WORKBENCH_DIVIDER_SIZE,
                        h: content_rect.h,
                    },
                    lr: true,
                };
                let term = Rect {
                    x: content_rect.x + stage_w + WORKBENCH_DIVIDER_SIZE,
                    y: content_rect.y,
                    w: term_w,
                    h: content_rect.h,
                };
                let term_content = Rect {
                    x: term.x,
                    y: term.y + TERM_HEADER_HEIGHT,
                    w: term.w,
                    h: (term.h - TERM_HEADER_HEIGHT).max(40.0),
                };
                dividers.push(div);
                (stage, Some(term), Some(term_content), Some(div))
            }
        };

        let mut visible_slots = Vec::new();
        if let Some(sb_slot) = sidebar_slot_rect {
            visible_slots.push((SLOT_SIDEBAR, sb_slot));
        }
        if let Some(stage_slot) = self.main_view.stage_slot() {
            // 设置子页顶部保留 42px 子页切换条，槽位实际高度扣除此条
            let slot_rect = if matches!(self.main_view, MainView::Settings(_)) {
                const SETTINGS_TAB_BAR_H: f32 = 44.0;
                Rect {
                    x: stage_rect.x,
                    y: stage_rect.y + SETTINGS_TAB_BAR_H,
                    w: stage_rect.w,
                    h: (stage_rect.h - SETTINGS_TAB_BAR_H).max(80.0),
                }
            } else {
                stage_rect
            };
            visible_slots.push((stage_slot, slot_rect));
        }
        if let (Some(tc), Some(active_term)) = (term_content_rect, self.active_term_slot()) {
            visible_slots.push((active_term, tc));
        }

        WorkbenchLayout {
            window,
            sidebar_rect,
            sidebar_slot_rect,
            sidebar_divider,
            right_rect,
            top_bar_rect,
            content_rect,
            stage_rect,
            term_rect,
            term_content_rect,
            term_divider,
            visible_slots,
            dividers,
        }
    }

    /// 拖动终端分隔条到屏幕位置 `pos`（底抽屉为 y，右分屏为 x），自动夹紧更新比例。
    pub fn drag_terminal_divider(&mut self, window_size: (f32, f32), pos: f32) -> bool {
        let lay = self.arrange(window_size);
        let content = lay.content_rect;
        match self.terminal_dock {
            TerminalDock::Collapsed => false,
            TerminalDock::BottomDrawer { .. } => {
                let avail = (content.h - WORKBENCH_DIVIDER_SIZE).max(1.0);
                let term_h = (content.y + content.h) - (pos + WORKBENCH_DIVIDER_SIZE * 0.5);
                let ratio = TerminalDock::clamp_ratio(term_h / avail, TERM_BOTTOM_DEFAULT_RATIO);
                self.set_terminal_dock(TerminalDock::BottomDrawer { ratio });
                true
            }
            TerminalDock::RightSplit { .. } => {
                let avail = (content.w - WORKBENCH_DIVIDER_SIZE).max(1.0);
                let term_w = (content.x + content.w) - (pos + WORKBENCH_DIVIDER_SIZE * 0.5);
                let ratio = TerminalDock::clamp_ratio(term_w / avail, TERM_RIGHT_DEFAULT_RATIO);
                self.set_terminal_dock(TerminalDock::RightSplit { ratio });
                true
            }
        }
    }

    /// 导出可落盘的 `layout.json` v2 快照。
    pub fn to_saved(&self, window: (f32, f32), id: String) -> WorkbenchSaved {
        WorkbenchSaved {
            id,
            window,
            sidebar_width: SidebarState::clamp_width(self.sidebar.width),
            sidebar_collapsed: self.sidebar.collapsed,
            terminal_dock: self.terminal_dock.clamped(),
            main_view: self.main_view,
            idle_stop_secs: normalize_idle_stop(self.idle_stop_secs),
        }
    }
}

fn normalize_idle_stop(secs: u64) -> u64 {
    if IDLE_STOP_PRESETS_SECS.contains(&secs) {
        secs
    } else {
        IDLE_STOP_DEFAULT_SECS
    }
}

/// `layout.json` v2 持久化快照。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkbenchSaved {
    pub id: String,
    pub window: (f32, f32),
    pub sidebar_width: f32,
    pub sidebar_collapsed: bool,
    pub terminal_dock: TerminalDock,
    pub main_view: MainView,
    pub idle_stop_secs: u64,
}

impl Default for WorkbenchSaved {
    fn default() -> Self {
        Self {
            id: layout::new_layout_id(),
            window: (1440.0, 810.0),
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            sidebar_collapsed: false,
            terminal_dock: TerminalDock::Collapsed,
            main_view: MainView::WorkspaceChat,
            idle_stop_secs: IDLE_STOP_DEFAULT_SECS,
        }
    }
}

/// 读 `layout.json` 时的解析结果：区分原版 v2 与从旧版 v1 自动平滑迁移。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkbenchParsed {
    pub saved: WorkbenchSaved,
    pub migrated_from_v1: bool,
}

impl WorkbenchSaved {
    pub fn to_json(&self) -> Value {
        let term = match self.terminal_dock.clamped() {
            TerminalDock::Collapsed => json!({ "mode": "collapsed" }),
            TerminalDock::BottomDrawer { ratio } => json!({ "mode": "bottom", "ratio": ratio }),
            TerminalDock::RightSplit { ratio } => json!({ "mode": "right", "ratio": ratio }),
        };
        json!({
            "version": 2,
            "id": self.id,
            "window": { "w": self.window.0, "h": self.window.1 },
            "sidebar": {
                "width": SidebarState::clamp_width(self.sidebar_width),
                "collapsed": self.sidebar_collapsed,
            },
            "terminal_dock": term,
            "main_view": self.main_view.key(),
            "idle_stop_secs": normalize_idle_stop(self.idle_stop_secs),
        })
    }

    /// 解析 `layout.json`：支持 v2 完整还原与 v1 旧分屏配置平滑迁移（仅提取 `window` 宽高，绝不报错）。
    pub fn from_slice(bytes: &[u8]) -> Result<WorkbenchParsed, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("读不出来：{e}"))?;
        let version = v.get("version").and_then(Value::as_u64);
        match version {
            Some(2) => {
                let dim = |k: &str| {
                    v.get("window")
                        .and_then(|w| w.get(k))
                        .and_then(Value::as_f64)
                        .filter(|n| (320.0..=20000.0).contains(n))
                };
                let window = (dim("w").ok_or("window.w 不对")? as f32, dim("h").ok_or("window.h 不对")? as f32);
                let id = match v.get("id") {
                    None => layout::new_layout_id(),
                    Some(Value::String(s)) if layout::valid_layout_id(s) => s.clone(),
                    Some(x) => return Err(format!("布局号写得不对：{x}")),
                };
                let sidebar_width = v
                    .get("sidebar")
                    .and_then(|s| s.get("width"))
                    .and_then(Value::as_f64)
                    .map(|n| SidebarState::clamp_width(n as f32))
                    .unwrap_or(SIDEBAR_DEFAULT_WIDTH);
                let sidebar_collapsed = v.get("sidebar").and_then(|s| s.get("collapsed")).and_then(Value::as_bool).unwrap_or(false);
                let terminal_dock = match v.get("terminal_dock").and_then(|t| t.get("mode")).and_then(Value::as_str) {
                    Some("bottom") => {
                        let r = v
                            .get("terminal_dock")
                            .and_then(|t| t.get("ratio"))
                            .and_then(Value::as_f64)
                            .map_or(TERM_BOTTOM_DEFAULT_RATIO, |n| n as f32);
                        TerminalDock::BottomDrawer { ratio: r }.clamped()
                    }
                    Some("right") => {
                        let r = v
                            .get("terminal_dock")
                            .and_then(|t| t.get("ratio"))
                            .and_then(Value::as_f64)
                            .map_or(TERM_RIGHT_DEFAULT_RATIO, |n| n as f32);
                        TerminalDock::RightSplit { ratio: r }.clamped()
                    }
                    None | Some("collapsed") => TerminalDock::Collapsed,
                    Some(other) => return Err(format!("terminal_dock.mode 不认识：{other}")),
                };
                let main_view = match v.get("main_view").and_then(Value::as_str) {
                    None => MainView::WorkspaceChat,
                    Some(s) => MainView::parse(s).ok_or_else(|| format!("main_view 不认识：{s}"))?,
                };
                let idle_stop_secs = v
                    .get("idle_stop_secs")
                    .and_then(Value::as_u64)
                    .map(normalize_idle_stop)
                    .unwrap_or(IDLE_STOP_DEFAULT_SECS);
                Ok(WorkbenchParsed {
                    saved: WorkbenchSaved {
                        id,
                        window,
                        sidebar_width,
                        sidebar_collapsed,
                        terminal_dock,
                        main_view,
                        idle_stop_secs,
                    },
                    migrated_from_v1: false,
                })
            }
            Some(1) => {
                // 旧版 v1 分屏 layout.json：只提取窗口宽高平滑迁入默认固定工作台，绝不报“配置损坏”
                let (w, h, id) = if let Ok(v1) = layout::Saved::from_slice(bytes) {
                    (v1.window.0.clamp(320.0, 20000.0), v1.window.1.clamp(240.0, 20000.0), v1.id)
                } else {
                    let dim = |k: &str, fb: f32| {
                        v.get("window")
                            .and_then(|w| w.get(k))
                            .and_then(Value::as_f64)
                            .filter(|n| (320.0..=20000.0).contains(n))
                            .map_or(fb, |n| n as f32)
                    };
                    let id = v
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| layout::valid_layout_id(s))
                        .map_or_else(layout::new_layout_id, str::to_string);
                    (dim("w", 1440.0), dim("h", 810.0), id)
                };
                Ok(WorkbenchParsed {
                    saved: WorkbenchSaved {
                        id,
                        window: (w, h),
                        ..WorkbenchSaved::default()
                    },
                    migrated_from_v1: true,
                })
            }
            _ => Err(format!("版本不认识：{}", v.get("version").unwrap_or(&Value::Null))),
        }
    }
}

/// 读固定工作台 `layout.json` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct WorkbenchLoad {
    pub saved: WorkbenchSaved,
    pub notice: Option<String>,
    pub stuck: bool,
    pub migrated_from_v1: bool,
}

/// 加载 `layout.json`：支持 v2 完整恢复、v1 静默平滑迁移（不弹损坏提示）、坏文件改名留底。
pub fn load_workbench_with_status(root: &Path) -> WorkbenchLoad {
    let path = root.join("layout.json");
    let default = WorkbenchSaved::default();
    match home::load_or_set_aside(&path, WorkbenchSaved::from_slice) {
        Ok(Some(parsed)) => WorkbenchLoad {
            saved: parsed.saved,
            notice: None,
            stuck: false,
            migrated_from_v1: parsed.migrated_from_v1,
        },
        Ok(None) => WorkbenchLoad {
            saved: default,
            notice: None,
            stuck: false,
            migrated_from_v1: false,
        },
        Err(home::SetAside::Moved(bad)) => WorkbenchLoad {
            saved: default,
            notice: Some(format!("排法文件 layout.json 读不出来，原文件改名为 {}。这次用默认工作台布局。", bad.display())),
            stuck: false,
            migrated_from_v1: false,
        },
        Err(home::SetAside::Stuck(why)) => WorkbenchLoad {
            saved: default,
            notice: Some(format!(
                "排法文件 {} 读不出来，也没能改名留底（{why}）。这次用默认工作台布局，这次运行不存排法。",
                path.display()
            )),
            stuck: true,
            migrated_from_v1: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_slots_never_open_manager_or_example() {
        let st = WorkbenchState::default();
        assert_eq!(st.main_view, MainView::WorkspaceChat);
        assert_eq!(st.terminal_dock, TerminalDock::Collapsed);
        let slots = st.desired_slots();
        assert_eq!(slots.get(&SLOT_SIDEBAR).map(String::as_str), Some(PLUGIN_WORKSPACES));
        assert_eq!(slots.get(&SLOT_CHAT).map(String::as_str), Some(PLUGIN_CHAT));
        assert_eq!(slots.get(&SLOT_NEEDS).map(String::as_str), Some(PLUGIN_NEEDS));
        assert!(!slots.contains_key(&SLOT_TERM));
        assert!(!slots.contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!slots.contains_key(&SLOT_SETTINGS_EXAMPLE));
    }

    #[test]
    fn terminal_stays_alive_after_collapsing_and_ratios_are_clamped() {
        let mut st = WorkbenchState::default();
        st.set_terminal_dock(TerminalDock::BottomDrawer { ratio: 0.95 });
        assert_eq!(st.terminal_dock, TerminalDock::BottomDrawer { ratio: TERM_RATIO_MAX });
        let first_slot = st.active_term_slot().expect("首开终端应自动分配标签槽位");
        assert_eq!(first_slot, SLOT_TERM_BASE);
        assert!(st.desired_slots().contains_key(&first_slot));

        st.set_terminal_dock(TerminalDock::RightSplit { ratio: 0.05 });
        assert_eq!(st.terminal_dock, TerminalDock::RightSplit { ratio: TERM_RATIO_MIN });

        // 收起后已建终端标签继续保活在 desired_slots 中，但不进入 visible_slots
        st.set_terminal_dock(TerminalDock::Collapsed);
        assert!(st.desired_slots().contains_key(&first_slot));
        let lay = st.arrange((1440.0, 810.0));
        assert!(lay.term_rect.is_none());
        assert!(!lay.visible_slots.iter().any(|(id, _)| *id == first_slot));
    }

    #[test]
    fn per_worktree_terminal_groups_isolate_and_preserve_tabs() {
        let mut st = WorkbenchState::default();
        // 选中工作区 A 并展开终端 -> 槽位 100
        st.select_context(ActiveContext {
            repo_root: Some("/tmp/repo".into()),
            wt_id: Some("wt-a".into()),
            cwd: Some("/tmp/repo".into()),
            branch: Some("main".into()),
            ..Default::default()
        });
        st.set_terminal_dock(TerminalDock::BottomDrawer { ratio: 0.35 });
        let a1 = st.active_term_slot().unwrap();
        assert_eq!(a1, SLOT_TERM_BASE);
        let a2 = st.open_term_tab(None).slot;
        assert_eq!(a2, SLOT_TERM_BASE + 1);
        assert_eq!(st.active_term_slot(), Some(a2));
        assert_eq!(st.term_tab_info(a2).unwrap().1.cwd.as_deref(), Some("/tmp/repo"));

        // 切到工作区 B -> 自动切到 B 的标签组（槽位 102），工作区 A 的两个槽位后台保活
        st.select_context(ActiveContext {
            repo_root: Some("/tmp/repo".into()),
            wt_id: Some("wt-b".into()),
            cwd: Some("/tmp/repo-b".into()),
            branch: Some("feat/b".into()),
            ..Default::default()
        });
        let b1 = st.active_term_slot().unwrap();
        assert_eq!(b1, SLOT_TERM_BASE + 2);
        assert_eq!(st.term_tab_info(b1).unwrap().1.cwd.as_deref(), Some("/tmp/repo-b"));

        let desired = st.desired_slots();
        assert!(desired.contains_key(&a1) && desired.contains_key(&a2) && desired.contains_key(&b1));

        // 仅当前工作区 B 的活跃标签进入 visible_slots
        let lay = st.arrange((1440.0, 810.0));
        assert!(lay.visible_slots.iter().any(|(id, _)| *id == b1));
        assert!(!lay.visible_slots.iter().any(|(id, _)| *id == a1 || *id == a2));

        // 切回工作区 A -> 自动恢复 A 原先激活的标签 a2
        st.select_context(ActiveContext {
            repo_root: Some("/tmp/repo".into()),
            wt_id: Some("wt-a".into()),
            cwd: Some("/tmp/repo".into()),
            branch: Some("main".into()),
            ..Default::default()
        });
        assert_eq!(st.active_term_slot(), Some(a2));
        assert!(st.switch_term_tab(a1));
        assert_eq!(st.active_term_slot(), Some(a1));

        // 移除标签后自动回退到剩余标签
        let removed = st.remove_term_tab(a1).unwrap();
        assert_eq!(removed.0, "wt-a");
        assert_eq!(st.active_term_slot(), Some(a2));
    }

    #[test]
    fn settings_tabs_open_manager_and_example_lazily() {
        let mut st = WorkbenchState::default();
        st.switch_main_view(MainView::Settings(SettingsTab::General));
        assert!(!st.desired_slots().contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!st.desired_slots().contains_key(&SLOT_SETTINGS_EXAMPLE));

        st.switch_main_view(MainView::Settings(SettingsTab::Plugins));
        assert!(st.desired_slots().contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!st.desired_slots().contains_key(&SLOT_SETTINGS_EXAMPLE));

        st.switch_main_view(MainView::Settings(SettingsTab::Example));
        assert!(st.desired_slots().contains_key(&SLOT_SETTINGS_EXAMPLE));
    }

    #[test]
    fn arrange_workbench_handles_sidebar_and_both_terminal_docks() {
        let mut st = WorkbenchState::default();
        st.resize_sidebar(100.0);
        assert_eq!(st.sidebar.width, SIDEBAR_MIN_WIDTH);
        st.resize_sidebar(900.0);
        assert_eq!(st.sidebar.width, SIDEBAR_MAX_WIDTH);
        st.resize_sidebar(264.0);

        // 默认：左侧边栏 + 右侧主对话
        let l0 = st.arrange((1440.0, 810.0));
        assert_eq!(l0.sidebar_rect.unwrap().w, 264.0);
        assert_eq!(l0.right_rect.x, 264.0 + WORKBENCH_DIVIDER_SIZE);
        assert_eq!(l0.visible_slots.len(), 2);
        assert_eq!(l0.visible_slots[0].0, SLOT_SIDEBAR);
        assert_eq!(l0.visible_slots[1].0, SLOT_CHAT);

        // 底抽屉终端
        st.set_terminal_dock(TerminalDock::BottomDrawer { ratio: 0.35 });
        let term_slot = st.active_term_slot().unwrap();
        let l1 = st.arrange((1440.0, 810.0));
        assert!(l1.term_rect.is_some());
        assert!(!l1.term_divider.unwrap().lr);
        assert_eq!(l1.visible_slots.len(), 3);
        assert_eq!(l1.visible_slots[2].0, term_slot);
        assert!(l1.stage_rect.h >= STAGE_MIN_H);
        assert!(l1.term_rect.unwrap().h >= TERM_MIN_H);

        // 右分屏终端 + 折叠侧边栏
        st.set_terminal_dock(TerminalDock::RightSplit { ratio: 0.40 });
        st.toggle_sidebar();
        let l2 = st.arrange((1440.0, 810.0));
        assert!(l2.sidebar_rect.is_none());
        assert_eq!(l2.right_rect.x, 0.0);
        assert!(l2.term_divider.unwrap().lr);
        assert_eq!(l2.visible_slots.len(), 2);
        assert_eq!(l2.visible_slots[0].0, SLOT_CHAT);
        assert_eq!(l2.visible_slots[1].0, term_slot);
    }

    #[test]
    fn v2_roundtrip_and_v1_smooth_migration_without_error_notice() {
        let dir = std::env::temp_dir().join(format!("fy-wb-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. v2 完整序列化往返
        let saved = WorkbenchSaved {
            id: "wb123456".into(),
            window: (1440.0, 810.0),
            sidebar_width: 300.0,
            sidebar_collapsed: true,
            terminal_dock: TerminalDock::RightSplit { ratio: 0.42 },
            main_view: MainView::Settings(SettingsTab::Plugins),
            idle_stop_secs: 1800,
        };
        let bytes = serde_json::to_vec(&saved.to_json()).unwrap();
        let parsed = WorkbenchSaved::from_slice(&bytes).unwrap();
        assert!(!parsed.migrated_from_v1);
        assert_eq!(parsed.saved, saved);

        // 2. 旧版 v1 分屏 layout.json：自动提取窗口宽高迁入默认工作台，零错误提示
        let v1_json = json!({
            "version": 1,
            "id": "old01234",
            "next_pane": 3,
            "window": { "w": 1360.0, "h": 768.0 },
            "tree": {
                "split": "lr",
                "ratio": 0.5,
                "first": { "pane": 0 },
                "second": { "pane": 1 }
            },
            "panes": {
                "0": { "plugin": "finyard.manager" },
                "1": { "plugin": "finyard.term" }
            },
            "focused": 0
        });
        std::fs::write(dir.join("layout.json"), serde_json::to_vec(&v1_json).unwrap()).unwrap();
        let loaded = load_workbench_with_status(&dir);
        assert!(loaded.migrated_from_v1);
        assert!(loaded.notice.is_none(), "v1 迁移严禁弹损坏提示: {:?}", loaded.notice);
        assert!(!loaded.stuck);
        assert_eq!(loaded.saved.window, (1360.0, 768.0));
        assert_eq!(loaded.saved.id, "old01234");
        assert_eq!(loaded.saved.main_view, MainView::WorkspaceChat);
        assert_eq!(loaded.saved.terminal_dock, TerminalDock::Collapsed);

        // 3. 损坏文件：改名留底并给温和提示
        std::fs::write(dir.join("layout.json"), b"{broken").unwrap();
        let bad = load_workbench_with_status(&dir);
        assert!(bad.notice.as_deref().is_some_and(|s| s.contains("改名为")));
        assert!(!bad.migrated_from_v1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_needs_badge_and_read_agents_summary() {
        let tree_3 = json!({
            "type": "page",
            "children": [
                { "type": "header", "text": "待处理", "badge": "3" }
            ]
        });
        assert_eq!(extract_needs_badge(&tree_3), Some(3));
        let tree_0 = json!({
            "type": "page",
            "children": [
                { "type": "header", "text": "待处理", "badge": "" }
            ]
        });
        assert_eq!(extract_needs_badge(&tree_0), Some(0));

        // 校验 agents.json 摘要绝不猜首项作为默认代理
        let dir = std::env::temp_dir().join(format!("fy-wb-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let acp_dir = dir.join("data").join("finyard.acp");
        std::fs::create_dir_all(&acp_dir).unwrap();
        std::fs::write(
            acp_dir.join("agents.json"),
            serde_json::to_vec(&json!({
                "agents": [
                    { "id": "pi-acp", "command": "pi-acp" },
                    { "id": "freehand", "enabled": false }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let sum = read_agents_summary(&dir);
        assert!(sum.config_exists);
        assert_eq!(sum.default_backend, None, "未显式写 default_backend 时绝不能猜首项");
        assert_eq!(sum.custom_agents, vec!["pi-acp".to_string()]);
        assert!(sum.freehand_disabled);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
