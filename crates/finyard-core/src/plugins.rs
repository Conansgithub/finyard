//! 有哪些插件、各是什么状态、哪些该起（A2、A4、B1–B4），和插件管理用的能力 `host.plugins`（C9）。
//! 别的核心能力（`host.worktree`、`host.needs`、`host.coord`）的转发在 [`hostcaps`]。
//!
//! 一个「插件表」线程拿着全部状态：内置插件（启动时读一次）、用户插件目录（监听，只在有通知时重扫）、
//! 启用记录、每个插件的状态和「从几点起」。进程的起停交给 [`Host`]，它的事件也进这个线程。
//! 调用方只经 [`Plugins`] 说话；`call` 在 [`Plugins::pop_msg`] 取到时转给插件表，不交给调用方。
use crate::host::{self, Held, Host, Request, Spec};

mod hostcaps;
mod p2p;
use crate::manifest::{self, Manifest, Ui};
use crate::settings::Settings;
use crate::theme::{self, Theme};
use finyard_plugin::proto::{CallError, HostMsg, Outcome, PluginMsg};
use notify::{RecursiveMode, Watcher};
pub use p2p::{cap_name, cap_names};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A4：每来一个通知，「静下来」重新计 300 毫秒；从这一批第一个通知起最长 1 秒。
const QUIET: Duration = Duration::from_millis(300);
const BATCH_MAX: Duration = Duration::from_secs(1);
/// 监听注册失败后 1、2、4…最多 60 秒再试注册。
const RETRY_MAX: Duration = Duration::from_secs(60);
/// C9：主程序这边办事超过 5 秒回 `timeout`。
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// C7：`logs` 回包最多 64 KiB；`list` 最多 200 个。
const LOGS_MAX: usize = 64 * 1024;
const LIST_MAX: usize = 200;
const CAP: &str = "host.plugins";
/// 用户放进来的插件带了 `.slint` 界面：不收，写给人看的原因。声明式界面（[`manifest::Ui::Decl`]）照常收。
pub const USER_SLINT: &str = "你放进来的插件不能带 .slint 界面：这种界面只给 finyard 自带的插件过渡用，不对外开放。\
     要界面就把 plugin.toml 的 [ui] 改成 mode = \"declarative\"（见 docs/decl-ui.md）；删掉 [ui] 一节，它就能当没有界面的插件启用";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Builtin,
    User,
}

/// B3 的状态。
#[derive(Clone, Debug, PartialEq)]
pub enum St {
    Discovered,
    Stopped,
    ManifestError(String),
    Duplicate(String),
    Starting,
    Running,
    Unresponsive,
    Error(String),
    Gone,
    /// 只有数据的插件启用了
    Enabled,
}

impl St {
    pub fn code(&self) -> &'static str {
        match self {
            St::Discovered => "discovered",
            St::Stopped => "stopped",
            St::ManifestError(_) => "manifest_error",
            St::Duplicate(_) => "duplicate",
            St::Starting => "starting",
            St::Running => "running",
            St::Unresponsive => "unresponsive",
            St::Error(_) => "error",
            St::Gone => "gone",
            St::Enabled => "enabled",
        }
    }

    fn reason(&self) -> &str {
        match self {
            St::ManifestError(w) | St::Duplicate(w) | St::Error(w) => w,
            _ => "",
        }
    }
}

/// 交给调用方的事件。
#[derive(Debug, Clone)]
pub enum Event {
    /// 插件管家的事件，原样转过来，在发生的线程上同步交出（所以握手事件一定先于这一代的消息）。
    Host(host::Event),
    /// 一个插件的记录变了，样子和 `list` 里的一样；`"removed":true` 是这一项从列表里没了。
    Changed(Value),
    /// 扫了一次用户插件目录（`FINYARD_TRACE` 的 `SCAN`），带原因。
    Scan(&'static str),
    /// 监听失效（带原因）或恢复（`None`）。
    Watch(Option<String>),
    /// 换主题了：界面照这一份画（E4）。插件那边核心已经发了 `theme`。
    Theme(Theme),
    /// 设置里的主题启动时找不到（不是已启用的主题插件）：这次用内置浅色。
    ThemeMissing(String),
    /// `settings.json` 读不出来：原文件改名成了哪里（或者改名也失败、这次运行不写它），这次用默认设置（启用记录都没了）。
    SettingsBad(crate::home::SetAside),
    /// 调用方要做的事没做成。
    Refused { what: &'static str, id: String, why: String },
    /// 人点了启用（或者重启一个界面文件有错的）：先请界面查、编它的界面文件（B3「启用 → 编译界面文件 → 启动中」、E7）。
    /// 界面编完用 [`Plugins::ui_result`] 带着同一个 `ask` 回话；回话之前不起进程。只在 `ui_gate` 时发。
    /// 主程序起来时自动起的、崩溃重启的不发：界面要开视图时自己编。
    NeedUi { id: String, dir: PathBuf, ask: u64 },
    /// 全局「待你拍板」队列实时件数变化，供固定工作台侧边栏直接刷新红点计数。
    NeedsCount(usize),
}

/// 人能做的三个动作（B3）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Enable,
    Disable,
    Restart,
}

pub struct Config {
    pub root: PathBuf,
    pub watcher: PathBuf,
    /// 主程序旁边的 `plugins/`；`None` 是 `--no-builtin`。
    pub builtin: Option<PathBuf>,
    /// 带界面的插件先等界面编过界面文件再起（[`Event::NeedUi`]）。没有界面的调用方（测试用主程序）给 false。
    pub ui_gate: bool,
    /// 用户插件目录里的插件能不能带 `.slint` 界面。正式启动一律给 false：`.slint` 只给内置插件过渡用（[`USER_SLINT`]）。
    /// 只有测试给 true：它们把带界面的测试插件装在用户目录里，查放进来、确认、热加载这些
    pub user_slint: bool,
    /// 只给检查用：记「每个插件每个方法调了几次」（[`Plugins::call_counts`]）。正式启动给 false，什么都不记
    pub count_calls: bool,
}

enum R {
    Host(host::Event),
    Fs(notify::Result<notify::Event>),
    Act(Action, String),
    /// 启用，但先核对现在这一份就是确认框上写的那一份
    EnableCopy(String, String),
    SetTheme(String),
    Call {
        caller: String,
        generation: u64,
        id: u64,
        cap: String,
        method: String,
        args: Value,
    },
    /// 读线程直接交来的插件给插件的消息（P3「走哪条路」）
    P2p(String, u64, PluginMsg, Held),
    /// 别的线程办完了一个核心能力的 `call`（`host.worktree` 要等 `git`），回到这里再回给插件
    Reply {
        caller: String,
        generation: u64,
        id: u64,
        result: Result<Value, CallError>,
    },
    /// 协调那边别的线程交进来的事（代理通道）
    Coord(crate::coord::Inbound),
    List(Sender<Vec<Value>>),
    UiResult(String, u64, Result<(), String>),
    /// 界面开视图前编，编不过：这一代收掉
    UiFailed(String, u64, String),
    Shutdown,
}

/// 调用方这头。
pub struct Plugins {
    host: Host,
    tx: Sender<R>,
    theme: Theme,
    builtin: Option<PathBuf>,
    user_slint: bool,
    /// 收到过的 `call`：（插件，方法）→ 次数。给检查看「点了没有发 call」「没人看就不问」。
    /// 只在 `count_calls` 时记，只记权限检查过了、主程序认识的方法（插件表线程记）
    calls: Calls,
}

type Calls = Arc<std::sync::Mutex<BTreeMap<(String, &'static str), u64>>>;

/// `host.plugins` 认识的方法。计数表只用这几个名字，不存插件发来的字。
const METHODS: &[&str] = &["list", "watch", "health", "logs", "set_theme", "enable", "disable", "restart"];

impl Plugins {
    /// 必须在拿到单实例锁以后调（A3）。
    pub fn start(cfg: Config) -> std::io::Result<(Plugins, Receiver<Event>)> {
        let (otx, orx) = mpsc::channel::<Event>();
        let (tx, rx) = mpsc::channel::<R>();
        let settings = Settings::load(&cfg.root);
        if let Some(bad) = &settings.bad {
            let _ = otx.send(Event::SettingsBad(bad.clone()));
        }
        let mut folders = BTreeMap::new();
        if let Some(b) = &cfg.builtin {
            read_builtin(b, &mut folders);
        }
        // 设置里的主题是一个已启用的内置主题插件就用它，不然用内置浅色值。用户目录里的主题等第一次扫完再换
        let theme = folders
            .values()
            .find_map(|f: &Folder| {
                let m = f.man.as_ref().ok()?;
                (m.id == settings.theme() && m.theme.is_some() && settings.record(&m.id).is_none_or(|r| r.0))
                    .then(|| load_theme(&f.path))
                    .flatten()
            })
            .unwrap_or_else(Theme::builtin_light);
        let (o2, t2) = (otx.clone(), tx.clone());
        let host = Host::start_with(
            &cfg.root,
            &cfg.watcher,
            theme.to_json(),
            Arc::new(move |e: host::Event| {
                let _ = o2.send(Event::Host(e.clone()));
                let _ = t2.send(R::Host(e));
            }),
        )?;
        // 插件给插件的消息：读线程直接交给插件表。起任何插件之前设好
        let t3 = tx.clone();
        host.set_route(Arc::new(move |id, g, m, held| {
            let _ = t3.send(R::P2p(id, g, m, held));
        }));
        let user = cfg.root.join("plugins");
        let want_theme = (theme.id != settings.theme()).then(|| settings.theme().to_string());
        let first_theme = theme.clone();
        let calls = Calls::default();
        let t4 = tx.clone();
        let coord = crate::coord::Coord::new(
            &cfg.root,
            Arc::new(move |m| {
                let _ = t4.send(R::Coord(m));
            }),
        );
        let initial_needs = coord.needs_count();
        let table = Table {
            coord,
            last_needs_count: initial_needs,
            caps: hostcaps::State::default(),
            calls: cfg.count_calls.then(|| calls.clone()),
            copy_key: std::hash::RandomState::new(),
            host: host.clone(),
            out: otx,
            tx: tx.clone(),
            root: cfg.root,
            user,
            settings,
            folders,
            entries: BTreeMap::new(),
            procs: BTreeMap::new(),
            watch: None,
            watched: None,
            retry_at: None,
            backoff: Duration::from_secs(1),
            batch: None,
            pending: vec![],
            watchers: vec![],
            want_theme,
            done: false,
            ui_gate: cfg.ui_gate,
            user_slint: cfg.user_slint,
            ui_need: BTreeMap::new(),
            next_ask: 0,
            ui_bad: BTreeMap::new(),
            fixed_noted: BTreeSet::new(),
            health: Health::default(),
            cur_theme: first_theme.id.clone(),
            p2p: p2p::State::default(),
        };
        let mut table = table;
        // 只给检查用：「线程没结束」「回收失败」平时造不出来，用它证明 health 里有这一项时插件管理会显示
        if let Ok(v) = std::env::var("FINYARD_TEST_HEALTH") {
            for k in v.split(',') {
                match k {
                    "thread_stuck" => table.health.stuck = Some((1, unix_ms())),
                    "reap" => table.health.reap = Some((1, unix_ms(), "测试造的".into())),
                    _ => {}
                }
            }
        }
        let _ = table.out.send(Event::NeedsCount(initial_needs));
        std::thread::Builder::new().name("finyard-plugins".into()).spawn(move || table.run(rx))?;
        Ok((
            Plugins {
                host,
                tx,
                theme: first_theme,
                builtin: cfg.builtin,
                user_slint: cfg.user_slint,
                calls,
            },
            orx,
        ))
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    /// 启动时定下的主题（设置里的、已启用的内置主题，不然内置浅色）。之后换了看 [`Event::Theme`]。
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// 这个插件文件夹里的 `.slint` 能不能编：只有内置目录下的能（测试另说，见 [`Config::user_slint`]）。
    /// 扫描时已经拦过一道；界面编之前再问一次，因为它重读磁盘上的清单，插件能趁两次扫描之间给自己加上 `.slint`。
    pub fn slint_allowed(&self, dir: &Path) -> bool {
        self.user_slint || self.builtin.as_deref().is_some_and(|b| dir.starts_with(b))
    }

    /// 回 [`Event::NeedUi`]（`ask` 原样带回）：界面文件编过了，或者有错（写给人看的原因）。
    pub fn ui_result(&self, id: &str, ask: u64, r: Result<(), String>) {
        let _ = self.tx.send(R::UiResult(id.into(), ask, r));
    }

    /// 界面要给这一代开视图时自己编，编不过：这一代还是当前的就收掉，标「出错：界面文件有错」。
    pub fn ui_failed(&self, id: &str, generation: u64, why: &str) {
        let _ = self.tx.send(R::UiFailed(id.into(), generation, why.into()));
    }

    /// 同 [`Host::pop_msg`]，但 `call` 交给插件表，不给调用方。按到达顺序，所以 `call` 也在它前面的消息应用之后才办。
    pub fn pop_msg(&self) -> Option<(String, u64, PluginMsg)> {
        loop {
            let (id, generation, m) = self.host.pop_msg()?;
            let PluginMsg::Call {
                id: call,
                cap,
                method,
                args,
                conn,
                ..
            } = m
            else {
                return Some((id, generation, m));
            };
            // 调核心的不能要连接
            if conn {
                let result = Outcome::Err(err("bad_args", "调核心的 call 不能带 conn"));
                self.host.send(&id, generation, &HostMsg::Reply { id: call, result, conn: false });
                continue;
            }
            let _ = self.tx.send(R::Call {
                caller: id,
                generation,
                id: call,
                cap,
                method,
                args,
            });
        }
    }

    /// 启用、停用、重启。结果看 [`Event::Changed`]；做不了的发 [`Event::Refused`]。
    pub fn act(&self, a: Action, id: &str) {
        let _ = self.tx.send(R::Act(a, id.into()));
    }

    /// 确认框答了「启用」：现在这一份还是框上写的那一份（记录里的 `copy`）才启用。
    /// 对不上发 [`Event::Refused`]，`what` 是 `enable_copy`。
    pub fn enable_copy(&self, id: &str, copy: &str) {
        let _ = self.tx.send(R::EnableCopy(id.into(), copy.into()));
    }

    pub fn set_theme(&self, id: &str) {
        let _ = self.tx.send(R::SetTheme(id.into()));
    }

    /// 全部插件的记录，样子和 `host.plugins` 的 `list` 一样（不受 200 个的限制）。最多等 5 秒。
    pub fn list(&self) -> Option<Vec<Value>> {
        let (tx, rx) = mpsc::channel();
        let _ = self.tx.send(R::List(tx));
        rx.recv_timeout(CALL_TIMEOUT).ok()
    }

    /// 到现在收到过的 `call`：（插件，方法）→ 次数。
    pub fn call_counts(&self) -> BTreeMap<(String, String), u64> {
        let m = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        m.iter().map(|((id, k), n)| ((id.clone(), k.to_string()), *n)).collect()
    }

    /// 主程序正常退出：停监听，全部插件一起收；收完有 `Event::Host(ShutdownDone)`。
    pub fn shutdown(&self) {
        let _ = self.tx.send(R::Shutdown);
    }
}

/// 磁盘上的一个插件文件夹。
struct Folder {
    source: Source,
    dir: String,
    path: PathBuf,
    man: Result<Manifest, String>,
}

/// 列表里的一项。
struct Rec {
    id: Option<String>,
    dir: String,
    source: Source,
    man: Option<Manifest>,
    st: St,
    since: u64,
    generation: u64,
    pid: Option<i32>,
}

/// 固定的插件（B3）：内置来源，并且清单里写了 `uses = ["host.plugins"]`。
/// 和「谁能调 `host.plugins`」（C9）是同一个条件。第 1 步只有插件管理。
fn fixed(source: Source, man: Option<&Manifest>) -> bool {
    source == Source::Builtin && man.is_some_and(|m| m.uses.iter().any(|u| u == CAP))
}

/// 交给插件管家的一个插件（有进程的、启用了的）。
struct Proc {
    key: String,
    state: host::State,
    generation: u64,
    pid: Option<i32>,
    /// 已经要它停了，等 `Stopped`
    stopping: bool,
    /// 交给管家的启动程序和参数。清单变了但还是好的：这一代照旧跑，下一代用新的（B3）
    spec: Spec,
}

enum Want {
    Show(St),
    Run(Spec),
    /// 要起，但界面文件还没编过：显示「启动中」，请界面去编
    NeedUi(PathBuf),
}

/// 一个在等结果的 `call`。
struct Pending {
    caller: String,
    generation: u64,
    id: u64,
    wait: Wait,
    deadline: Instant,
}

enum Wait {
    /// 启用：到「在跑」或「已启用」算成，到别的定下来的状态算失败
    Enabled(String),
    Stopped(String),
    /// 重启：换了一代并且到「在跑」
    Restarted(String, u64),
}

struct Table {
    host: Host,
    out: Sender<Event>,
    tx: Sender<R>,
    root: PathBuf,
    user: PathBuf,
    settings: Settings,
    folders: BTreeMap<String, Folder>,
    entries: BTreeMap<String, Rec>,
    procs: BTreeMap<String, Proc>,
    watch: Option<notify::RecommendedWatcher>,
    /// 注册时插件目录的（设备号，inode）：对不上就是目录本身被删、被换了
    watched: Option<(u64, u64)>,
    retry_at: Option<Instant>,
    backoff: Duration,
    /// 这一批通知：第一个、最后一个到的时刻
    batch: Option<(Instant, Instant)>,
    pending: Vec<Pending>,
    /// 调过 `watch` 的：插件、代次
    watchers: Vec<(String, u64)>,
    /// 设置里的主题启动时没在内置插件里找到：第一次扫完用户目录再找一次
    want_theme: Option<String>,
    done: bool,
    ui_gate: bool,
    user_slint: bool,
    /// 起进程之前要先编界面文件的（人点了启用、重启界面文件有错的）：id → 发过的 NeedUi 的 `ask`（还没发是 None）。
    /// 不在这里的照常起，界面要开视图时自己编
    ui_need: BTreeMap<String, Option<u64>>,
    next_ask: u64,
    /// 界面文件有错的：原因
    ui_bad: BTreeMap<String, String>,
    /// 设置里写成停用的固定插件，日志已经记过一行的（只记一次）
    fixed_noted: BTreeSet<String>,
    /// 主程序自己的毛病（C9 的 `health`）
    health: Health,
    /// 界面现在用着的主题插件的 id（`list` 里的 `in_use`）
    cur_theme: String,
    /// 只给检查用的计数表，正式启动是 `None`
    calls: Option<Calls>,
    /// 算 `copy` 用的钥匙，每次运行随机：插件猜不出、也凑不出同一个值
    copy_key: std::hash::RandomState,
    /// 插件给插件（P 节）
    p2p: p2p::State,
    /// `host.needs`、`host.coord` 的状态
    coord: crate::coord::Coord,
    /// 最近一次向界面汇报的「待处理」件数，避免无变化时重复发事件
    last_needs_count: usize,
    /// `host.plugins` 以外的核心能力转发用的
    caps: hostcaps::State,
}

/// C9 `health` 的四种。监听失效恢复了就没有；后三种这次运行里只增不减。
#[derive(Default, Clone, PartialEq)]
struct Health {
    /// 原因、从几点起
    watch: Option<(String, u64)>,
    /// 从几点起
    watcher: Option<u64>,
    /// 次数、第一次是几点
    stuck: Option<(u64, u64)>,
    /// 次数、第一次是几点、最近一次的结果
    reap: Option<(u64, u64, String)>,
    /// 跟后代出的问题：次数、第一次是几点、最近一次是哪个插件、什么事
    track: Option<(u64, u64, String)>,
}

impl Health {
    fn json(&self) -> Value {
        let mut items = vec![];
        if let Some((why, t)) = &self.watch {
            items.push(json!({"kind": "watch", "text": format!("插件目录监听失效：{why}"), "since_unix_ms": t, "count": 1}));
        }
        if let Some(t) = self.watcher {
            items.push(json!({"kind": "watcher", "text": "看门进程起不来了：主程序被强杀时，在跑的插件收不掉", "since_unix_ms": t, "count": 1}));
        }
        if let Some((n, t)) = self.stuck {
            items.push(json!({"kind": "thread_stuck", "text": format!("有线程 3 秒没结束，{n} 次"), "since_unix_ms": t, "count": n}));
        }
        if let Some((n, t, last)) = &self.reap {
            items.push(json!({"kind": "reap", "text": format!("收插件进程时没收干净，{n} 次。最近一次：{last}"), "since_unix_ms": t, "count": n}));
        }
        if let Some((n, t, last)) = &self.track {
            items.push(json!({"kind": "track", "text": format!("跟插件起的后台进程时出了问题，{n} 次。最近一次：{last}"), "since_unix_ms": t, "count": n}));
        }
        json!({ "items": items })
    }
}

/// 一次先冻后杀里有没有失败的项（D5 第 5 步）：列进程失败、整组信号失败、没权限、别的错误、根身份不符、没法验证。
fn reap_failed(r: &crate::reap::Report) -> bool {
    r.list_fail + r.group_fail + r.denied + r.other + r.mismatch + r.root_unknown > 0
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn err(code: &str, text: impl Into<String>) -> CallError {
    let text = text.into();
    CallError {
        code: code.into(),
        text: (!text.is_empty()).then_some(text),
    }
}

fn load_theme(dir: &Path) -> Option<Theme> {
    match theme::read_theme_plugin(dir) {
        Ok(Some((t, warns))) => {
            for w in warns {
                crate::log::log(&format!("主题 {}：{w}", t.id));
            }
            Some(t)
        }
        Ok(None) => None,
        Err(e) => {
            crate::log::log(&format!("主题 {} 读不出来：{e}", dir.display()));
            None
        }
    }
}

/// 读一个目录下的插件文件夹。没有 `plugin.toml` 的不算（A4「清单后到」）。目录读不出来返回 Err。
/// 不许带 `.slint` 的（`slint` 是 false）带了，当清单有错：后面哪一步都拿不到它的清单，不会起进程、不会编它的界面文件。
/// 声明式界面没有要编的文件，谁的都收。
fn read_folders(dir: &Path, source: Source, slint: bool) -> std::io::Result<Vec<Folder>> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir)?.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        let man = match manifest::read(&path) {
            Ok(None) => continue,
            Ok(Some(m)) if matches!(m.ui, Some(Ui::Slint(_))) && !slint => Err(USER_SLINT.into()),
            Ok(Some(m)) => Ok(m),
            Err(e) => Err(e),
        };
        out.push(Folder { source, dir: name, path, man });
    }
    Ok(out)
}

fn read_builtin(dir: &Path, folders: &mut BTreeMap<String, Folder>) {
    match read_folders(dir, Source::Builtin, true) {
        Ok(v) => {
            for f in v {
                folders.insert(format!("b/{}", f.dir), f);
            }
        }
        Err(e) => crate::log::log(&format!("内置插件目录读不出来：{}：{e}", dir.display())),
    }
}

fn dev_ino(p: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

impl Table {
    fn run(mut self, rx: Receiver<R>) {
        self.register();
        loop {
            let now = Instant::now();
            self.timers(now);
            if self.done {
                return;
            }
            let next = [
                self.batch.map(|(first, last)| (last + QUIET).min(first + BATCH_MAX)),
                self.retry_at,
                self.pending.iter().map(|p| p.deadline).min(),
                self.p2p.next_deadline(),
                self.coord.next_deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            let wait = next.map_or(Duration::from_secs(3600), |t| t.saturating_duration_since(Instant::now()));
            match rx.recv_timeout(wait) {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn timers(&mut self, now: Instant) {
        if let Some((first, last)) = self.batch
            && (now >= last + QUIET || now >= first + BATCH_MAX)
        {
            self.batch = None;
            self.scan("notify");
        }
        if self.retry_at.is_some_and(|t| now >= t) {
            self.retry_at = None;
            self.register();
        }
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|p| now >= p.deadline);
        self.pending = rest;
        for p in due {
            self.reply(&p.caller, p.generation, p.id, Err(err("timeout", "主程序这边办事超过 5 秒")));
        }
        self.p2p_timers(now);
        self.coord.tick(now);
        self.coord_flush();
    }

    /// 先注册监听，成功后完整扫一次（A4 第 1 条）。失败就按 1、2、4…60 秒后再试注册。
    fn register(&mut self) {
        self.watch = None;
        self.watched = None;
        let r = (|| -> Result<notify::RecommendedWatcher, String> {
            std::fs::create_dir_all(&self.user).map_err(|e| format!("建不了插件目录：{e}"))?;
            let tx = self.tx.clone();
            let mut w = notify::recommended_watcher(move |e| {
                let _ = tx.send(R::Fs(e));
            })
            .map_err(|e| format!("建不了监听：{e}"))?;
            w.watch(&self.user, RecursiveMode::Recursive).map_err(|e| format!("注册监听失败：{e}"))?;
            Ok(w)
        })();
        match r {
            Ok(w) => {
                self.watch = Some(w);
                self.watched = dev_ino(&self.user);
                if self.backoff > Duration::from_secs(1) || self.retry_at.is_some() {
                    let _ = self.out.send(Event::Watch(None));
                }
                if self.health.watch.is_some() {
                    self.set_health(|h| h.watch = None);
                }
                self.backoff = Duration::from_secs(1);
                self.retry_at = None;
                self.batch = None;
                self.scan("full");
            }
            Err(e) => {
                crate::log::log(&format!("插件目录监听失效：{e}；{} 秒后再试", self.backoff.as_secs()));
                let _ = self.out.send(Event::Watch(Some(e.clone())));
                self.retry_at = Some(Instant::now() + self.backoff);
                self.backoff = (self.backoff * 2).min(RETRY_MAX);
                let since = self.health.watch.as_ref().map_or_else(unix_ms, |w| w.1);
                self.set_health(|h| h.watch = Some((e, since)));
            }
        }
    }

    fn handle(&mut self, m: R) {
        match m {
            R::Fs(Ok(e)) => {
                if e.need_rescan() {
                    // 通知溢出：立刻扫一次完整的
                    self.batch = None;
                    self.scan("rescan");
                    return;
                }
                let now = Instant::now();
                self.batch = Some(self.batch.map_or((now, now), |(first, _)| (first, now)));
            }
            R::Fs(Err(e)) => {
                crate::log::log(&format!("插件目录监听报错：{e}，重建"));
                self.register();
            }
            R::Host(e) => self.host_event(e),
            R::Act(a, id) => {
                if let Err(e) = self.act(a, &id, None, false) {
                    let what = match a {
                        Action::Enable => "enable",
                        Action::Disable => "disable",
                        Action::Restart => "restart",
                    };
                    let _ = self.out.send(Event::Refused {
                        what,
                        id,
                        why: e.text.unwrap_or(e.code),
                    });
                }
            }
            R::EnableCopy(id, copy) => {
                if let Err(e) = self.same_copy(&id, Some(&copy)).and_then(|_| self.act(Action::Enable, &id, None, true)) {
                    let _ = self.out.send(Event::Refused {
                        what: "enable_copy",
                        id,
                        why: e.text.unwrap_or(e.code),
                    });
                }
            }
            R::SetTheme(id) => {
                if let Err(e) = self.set_theme(&id) {
                    let _ = self.out.send(Event::Refused {
                        what: "set_theme",
                        id,
                        why: e.text.unwrap_or(e.code),
                    });
                }
            }
            R::Call {
                caller,
                generation,
                id,
                cap,
                method,
                args,
            } => self.call(caller, generation, id, &cap, &method, &args),
            R::P2p(from, generation, m, held) => self.p2p(from, generation, m, held),
            R::Reply {
                caller,
                generation,
                id,
                result,
            } => self.reply(&caller, generation, id, result),
            R::Coord(m) => {
                self.coord.inbound(m);
                self.coord_flush();
            }
            R::UiResult(id, ask, r) => {
                // 对不上的是旧的那次（停用过、又启用了一次）：丢掉
                if self.ui_need.get(&id) != Some(&Some(ask)) {
                    return;
                }
                self.ui_need.remove(&id);
                if let Err(why) = r {
                    crate::log::log(&format!("{id} 的界面文件有错：{why}"));
                    self.ui_bad.insert(id, why);
                }
                self.reconcile();
            }
            R::UiFailed(id, generation, why) => {
                // 清单里没有界面的不算界面文件有错：照常跑，只是没有视图
                let has_ui = |p: &Proc| self.entries.get(&p.key).and_then(|r| r.man.as_ref()).is_some_and(|m| m.ui.is_some());
                let cur = self.procs.get(&id).is_some_and(|p| p.generation == generation && !p.stopping && has_ui(p));
                if !cur {
                    return;
                }
                crate::log::log(&format!("{id} 的界面文件有错（第 {generation} 代开视图前编的）：{why}"));
                self.ui_bad.insert(id, why);
                self.reconcile();
            }
            R::List(tx) => {
                let _ = tx.send(self.entries.keys().map(|k| self.json(k, true)).collect());
            }
            R::Shutdown => {
                self.watch = None;
                self.done = true;
                self.host.request(Request::Shutdown);
            }
        }
    }

    /// 扫一次用户插件目录，然后重新认一遍状态。插件目录本身没了或被换了：重建监听（它会再扫）。
    fn scan(&mut self, why: &'static str) {
        if self.watch.is_some() && dev_ino(&self.user) != self.watched {
            crate::log::log("插件目录本身被删或被换了：重建监听");
            self.register();
            return;
        }
        if std::env::var_os("FINYARD_TRACE").is_some_and(|v| v == "1") {
            println!("SCAN {:.1} {why}", crate::procinfo::mono_ms());
        }
        let _ = self.out.send(Event::Scan(why));
        let found = read_folders(&self.user, Source::User, self.user_slint).unwrap_or_else(|e| {
            crate::log::log(&format!("插件目录读不出来：{e}"));
            vec![]
        });
        self.folders.retain(|_, f| f.source == Source::Builtin);
        for f in found {
            self.folders.insert(format!("u/{}", f.dir), f);
        }
        self.reconcile();
        if let Some(id) = self.want_theme.take() {
            let theme = self
                .entries
                .iter()
                .find(|(_, r)| r.id.as_deref() == Some(&id) && r.st == St::Enabled && r.man.as_ref().is_some_and(|m| m.theme.is_some()))
                .and_then(|(k, _)| self.folders.get(k))
                .and_then(|f| load_theme(&f.path));
            match theme {
                Some(t) => {
                    self.host.request(Request::Theme(t.to_json()));
                    self.theme_now(&t.id);
                    let _ = self.out.send(Event::Theme(t));
                }
                None => {
                    crate::log::log(&format!("设置里的主题 {id} 不是已启用的主题插件，用内置浅色"));
                    let _ = self.out.send(Event::ThemeMissing(id));
                }
            }
        }
    }

    /// 照磁盘上的文件夹、启用记录、进程的状态，把每一项该是什么认一遍（B3、B4），该起的起、该收的收。
    fn reconcile(&mut self) {
        let builtin_ids: BTreeSet<String> = self
            .folders
            .values()
            .filter(|f| f.source == Source::Builtin)
            .filter_map(|f| f.man.as_ref().ok().map(|m| m.id.clone()))
            .collect();
        let mut by_id: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for f in self.folders.values().filter(|f| f.source == Source::User) {
            if let Ok(m) = &f.man {
                by_id.entry(&m.id).or_default().push(&f.dir);
            }
        }
        let mut want: BTreeMap<String, (Option<String>, Want)> = BTreeMap::new();
        for (key, f) in &self.folders {
            let m = match &f.man {
                Err(e) => {
                    want.insert(key.clone(), (None, Want::Show(St::ManifestError(e.clone()))));
                    continue;
                }
                Ok(m) => m,
            };
            let rec = self.settings.record(&m.id);
            let w = if f.source == Source::User && builtin_ids.contains(&m.id) {
                Want::Show(St::Duplicate("和内置插件重名".into()))
            } else if f.source == Source::User && by_id[m.id.as_str()].len() > 1 {
                // 启用记录里 id 和文件夹名都对得上的那一份照常，其余的标重名（B4）
                let dirs = &by_id[m.id.as_str()];
                let matched = dirs.iter().find(|d| rec.as_ref().is_some_and(|r| r.1 == **d));
                match matched {
                    Some(d) if *d == f.dir => self.want_for(f, m, rec.map(|r| r.0)),
                    Some(d) => Want::Show(St::Duplicate(format!("和 {d} 重名"))),
                    None => {
                        let other = dirs.iter().find(|d| **d != f.dir).copied().unwrap_or("");
                        Want::Show(St::Duplicate(format!("和 {other} 重名")))
                    }
                }
            } else {
                let enabled = match f.source {
                    // 固定的插件（B3）：设置里写成停用也不认，照样起，记一行日志，不改文件
                    Source::Builtin if fixed(f.source, Some(m)) => {
                        if rec.as_ref().is_some_and(|r| !r.0) && self.fixed_noted.insert(m.id.clone()) {
                            crate::log::log(&format!("settings.json 里把 {} 写成了停用；它是固定的插件，不认，照样起", m.id));
                        }
                        Some(true)
                    }
                    // 内置的默认启用：没有启用记录按「是」算
                    Source::Builtin => Some(rec.is_none_or(|r| r.0)),
                    // 用户的：id 和文件夹名都对得上的记录才算（改名就要重新启用，A4）
                    Source::User => rec.filter(|r| r.1 == f.dir).map(|r| r.0),
                };
                self.want_for(f, m, enabled)
            };
            want.insert(key.clone(), (Some(m.id.clone()), w));
        }
        // 有启用记录、文件夹没了：不在了
        for id in self.settings.record_ids() {
            let Some((_, dir)) = self.settings.record(&id) else { continue };
            if builtin_ids.contains(&id) {
                continue;
            }
            let key = format!("u/{dir}");
            match self.folders.get(&key).map(|f| &f.man) {
                Some(Ok(m)) if m.id == id => {}
                // 启用记录里的文件夹还在、清单坏了：就是这一份「清单有错」，id 照启用记录填，不另列「不在了」（B3）
                Some(Err(_)) => {
                    if let Some(w) = want.get_mut(&key) {
                        w.0 = Some(id);
                    }
                }
                Some(Ok(_)) => {
                    want.insert(format!("gone/{id}"), (Some(id), Want::Show(St::Gone)));
                }
                None => {
                    want.insert(key, (Some(id), Want::Show(St::Gone)));
                }
            }
        }

        // 进程：不该跑的收掉，该跑还没起的起来
        let run: BTreeMap<String, (String, Spec)> = want
            .iter()
            .filter_map(|(k, (id, w))| match w {
                Want::Run(s) => Some((id.clone()?, (k.clone(), s.clone()))),
                Want::Show(_) | Want::NeedUi(_) => None,
            })
            .collect();
        for (id, w) in want.values() {
            if let (Some(id), Want::NeedUi(dir)) = (id, w)
                && let Some(slot @ None) = self.ui_need.get_mut(id)
            {
                self.next_ask += 1;
                *slot = Some(self.next_ask);
                let _ = self.out.send(Event::NeedUi {
                    id: id.clone(),
                    dir: dir.clone(),
                    ask: self.next_ask,
                });
            }
        }
        for (id, p) in self.procs.iter_mut() {
            if !p.stopping && run.get(id).map(|r| &r.0) != Some(&p.key) {
                p.stopping = true;
                self.host.request(Request::Stop(id.clone()));
            }
        }
        for (id, (key, spec)) in &run {
            match self.procs.get_mut(id) {
                None => {
                    self.procs.insert(
                        id.clone(),
                        Proc {
                            key: key.clone(),
                            state: host::State::Starting,
                            generation: 0,
                            pid: None,
                            stopping: false,
                            spec: spec.clone(),
                        },
                    );
                    self.host.request(Request::Start(spec.clone()));
                }
                // 人点重启、崩溃后自动重启都算「下次起」：管家记下新的，起下一代时用
                Some(p) if !p.stopping && p.key == *key && p.spec != *spec => {
                    p.spec = spec.clone();
                    self.host.request(Request::Spec(spec.clone()));
                }
                Some(_) => {}
            }
        }

        // 显示的状态
        let mut keys: BTreeSet<String> = self.entries.keys().cloned().collect();
        keys.extend(want.keys().cloned());
        for key in keys {
            // 还在收进程的：先收完再换状态（「删除时先收进程再不在了」、停用）
            let stopping = self.procs.values().find(|p| p.key == key && p.stopping);
            let (st, generation, pid) = match (want.get(&key), stopping) {
                (_, Some(p)) => {
                    let st = self.entries.get(&key).map_or(St::Starting, |r| r.st.clone());
                    (st, p.generation, p.pid)
                }
                (Some((Some(id), Want::Run(_))), None) => match self.procs.get(id) {
                    Some(p) if p.key == key => (proc_state(&p.state), p.generation, p.pid),
                    _ => (St::Starting, 0, None),
                },
                (Some((_, Want::Show(s))), None) => (s.clone(), 0, None),
                (Some((_, Want::NeedUi(_))), None) => (St::Starting, 0, None),
                (Some((None, Want::Run(_))), None) => unreachable!("要起的一定有 id"),
                (None, None) => {
                    self.entries.remove(&key);
                    self.broadcast(json!({"key": key, "removed": true}));
                    continue;
                }
            };
            let (id, f) = match want.get(&key) {
                Some((id, _)) => (id.clone(), self.folders.get(&key)),
                None => (self.entries.get(&key).and_then(|r| r.id.clone()), None),
            };
            let (dir, source, man) = match (f, self.entries.get(&key)) {
                (Some(f), _) => (f.dir.clone(), f.source, f.man.as_ref().ok().cloned()),
                (None, Some(r)) => (r.dir.clone(), r.source, r.man.clone()),
                (None, None) => {
                    let dir = id.as_deref().and_then(|i| self.settings.record(i)).map_or_else(String::new, |r| r.1);
                    (dir, Source::User, None)
                }
            };
            let next = Rec {
                id,
                dir,
                source,
                man,
                st,
                since: 0,
                generation,
                pid,
            };
            self.put(&key, next);
        }
        self.settle();
        self.peers_sync();
    }

    fn want_for(&self, f: &Folder, m: &Manifest, enabled: Option<bool>) -> Want {
        match enabled {
            Some(true) => match &m.process {
                Some(_) if self.ui_gate && m.ui.is_some() && self.ui_bad.contains_key(&m.id) => {
                    Want::Show(St::Error(format!("界面文件有错：{}", self.ui_bad[&m.id])))
                }
                Some(_) if self.ui_gate && m.ui.is_some() && self.ui_need.contains_key(&m.id) => Want::NeedUi(f.path.clone()),
                Some((exe, args)) => Want::Run(Spec {
                    id: m.id.clone(),
                    dir: f.path.clone(),
                    exe: exe.clone(),
                    args: args.clone(),
                    wait_arrival: self.ui_gate && m.ui.is_some(),
                    track: !m.keep,
                }),
                None => Want::Show(St::Enabled),
            },
            Some(false) => Want::Show(St::Stopped),
            None => Want::Show(St::Discovered),
        }
    }

    /// 换上新的记录。状态换了才改「从几点起」（C9）；有变化才发 `changed`。
    fn put(&mut self, key: &str, mut next: Rec) {
        let changed = match self.entries.get(key) {
            None => {
                next.since = unix_ms();
                true
            }
            Some(old) => {
                next.since = if old.st.code() == next.st.code() { old.since } else { unix_ms() };
                old.st != next.st
                    || old.since != next.since
                    || old.generation != next.generation
                    || old.pid != next.pid
                    || old.id != next.id
                    || old.man != next.man
            }
        };
        self.entries.insert(key.into(), next);
        if changed {
            let j = self.json(key, false);
            self.broadcast(j);
        }
    }

    fn broadcast(&mut self, data: Value) {
        let _ = self.out.send(Event::Changed(data.clone()));
        let msg = HostMsg::Event {
            sub: None,
            cap: CAP.into(),
            name: "changed".into(),
            data,
        };
        for (id, g) in &self.watchers {
            self.host.send(id, *g, &msg);
        }
    }

    /// 换了主题：新旧两套的记录 `in_use` 变了，发 `changed`。
    fn theme_now(&mut self, id: &str) {
        let old = std::mem::replace(&mut self.cur_theme, id.to_string());
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, r)| r.id.as_deref().is_some_and(|i| i == old || i == id))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            let j = self.json(&k, false);
            self.broadcast(j);
        }
    }

    /// 改主程序自己的毛病；变了就告诉调过 `watch` 的插件（C9）。
    fn set_health(&mut self, f: impl FnOnce(&mut Health)) {
        let old = self.health.clone();
        f(&mut self.health);
        if self.health == old {
            return;
        }
        let msg = HostMsg::Event {
            sub: None,
            cap: CAP.into(),
            name: "changed".into(),
            data: json!({ "health": self.health.json() }),
        };
        for (id, g) in &self.watchers {
            self.host.send(id, *g, &msg);
        }
    }

    fn json(&self, key: &str, mem: bool) -> Value {
        let Some(r) = self.entries.get(key) else { return Value::Null };
        let m = r.man.as_ref();
        let kind = m.map(|m| match (&m.process, &m.ui) {
            (Some(_), Some(_)) => "ui",
            (Some(_), None) => "process",
            (None, _) => "data",
        });
        let mut v = json!({
            "key": key,
            "id": r.id,
            "dir": r.dir,
            "source": if r.source == Source::Builtin { "builtin" } else { "user" },
            "kind": kind,
            "name": m.map(|m| &m.name),
            "version": m.map(|m| &m.version),
            "description": m.map(|m| &m.description),
            "author": m.map(|m| &m.author),
            "theme": m.is_some_and(|m| m.theme.is_some()),
            // 清单写了 detached = "keep"：不跟它的后代（X1）
            "keep": m.is_some_and(|m| m.keep),
            "state": r.st.code(),
            "reason": r.st.reason(),
            "state_since_unix_ms": r.since,
            "generation": r.generation,
            "pid": r.pid,
            "fixed": fixed(r.source, m),
            "in_use": m.is_some_and(|m| m.theme.is_some()) && r.st == St::Enabled && r.id.as_deref() == Some(self.cur_theme.as_str()),
            "path": self.folders.get(key).map_or_else(|| self.user.join(&r.dir), |f| f.path.clone()),
            "copy": self.copy_of(key),
            "ask": self.ask_of(r, key),
        });
        // P6：这一代记下的 provides、uses（没在跑的取清单的），和已启用的插件里谁用到它
        let live = r.pid.and(r.id.as_ref()).and_then(|_| self.p2p.caps_of(r.generation));
        let (provides, uses) = match (live, m) {
            (Some(g), _) => (g.provides.clone(), g.uses.clone()),
            (None, Some(m)) => (m.provides.clone(), m.uses.clone()),
            (None, None) => (vec![], vec![]),
        };
        v["used_by"] = self.used_by(&provides).into();
        v["provides"] = provides.into();
        v["uses"] = uses.into();
        v["uses_changed"] = self.uses_changed(r).into();
        if mem {
            v["mem"] = r.pid.and_then(crate::procinfo::footprint).into();
        }
        v
    }

    /// 已启用的插件里，清单的 `uses` 用到这些能力的（P6），给 `id`。
    fn used_by(&self, provides: &[String]) -> Vec<String> {
        if provides.is_empty() {
            return vec![];
        }
        let mut out: Vec<String> = self
            .entries
            .values()
            .filter(|r| matches!(r.st, St::Running | St::Starting | St::Unresponsive | St::Error(_) | St::Enabled))
            .filter(|r| r.man.as_ref().is_some_and(|m| m.uses.iter().any(|u| provides.contains(u))))
            .filter_map(|r| r.id.clone())
            .collect();
        out.dedup();
        out
    }

    /// 用户插件的清单多写了没同意过的 `uses`（P6）：下一代起回 `denied`，要重新启用。
    fn uses_changed(&self, r: &Rec) -> bool {
        let (Source::User, Some(m), Some(id)) = (r.source, &r.man, &r.id) else {
            return false;
        };
        if matches!(r.st, St::Discovered | St::ManifestError(_) | St::Duplicate(_) | St::Gone) {
            return false;
        }
        let ok = self.settings.record_uses(id).unwrap_or_default();
        m.uses.iter().any(|u| !ok.contains(u))
    }

    /// 「这一份」的记号：列表的键、文件夹路径、读出来的清单全文，变了哪一样记号都变。
    fn copy_of(&self, key: &str) -> String {
        let Some(r) = self.entries.get(key) else { return String::new() };
        self.copy_hash(key, self.folders.get(key).map(|f| &f.path), &r.man)
    }

    fn copy_hash(&self, key: &str, path: Option<&PathBuf>, man: &Option<Manifest>) -> String {
        use std::hash::{BuildHasher, Hash, Hasher};
        let mut h = self.copy_key.build_hasher();
        key.hash(&mut h);
        path.hash(&mut h);
        format!("{man:?}").hash(&mut h);
        format!("{:016x}", h.finish())
    }

    /// 启用前要不要先问人（E10）：你放进来的、第一次启用（已发现）的要问。要问时给出确认框的标题和正文，
    /// 插件管理、分区上的「启用」都照这一份弹，判断只在这里。
    fn ask_of(&self, r: &Rec, key: &str) -> Value {
        // 第一次启用要问；停着的、清单多写了 uses 的，再启用也要问（P6）
        if !(r.source == Source::User && (r.st == St::Discovered || (r.st == St::Stopped && self.uses_changed(r)))) {
            return Value::Null;
        }
        let Some(m) = &r.man else { return Value::Null };
        let name = if m.name.is_empty() { &r.dir } else { &m.name };
        let first = if m.data_only() {
            "它只有主题数据，不带程序。"
        } else {
            "它是一个独立的程序。启用以后，它能读写你电脑上的文件，也能上网。"
        };
        let author = if m.author.is_empty() { "没写" } else { &m.author };
        let path = self.folders.get(key).map_or_else(|| self.user.join(&r.dir), |f| f.path.clone());
        json!({
            "title": format!("启用「{name}」？"),
            "text": format!("{first}\n作者：{author}\n文件夹：{}{}", path.display(), p2p::caps_text(&m.uses, &m.provides)),
        })
    }

    /// 带了 `copy` 的启用：这个 `id` 现在能动的那一份的记号要和它一样。没带不核对。
    /// 不只比表里缓存的（R1-2）：文件夹整个换掉以后、下一次扫描以前，缓存还是旧的。
    /// 所以把这一个插件的文件夹和清单从磁盘上重新读一次，用读到的再算一次记号，两样都对上才算。
    fn same_copy(&self, id: &str, copy: Option<&str>) -> Result<(), CallError> {
        let Some(copy) = copy else { return Ok(()) };
        let now = self.entries.iter().find(|(_, r)| r.id.as_deref() == Some(id) && is_actionable(&r.st));
        let on_disk = |k: &str| {
            let path = self.folders.get(k).map(|f| f.path.clone());
            let man = path.as_deref().filter(|p| p.is_dir()).and_then(|p| manifest::read(p).ok().flatten());
            self.copy_hash(k, path.as_ref(), &man)
        };
        match now {
            Some((k, _)) if self.copy_of(k) == copy && on_disk(k) == copy => Ok(()),
            _ => Err(err("changed", "插件在确认期间变了，请重新确认")),
        }
    }

    fn host_event(&mut self, e: host::Event) {
        match e {
            host::Event::State { id, generation, state } => {
                let Some(p) = self.procs.get_mut(&id) else { return };
                if state == host::State::Stopped {
                    self.procs.remove(&id);
                } else {
                    p.state = state;
                    p.generation = generation;
                }
            }
            host::Event::Spawned { id, generation, pid } => {
                let Some(p) = self.procs.get_mut(&id) else { return };
                p.generation = generation;
                p.pid = Some(pid);
                self.p2p_spawned(&id, generation);
            }
            host::Event::Handshake { generation, .. } => return self.p2p_handshake(generation),
            host::Event::Exited { id, generation, .. } => {
                let Some(p) = self.procs.get_mut(&id).filter(|p| p.generation == generation) else {
                    return;
                };
                p.pid = None;
            }
            host::Event::GenEnd { id, generation, .. } => {
                // 还没回的 call、watch 订阅随这一代作废（C9、D4）
                self.pending.retain(|p| !(p.caller == id && p.generation == generation));
                self.watchers.retain(|w| !(w.0 == id && w.1 == generation));
                self.coord.gen_end(&id, generation);
                self.coord_flush();
                return self.p2p_gen_end(&id, generation);
            }
            host::Event::ThreadStuck { .. } => {
                return self.set_health(|h| h.stuck = Some(h.stuck.map_or((1, unix_ms()), |(n, t)| (n + 1, t))));
            }
            host::Event::Watcher(crate::keeper::WatcherEvent::GaveUp { .. }) => {
                return self.set_health(|h| h.watcher = h.watcher.or(Some(unix_ms())));
            }
            host::Event::Track { id, why, .. } => {
                let line = format!("{id}：{why}");
                return self.set_health(|h| h.track = Some(h.track.take().map_or((1, unix_ms(), line.clone()), |(n, t, _)| (n + 1, t, line.clone()))));
            }
            host::Event::Reaped { report, .. } => {
                if reap_failed(&report) {
                    let line = report.line();
                    self.set_health(|h| h.reap = Some(h.reap.take().map_or((1, unix_ms(), line.clone()), |(n, t, _)| (n + 1, t, line.clone()))));
                }
                return;
            }
            _ => return,
        }
        self.reconcile();
    }

    /// 启用、停用、重启（B3）。返回要等的结果；`None` 是已经办完了。
    /// `copied`：启用带了 `copy`，并且核对过就是确认框上那一份。
    fn act(&mut self, a: Action, id: &str, caller: Option<&str>, copied: bool) -> Result<Option<Wait>, CallError> {
        // 「不在了」时点停用：删掉这条启用记录，这一项从列表里拿掉（B3）
        if a == Action::Disable && self.entries.values().any(|r| r.id.as_deref() == Some(id) && r.st == St::Gone) {
            self.settings.remove_record(id).map_err(|e| err("io", format!("写不了 settings.json：{e}")))?;
            crate::log::log(&format!("{id} 不在了，人点了停用：删掉它的启用记录"));
            self.reconcile();
            return Ok(None);
        }
        let Some((_, r)) = self.entries.iter().find(|(_, r)| r.id.as_deref() == Some(id) && is_actionable(&r.st)) else {
            return Err(match self.entries.values().find(|r| r.id.as_deref() == Some(id)) {
                Some(r) => err("not_allowed", format!("{id} 现在是「{}」，不能{}", r.st.code(), verb(a))),
                None => err("not_found", format!("没有 {id}")),
            });
        };
        let (dir, st) = (r.dir.clone(), r.st.clone());
        // 固定的插件（B3）：谁来都不能停用；在跑、启动中时不能重启（出错、没响应时重启是修它，照常）
        if fixed(r.source, r.man.as_ref()) {
            match a {
                Action::Disable => return Err(err("denied", format!("{id} 是固定的插件，不能停用"))),
                Action::Restart if matches!(st, St::Running | St::Starting) => {
                    return Err(err("denied", format!("{id} 是固定的插件，在跑时不能重启")));
                }
                _ => {}
            }
        }
        match a {
            Action::Enable => {
                if matches!(st, St::Discovered | St::Stopped) {
                    // 清单多写了没同意过的 uses：只认针对这一份的确认（带 copy），不带的不能把新的记成同意过。
                    // 发请求的人看到的可能是变之前的那份「不用问」
                    if !copied && st == St::Stopped && self.uses_changed(r) {
                        return Err(err("changed", "插件的清单多写了要用的能力，请重新确认"));
                    }
                    // 启用 → 编译界面文件 → 启动中（B3）：每次启用都重编，编过才起
                    self.ui_need.insert(id.into(), None);
                    self.ui_bad.remove(id);
                    // 用户插件：存下这一次同意的 uses（P6）；内置的不问、不存
                    let r = match (r.source, &r.man) {
                        (Source::User, Some(m)) => self.settings.set_record_uses(id, &dir, &m.uses),
                        _ => self.settings.set_record(id, true, &dir),
                    };
                    r.map_err(|e| err("io", format!("写不了 settings.json：{e}")))?;
                    self.reconcile();
                }
                Ok(Some(Wait::Enabled(id.into())))
            }
            Action::Disable => {
                // 能调 host.plugins 的都是固定的插件，上面已经拒了；这一道留着做保险
                if caller == Some(id) {
                    return Err(err("denied", "不能停用自己"));
                }
                if st == St::Discovered {
                    return Err(err("not_allowed", format!("{id} 还没启用过")));
                }
                // 看实际正在用的那套，不看设置里写的：设置里的找不到时用的是内置浅色
                if st == St::Enabled && id == self.cur_theme {
                    return Err(err("not_allowed", "这套主题正在用，先换成别的再停"));
                }
                if st != St::Stopped {
                    self.settings
                        .set_record(id, false, &dir)
                        .map_err(|e| err("io", format!("写不了 settings.json：{e}")))?;
                    // 还在等界面编的那次作废，之后到的结果对不上 ask
                    self.ui_need.remove(id);
                    self.reconcile();
                }
                Ok(Some(Wait::Stopped(id.into())))
            }
            // 界面文件有错的没有进程：重启就是重新查、编一次，编过才起
            Action::Restart if self.ui_bad.remove(id).is_some() => {
                self.ui_need.insert(id.into(), None);
                self.reconcile();
                Ok(Some(Wait::Enabled(id.into())))
            }
            Action::Restart => match self.procs.get(id) {
                Some(p) if !p.stopping => {
                    let before = p.generation;
                    self.host.request(Request::Restart(id.into()));
                    Ok(Some(Wait::Restarted(id.into(), before)))
                }
                _ => Err(err("not_allowed", format!("{id} 现在是「{}」，不能重启", st.code()))),
            },
        }
    }

    /// 等着的 `call` 有结果了就回。
    fn settle(&mut self) {
        let mut done = vec![];
        for (i, p) in self.pending.iter().enumerate() {
            if let Some(r) = self.check(&p.wait) {
                done.push((i, r));
            }
        }
        for (i, r) in done.into_iter().rev() {
            let p = self.pending.remove(i);
            self.reply(&p.caller, p.generation, p.id, r);
        }
    }

    fn check(&self, w: &Wait) -> Option<Result<Value, CallError>> {
        let find = |id: &str| self.entries.iter().find(|(_, r)| r.id.as_deref() == Some(id) && is_actionable(&r.st));
        let failed = |k: &str, r: &Rec| Some(Err(err("failed", format!("{k}：{} {}", r.st.code(), r.st.reason()))));
        match w {
            Wait::Enabled(id) => {
                let Some((k, r)) = find(id) else {
                    return Some(Err(err("failed", format!("{id} 不在列表里了"))));
                };
                match r.st {
                    St::Running | St::Enabled | St::Unresponsive => Some(Ok(self.json(k, false))),
                    St::Starting => None,
                    _ => failed(k, r),
                }
            }
            Wait::Stopped(id) => {
                let (k, r) = find(id)?;
                (r.st == St::Stopped && !self.procs.contains_key(id)).then(|| Ok(self.json(k, false)))
            }
            Wait::Restarted(id, before) => {
                let (k, r) = find(id)?;
                match r.st {
                    St::Running if r.generation > *before => Some(Ok(self.json(k, false))),
                    St::Error(_) if r.generation > *before => failed(k, r),
                    St::Stopped => failed(k, r),
                    _ => None,
                }
            }
        }
    }

    fn reply(&self, caller: &str, generation: u64, id: u64, r: Result<Value, CallError>) {
        let result = match r {
            Ok(v) => Outcome::Ok(v),
            Err(e) => Outcome::Err(e),
        };
        self.host.send(caller, generation, &HostMsg::Reply { id, result, conn: false });
    }

    fn call(&mut self, caller: String, generation: u64, id: u64, cap: &str, method: &str, args: &Value) {
        // 和调别的插件的、host.procs 的共用 16 个（P5、X3）
        if self.waiting_all(&caller, generation) as u64 >= finyard_plugin::proto::Limits::DEFAULT.calls {
            return self.reply(&caller, generation, id, Err(err("busy", "同时在等回包的 call 已经 16 个")));
        }
        if cap != CAP {
            return self.host_cap_call(caller, generation, id, cap, method, args);
        }
        // 内置来源，并且清单里写了 uses = ["host.plugins"]（C9）
        let allowed = self
            .procs
            .get(&caller)
            .and_then(|p| self.entries.get(&p.key))
            .is_some_and(|r| fixed(r.source, r.man.as_ref()));
        if !allowed {
            return self.reply(
                &caller,
                generation,
                id,
                Err(err("denied", "只给内置并且声明了 uses = [\"host.plugins\"] 的插件")),
            );
        }
        if let (Some(calls), Some(m)) = (&self.calls, METHODS.iter().find(|m| **m == method)) {
            *calls.lock().unwrap_or_else(|e| e.into_inner()).entry((caller.clone(), *m)).or_default() += 1;
        }
        let target = args.get("id").and_then(Value::as_str);
        let r: Result<Option<Wait>, CallError> = match (method, target) {
            ("list", _) => {
                if self.entries.len() > LIST_MAX {
                    Err(err("too_many", format!("{} 个插件，超过 {LIST_MAX} 个", self.entries.len())))
                } else {
                    Ok(None)
                }
            }
            ("watch", _) => {
                if !self.watchers.contains(&(caller.clone(), generation)) {
                    self.watchers.push((caller.clone(), generation));
                }
                Ok(None)
            }
            ("health", _) => Ok(None),
            ("logs", Some(t)) if theme::valid_id(t) => Ok(None),
            ("set_theme", Some(t)) => self.set_theme(t).map(|_| None),
            ("enable", Some(t)) => {
                let copy = args.get("copy").and_then(Value::as_str);
                self.same_copy(t, copy).and_then(|_| self.act(Action::Enable, t, Some(&caller), copy.is_some()))
            }
            ("disable", Some(t)) => self.act(Action::Disable, t, Some(&caller), false),
            ("restart", Some(t)) => self.act(Action::Restart, t, Some(&caller), false),
            ("logs" | "set_theme" | "enable" | "disable" | "restart", None) => Err(err("bad_args", "要 {\"id\": …}")),
            _ => Err(err("unknown_method", format!("没有方法 {method}"))),
        };
        match r {
            Err(e) => self.reply(&caller, generation, id, Err(e)),
            Ok(Some(wait)) => match self.check(&wait) {
                Some(r) => self.reply(&caller, generation, id, r),
                None => self.pending.push(Pending {
                    caller,
                    generation,
                    id,
                    wait,
                    deadline: Instant::now() + CALL_TIMEOUT,
                }),
            },
            Ok(None) => {
                let ok = match method {
                    "list" => Value::Array(self.entries.keys().map(|k| self.json(k, true)).collect()),
                    "health" => self.health.json(),
                    "logs" => {
                        let n = args.get("lines").and_then(Value::as_u64).unwrap_or(200);
                        self.logs(target.unwrap_or_default(), n as usize)
                    }
                    _ => json!({}),
                };
                self.reply(&caller, generation, id, Ok(ok));
            }
        }
    }

    /// 插件日志的最后 n 行，从最新的往前按字节截到 64 KiB（C7）。
    fn logs(&self, id: &str, n: usize) -> Value {
        let base = self.root.join("logs/plugins").join(format!("{id}.log"));
        let mut text = String::new();
        // 当前文件不够 n 行就把换下来的旧文件接在前面
        for p in [base.with_extension("log.1"), base.clone()] {
            if let Ok(b) = std::fs::read(&p) {
                text.push_str(&String::from_utf8_lossy(&b));
            }
        }
        let mut lines: Vec<&str> = vec![];
        // 整条回包算在 64 KiB 里：留 128 字节给外壳（`{"t":"reply","id":…,"ok":{"lines":[…],"truncated":true}}`）
        let mut bytes = 128;
        let mut truncated = false;
        for l in text.lines().rev() {
            if lines.len() >= n {
                break;
            }
            let sz = serde_json::to_string(l).map_or(l.len(), |s| s.len()) + 1;
            if bytes + sz > LOGS_MAX {
                truncated = true;
                break;
            }
            bytes += sz;
            lines.push(l);
        }
        lines.reverse();
        json!({"lines": lines, "truncated": truncated})
    }

    /// 检查是一个已启用的主题插件，写进 settings.json，给每个在跑的插件发 `theme`，再交给界面（C9、E4）。
    fn set_theme(&mut self, id: &str) -> Result<(), CallError> {
        let (key, _) = self
            .entries
            .iter()
            .find(|(_, r)| r.id.as_deref() == Some(id) && r.st == St::Enabled && r.man.as_ref().is_some_and(|m| m.theme.is_some()))
            .ok_or_else(|| err("not_allowed", format!("{id} 不是已启用的主题插件")))?;
        let path = self
            .folders
            .get(key)
            .map(|f| f.path.clone())
            .ok_or_else(|| err("not_allowed", "文件夹不在了"))?;
        let theme = load_theme(&path).ok_or_else(|| err("failed", "主题文件读不出来"))?;
        self.settings.set_theme(id).map_err(|e| err("io", format!("写不了 settings.json：{e}")))?;
        self.host.request(Request::Theme(theme.to_json()));
        self.theme_now(id);
        let _ = self.out.send(Event::Theme(theme));
        Ok(())
    }
}

fn verb(a: Action) -> &'static str {
    match a {
        Action::Enable => "启用",
        Action::Disable => "停用",
        Action::Restart => "重启",
    }
}

/// 清单有错、重名、不在了的不能动（B1、B4）。
fn is_actionable(st: &St) -> bool {
    !matches!(st, St::ManifestError(_) | St::Duplicate(_) | St::Gone)
}

fn proc_state(s: &host::State) -> St {
    match s {
        host::State::Starting => St::Starting,
        host::State::Running => St::Running,
        host::State::Unresponsive => St::Unresponsive,
        host::State::Error(w) => St::Error(w.clone()),
        // 收完了的不在 procs 里
        host::State::Stopped => St::Stopped,
    }
}
