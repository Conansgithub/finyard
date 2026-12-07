//! 核心接到界面上（任务 12）。
//!
//! 界面线程上一个定时器：每一轮取核心的事件和插件发来的消息，每 250 毫秒叫一次核心的 `tick()`。
//! 界面线程从不等核心的线程：取消息、取事件、发消息都是不阻塞的。
//! - 视图（C3）：每个视图一个编号，一次运行里递增；记着属于哪个插件的哪一代。
//! - 插件发来的消息（C4、C6、C10）：严格按到达的先后逐条应用，核对在应用的那一刻、按已经显示的值做。
//! - 到位（D4）：新一代的每个视图都 `VIEW_READY`（或分区显示着「太窄」）；窗口看得见时还要那一帧 `PRESENTED`。
//!   窗口看不见（藏起来、最小化、尺寸是 0、整个被挡住）时没有帧可画，不等 `PRESENTED`。
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use finyard_core::home::SetAside;
use finyard_core::host::{self, Host, Request};
use finyard_core::log::log;
use finyard_core::plugins::{Action, Event, Plugins};
use finyard_core::procinfo::mono_ms;
use finyard_core::proto::{self, HostMsg, Level, Limits, ListOp, PluginMsg};
use serde_json::Value as J;
use slint::{ComponentHandle, Model};
use slint_interpreter::{ComponentDefinition, Value};

use crate::bridge::{self, Bridge};
use crate::plugui::{self, Live};
use crate::{App, notice, out, trace_on};

/// 界面线程每一轮处理插件消息的预算（C10）。
pub const BUDGET: Duration = Duration::from_millis(4);
/// 多久来取一次。有剩下的不等这个，紧接着排下一轮。
const PUMP_EVERY: Duration = Duration::from_millis(10);
/// 刚取到过插件消息时（比如对话正在出字）多久取一次：省掉空等的那 10 毫秒（第 2 步「出字到画出来 ≤ 50 ms」）。
const PUMP_BUSY: Duration = Duration::from_millis(2);
/// 取到消息以后多久之内按 `PUMP_BUSY` 取。Claude 插件每 33 毫秒发一段，这个要比它长。
const BUSY_FOR: Duration = Duration::from_millis(100);
const TICK_EVERY: Duration = Duration::from_millis(250);
/// `view_resize` 在这么长里合并成一条（C3）。
const RESIZE_MERGE: Duration = Duration::from_millis(100);
/// 同一个插件同一个名字的 `warn` 每分钟最多一次（C4）。
const WARN_EVERY: Duration = Duration::from_secs(60);
/// 限频的表每个插件每一代最多记这么多个名字；满了以后新的名字合成一条「还有很多」（任务 18，审查 4-4）。
pub const WARN_NAMES: usize = 256;
/// 名字记进限频的表、写进日志、回给插件之前截到这么多字节。
pub const WARN_NAME_BYTES: usize = 64;
/// 确认框最多几个按钮（C8）。
const MAX_BUTTONS: usize = 4;
/// 通知条：每个插件 10 秒内最多 5 条（C5）。
const NOTIFY_WINDOW: Duration = Duration::from_secs(10);

/// 一个开着的确认框（C8）：和「插件、代次、视图、req」绑在一起。界面上只有 `key`。
pub struct Pending {
    pub id: String,
    pub generation: u64,
    pub req: u64,
    pub data: crate::ConfirmData,
}

/// 一个开着的文件夹选择框（R2）：和「插件、代次、视图、req」绑在一起，照确认框的规矩（C8）。
pub struct PickPending {
    pub id: String,
    pub generation: u64,
    pub req: u64,
    /// 关掉这个框（真的框是 `NSOpenPanel` 的 `cancel:`，测试里的假框记一行日志）。视图关了、这一代结束了时调（R2 照 C8 撤框）
    pub withdraw: Box<dyn FnOnce()>,
}

/// 撤掉一个选择框：先把记录删了（调用方做），再在下一轮关窗口。关窗口会调完成回调，回调要借 App，
/// 这里正借着，所以挪到下一轮；那时记录已经没了，回调对不上，不会再回答一次。
fn withdraw_pick(p: PickPending) {
    let w = p.withdraw;
    slint::Timer::single_shot(Duration::ZERO, w);
}

/// 测试入口（F1 的做法）：设了 `FINYARD_TEST_PICK` 就不弹真的框，等测试命令 `pickans` 回答。离屏测试一律不弹。
fn fake_pick() -> bool {
    cfg!(test) || std::env::var_os("FINYARD_TEST_PICK").is_some()
}

/// 选择框进 `host.log`（R2）：谁问的、选了什么。
fn pick_log(id: &str, generation: u64, view: u64, req: u64, what: &str) {
    log(&format!("选择框 {id} 第 {generation} 代 视图 {view} req={req}：{}", what.replace('\n', "\\n")));
}

fn send_pick(host: &Host, id: &str, generation: u64, req: u64, path: Option<String>, reason: Option<&str>) {
    trace(&format!("PICK_RESULT {id} {generation} req={req} path={path:?} reason={reason:?}"));
    host.send(
        id,
        generation,
        &HostMsg::PickResult {
            req,
            path,
            reason: reason.map(String::from),
        },
    );
}

/// 一个插件这一代的限频表：名字 → 上次回 `warn` 的时刻；表满了以后的名字共用 `many`。
#[derive(Default)]
pub struct Warned {
    pub generation: u64,
    pub names: HashMap<String, Instant>,
    many: Option<Instant>,
}

/// 分区上点「启用」、要先问一声的（E10）：主程序自己弹的确认框。答「启用」时带着 `copy` 交给核心核对（任务 18）。
pub struct Ask {
    pub id: String,
    pub copy: String,
    pub data: crate::ConfirmData,
}

/// 一个带界面的插件在界面这边的东西：编好的界面、`Bridge` 的类型、编不过时的错误。
pub struct PlugUi {
    pub dir: PathBuf,
    pub file: String,
    pub min: (f32, f32),
    pub def: Option<ComponentDefinition>,
    pub bridge: Rc<Bridge>,
    pub errors: Vec<String>,
}

/// 一个开着的视图：分区里放着的插件，它当前这一代给了一个视图编号。
pub struct Open {
    pub view: u64,
    pub id: String,
    pub generation: u64,
    pub live: Rc<Live>,
    pub size: (u32, u32),
    /// 每个属性当前值的 JSON 字节数（C4）
    bytes: HashMap<String, usize>,
    /// 列表每一行：JSON 字节数、行里嵌着的数组的行数
    rows: HashMap<String, Vec<(usize, u64)>>,
    /// 插件报了 `view_ready`
    ready: bool,
    /// 打过 `VIEW_READY`：在第几帧开画之后
    ready_after: Option<u64>,
    pub presented: bool,
    /// 开这个视图时已经开画了几帧
    opened_at: u64,
}

impl Open {
    fn total(&self) -> usize {
        self.bytes.values().sum()
    }

    /// 打过 `VIEW_READY` 了（测试看）。
    #[cfg(test)]
    pub fn view_ready(&self) -> bool {
        self.ready_after.is_some()
    }
}

pub struct Core {
    pub plugs: Plugins,
    pub host: Host,
    events: std::sync::mpsc::Receiver<Event>,
    /// 核心的插件表，键是 `b/<文件夹>`、`u/<文件夹>`，样子和 `host.plugins` 的 `list` 一样
    pub recs: BTreeMap<String, J>,
    pub uis: HashMap<String, PlugUi>,
    /// 握手完、还没结束的一代
    pub gens: HashMap<String, u64>,
    /// 分区 → 开着的视图
    pub open: HashMap<u64, Open>,
    /// 等「到位」的：插件 → 代次
    arrival: HashMap<String, u64>,
    /// 等着编的界面文件。一轮只编一个：编一个要十几到几十毫秒，两个挤在一轮里就超过 50 毫秒
    need_ui: std::collections::VecDeque<(String, PathBuf)>,
    /// 编过界面文件，下一轮再放进分区、再画：编和第一次画挤在一轮里会超过 40 毫秒
    placed_later: bool,
    /// 名字不对的警告限频（C4）：插件 → 这一代的表。这一代结束就清掉
    pub warned: HashMap<String, Warned>,
    last_tick: Instant,
    /// 上一次取到插件消息的时刻
    last_msg: Instant,
    /// 今天是哪一天：过了半夜，「从几点起」要改写成带日期的
    day: (i32, i32),
    /// 第一次扫完了用户插件目录：之后还找不到的插件才算「没有」
    pub scanned: bool,
    pub shutdown_done: bool,
    timer: slint::Timer,
    resize_timer: slint::Timer,
    resize_pending: BTreeSet<u64>,
    /// 测试命令 `theme <id>` 要的回显
    pub theme_echo: bool,
    /// 开着的确认框：视图 → 确认框。每个视图同时最多 1 个（C5）
    pub confirms: HashMap<u64, Pending>,
    next_confirm: i32,
    /// 开着的文件夹选择框：视图 → 选择框。每个视图同时最多 1 个（R2）
    pub picks: HashMap<u64, PickPending>,
    /// 分区上「启用」弹的确认框：分区 → 确认框
    pub asks: HashMap<u64, Ask>,
    /// 每个插件每一代最近 10 秒里弹过的通知条（C5）。随旧一代作废（D4）
    notified: HashMap<(String, u64), std::collections::VecDeque<Instant>>,
    /// 插件进了「出错」时主程序弹的那条通知条（E5）：插件表的键 → 通知条的 key
    pub err_notes: HashMap<String, i32>,
}

/// 插件状态变了，「出错」那条通知条要怎么办（E5）。
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ErrNote {
    Keep,
    /// 从别的变成出错：弹一条（已经有就换字）
    Show,
    /// 离开出错了（到在跑、已停、文件夹没了……）：收掉。重启当中的「启动中」不算离开，又出错时换字
    Close,
}

pub fn err_note(was: &str, now: &str) -> ErrNote {
    match (was == "error", now) {
        (false, "error") => ErrNote::Show,
        (_, "error" | "starting") => ErrNote::Keep,
        _ => ErrNote::Close,
    }
}

thread_local! {
    /// 开画了几帧（winit 交来 RedrawRequested、离屏测试画一帧前各加一）。
    static FRAMES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 视图编号，一次运行里递增、不重复用（C3）。load-ui 也从这里取。
    static NEXT_VIEW: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
    /// 离屏测试看「应用了什么」：插件、视图、名字、值。只在测试里装。
    #[cfg(test)]
    pub static ON_APPLY: std::cell::RefCell<Option<OnApply>> = const { std::cell::RefCell::new(None) };
    /// 每一轮处理消息的用时和最后一条的用时（毫秒），给离屏测试核对 4 毫秒的预算。
    /// 离屏测试数「插件发了几条消息」：插件 → 交到界面线程的条数（hello、pong 不经这里，call 另有 `call_counts`）。
    #[cfg(test)]
    pub static MSGS: std::cell::RefCell<BTreeMap<String, u64>> = const { std::cell::RefCell::new(BTreeMap::new()) };
    #[cfg(test)]
    pub static COMPILED_IN_ROUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(test)]
    pub static SLICES: std::cell::RefCell<Vec<(f64, f64, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// 发出去的确认框回答：(插件, 代次, req, 回答, 原因)。离屏测试核对「回答对得上」「旧一代收不到」。
    #[cfg(test)]
    pub static ANSWERS: std::cell::RefCell<Vec<Answer>> = const { std::cell::RefCell::new(Vec::new()) };
    /// 起过的看门进程的进程号（检查「看门进程 60 秒内死 3 次」要杀它）。
    #[cfg(test)]
    pub static WATCHER_PIDS: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
    /// 关确认框时把焦点还给插件界面的次数。
    #[cfg(test)]
    pub static RESTORES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 测试记下的一条确认框回答：(插件, 代次, req, 回答, 原因)。
#[cfg(test)]
pub type Answer = (String, u64, u64, Option<u32>, Option<String>);

/// 确认框进 `host.log`（C8 最后一条）：一行写完，换行写成 `\n`。
fn confirm_log(id: &str, generation: u64, view: u64, req: u64, what: &str) {
    log(&format!("确认框 {id} 第 {generation} 代 视图 {view} req={req}：{}", what.replace('\n', "\\n")));
}

/// 给插件回确认框的回答（C8）。
/// 确认框要画的那一份（E5、C8）。插件弹的和分区上「启用」弹的都用它。
fn confirm_data(key: i32, from: &str, title: &str, text: &str, buttons: &[String], danger: Option<u32>, cancel: Option<u32>) -> crate::ConfirmData {
    let n = buttons.len();
    let danger = danger.filter(|d| (*d as usize) < n);
    // 没给、越界、或者和 danger 是同一个：Esc 不起作用（C8）
    let cancel = cancel.filter(|x| (*x as usize) < n && Some(*x) != danger);
    // 默认圈第一个不危险的；一个不危险的都没有就什么都不圈，回车不答，要人用 Tab 或鼠标选（E5，任务 18）
    let default = (0..n).find(|i| Some(*i as u32) != danger).map_or(-1, |i| i as i32);
    let buttons: Vec<slint::SharedString> = buttons.iter().map(|b| notice::clip(b, 20).into()).collect();
    // 回车点的是圈着的那个：带危险按钮时圈着的是取消，所以不写「确认」这个词（E5）
    let enter = if default < 0 { "Tab：选一个按钮" } else { "回车：圈着的那个" };
    let hint = match cancel {
        Some(x) => format!("{enter} · Esc：{}", buttons[x as usize]),
        None => enter.into(),
    };
    crate::ConfirmData {
        open: true,
        key,
        from: from.into(),
        title: notice::clip(title, 200).into(),
        text: notice::clip(text, 2000).into(),
        buttons: Rc::new(slint::VecModel::from(buttons)).into(),
        danger: danger.map_or(-1, |d| d as i32),
        cancel: cancel.map_or(-1, |x| x as i32),
        default,
        hint: hint.into(),
    }
}

/// 截到不超过 `max` 字节，不切开一个字。
pub fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn send_answer(host: &Host, id: &str, generation: u64, req: u64, answer: Option<u32>, reason: Option<&str>) {
    #[cfg(test)]
    ANSWERS.with(|a| a.borrow_mut().push((id.to_string(), generation, req, answer, reason.map(String::from))));
    trace(&format!("CONFIRM_RESULT {id} {generation} req={req} answer={answer:?} reason={reason:?}"));
    host.send(
        id,
        generation,
        &HostMsg::ConfirmResult {
            req,
            answer,
            reason: reason.map(String::from),
        },
    );
}

/// 测试看「应用了什么」的钩子：插件、视图、名字、值。
#[cfg(test)]
pub type OnApply = Box<dyn Fn(&str, u64, &str, &J)>;

pub fn next_view() -> u64 {
    let v = NEXT_VIEW.get();
    NEXT_VIEW.set(v + 1);
    v
}

fn trace(s: &str) {
    if trace_on() {
        out(&format!(
            "{} {:.1} {}",
            s.split_whitespace().next().unwrap_or(""),
            mono_ms(),
            s.split_once(' ').map_or("", |x| x.1)
        ));
    }
}

/// 墙上钟，毫秒（从 1970 年起）。
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 一帧开画：返回它的序号。
pub fn frame_started() -> u64 {
    let n = FRAMES.get() + 1;
    FRAMES.set(n);
    n
}

impl Core {
    pub fn new(plugs: Plugins, events: std::sync::mpsc::Receiver<Event>) -> Core {
        Core {
            host: plugs.host().clone(),
            plugs,
            events,
            recs: BTreeMap::new(),
            uis: HashMap::new(),
            gens: HashMap::new(),
            open: HashMap::new(),
            arrival: HashMap::new(),
            need_ui: Default::default(),
            placed_later: false,
            warned: HashMap::new(),
            last_tick: Instant::now(),
            last_msg: Instant::now(),
            day: finyard_core::procinfo::local_day(unix_ms()),
            scanned: false,
            shutdown_done: false,
            timer: slint::Timer::default(),
            resize_timer: slint::Timer::default(),
            resize_pending: BTreeSet::new(),
            theme_echo: false,
            confirms: HashMap::new(),
            next_confirm: 1,
            picks: HashMap::new(),
            asks: HashMap::new(),
            notified: HashMap::new(),
            err_notes: HashMap::new(),
        }
    }

    /// 按 `id` 找插件的记录。重名、清单有错的那几份排在后面：同一个 `id` 有能用的那一份就用它。
    pub fn rec(&self, id: &str) -> Option<&J> {
        let mut best: Option<&J> = None;
        for r in self.recs.values().filter(|r| r["id"].as_str() == Some(id)) {
            let usable = !matches!(r["state"].as_str(), Some("duplicate" | "manifest_error"));
            if usable || best.is_none() {
                best = Some(r);
            }
        }
        best
    }

    pub fn state(&self, id: &str) -> &str {
        self.rec(id).and_then(|r| r["state"].as_str()).unwrap_or("")
    }

    /// 空分区、「换插件」列出的：已启用、有界面的插件（E1）。
    pub fn choices(&self) -> Vec<(String, String)> {
        self.recs
            .values()
            .filter(|r| r["kind"] == "ui" && matches!(r["state"].as_str(), Some("starting" | "running" | "unresponsive" | "error")))
            .filter_map(|r| Some((r["id"].as_str()?.to_string(), r["name"].as_str().unwrap_or("").to_string())))
            .collect()
    }

    /// 正常退出：让核心收掉全部插件，等它说收完了，最多 `limit`。窗口已经关了，这里可以等。
    pub fn shutdown_blocking(&mut self, limit: Duration) -> bool {
        self.timer.stop();
        self.plugs.shutdown();
        let end = Instant::now() + limit;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.events.recv_timeout(left) {
                Ok(Event::Host(host::Event::ShutdownDone)) => return true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        false
    }
}

impl App {
    /// 接上核心：从这一刻起界面线程上的定时器开始取它的事件和消息。
    pub fn attach_core(&mut self, plugs: Plugins, events: std::sync::mpsc::Receiver<Event>) {
        self.core = Some(Core::new(plugs, events));
        self.arm(PUMP_EVERY);
    }

    /// 一轮：事件都取完；每 250 毫秒 `tick()`；插件消息按到达的先后逐条应用，到 4 毫秒就停（C10）。
    pub fn pump(&mut self) {
        let Some(c) = self.core.as_mut() else { return };
        // 编界面文件的那一轮只编：事件、插件消息、排版都留给下一轮，这一轮就没有要画的
        if let Some((id, dir)) = c.need_ui.pop_front() {
            self.compile_for(&id, dir);
            self.arm(Duration::ZERO);
            return;
        }
        if std::mem::take(&mut c.placed_later) {
            self.relayout();
            self.sync_views();
            self.arm(Duration::ZERO);
            return;
        }
        let Some(c) = self.core.as_mut() else { return };
        if c.last_tick.elapsed() >= TICK_EVERY {
            c.last_tick = Instant::now();
            c.host.tick();
            let day = finyard_core::procinfo::local_day(unix_ms());
            if std::mem::replace(&mut c.day, day) != day {
                self.relayout();
            }
        }
        self.drain_events();
        let start = Instant::now();
        let mut n = 0;
        let mut last = Duration::ZERO;
        let mut more = false;
        loop {
            if start.elapsed() >= BUDGET {
                more = true;
                break;
            }
            let Some((id, generation, m)) = self.core.as_ref().and_then(|c| c.plugs.pop_msg()) else {
                break;
            };
            let t = Instant::now();
            // 没见过的代：它的握手事件已经在通道里，先把事件读完再核对（D2）
            if self.core.as_ref().is_some_and(|c| c.gens.get(&id) != Some(&generation)) {
                self.drain_events();
            }
            #[cfg(test)]
            let what = match &m {
                PluginMsg::Set { name, .. } => format!("set {name}"),
                PluginMsg::List { name, .. } => format!("list {name}"),
                _ => String::new(),
            };
            self.apply(&id, generation, m);
            last = t.elapsed();
            #[cfg(test)]
            if last > Duration::from_millis(10) {
                println!("NOTE {:.1} SLOW_MSG {:.1} ms {what}", mono_ms(), last.as_secs_f64() * 1e3);
            }
            n += 1;
        }
        if n > 0 {
            let ms = start.elapsed().as_secs_f64() * 1e3;
            let last_ms = last.as_secs_f64() * 1e3;
            trace(&format!("SLICE ms={ms:.3} n={n} last={last_ms:.3}"));
            #[cfg(test)]
            SLICES.with(|s| s.borrow_mut().push((ms, last_ms, n)));
        }
        // 窗口看不见：没有帧来推「到位」，在这里推（D4）
        if self.core.as_ref().is_some_and(|c| !c.arrival.is_empty()) && !self.window_shown() {
            self.arrive_unseen();
        }
        // 剩下的下一轮做。始终只有这一个定时器：同时到点的几个定时器是后排的先跑，
        // 而且两个都到点时同一轮里会取两次，超了预算。刚取到过消息的一小段时间里取得勤一点
        let Some(c) = self.core.as_mut() else { return };
        if n > 0 {
            c.last_msg = Instant::now();
        }
        let busy = c.last_msg.elapsed() < BUSY_FOR;
        self.arm(if more {
            Duration::ZERO
        } else if busy {
            PUMP_BUSY
        } else {
            PUMP_EVERY
        });
    }

    fn arm(&self, after: Duration) {
        if let Some(c) = &self.core {
            c.timer.start(slint::TimerMode::SingleShot, after, || {
                // App 正借着（重入）：推迟到这一轮的事做完再取，不能就此断了
                if crate::with_app(|a| a.pump()).is_none() {
                    crate::later(|a| a.pump());
                }
            });
        }
    }

    fn drain_events(&mut self) {
        loop {
            let Some(e) = self.core.as_ref().and_then(|c| c.events.try_recv().ok()) else {
                return;
            };
            self.event(e);
        }
    }

    fn event(&mut self, e: Event) {
        let Some(c) = self.core.as_mut() else { return };
        match e {
            Event::Host(host::Event::Handshake { id, generation, .. }) => {
                trace(&format!("GEN {id} {generation}"));
                c.gens.insert(id.clone(), generation);
                // 没有分区放着它：握手完就算到位
                if self.panes.values().any(|p| *p == id) {
                    c.arrival.insert(id.clone(), generation);
                } else {
                    c.host.request(Request::Arrived { id: id.clone(), generation });
                }
                self.sync_views();
            }
            Event::Host(host::Event::GenEnd { id, generation, reason, .. }) => {
                trace(&format!("GEN_END {id} {generation} {reason}"));
                if c.warned.get(&id).is_some_and(|w| w.generation == generation) {
                    c.warned.remove(&id);
                }
                if c.gens.get(&id) == Some(&generation) {
                    c.gens.remove(&id);
                }
                if c.arrival.get(&id) == Some(&generation) {
                    c.arrival.remove(&id);
                }
                self.sync_views();
            }
            Event::Host(host::Event::ShutdownDone) => c.shutdown_done = true,
            #[cfg(test)]
            Event::Host(host::Event::Watcher(finyard_core::keeper::WatcherEvent::Spawned { pid, .. })) => WATCHER_PIDS.with(|w| w.borrow_mut().push(pid)),
            Event::Host(host::Event::ThreadStuck { id, generation }) => trace(&format!("THREAD_STUCK {id} {generation}")),
            Event::Host(_) => {}
            Event::Changed(v) => {
                let key = v["key"].as_str().unwrap_or("").to_string();
                let was = c.recs.get(&key).and_then(|r| r["state"].as_str()).unwrap_or("").to_string();
                let now = if v["removed"] == true { "" } else { v["state"].as_str().unwrap_or("") };
                let note = err_note(&was, now);
                let (name, reason) = (
                    match v["name"].as_str() {
                        Some(n) if !n.is_empty() => n.to_string(),
                        _ => v["dir"].as_str().unwrap_or("").to_string(),
                    },
                    v["reason"].as_str().unwrap_or("").to_string(),
                );
                if v["removed"] == true {
                    c.recs.remove(&key);
                } else {
                    trace(&format!(
                        "PLUGIN_STATE {} {} gen={} {}",
                        v["id"].as_str().unwrap_or("-"),
                        v["state"].as_str().unwrap_or(""),
                        v["generation"],
                        v["reason"].as_str().unwrap_or("")
                    ));
                    if let Some(id) = v["id"].as_str() {
                        let hang = v["state"] == "unresponsive";
                        for o in c.open.values().filter(|o| o.id == id) {
                            o.live.unresponsive.set(hang);
                        }
                    }
                    c.recs.insert(key.clone(), v);
                }
                self.relayout();
                self.error_notice(&key, note, &name, &reason);
            }
            Event::Theme(t) => {
                let echo = std::mem::take(&mut c.theme_echo);
                self.use_theme(t);
                if echo {
                    out(&format!("THEME {} {}", self.theme.id, self.theme_readback()));
                }
            }
            Event::NeedUi { id, dir } => c.need_ui.push_back((id, dir)),
            Event::Scan(_) => {
                if !c.scanned {
                    c.scanned = true;
                    self.relayout();
                }
            }
            Event::SettingsBad(SetAside::Moved(p)) => {
                self.notice(
                    "finyard",
                    Level::Error,
                    &format!(
                        "设置文件 settings.json 读不出来，原文件改名为 {}。这次用默认设置，插件要重新启用。",
                        p.display()
                    ),
                );
            }
            Event::SettingsBad(SetAside::Stuck(why)) => {
                self.notice(
                    "finyard",
                    Level::Error,
                    &format!(
                        "设置文件 settings.json（在 {} 里）读不出来，也没能改名留底（{why}）。这次用默认设置，这次运行不改它，换主题、启用、停用都会失败。",
                        self.root.display()
                    ),
                );
            }
            Event::ThemeMissing(id) => {
                self.notice("finyard", Level::Warn, &format!("设置里的主题 {id} 找不到，现在用的是内置浅色。"));
            }
            // 分区上「启用」的确认框答了以后，这一份已经不是框上那一份了：不启用，告诉人（任务 18）
            Event::Refused { what: "enable_copy", id, why } => {
                log(&format!("enable {id} 没做成：{why}"));
                let name = self.plugin_name(&id);
                self.notice("finyard", Level::Error, &format!("{name}：启用没成。{why}"));
            }
            Event::Refused { what, id, why } => log(&format!("{what} {id} 没做成：{why}")),
            Event::Watch(w) => log(&format!("插件目录监听：{w:?}")),
        }
    }

    /// 查、编一个插件的界面文件（E6、E7），把结果告诉核心。编不过就不起进程。
    fn compile_for(&mut self, id: &str, dir: PathBuf) {
        let (file, min) = match finyard_core::manifest::ui_part(&dir) {
            Ok(Some(m)) => (m.file, (m.min_width, m.min_height)),
            Ok(None) => (String::new(), (0.0, 0.0)),
            Err(e) => {
                self.ui_failed(id, dir, String::new(), (0.0, 0.0), vec![format!("plugin.toml：{e}")]);
                return;
            }
        };
        let t = Instant::now();
        let r = plugui::compile(id, &dir, &file).and_then(|c| bridge::read(&c.def, &file).map(|b| (c.def, b)));
        trace(&format!("COMPILE {id} ms={:.1} ok={}", t.elapsed().as_secs_f64() * 1e3, r.is_ok()));
        #[cfg(test)]
        {
            println!("NOTE {:.1} COMPILE {id} {:.1} ms", mono_ms(), t.elapsed().as_secs_f64() * 1e3);
            COMPILED_IN_ROUND.set(true);
        }
        match r {
            Ok((def, b)) => {
                let Some(c) = self.core.as_mut() else { return };
                c.uis.insert(
                    id.into(),
                    PlugUi {
                        dir,
                        file,
                        min,
                        def: Some(def),
                        bridge: Rc::new(b),
                        errors: vec![],
                    },
                );
                c.plugs.ui_result(id, Ok(()));
            }
            Err(e) => self.ui_failed(id, dir, file, min, e),
        }
        // 放进分区、画留到下一轮（见 pump）
        if let Some(c) = self.core.as_mut() {
            c.placed_later = true;
        }
    }

    fn ui_failed(&mut self, id: &str, dir: PathBuf, file: String, min: (f32, f32), errors: Vec<String>) {
        log(&format!("{id} 的界面文件有错：{}", errors.join("；")));
        let Some(c) = self.core.as_mut() else { return };
        c.plugs.ui_result(id, Err(errors.first().cloned().unwrap_or_default()));
        c.uis.insert(
            id.into(),
            PlugUi {
                dir,
                file,
                min,
                def: None,
                bridge: Rc::default(),
                errors,
            },
        );
    }

    /// 「重新加载」：重编。编过了而插件在跑，就重启它，新一代用新的界面（界面实例整个重建）。
    pub fn reload_plugin(&mut self, id: &str) {
        let Some(dir) = self.core.as_ref().and_then(|c| c.uis.get(id)).map(|u| u.dir.clone()) else {
            return;
        };
        let running = matches!(self.core.as_ref().map(|c| c.state(id)), Some("running" | "unresponsive" | "starting"));
        self.compile_for(id, dir);
        let ok = self.core.as_ref().and_then(|c| c.uis.get(id)).is_some_and(|u| u.def.is_some());
        if ok
            && running
            && let Some(c) = &self.core
        {
            c.plugs.act(Action::Restart, id);
        }
    }

    pub fn core_act(&mut self, a: Action, id: &str) {
        if let Some(c) = &self.core {
            c.plugs.act(a, id);
        }
    }

    /// 分区内容区的大小（逻辑像素）：纸往里缩（E1）。
    pub fn content_size(&self, pane: u64) -> (u32, u32) {
        let (panes, _) = self.arrange();
        let Some((_, r)) = panes.iter().find(|p| p.0 == pane) else { return (0, 0) };
        let (w, h) = self.content_wh(r);
        (w.max(0.0) as u32, h.max(0.0) as u32)
    }

    pub fn content_wh(&self, r: &crate::layout::Rect) -> (f32, f32) {
        let unit = self.theme.number("unit");
        let inset = (self.theme.number("radius-sheet") * 0.3 / unit).ceil() * unit;
        (r.w - inset * 2.0, r.h - self.theme.number("title-bar-height") - inset)
    }

    /// 让开着的视图和「哪个分区放哪个插件、插件现在是哪一代」对上（C3、D4）。
    /// 换了插件、关了分区：旧视图发 `view_close`（那一代还活着时）。新一代起来：每个分区一个新编号的 `view_open`，界面实例整个重建。
    pub fn sync_views(&mut self) {
        let Some(c) = self.core.as_ref() else { return };
        let mut close = vec![];
        let mut open = vec![];
        for (pane, o) in &c.open {
            let keep = self.panes.get(pane) == Some(&o.id) && c.gens.get(&o.id) == Some(&o.generation);
            if !keep {
                close.push(*pane);
            }
        }
        for (pane, id) in &self.panes {
            let live_gen = c.gens.get(id).copied();
            let has_def = c.uis.get(id).is_some_and(|u| u.def.is_some());
            let fresh = c.open.get(pane).is_some_and(|o| o.id == *id && Some(o.generation) == live_gen);
            if let (Some(g), true, false) = (live_gen, has_def, fresh) {
                open.push((*pane, id.clone(), g));
            }
        }
        if close.is_empty() && open.is_empty() {
            return;
        }
        for pane in close {
            let c = self.core.as_mut().expect("有核心");
            let Some(o) = c.open.remove(&pane) else { continue };
            let alive = c.gens.get(&o.id) == Some(&o.generation);
            // 撤框（C8）：视图关了但这一代还活着，先回 view_closed；这一代已经结束，只撤不回
            if let Some(p) = c.confirms.remove(&o.view) {
                if alive && p.generation == o.generation {
                    confirm_log(&p.id, p.generation, o.view, p.req, "结论：视图关了，撤框，回 view_closed");
                    send_answer(&c.host, &p.id, p.generation, p.req, None, Some("view_closed"));
                } else {
                    confirm_log(&p.id, p.generation, o.view, p.req, "结论：这一代结束了，撤框，不回答");
                }
            }
            // 选择框同样：视图关了回 view_closed，这一代结束了不回。开着的框撤掉（C8）
            if let Some(p) = c.picks.remove(&o.view) {
                if alive && p.generation == o.generation {
                    pick_log(&p.id, p.generation, o.view, p.req, "结论：视图关了，撤框，回 view_closed");
                    send_pick(&c.host, &p.id, p.generation, p.req, None, Some("view_closed"));
                } else {
                    pick_log(&p.id, p.generation, o.view, p.req, "结论：这一代结束了，撤框，不回答");
                }
                withdraw_pick(p);
            }
            if alive {
                c.host.send(&o.id, o.generation, &HostMsg::ViewClose { view: o.view });
            }
            self.reset_slot(pane);
        }
        for (pane, id, generation) in open {
            let size = self.content_size(pane);
            let c = self.core.as_mut().expect("有核心");
            let ui = &c.uis[&id];
            let view = next_view();
            let lists = ui
                .bridge
                .props
                .iter()
                .filter(|(_, t)| matches!(t, i_slint_compiler::langtype::Type::Array(_)))
                .map(|(n, _)| (n.clone(), Rc::new(slint::VecModel::<Value>::default())))
                .collect();
            let live = Rc::new(Live {
                pane,
                view,
                lists,
                scalars: Default::default(),
                inst: Default::default(),
                cb: Some(plugui::CbTarget {
                    host: c.host.clone(),
                    id: id.clone(),
                    generation,
                    names: ui.bridge.callbacks.keys().cloned().collect(),
                }),
                unresponsive: Rc::new(std::cell::Cell::new(c.state(&id) == "unresponsive")),
            });
            c.host.send(&id, generation, &HostMsg::ViewOpen { view, w: size.0, h: size.1 });
            c.open.insert(
                pane,
                Open {
                    view,
                    id,
                    generation,
                    live,
                    size,
                    bytes: HashMap::new(),
                    rows: HashMap::new(),
                    ready: false,
                    ready_after: None,
                    presented: false,
                    opened_at: FRAMES.get(),
                },
            );
            self.reset_slot(pane);
        }
        self.relayout();
        // 「太窄」的分区要开视图以后画过一帧才算到位（check_arrival）
        crate::request_frame(self.ui.window());
    }

    /// 分区大小变了：100 毫秒内合并成一条 `view_resize`（C3）。
    pub fn note_resizes(&mut self) {
        let Some(c) = self.core.as_ref() else { return };
        let panes: Vec<u64> = c.open.keys().copied().collect();
        let sizes: Vec<(u64, (u32, u32))> = panes.iter().map(|p| (*p, self.content_size(*p))).collect();
        let c = self.core.as_mut().expect("有核心");
        let mut any = false;
        for (p, s) in sizes {
            if c.open.get(&p).is_some_and(|o| o.size != s) {
                c.resize_pending.insert(p);
                any = true;
            }
        }
        if any && !c.resize_timer.running() {
            c.resize_timer.start(slint::TimerMode::SingleShot, RESIZE_MERGE, || {
                crate::with_app(|a| a.flush_resizes());
            });
        }
    }

    fn flush_resizes(&mut self) {
        let Some(c) = self.core.as_ref() else { return };
        let pending: Vec<u64> = c.resize_pending.iter().copied().collect();
        let sizes: Vec<(u64, (u32, u32))> = pending.iter().map(|p| (*p, self.content_size(*p))).collect();
        let c = self.core.as_mut().expect("有核心");
        c.resize_pending.clear();
        for (p, s) in sizes {
            let Some(o) = c.open.get_mut(&p) else { continue };
            if o.size != s && c.gens.get(&o.id) == Some(&o.generation) {
                o.size = s;
                c.host.send(&o.id, o.generation, &HostMsg::ViewResize { view: o.view, w: s.0, h: s.1 });
            }
        }
    }

    // ---------------- 应用一条消息（C4、C6） ----------------

    fn apply(&mut self, id: &str, generation: u64, m: PluginMsg) {
        #[cfg(test)]
        MSGS.with(|n| *n.borrow_mut().entry(id.to_string()).or_default() += 1);
        let Some(c) = self.core.as_mut() else { return };
        // 应用的那一刻核对代次（D2）
        if c.gens.get(id) != Some(&generation) {
            trace(&format!("DROP {id} {generation} 不是当前这一代"));
            return;
        }
        let view = match &m {
            PluginMsg::Set { view, .. }
            | PluginMsg::List { view, .. }
            | PluginMsg::ViewReady { view }
            | PluginMsg::Confirm { view, .. }
            | PluginMsg::Pick { view, .. } => *view,
            PluginMsg::Notify { level, text } => {
                let (level, text) = (*level, text.clone());
                self.plugin_notice(id, generation, level, &text);
                return;
            }
            // hello、pong 核心自己收，call 插件表收：到不了这里
            _ => return,
        };
        // 每个 confirm 都有回答（C8）：视图不在、不属于这一代，不弹，回 view_closed
        let no_view = |c: &Core, why: &str| {
            log(&format!("{id} 第 {generation} 代：视图 {view} {why}，丢掉一条"));
            trace(&format!("DROP {id} {generation} view={view} 视图{why}"));
            if let PluginMsg::Confirm { req, .. } = &m {
                confirm_log(id, generation, view, *req, &format!("结论：没弹，视图{why}，回 view_closed"));
                send_answer(&c.host, id, generation, *req, None, Some("view_closed"));
            }
            if let PluginMsg::Pick { req, .. } = &m {
                pick_log(id, generation, view, *req, &format!("结论：没弹，视图{why}，回 view_closed"));
                send_pick(&c.host, id, generation, *req, None, Some("view_closed"));
            }
        };
        let Some(pane) = c.open.iter().find(|(_, o)| o.view == view).map(|(p, _)| *p) else {
            no_view(c, "已关掉或不存在");
            return;
        };
        let o = &c.open[&pane];
        if o.id != id || o.generation != generation {
            no_view(c, "不属于它");
            return;
        }
        if let PluginMsg::ViewReady { .. } = m {
            c.open.get_mut(&pane).expect("刚找到").ready = true;
            self.check_ready(pane);
            return;
        }
        if let PluginMsg::Pick { req, kind, title, start, .. } = m {
            self.open_pick(id, generation, view, req, &kind, &title, start.as_deref());
            return;
        }
        if let PluginMsg::Confirm {
            req,
            title,
            text,
            buttons,
            danger,
            cancel,
            ..
        } = m
        {
            self.open_confirm(id, generation, view, req, &title, &text, &buttons, danger, cancel);
            return;
        }
        let bridge = c.uis.get(id).map(|u| u.bridge.clone()).unwrap_or_default();
        let r = match m {
            PluginMsg::Set { name, value, .. } => {
                let r = apply_set(c.open.get_mut(&pane).expect("刚找到"), &bridge, &name, &value);
                // 整数的设属性打出来：真窗口的检查靠它看 ticker 的序号连不连续（只在 FINYARD_TRACE=1 时）
                if r.is_ok()
                    && let Some(n) = value.as_i64()
                {
                    trace(&format!("SET {id} view={view} {name}={n}"));
                }
                r
            }
            PluginMsg::List { name, op, .. } => apply_list(c.open.get_mut(&pane).expect("刚找到"), &bridge, &name, op),
            _ => return,
        };
        if let Err((code, name, why)) = r {
            // 名字是插件随便写的：截短了再记、再回
            let name = clip_bytes(&name, WARN_NAME_BYTES).to_string();
            log(&format!("{id} 第 {generation} 代 视图 {view}：丢掉一条 {name}：{why}"));
            trace(&format!("DROP {id} {generation} view={view} {code} {name}"));
            let w = c.warned.entry(id.to_string()).or_default();
            if w.generation != generation {
                *w = Warned {
                    generation,
                    ..Default::default()
                };
            }
            let now = Instant::now();
            let due = |t: Option<&Instant>| !t.is_some_and(|t| now.duration_since(*t) < WARN_EVERY);
            // 表满了：新的名字不再单独限频，合成一条「还有很多」，不带名字
            let (send, name) = if w.names.contains_key(&name) || w.names.len() < WARN_NAMES {
                let send = due(w.names.get(&name));
                if send {
                    w.names.insert(name.clone(), now);
                }
                (send, Some(name))
            } else {
                let send = due(w.many.as_ref());
                if send {
                    w.many = Some(now);
                    log(&format!(
                        "{id} 第 {generation} 代：名字不对的属性还有很多（超过 {WARN_NAMES} 个），这一分钟里只回一条不带名字的 warn"
                    ));
                }
                (send, None)
            };
            if send {
                c.host.send(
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
    }

    // ---------------- 确认框、通知条（C8、E5） ----------------

    /// 插件名：主程序按管道认出是谁，不信消息里写的（C1、E5）。
    fn plugin_name(&self, id: &str) -> String {
        self.core
            .as_ref()
            .and_then(|c| c.rec(id))
            .and_then(|r| r["name"].as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(id)
            .to_string()
    }

    /// 插件要弹文件夹选择框（R2）。视图已经核对过属于这一代。
    #[allow(clippy::too_many_arguments)]
    fn open_pick(&mut self, id: &str, generation: u64, view: u64, req: u64, kind: &str, title: &str, start: Option<&str>) {
        let Some(c) = self.core.as_mut() else { return };
        if c.picks.contains_key(&view) {
            pick_log(id, generation, view, req, "结论：没弹，这个视图已经有一个选择框开着，回 busy");
            send_pick(&c.host, id, generation, req, None, Some("busy"));
            return;
        }
        if kind != "folder" {
            pick_log(
                id,
                generation,
                view,
                req,
                &format!("结论：没弹，不认识的种类「{}」，回 invalid", clip_bytes(kind, 64)),
            );
            send_pick(&c.host, id, generation, req, None, Some("invalid"));
            return;
        }
        let title = notice::clip(title, 200);
        pick_log(id, generation, view, req, &format!("打开：标题「{title}」起点「{}」", start.unwrap_or("")));
        trace(&format!("PICK_OPEN {id} {generation} view={view} req={req}"));
        let withdraw: Box<dyn FnOnce()> = if fake_pick() {
            let (id, generation) = (id.to_string(), generation);
            Box::new(move || pick_log(&id, generation, view, req, "撤框：关掉了（假的框）"))
        } else {
            crate::picker::open(&title, start, move |path| {
                crate::with_app(|a| a.pick_done(view, req, path));
            })
        };
        c.picks.insert(
            view,
            PickPending {
                id: id.to_string(),
                generation,
                req,
                withdraw,
            },
        );
    }

    /// 选择框有结论了（真的框关了，或者测试回答了）：还是同一个视图、同一代、同一个 `req` 才回（C8 的做法）。
    pub fn pick_done(&mut self, view: u64, req: u64, path: Option<String>) -> bool {
        let Some(c) = self.core.as_mut() else { return false };
        if c.picks.get(&view).is_none_or(|p| p.req != req) {
            return false;
        }
        let p = c.picks.remove(&view).expect("刚找到");
        // 有结论了，框已经关了，不用再撤
        drop(p.withdraw);
        if c.gens.get(&p.id) != Some(&p.generation) {
            pick_log(&p.id, p.generation, view, p.req, "结论：这一代已经结束，不回答");
            return false;
        }
        match &path {
            Some(x) => pick_log(&p.id, p.generation, view, p.req, &format!("结论：选了「{x}」")),
            None => pick_log(&p.id, p.generation, view, p.req, "结论：取消"),
        }
        let reason = path.is_none().then_some("cancel");
        send_pick(&c.host, &p.id, p.generation, p.req, path, reason);
        true
    }

    /// 测试回答一个分区里开着的选择框（假的框）。`None` 是取消。分区里没有开着的返回 false。
    pub fn pick_answer(&mut self, pane: u64, path: Option<String>) -> bool {
        let Some(c) = self.core.as_ref() else { return false };
        let Some(view) = c.open.get(&pane).map(|o| o.view) else { return false };
        let Some(req) = c.picks.get(&view).map(|p| p.req) else { return false };
        self.pick_done(view, req, path)
    }

    /// 插件要弹确认框。视图已经核对过属于这一代。
    #[allow(clippy::too_many_arguments)]
    fn open_confirm(
        &mut self,
        id: &str,
        generation: u64,
        view: u64,
        req: u64,
        title: &str,
        text: &str,
        buttons: &[String],
        danger: Option<u32>,
        cancel: Option<u32>,
    ) {
        let from = self.plugin_name(id);
        let Some(c) = self.core.as_mut() else { return };
        // 每个视图同时最多 1 个：第 2 个立刻回 busy，这一代不结束（C5、C6）
        if c.confirms.contains_key(&view) {
            confirm_log(
                id,
                generation,
                view,
                req,
                &format!("结论：没弹，这个视图已经有一个确认框开着，回 busy。标题「{title}」"),
            );
            send_answer(&c.host, id, generation, req, None, Some("busy"));
            return;
        }
        // 按钮是空的、多于 4 个：不弹，回 invalid 和 warn（C8）
        if buttons.is_empty() || buttons.len() > MAX_BUTTONS {
            confirm_log(
                id,
                generation,
                view,
                req,
                &format!(
                    "结论：没弹，有 {} 个按钮（要 1 到 {MAX_BUTTONS} 个），回 invalid。标题「{title}」",
                    buttons.len()
                ),
            );
            trace(&format!("DROP {id} {generation} view={view} 确认框按钮数不对"));
            send_answer(&c.host, id, generation, req, None, Some("invalid"));
            c.host.send(
                id,
                generation,
                &HostMsg::Warn {
                    code: "type".into(),
                    view: None,
                    name: None,
                },
            );
            return;
        }
        confirm_log(
            id,
            generation,
            view,
            req,
            &format!(
                "打开：标题「{title}」正文「{text}」按钮 [{}]",
                buttons.iter().map(|b| format!("「{b}」")).collect::<Vec<_>>().join(" ")
            ),
        );
        let key = c.next_confirm;
        c.next_confirm += 1;
        trace(&format!("CONFIRM_OPEN {id} {generation} view={view} req={req} key={key}"));
        let data = confirm_data(key, &from, title, text, buttons, danger, cancel);
        c.confirms.insert(
            view,
            Pending {
                id: id.to_string(),
                generation,
                req,
                data,
            },
        );
        self.relayout();
    }

    /// 分区上「还没启用」「已停」那张说明上的「启用」（任务 18，审查 5-2）：和插件管理里点启用走同一条路。
    /// 核心说要先问（记录里的 `ask`，E10）就在这块分区里弹确认框，答「启用」才带着这一份的 `copy` 启用；不要问的直接启用。
    pub fn enable_from_pane(&mut self, pane: u64, pid: &str) {
        let Some(c) = self.core.as_mut() else { return };
        let Some(r) = c.rec(pid) else { return };
        let (Some(title), Some(text)) = (r["ask"]["title"].as_str(), r["ask"]["text"].as_str()) else {
            c.plugs.act(Action::Enable, pid);
            return;
        };
        let (title, text) = (title.to_string(), text.to_string());
        if c.asks.contains_key(&pane) {
            return;
        }
        let copy = r["copy"].as_str().unwrap_or("").to_string();
        let buttons = ["启用".to_string(), "取消".to_string()];
        let key = c.next_confirm;
        c.next_confirm += 1;
        let data = confirm_data(key, "finyard", &title, &text, &buttons, None, Some(1));
        log(&format!("分区 {pane} 点了启用 {pid}：先问一声（E10）"));
        c.asks.insert(
            pane,
            Ask {
                id: pid.to_string(),
                copy,
                data,
            },
        );
        self.relayout();
    }

    /// 人答了确认框：点按钮、回车、Esc。真正发出前再核对一次：还是同一代、这个 req 还在等（C8）。
    /// `had_focus`：那一刻焦点在不在确认框上。只有视图还在、还是同一代、焦点在确认框上，才把焦点还给插件界面（E5）。
    pub fn confirm_answer(&mut self, key: i32, button: i32, had_focus: bool) {
        let Some(c) = self.core.as_mut() else { return };
        // 分区上「启用」弹的那种：答「启用」带着框上那一份的 copy 交给核心，别的什么都不做（E10）
        if let Some(pane) = c.asks.iter().find(|(_, a)| a.data.key == key).map(|(p, _)| *p) {
            let a = c.asks.remove(&pane).expect("刚找到");
            log(&format!("分区 {pane} 启用 {} 的确认框：答了第 {button} 个", a.id));
            if button == 0 {
                c.plugs.enable_copy(&a.id, &a.copy);
            }
            self.relayout();
            return;
        }
        let Some(view) = c.confirms.iter().find(|(_, p)| p.data.key == key).map(|(v, _)| *v) else {
            log(&format!("确认框 {key} 已经不在了，这次点击不算"));
            return;
        };
        // 插件没响应时确认框是藏着的，答不了；万一有一次点击排在藏起来之前，也不算（E5）
        if c.state(&c.confirms[&view].id) == "unresponsive" {
            log(&format!("确认框 {key}：插件没响应，这次回答不算"));
            return;
        }
        let p = c.confirms.remove(&view).expect("刚找到");
        let open = c.open.values().find(|o| o.view == view && o.generation == p.generation && o.id == p.id);
        let alive = c.gens.get(&p.id) == Some(&p.generation) && open.is_some();
        let inst = open.and_then(|o| o.live.instance());
        if alive && button >= 0 && (button as usize) < p.data.buttons.row_count() {
            let text = p.data.buttons.row_data(button as usize).unwrap_or_default();
            confirm_log(&p.id, p.generation, view, p.req, &format!("结论：答了第 {button} 个「{text}」"));
            send_answer(&c.host, &p.id, p.generation, p.req, Some(button as u32), None);
        } else {
            confirm_log(&p.id, p.generation, view, p.req, "结论：这一代结束了或视图不在了，撤框，不回答");
        }
        self.relayout();
        if alive
            && had_focus
            && let Some(inst) = inst
        {
            #[cfg(test)]
            RESTORES.set(RESTORES.get() + 1);
            if let Err(e) = inst.invoke("restore-focus", &[]) {
                log(&format!("把焦点还给视图 {view} 失败：{e}"));
            }
        }
    }

    /// 插件弹通知条：每个插件 10 秒内最多 5 条，超出的回 `warn busy`，这一代不结束（C5、C6）。
    /// 插件进了「出错」的那条通知条（E5）：弹、换字、收掉。
    fn error_notice(&mut self, key: &str, what: ErrNote, name: &str, reason: &str) {
        let Some(c) = self.core.as_mut() else { return };
        match what {
            ErrNote::Keep => {}
            ErrNote::Show => {
                // 已经有一条还没点掉的：换字，不另加
                let old = c.err_notes.get(key).copied();
                if !old.is_some_and(|k| self.notice_retext(k, reason)) {
                    let k = self.notice(name, Level::Error, reason);
                    if let Some(c) = self.core.as_mut() {
                        c.err_notes.insert(key.to_string(), k);
                    }
                }
            }
            ErrNote::Close => {
                if let Some(k) = c.err_notes.remove(key) {
                    self.notice_close(k);
                }
            }
        }
    }

    fn plugin_notice(&mut self, id: &str, generation: u64, level: Level, text: &str) {
        let from = self.plugin_name(id);
        let Some(c) = self.core.as_mut() else { return };
        let now = Instant::now();
        // 只留这一代的计数：旧一代的随它作废（D4）
        c.notified.retain(|(i, g), _| i != id || *g == generation);
        let q = c.notified.entry((id.to_string(), generation)).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) >= NOTIFY_WINDOW) {
            q.pop_front();
        }
        if q.len() as u64 >= Limits::DEFAULT.notify_per_10s {
            log(&format!(
                "{id} 第 {generation} 代：10 秒内通知条超过 {} 条，这一条回 busy",
                Limits::DEFAULT.notify_per_10s
            ));
            trace(&format!("DROP {id} {generation} 通知条过量"));
            c.host.send(
                id,
                generation,
                &HostMsg::Warn {
                    code: "busy".into(),
                    view: None,
                    name: None,
                },
            );
            return;
        }
        q.push_back(now);
        self.notice(&from, level, text);
    }

    /// 视图满足 F1 的条件时打 `VIEW_READY`：插件报了好、这一代握手完、实例建好放进分区、分区没有遮罩、不小于最小尺寸。
    fn check_ready(&mut self, pane: u64) {
        let shown = self.pane_ui(pane) == 1;
        let Some(o) = self.core.as_mut().and_then(|c| c.open.get_mut(&pane)) else {
            return;
        };
        if o.ready && o.ready_after.is_none() && shown && o.live.instance().is_some() {
            o.ready_after = Some(FRAMES.get());
            trace(&format!("VIEW_READY view={} pane={pane} {} {}", o.view, o.id, o.generation));
            crate::request_frame(self.ui.window());
        }
    }

    /// 一帧画完了（`id` 是 [`frame_started`] 给的序号）。`VIEW_READY` 之后开画的第一帧打 `PRESENTED`；
    /// 然后看哪些插件的新一代到位了（D4）。
    pub fn frame_done(&mut self, id: u64) {
        let panes: Vec<u64> = self.core.as_ref().map(|c| c.open.keys().copied().collect()).unwrap_or_default();
        for p in &panes {
            self.check_ready(*p);
        }
        let Some(c) = self.core.as_mut() else { return };
        for (pane, o) in c.open.iter_mut() {
            if !o.presented
                && let Some(after) = o.ready_after
                && id > after
                && c.gens.get(&o.id) == Some(&o.generation)
            {
                o.presented = true;
                trace(&format!("PRESENTED view={} pane={pane} {} {}", o.view, o.id, o.generation));
            }
        }
        self.check_arrival(Some(id));
    }

    /// 窗口看不见时推「到位」：没有帧，界面实例不会自己造出来，这里让 Slint 造；`VIEW_READY` 照常打。
    fn arrive_unseen(&mut self) {
        i_slint_core::window::WindowInner::from_pub(self.ui.window()).ensure_tree_instantiated();
        let panes: Vec<u64> = self.core.as_ref().map(|c| c.open.keys().copied().collect()).unwrap_or_default();
        for p in panes {
            self.check_ready(p);
        }
        self.check_arrival(None);
    }

    /// 哪些插件的新一代到位了（D4），告诉核心。每个视图都要 `VIEW_READY`，或者分区显示着「太窄」。
    /// `frame`：刚画完的那一帧。有它（窗口看得见）就还要那一帧已经 `PRESENTED`；「太窄」的要开视图以后画过一帧。
    fn check_arrival(&mut self, frame: Option<u64>) {
        let Some(c) = self.core.as_ref() else { return };
        let narrow: BTreeSet<u64> = c.open.keys().copied().filter(|p| self.pane_ui(*p) == 3).collect();
        let arrived: Vec<(String, u64)> = c
            .arrival
            .iter()
            .filter(|(pid, g)| {
                self.panes.iter().filter(|(_, x)| x == pid).all(|(pane, _)| {
                    c.open.get(pane).is_some_and(|o| {
                        o.generation == **g
                            && match frame {
                                Some(f) => o.presented || (narrow.contains(pane) && f > o.opened_at),
                                None => o.ready_after.is_some() || narrow.contains(pane),
                            }
                    })
                })
            })
            .map(|(p, g)| (p.clone(), *g))
            .collect();
        let c = self.core.as_mut().expect("有核心");
        for (pid, g) in arrived {
            c.arrival.remove(&pid);
            trace(&format!("ARRIVED {pid} {g}{}", if frame.is_none() { " 窗口看不见" } else { "" }));
            c.host.request(Request::Arrived { id: pid, generation: g });
        }
    }

    /// 还在等「到位」的插件（测试看）。
    #[cfg(test)]
    pub fn arriving(&self, id: &str) -> bool {
        self.core.as_ref().is_some_and(|c| c.arrival.contains_key(id))
    }

    /// 测试命令 `get`：分区里插件界面的 `Bridge` 属性。
    pub fn get_prop(&self, pane: u64, name: &str) -> Option<J> {
        let o = self.core.as_ref()?.open.get(&pane)?;
        let inst = o.live.instance()?;
        inst.get_global_property("Bridge", &bridge::norm(name)).ok().map(|v| bridge::to_json(&v))
    }
}

/// 一个值换成 JSON 有多少字节（C4 按收到的 JSON 字节数记；核心交来的是解析好的值，这里重新算一遍）。
fn jlen(v: &J) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

type Bad = (&'static str, String, String);

fn type_err(name: &str, why: impl Into<String>) -> Bad {
    ("type", name.to_string(), why.into())
}

fn range_err(name: &str, why: impl Into<String>) -> Bad {
    ("range", name.to_string(), why.into())
}

/// 设属性。全部核对过了才动界面，有一处不对就什么都不改（C4）。
fn apply_set(o: &mut Open, b: &Bridge, name: &str, value: &J) -> Result<(), Bad> {
    let l = Limits::DEFAULT;
    let n = bridge::norm(name);
    let t = b.props.get(&n).ok_or_else(|| type_err(&n, "Bridge 里没有这个属性"))?;
    let v = bridge::to_value(t, value).map_err(|e| type_err(&n, e))?;
    let rows = proto::rows(value);
    if rows > l.list_rows {
        return Err(range_err(&n, format!("{rows} 行，超过 {}", l.list_rows)));
    }
    let bytes = jlen(value);
    if bytes as u64 > l.value_bytes {
        return Err(range_err(&n, format!("{bytes} 字节，超过 {}", l.value_bytes)));
    }
    let total = o.total() - o.bytes.get(&n).copied().unwrap_or(0) + bytes;
    if total as u64 > l.view_bytes {
        return Err(range_err(&n, format!("视图合计 {total} 字节，超过 {}", l.view_bytes)));
    }
    // 数组的属性也走主程序拿着的那个模型（C10）
    if let (Some(m), Value::Model(rows_v), J::Array(a)) = (o.live.lists.get(&n), &v, value) {
        m.set_vec(rows_v.iter().collect::<Vec<_>>());
        o.rows.insert(n.clone(), a.iter().map(|r| (jlen(r), proto::rows(r))).collect());
    } else {
        if let Some(inst) = o.live.instance() {
            inst.set_global_property("Bridge", &n, v.clone()).map_err(|e| type_err(&n, e.to_string()))?;
        }
        o.live.scalars.borrow_mut().insert(n.clone(), v);
    }
    o.bytes.insert(n.clone(), bytes);
    #[cfg(test)]
    ON_APPLY.with(|f| f.borrow().as_ref().map(|f| f(&o.id, o.view, &n, value)));
    Ok(())
}

/// 改一行时，行里嵌的列表内容没变就留着原来那张：换成一张内容一样的新表，Slint 会把里面的元件全部重造，
/// 正在打字的输入框、按到一半的按钮就没了（真窗口走出来的：选择题卡片的「等了 N 秒」每秒改一次这一行）。
fn keep_inner(old: Option<Value>, new: Value) -> Value {
    let (Some(Value::Struct(old)), Value::Struct(mut new)) = (old, new.clone()) else {
        return new;
    };
    for (k, ov) in old.iter() {
        if matches!(ov, Value::Model(_)) && new.get_field(k).is_some_and(|nv| bridge::to_json(nv) == bridge::to_json(ov)) {
            new.set_field(k.into(), ov.clone());
        }
    }
    Value::Struct(new)
}

/// 列表：换整张、改一行（C4）。行数按已经显示的模型算。
fn apply_list(o: &mut Open, b: &Bridge, name: &str, op: ListOp) -> Result<(), Bad> {
    let l = Limits::DEFAULT;
    let n = bridge::norm(name);
    let t = b.props.get(&n).ok_or_else(|| type_err(&n, "Bridge 里没有这个属性"))?;
    let i_slint_compiler::langtype::Type::Array(et) = t else {
        return Err(type_err(&n, "不是列表"));
    };
    let m = o.live.lists.get(&n).cloned().ok_or_else(|| type_err(&n, "不是列表"))?;
    let others = o.total() - o.bytes.get(&n).copied().unwrap_or(0);
    // 一张列表的 JSON：两个方括号、行之间的逗号，加各行
    let size = |rows: &[(usize, u64)]| 2 + rows.iter().map(|r| r.0).sum::<usize>() + rows.len().saturating_sub(1);
    let count = |rows: &[(usize, u64)]| rows.len() as u64 + rows.iter().map(|r| r.1).sum::<u64>();
    match op {
        ListOp::Reset { reset } => {
            let vals = reset
                .iter()
                .map(|r| bridge::to_value(et, r))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| type_err(&n, e))?;
            let rows: Vec<(usize, u64)> = reset.iter().map(|r| (jlen(r), proto::rows(r))).collect();
            check_list(&n, count(&rows), size(&rows), others, &l)?;
            m.set_vec(vals);
            o.bytes.insert(n.clone(), size(&rows));
            o.rows.insert(n.clone(), rows);
            #[cfg(test)]
            ON_APPLY.with(|f| f.borrow().as_ref().map(|f| f(&o.id, o.view, &n, &J::Array(reset.clone()))));
        }
        ListOp::Row { row, value } => {
            let v = bridge::to_value(et, &value).map_err(|e| type_err(&n, e))?;
            let i = row as usize;
            if i >= m.row_count() {
                return Err(range_err(&n, format!("第 {row} 行越界，现在 {} 行", m.row_count())));
            }
            let mut rows = o.rows.get(&n).cloned().unwrap_or_default();
            rows.resize(m.row_count(), (0, 0));
            rows[i] = (jlen(&value), proto::rows(&value));
            check_list(&n, count(&rows), size(&rows), others, &l)?;
            m.set_row_data(i, keep_inner(m.row_data(i), v));
            o.bytes.insert(n.clone(), size(&rows));
            o.rows.insert(n.clone(), rows);
            #[cfg(test)]
            ON_APPLY.with(|f| f.borrow().as_ref().map(|f| f(&o.id, o.view, &format!("{n}[{row}]"), &value)));
        }
        // R1：加在最后。核对照 C4，按加完以后的算
        ListOp::Append { append } => {
            let vals = append
                .iter()
                .map(|r| bridge::to_value(et, r))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| type_err(&n, e))?;
            let mut rows = o.rows.get(&n).cloned().unwrap_or_default();
            rows.resize(m.row_count(), (0, 0));
            rows.extend(append.iter().map(|r| (jlen(r), proto::rows(r))));
            check_list(&n, count(&rows), size(&rows), others, &l)?;
            m.extend(vals);
            o.bytes.insert(n.clone(), size(&rows));
            o.rows.insert(n.clone(), rows);
            #[cfg(test)]
            ON_APPLY.with(|f| f.borrow().as_ref().map(|f| f(&o.id, o.view, &format!("{n}+"), &J::Array(append.clone()))));
        }
    }
    Ok(())
}

fn check_list(n: &str, rows: u64, bytes: usize, others: usize, l: &Limits) -> Result<(), Bad> {
    if rows > l.list_rows {
        return Err(range_err(n, format!("{rows} 行，超过 {}", l.list_rows)));
    }
    if bytes as u64 > l.value_bytes {
        return Err(range_err(n, format!("{bytes} 字节，超过 {}", l.value_bytes)));
    }
    if (others + bytes) as u64 > l.view_bytes {
        return Err(range_err(n, format!("视图合计 {} 字节，超过 {}", others + bytes, l.view_bytes)));
    }
    Ok(())
}
