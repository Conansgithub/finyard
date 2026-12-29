//! 声明式视图的持久状态与性能缓存层。
//!
//! 关键职责：
//! 1. 原生输入法（IME）安全：`InputState` / `TextareaState` 在 `PressEnter` 事件中严格检测 `is_composing()`，
//!    组字态按回车只确认候选词、绝不误发提交；多行输入框开启 `submit_on_enter(true)`，确保 `Enter` 提交、`Shift+Enter` 换行。
//! 2. 离树草稿与版本仲裁：通过 `synced_loads` / `synced_fills` 水位与 `DeclViewState::draft(key)` 双向同步，
//!    插件更新 `seq`/`offer` 或执行 `Take` 清空时单向写入控件且不回触发 `InputEvent::Change`。
//! 3. 懒加载 Markdown 缓存池（`MarkdownPool`）：按稳定渲染键缓存 `Entity<TextViewState>` 与原始文本快照，
//!    内容未变时零重解析；流式前缀追加走 `push_str` 增量解析；与 `MessageScroller` 虚拟化协作，只解析滚入视口的消息。
//! 4. 虚拟化对话流：对接 `gpui-kit` `MessageScrollerState`，500+ 条消息仅实例化视口附近行。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use finyard_plugin::decl::{Action as DeclAction, Kind, Node as DeclNode};
use finyard_shell::decl_state::{DeclViewState, PenState};
use finyard_shell::sink::CanvasFrameCommit;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::text::TextViewState;
use gpui_kit::{App, AppContext, Entity, ScrollHandle, SharedString, Subscription, Window, point, px};

use super::canvas::{CanvasMetrics, CanvasSurface};
use super::{DeclEventHandler, DeclUiEvent};
use crate::app::CanvasSummary;

/// 单个视图中 Markdown 缓存的最大条目数，防止超长会话无限增长。
const MAX_MARKDOWN_CACHE_ENTRIES: usize = 1024;

/// 供测试和诊断读取的声明式渲染缓存与同步统计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeclMetrics {
    /// 全量创建或重置 Markdown `TextViewState` 的次数。
    pub markdown_full_parses: u64,
    /// 流式前缀追加（`push_str`）次数。
    pub markdown_incremental_appends: u64,
    /// 缓存命中（零重解析）次数。
    pub markdown_cache_hits: u64,
    /// 因 IME 组字态被守卫拦截的回车次数。
    pub ime_enter_guards: u64,
}

/// 单行或多行原生输入框槽位句柄（可廉价克隆用于虚拟化子项渲染）。
#[derive(Clone)]
pub enum InputControl {
    Single(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl InputControl {
    pub fn value(&self, cx: &App) -> String {
        match self {
            Self::Single(s) => s.read(cx).value().to_string(),
            Self::Multi(s) => s.read(cx).value().to_string(),
        }
    }

    pub fn is_composing(&self, cx: &App) -> bool {
        match self {
            Self::Single(s) => s.read(cx).is_composing(),
            Self::Multi(s) => s.read(cx).is_composing(),
        }
    }

    pub fn set_value(&self, text: &str, window: &mut Window, cx: &mut App) {
        let owned = SharedString::from(text.to_string());
        match self {
            Self::Single(s) => s.update(cx, |st, cx| st.set_value(owned, window, cx)),
            Self::Multi(s) => s.update(cx, |st, cx| st.set_value(owned, window, cx)),
        }
    }

    pub fn set_placeholder(&self, placeholder: &str, window: &mut Window, cx: &mut App) {
        let owned = SharedString::from(placeholder.to_string());
        match self {
            Self::Single(s) => s.update(cx, |st, cx| st.set_placeholder(owned, window, cx)),
            Self::Multi(s) => s.update(cx, |st, cx| st.set_placeholder(owned, window, cx)),
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Single(s) => s.update(cx, |st, cx| st.focus(window, cx)),
            Self::Multi(s) => s.update(cx, |st, cx| st.focus(window, cx)),
        }
    }

    pub fn is_multiline(&self) -> bool {
        matches!(self, Self::Multi(_))
    }
}

/// 动态变化的输入框动作引用，供长期订阅回调读取最新节点上的 `change` / `submit` 动作。
#[derive(Default)]
struct InputActions {
    change: Option<DeclAction>,
    submit: Option<DeclAction>,
}

/// 单个 `input` 节点在当前视图中的持久状态。
pub struct InputSlot {
    pub control: InputControl,
    actions: Rc<RefCell<InputActions>>,
    synced_loads: i32,
    synced_fills: i32,
    last_placeholder: String,
    _sub: Subscription,
}

impl InputSlot {
    pub fn control(&self) -> &InputControl {
        &self.control
    }
}

/// 原地可编辑文字（`Kind::Text` 带 `act2`）的当前编辑状态。
pub struct InlineEditSession {
    pub key: String,
    pub state: Entity<InputState>,
    pub action: DeclAction,
    _sub: Subscription,
}

/// 列表滚动状态。
pub struct ListScrollSlot {
    pub handle: ScrollHandle,
    pub last_seq: i32,
    pub more_fired_for_len: usize,
}

/// 对话流虚拟化滚动状态。
pub struct FeedScrollSlot {
    pub state: Entity<MessageScrollerState>,
    pub last_seq: i32,
    pub last_len: usize,
    pub last_first_key: Option<String>,
    pub last_last_key: Option<String>,
    pub last_at_top: bool,
}

/// 缓存的一份已解析 Markdown `TextViewState`。
struct CachedMarkdown {
    source: String,
    state: Entity<TextViewState>,
    last_epoch: u64,
}

struct MarkdownPoolInner {
    entries: HashMap<String, CachedMarkdown>,
    epoch: u64,
}

/// 可克隆共享的懒加载 Markdown 解析缓存池，供常规树渲染与虚拟化 `MessageScroller` 视口闭包共用。
#[derive(Clone)]
pub struct MarkdownPool {
    inner: Rc<RefCell<MarkdownPoolInner>>,
    metrics: Rc<RefCell<DeclMetrics>>,
}

impl MarkdownPool {
    fn new(metrics: Rc<RefCell<DeclMetrics>>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(MarkdownPoolInner {
                entries: HashMap::new(),
                epoch: 0,
            })),
            metrics,
        }
    }

    /// 取得或更新缓存中的 `TextViewState`：
    /// - 文本完全一致：直接命中缓存返回（0 次重解析）；
    /// - 文本为流式前缀追加：调用 `push_str` 增量解析；
    /// - 首次或整段改写：创建或 `set_text` 全量解析。
    ///
    /// 在调用任何 GPUI `cx.new` / `entity.update` 前先释放 `RefCell` 借用，防止潜在重入 panic。
    pub fn get_or_parse(&self, cache_key: &str, text: &str, cx: &mut App) -> Entity<TextViewState> {
        enum Action {
            Hit(Entity<TextViewState>),
            Append(Entity<TextViewState>, String),
            Reset(Entity<TextViewState>),
            Miss(u64),
        }

        let action = {
            let mut inner = self.inner.borrow_mut();
            inner.epoch = inner.epoch.wrapping_add(1);
            let epoch = inner.epoch;

            if let Some(entry) = inner.entries.get_mut(cache_key) {
                entry.last_epoch = epoch;
                if entry.source == text {
                    Action::Hit(entry.state.clone())
                } else if text.starts_with(entry.source.as_str()) && !entry.source.is_empty() {
                    let delta = text[entry.source.len()..].to_string();
                    entry.source.push_str(&delta);
                    Action::Append(entry.state.clone(), delta)
                } else {
                    entry.source.clear();
                    entry.source.push_str(text);
                    Action::Reset(entry.state.clone())
                }
            } else {
                if inner.entries.len() >= MAX_MARKDOWN_CACHE_ENTRIES {
                    evict_oldest_markdown(&mut inner.entries, MAX_MARKDOWN_CACHE_ENTRIES / 4);
                }
                Action::Miss(epoch)
            }
        };

        match action {
            Action::Hit(state) => {
                self.metrics.borrow_mut().markdown_cache_hits += 1;
                state
            }
            Action::Append(state, delta) => {
                state.update(cx, |tv, cx| tv.push_str(&delta, cx));
                self.metrics.borrow_mut().markdown_incremental_appends += 1;
                state
            }
            Action::Reset(state) => {
                state.update(cx, |tv, cx| tv.set_text(text, cx));
                self.metrics.borrow_mut().markdown_full_parses += 1;
                state
            }
            Action::Miss(epoch) => {
                let state = cx.new(|cx| TextViewState::markdown(text, cx));
                self.metrics.borrow_mut().markdown_full_parses += 1;
                self.inner.borrow_mut().entries.insert(
                    cache_key.to_string(),
                    CachedMarkdown {
                        source: text.to_string(),
                        state: state.clone(),
                        last_epoch: epoch,
                    },
                );
                state
            }
        }
    }

    pub fn cached(&self, cache_key: &str) -> Option<Entity<TextViewState>> {
        self.inner.borrow().entries.get(cache_key).map(|e| e.state.clone())
    }

    pub fn len(&self) -> usize {
        self.inner.borrow().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.borrow().entries.is_empty()
    }
}

fn evict_oldest_markdown(map: &mut HashMap<String, CachedMarkdown>, count: usize) {
    let mut keys: Vec<(String, u64)> = map.iter().map(|(k, v)| (k.clone(), v.last_epoch)).collect();
    keys.sort_by_key(|(_, ep)| *ep);
    for (k, _) in keys.into_iter().take(count) {
        map.remove(&k);
    }
}

/// 单视图声明式状态与缓存容器（按 `view: u64` 隔离）。
pub struct ViewDeclCache {
    pub pane_id: u64,
    pub view: u64,
    pub inputs: HashMap<String, InputSlot>,
    pub canvases: HashMap<String, Entity<CanvasSurface>>,
    pub lists: HashMap<String, ListScrollSlot>,
    pub logs: HashMap<String, (ScrollHandle, i32, usize)>,
    pub feed_scroller: Option<FeedScrollSlot>,
    pub inline_edit: RefCell<Option<InlineEditSession>>,
    /// 当插件未给 `fold` 配 `act` 时的本地折叠覆盖态。
    pub local_folds: Rc<RefCell<HashMap<String, bool>>>,
    pub markdown: MarkdownPool,
    metrics: Rc<RefCell<DeclMetrics>>,
    auto_focused_keys: HashSet<String>,
    auto_focused_canvases: HashSet<String>,
}

impl ViewDeclCache {
    fn new(pane_id: u64, view: u64, metrics: Rc<RefCell<DeclMetrics>>) -> Self {
        Self {
            pane_id,
            view,
            inputs: HashMap::new(),
            canvases: HashMap::new(),
            lists: HashMap::new(),
            logs: HashMap::new(),
            feed_scroller: None,
            inline_edit: RefCell::new(None),
            local_folds: Rc::new(RefCell::new(HashMap::new())),
            markdown: MarkdownPool::new(metrics.clone()),
            metrics,
            auto_focused_keys: HashSet::new(),
            auto_focused_canvases: HashSet::new(),
        }
    }

    /// 取得或更新缓存中的 `TextViewState`。内容完全一致时零重解析直接复用。
    pub fn markdown_state(&self, cache_key: &str, text: &str, cx: &mut App) -> Entity<TextViewState> {
        self.markdown.get_or_parse(cache_key, text, cx)
    }

    /// 拷贝一份只读输入框控件映射，供虚拟化 `MessageScroller` 内的卡片输入节点直接复用。
    pub fn input_controls_snapshot(&self) -> HashMap<String, InputControl> {
        self.inputs.iter().map(|(k, v)| (k.clone(), v.control.clone())).collect()
    }

    /// 拷贝一份只读画布表面实体映射，供虚拟化 `MessageScroller` 内的画布节点直接复用。
    pub fn canvas_surfaces_snapshot(&self) -> HashMap<String, Entity<CanvasSurface>> {
        self.canvases.clone()
    }

    /// 查找当前视图内某个 `canvas` 表面实体（供渲染与测试直接访问）。
    pub fn canvas_surface(&self, key: &str) -> Option<&Entity<CanvasSurface>> {
        self.canvases.get(key)
    }

    /// 释放本视图持有的全部 `RenderImage`（关闭/切走插件或回收视图前必须调用）。
    pub fn release_all_canvases(&self, mut window: Option<&mut Window>, cx: &mut App) {
        for surf in self.canvases.values() {
            surf.update(cx, |s, cx| s.release_image(window.as_deref_mut(), cx));
        }
    }

    /// 将本视图已有像素缓冲的画布重新生成 GPU 纹理（切回隐藏标签时秒级重绘）。
    pub fn ensure_all_canvases(&self, window: &mut Window, cx: &mut App) {
        for surf in self.canvases.values() {
            surf.update(cx, |s, cx| s.ensure_image(window, cx));
        }
    }

    /// 开始编辑某个带原地改名动作的 `Kind::Text`。
    pub fn begin_inline_edit(&self, key: String, initial: String, action: DeclAction, on_event: DeclEventHandler, window: &mut Window, cx: &mut App) {
        let state = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        let pane_id = self.pane_id;
        let view = self.view;
        let act_enter = action.clone();
        let metrics = self.metrics.clone();
        let on_event_sub = on_event.clone();
        let sub = window.subscribe(&state, cx, move |input, ev, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = ev {
                if input.read(cx).is_composing() {
                    metrics.borrow_mut().ime_enter_guards += 1;
                    return;
                }
                let text = input.read(cx).value().to_string();
                on_event_sub(
                    DeclUiEvent::Action {
                        pane_id,
                        view,
                        action: act_enter.clone(),
                        extra_text: Some(text),
                        sync_input: None,
                    },
                    window,
                    cx,
                );
            }
        });
        let st_focus = state.clone();
        window.defer(cx, move |window, cx| {
            st_focus.update(cx, |st, cx| st.focus(window, cx));
        });
        *self.inline_edit.borrow_mut() = Some(InlineEditSession { key, state, action, _sub: sub });
    }

    /// 取消或关闭当前原地编辑。
    pub fn cancel_inline_edit(&self) -> bool {
        self.inline_edit.borrow_mut().take().is_some()
    }

    /// 切换本地折叠态（用于无 `act` 回调的 `Fold` 节点）。
    pub fn toggle_local_fold(&self, key: &str, default_open: bool) {
        let mut map = self.local_folds.borrow_mut();
        let cur = map.get(key).copied().unwrap_or(default_open);
        map.insert(key.to_string(), !cur);
    }

    /// 读取 `Fold` 节点当前是否展开（优先尊重带 `act` 的插件树状态）。
    pub fn is_fold_open(&self, node: &DeclNode) -> bool {
        if node.act.is_some() {
            node.on
        } else {
            self.local_folds.borrow().get(&node.key).copied().unwrap_or(node.on)
        }
    }

    /// 查找当前视图内某个 `input` 槽位（供测试或调试直接访问原生 `InputState` / `TextareaState`）。
    pub fn input_slot(&self, key: &str) -> Option<&InputSlot> {
        self.inputs.get(key)
    }

    /// 查找已缓存的 Markdown `TextViewState`（供测试验证选区与内容）。
    pub fn cached_markdown_state(&self, cache_key: &str) -> Option<Entity<TextViewState>> {
        self.markdown.cached(cache_key)
    }
}

/// 跨全部视图的声明式状态宿主，挂在 `FinyardApp` 上。
pub struct DeclHost {
    views: HashMap<u64, ViewDeclCache>,
    metrics: Rc<RefCell<DeclMetrics>>,
    canvas_metrics: Rc<RefCell<CanvasMetrics>>,
}

impl Default for DeclHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DeclHost {
    pub fn new() -> Self {
        Self {
            views: HashMap::new(),
            metrics: Rc::new(RefCell::new(DeclMetrics::default())),
            canvas_metrics: Rc::new(RefCell::new(CanvasMetrics::default())),
        }
    }

    pub fn view(&self, view: u64) -> Option<&ViewDeclCache> {
        self.views.get(&view)
    }

    pub fn view_mut(&mut self, view: u64) -> Option<&mut ViewDeclCache> {
        self.views.get_mut(&view)
    }

    pub fn metrics(&self) -> DeclMetrics {
        *self.metrics.borrow()
    }

    pub fn reset_metrics(&self) {
        *self.metrics.borrow_mut() = DeclMetrics::default();
    }

    pub fn canvas_metrics(&self) -> CanvasMetrics {
        *self.canvas_metrics.borrow()
    }

    pub fn reset_canvas_metrics(&self) {
        *self.canvas_metrics.borrow_mut() = CanvasMetrics::default();
    }

    /// 将一帧共享内存画布行条带提交应用到对应 [`CanvasSurface`]，自动替换并 `drop_image` 旧帧。
    pub fn apply_canvas_commit(&mut self, commit: CanvasFrameCommit, window: &mut Window, cx: &mut App) -> Option<CanvasSummary> {
        self.apply_canvas_commit_for_visibility(commit, true, window, cx)
    }

    /// 按可见性应用画布提交：不可见视图仅更新 CPU 后备缓冲且不占用 GPU 纹理。
    pub fn apply_canvas_commit_for_visibility(&mut self, commit: CanvasFrameCommit, visible: bool, window: &mut Window, cx: &mut App) -> Option<CanvasSummary> {
        let surface = self.views.get(&commit.view)?.canvases.get(&commit.name)?.clone();
        Some(surface.update(cx, |s, cx| s.apply_commit_with_visibility(commit, visible, window, cx)))
    }

    /// 同步全部视图的 GPU 纹理可见性：非当前可见视图立即 `cx.drop_image` 释放显存，
    /// 当前可见视图按需从后备缓冲秒级重建纹理，保持单可见画布 `live_images <= 1`。
    pub fn sync_canvas_visibility(&self, visible_views: &HashSet<u64>, window: &mut Window, cx: &mut App) {
        for (view_id, cache) in &self.views {
            if !visible_views.contains(view_id) {
                cache.release_all_canvases(Some(window), cx);
            }
        }
        for (view_id, cache) in &self.views {
            if visible_views.contains(view_id) {
                cache.ensure_all_canvases(window, cx);
            }
        }
    }

    /// 检查当前窗口焦点是否落在某块画布上（可选仅检查指定 `view`），若是则返回 `true`。
    pub fn has_focused_canvas(&self, only_view: Option<u64>, window: &Window, cx: &App) -> bool {
        match only_view {
            Some(v) => self.views.get(&v).is_some_and(|c| c.canvases.values().any(|s| s.read(cx).is_focused(window))),
            None => self.views.values().any(|c| c.canvases.values().any(|s| s.read(cx).is_focused(window))),
        }
    }

    /// 显式释放全部视图当前持有的画布纹理（窗口关闭或退出前调用）。
    pub fn release_all_canvases(&self, mut window: Option<&mut Window>, cx: &mut App) {
        for cache in self.views.values() {
            cache.release_all_canvases(window.as_deref_mut(), cx);
        }
    }

    /// 清除已关闭视图的缓存与实体，并同步显式释放其全部画布 `RenderImage`，防止 Metal 纹理图集泄漏。
    pub fn gc(&mut self, active_views: &HashSet<u64>, mut window: Option<&mut Window>, cx: &mut App) {
        let stale_views: Vec<u64> = self.views.keys().copied().filter(|v| !active_views.contains(v)).collect();
        for v in stale_views {
            if let Some(cache) = self.views.remove(&v) {
                cache.release_all_canvases(window.as_deref_mut(), cx);
            }
        }
    }

    /// 在每次树更新或渲染前同步单个声明式视图的全部交互状态（含共享内存画布实体）。
    #[allow(clippy::too_many_arguments)]
    pub fn sync_view(
        &mut self,
        pane_id: u64,
        view: u64,
        decl: &mut DeclViewState,
        allow_auto_focus: bool,
        refocus_key: Option<&str>,
        on_event: &DeclEventHandler,
        window: &mut Window,
        cx: &mut App,
    ) {
        let metrics = self.metrics.clone();
        let canvas_metrics = self.canvas_metrics.clone();
        let cache = self.views.entry(view).or_insert_with(|| ViewDeclCache::new(pane_id, view, metrics.clone()));
        cache.pane_id = pane_id;

        // 收集当前树里和消息流里所有存活的 input / canvas / list / log 节点及 feed 节点 seq。
        let mut live_inputs: Vec<InputNodeSpec> = Vec::new();
        let mut live_canvases: Vec<(String, bool)> = Vec::new();
        let mut live_lists: Vec<(String, i32)> = Vec::new();
        let mut live_logs: Vec<(String, i32, usize)> = Vec::new();
        let mut live_keys: HashSet<String> = HashSet::new();
        let mut feed_seq: i32 = 0;

        if let Some(page) = &decl.page {
            collect_live_nodes(
                page,
                &mut live_inputs,
                &mut live_canvases,
                &mut live_lists,
                &mut live_logs,
                &mut live_keys,
                &mut feed_seq,
            );
        }
        if let Some(feed) = &decl.feed {
            for row in &feed.rows {
                collect_live_nodes(
                    row,
                    &mut live_inputs,
                    &mut live_canvases,
                    &mut live_lists,
                    &mut live_logs,
                    &mut live_keys,
                    &mut feed_seq,
                );
            }
        }

        // 若正在原地编辑的 Text 节点已从树中消失，自动收起编辑态。
        let drop_inline_edit = cache.inline_edit.borrow().as_ref().is_some_and(|ed| !live_keys.contains(&ed.key));
        if drop_inline_edit {
            *cache.inline_edit.borrow_mut() = None;
        }

        // 同步所有 Input / Textarea 状态与离树草稿、seq/offer 水位及自动聚焦。
        let mut seen_input_keys = HashSet::with_capacity(live_inputs.len());
        let mut focus_target: Option<String> = None;

        for spec in live_inputs {
            seen_input_keys.insert(spec.key.clone());
            let draft_snap = decl.draft(&spec.key).cloned();
            let draft_text = draft_snap.as_ref().map_or(spec.value.as_str(), |d| d.text.as_str());
            let draft_loads = draft_snap.as_ref().map_or(0, |d| d.loads);
            let draft_fills = draft_snap.as_ref().map_or(0, |d| d.fills);

            let need_recreate = cache.inputs.get(&spec.key).is_none_or(|slot| slot.control.is_multiline() != spec.multiline);

            if need_recreate {
                let slot = create_input_slot(
                    pane_id,
                    view,
                    &spec,
                    draft_text,
                    draft_loads,
                    draft_fills,
                    on_event.clone(),
                    metrics.clone(),
                    window,
                    cx,
                );
                cache.inputs.insert(spec.key.clone(), slot);
                if spec.auto_focus && !cache.auto_focused_keys.contains(&spec.key) {
                    cache.auto_focused_keys.insert(spec.key.clone());
                    focus_target = Some(spec.key.clone());
                }
            } else if let Some(slot) = cache.inputs.get_mut(&spec.key) {
                {
                    let mut acts = slot.actions.borrow_mut();
                    acts.change = spec.act.clone();
                    acts.submit = spec.act2.clone();
                }
                if slot.last_placeholder != spec.placeholder {
                    slot.control.set_placeholder(&spec.placeholder, window, cx);
                    slot.last_placeholder = spec.placeholder.clone();
                }
                if slot.synced_loads != draft_loads || slot.synced_fills != draft_fills {
                    if slot.control.value(cx) != draft_text {
                        slot.control.set_value(draft_text, window, cx);
                    }
                    slot.synced_loads = draft_loads;
                    slot.synced_fills = draft_fills;
                }
                if spec.auto_focus && !cache.auto_focused_keys.contains(&spec.key) {
                    cache.auto_focused_keys.insert(spec.key.clone());
                    focus_target = Some(spec.key.clone());
                }
            }
        }

        // 离开当前树的输入框从实体表移除，草稿仍安全保存在 `DeclViewState` 中（最多 32 条）。
        cache.inputs.retain(|k, _| seen_input_keys.contains(k));
        cache.auto_focused_keys.retain(|k| seen_input_keys.contains(k));

        // 同步所有共享内存画布实体：更新光标 `PenState`，移除离树画布时显式释放旧 `RenderImage`。
        let pen_map: HashMap<String, PenState> = decl.canvases().into_iter().map(|(k, p, _)| (k, p)).collect();
        let mut seen_canvas_keys = HashSet::with_capacity(live_canvases.len());
        let mut canvas_focus_target: Option<String> = None;

        for (key, auto_focus) in live_canvases {
            seen_canvas_keys.insert(key.clone());
            let pen = pen_map.get(&key).copied().unwrap_or_default();
            if let Some(existing) = cache.canvases.get(&key) {
                existing.update(cx, |s, _| s.sync_meta(pane_id, pen, on_event.clone()));
            } else {
                let surface = cx.new(|cx| CanvasSurface::new(pane_id, view, key.clone(), pen, on_event.clone(), canvas_metrics.clone(), window, cx));
                cache.canvases.insert(key.clone(), surface);
            }
            if auto_focus && allow_auto_focus && !cache.auto_focused_canvases.contains(&key) {
                cache.auto_focused_canvases.insert(key.clone());
                canvas_focus_target = Some(key);
            }
        }

        let stale_canvases: Vec<String> = cache.canvases.keys().filter(|k| !seen_canvas_keys.contains(*k)).cloned().collect();
        for key in stale_canvases {
            if let Some(surface) = cache.canvases.remove(&key) {
                surface.update(cx, |s, cx| s.release_image(Some(window), cx));
            }
        }
        cache.auto_focused_canvases.retain(|k| seen_canvas_keys.contains(k));

        // 显式重聚焦优先于首次自动聚焦（支持 Input 与 Canvas 双向仲裁，通过 defer 避开 FinyardApp update 重入）。
        let final_focus = refocus_key
            .map(str::to_string)
            .or_else(|| allow_auto_focus.then_some(focus_target).flatten())
            .or(canvas_focus_target);
        if let Some(target_key) = final_focus {
            if let Some(slot) = cache.inputs.get(&target_key) {
                let ctrl = slot.control.clone();
                window.defer(cx, move |window, cx| {
                    ctrl.focus(window, cx);
                });
            } else if let Some(surface) = cache.canvases.get(&target_key) {
                let surf = surface.clone();
                window.defer(cx, move |window, cx| {
                    let handle = surf.read(cx).focus_handle().clone();
                    window.focus(&handle, cx);
                });
            }
        }

        // 同步 List 滚动槽位：seq 变化时回到顶部并重置 `more` 触发水位。
        let mut seen_list_keys = HashSet::with_capacity(live_lists.len());
        for (key, seq) in live_lists {
            seen_list_keys.insert(key.clone());
            let entry = cache.lists.entry(key).or_insert_with(|| ListScrollSlot {
                handle: ScrollHandle::new(),
                last_seq: seq,
                more_fired_for_len: 0,
            });
            if entry.last_seq != seq {
                entry.last_seq = seq;
                entry.more_fired_for_len = 0;
                entry.handle.set_offset(point(px(0.0), px(0.0)));
            }
        }
        cache.lists.retain(|k, _| seen_list_keys.contains(k));

        // 同步 Log 滚动槽位。
        let mut seen_log_keys = HashSet::with_capacity(live_logs.len());
        for (key, seq, len) in live_logs {
            seen_log_keys.insert(key.clone());
            let entry = cache.logs.entry(key).or_insert_with(|| (ScrollHandle::new(), seq, len));
            entry.1 = seq;
            entry.2 = len;
        }
        cache.logs.retain(|k, _| seen_log_keys.contains(k));

        // 同步 Feed 虚拟化 MessageScrollerState。
        let mut feed_at_top_update: Option<(String, bool)> = None;
        if let Some(feed) = &decl.feed {
            let len = feed.rows.len();
            let first_key = feed.rows.first().map(|r| r.key.clone());
            let last_key = feed.rows.last().map(|r| r.key.clone());
            match &mut cache.feed_scroller {
                None => {
                    let scroller = cx.new(|cx| MessageScrollerState::new(len, cx));
                    if len > 0 {
                        scroller.update(cx, |st, cx| st.scroll_to_end(cx));
                    }
                    cache.feed_scroller = Some(FeedScrollSlot {
                        state: scroller,
                        last_seq: feed_seq,
                        last_len: len,
                        last_first_key: first_key,
                        last_last_key: last_key,
                        last_at_top: len == 0,
                    });
                }
                Some(slot) => {
                    if slot.last_seq != feed_seq {
                        slot.state.update(cx, |st, cx| {
                            st.reset(len, cx);
                            if len > 0 {
                                st.scroll_to_end(cx);
                            }
                        });
                    } else if len != slot.last_len {
                        if len > slot.last_len && slot.last_len > 0 && first_key == slot.last_first_key {
                            let delta = len - slot.last_len;
                            slot.state.update(cx, |st, cx| {
                                st.append(delta, cx);
                            });
                        } else if len > slot.last_len && slot.last_len > 0 && last_key == slot.last_last_key {
                            let delta = len - slot.last_len;
                            slot.state.update(cx, |st, cx| {
                                st.prepend(delta, cx);
                            });
                        } else {
                            let was_scrolled_up = slot.state.read(cx).is_scrolled_up();
                            slot.state.update(cx, |st, cx| {
                                st.reset(len, cx);
                                if !was_scrolled_up && len > 0 {
                                    st.scroll_to_end(cx);
                                }
                            });
                        }
                    } else if first_key != slot.last_first_key || last_key != slot.last_last_key {
                        let was_scrolled_up = slot.state.read(cx).is_scrolled_up();
                        slot.state.update(cx, |st, cx| {
                            st.reset(len, cx);
                            if !was_scrolled_up && len > 0 {
                                st.scroll_to_end(cx);
                            }
                        });
                    }
                    slot.last_seq = feed_seq;
                    slot.last_len = len;
                    slot.last_first_key = first_key;
                    slot.last_last_key = last_key;

                    let at_top = len == 0 || slot.state.read(cx).logical_scroll_top().item_ix == 0;
                    if at_top != slot.last_at_top {
                        slot.last_at_top = at_top;
                        feed_at_top_update = Some((feed.key.clone(), at_top));
                    }
                }
            }
        } else {
            cache.feed_scroller = None;
        }
        if let Some((fkey, at_top)) = feed_at_top_update {
            decl.set_feed_at_top(&fkey, at_top);
        }
    }
}

struct InputNodeSpec {
    key: String,
    placeholder: String,
    value: String,
    multiline: bool,
    max_lines: usize,
    auto_focus: bool,
    act: Option<DeclAction>,
    act2: Option<DeclAction>,
}

fn collect_live_nodes(
    node: &DeclNode,
    inputs: &mut Vec<InputNodeSpec>,
    canvases: &mut Vec<(String, bool)>,
    lists: &mut Vec<(String, i32)>,
    logs: &mut Vec<(String, i32, usize)>,
    live_keys: &mut HashSet<String>,
    feed_seq: &mut i32,
) {
    live_keys.insert(node.key.clone());
    match node.kind {
        Kind::Input => {
            let multiline = node.lines > 0;
            let max_lines = if multiline { (node.lines as usize).clamp(2, 10) } else { 1 };
            inputs.push(InputNodeSpec {
                key: node.key.clone(),
                placeholder: node.text.clone(),
                value: node.value.clone(),
                multiline,
                max_lines,
                auto_focus: node.on,
                act: node.act.clone(),
                act2: node.act2.clone(),
            });
        }
        Kind::Canvas => {
            canvases.push((node.key.clone(), node.on));
        }
        Kind::List => {
            lists.push((node.key.clone(), node.seq));
        }
        Kind::Log => {
            logs.push((node.key.clone(), node.seq, node.log.len()));
        }
        Kind::Feed => {
            *feed_seq = node.seq;
        }
        _ => {}
    }
    for kid in &node.kids {
        collect_live_nodes(kid, inputs, canvases, lists, logs, live_keys, feed_seq);
    }
}

#[allow(clippy::too_many_arguments)]
fn create_input_slot(
    pane_id: u64,
    view: u64,
    spec: &InputNodeSpec,
    initial_text: &str,
    draft_loads: i32,
    draft_fills: i32,
    on_event: DeclEventHandler,
    metrics: Rc<RefCell<DeclMetrics>>,
    window: &mut Window,
    cx: &mut App,
) -> InputSlot {
    let actions = Rc::new(RefCell::new(InputActions {
        change: spec.act.clone(),
        submit: spec.act2.clone(),
    }));
    let key = spec.key.clone();
    let placeholder = spec.placeholder.clone();
    let initial = initial_text.to_string();

    if spec.multiline {
        let max_rows = spec.max_lines;
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder.clone())
                .default_value(initial)
                .soft_wrap(true)
                .submit_on_enter(true)
                .auto_grow(2, max_rows)
        });
        let acts_ref = actions.clone();
        let key_ref = key.clone();
        let metrics_ref = metrics.clone();
        let sub = window.subscribe(&state, cx, move |input, ev, window, cx| match ev {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                let change_act = acts_ref.borrow().change.clone();
                on_event(
                    DeclUiEvent::InputChanged {
                        pane_id,
                        view,
                        key: key_ref.clone(),
                        text,
                        action: change_act,
                    },
                    window,
                    cx,
                );
            }
            InputEvent::PressEnter { secondary: _, shift } => {
                if *shift {
                    return;
                }
                if input.read(cx).is_composing() {
                    metrics_ref.borrow_mut().ime_enter_guards += 1;
                    return;
                }
                let submit_act = acts_ref.borrow().submit.clone();
                if let Some(submit_act) = submit_act {
                    let text = input.read(cx).value().to_string();
                    on_event(
                        DeclUiEvent::Action {
                            pane_id,
                            view,
                            action: submit_act,
                            extra_text: None,
                            sync_input: Some((key_ref.clone(), text)),
                        },
                        window,
                        cx,
                    );
                }
            }
            InputEvent::Focus => {
                on_event(
                    DeclUiEvent::InputFocused {
                        pane_id,
                        view,
                        key: key_ref.clone(),
                    },
                    window,
                    cx,
                );
            }
            InputEvent::Blur => {}
        });
        InputSlot {
            control: InputControl::Multi(state),
            actions,
            synced_loads: draft_loads,
            synced_fills: draft_fills,
            last_placeholder: placeholder,
            _sub: sub,
        }
    } else {
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder.clone()).default_value(initial));
        let acts_ref = actions.clone();
        let key_ref = key.clone();
        let metrics_ref = metrics.clone();
        let sub = window.subscribe(&state, cx, move |input, ev, window, cx| match ev {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                let change_act = acts_ref.borrow().change.clone();
                on_event(
                    DeclUiEvent::InputChanged {
                        pane_id,
                        view,
                        key: key_ref.clone(),
                        text,
                        action: change_act,
                    },
                    window,
                    cx,
                );
            }
            InputEvent::PressEnter { secondary: _, shift } => {
                if *shift {
                    return;
                }
                if input.read(cx).is_composing() {
                    metrics_ref.borrow_mut().ime_enter_guards += 1;
                    return;
                }
                let submit_act = acts_ref.borrow().submit.clone();
                if let Some(submit_act) = submit_act {
                    let text = input.read(cx).value().to_string();
                    on_event(
                        DeclUiEvent::Action {
                            pane_id,
                            view,
                            action: submit_act,
                            extra_text: None,
                            sync_input: Some((key_ref.clone(), text)),
                        },
                        window,
                        cx,
                    );
                }
            }
            InputEvent::Focus => {
                on_event(
                    DeclUiEvent::InputFocused {
                        pane_id,
                        view,
                        key: key_ref.clone(),
                    },
                    window,
                    cx,
                );
            }
            InputEvent::Blur => {}
        });
        InputSlot {
            control: InputControl::Single(state),
            actions,
            synced_loads: draft_loads,
            synced_fills: draft_fills,
            last_placeholder: placeholder,
            _sub: sub,
        }
    }
}
