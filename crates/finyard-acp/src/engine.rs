//! 会话引擎：调用、订阅、代理的事件、定时的事都排进同一个通道，在一个线程上一件一件做。
//! 所以「补的那一批」「history 的内容和 rev」都是同一刻的样子。
//!
//! 空闲回收（每秒看一次）：代理接好了、没在忙、没有等人的卡片、没有后台任务、没有排着的话，**全部满足**并且闲够了才停。
//! 一次性交办（`ephemeral`）不等，一轮完了马上停。停了以后底账还在，再说话就起一个新的代理、续上原来的会话，
//! 并且在对话里写明是唤醒的、上下文接没接上。
use crate::backend::{self, Backend, CatalogItem};
use crate::conv::*;
use crate::driver::*;
use crate::items::*;
use crate::store::{INDEX, OWN, Store};
use crate::{acp, freehand, proc, registry};
use finyard_core::procinfo::local_day;
use finyard_plugin::agent::*;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// 回一个调用：从引擎线程上调。
pub type Reply = Box<dyn FnOnce(Result<Value, Err>) + Send>;
/// 发订阅事件：（订阅号，事件名，内容）。
pub type Sink = Arc<dyn Fn(u64, &str, Value) + Send + Sync>;
/// 向核心的 `host.coord` 报一件事：（方法，参数）。不等回音。
pub type Facts = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

/// 各种等多久。测试改短。
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// 起代理、开好会话最多等多久（续接要等它的 MCP 服务起来）
    pub init_wait: Duration,
    /// 打断以后多久这一轮还没结束，就停进程
    pub interrupt_wait: Duration,
    /// 停代理的各步
    pub waits: Waits,
    /// 出字合并：最多每隔这么久发一条
    pub delta_every: Duration,
    /// 索引晚写多久
    pub index_delay: Duration,
    /// 问登录 shell 要 `PATH` 最多等多久
    pub path_wait: Duration,
    /// 会改东西的调用排了这么久才轮到，就不做了：调用方多半已经超时、把字还给人了
    pub stale_call: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            init_wait: Duration::from_secs(60),
            interrupt_wait: Duration::from_secs(10),
            waits: Waits {
                stdin: Duration::from_secs(5),
                term: Duration::from_secs(3),
                // 核心发 bye 以后 2 秒强杀：要在那之前自己收完。后面先冻后杀、读完输出还要最多 0.6 秒
                bye: Duration::from_millis(800),
                write: Duration::from_secs(30),
            },
            delta_every: Duration::from_millis(33),
            index_delay: Duration::from_secs(1),
            path_wait: Duration::from_secs(15),
            stale_call: Duration::from_secs(8),
        }
    }
}

pub struct Config {
    /// `$FINYARD_DATA_DIR`
    pub data_dir: PathBuf,
    /// 能起的代理（`catalog_mode == true` 时由三源自动构建并热重载，末尾为可选兜底 `freehand`）
    pub backends: Vec<Backend>,
    /// 用户显式设置的默认代理名；`None` 表示尚未设置（绝不回退到首项）
    pub default_backend: Option<String>,
    /// 是否启用三源目录自动发现与热重载（正式插件为 `true`，纯自定义驱动测试可为 `false`）
    pub catalog_mode: bool,
    /// `agents.json` 路径覆写；`None` 时默认 `<data_dir>/agents.json`
    pub agents_file: Option<PathBuf>,
    /// 是否应用 `FINYARD_ACP_<NAME>_BIN` / `_ARGS` 环境变量覆写
    pub apply_env_overrides: bool,
    /// 活跃后端列表变化时回调（用于通知 `Link::up` 同步 `host.coord/watch`）
    pub on_backends: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    /// 注册表抓取器；`None` 时使用默认 [`registry::CurlFetcher`]
    pub fetcher: Option<Arc<dyn registry::RegistryFetcher>>,
    /// 问哪个登录 shell 要 `PATH`。`None`：不问，用自己的
    pub login_shell: Option<PathBuf>,
    /// 协调工具桥可能在哪，按先后找。每次起代理时现找
    pub bridges: Vec<PathBuf>,
    pub timing: Timing,
    /// 插件日志（插件里是标准错误）
    pub log: Log,
    pub facts: Facts,
    /// 一个代理退了以后，请主程序再收一遍它的后代
    pub reap: Option<Reap>,
}

/// 核心交来的事，由 [`crate::link`] 转进来。
pub enum Order {
    /// 一句话送进会话，没写会话就新开一个。先排好、压着。回 `{conv, queued, turn_seq}`
    Mail(Value),
    /// 核心记下「送到了」：那一句可以说了
    Go { conv: String, id: String },
    /// 核心没认：那一句不说了
    Drop { conv: String, id: String, why: String },
    /// 人在待处理里答了一张权限卡
    Permit(Value),
}

enum Msg {
    /// 最后一个是调用到的时刻
    Call(String, Value, Reply, Instant),
    Sub(u64, String, Value, Reply),
    Unsub(u64),
    Order(Order, Sender<Result<Value, Err>>),
    Bye(Sender<()>),
    /// 会话、它的第几个代理、事件、占多少字节
    Agent(String, u64, Event, usize, Arc<Budget>),
    /// 登录 shell 的 PATH 问完了（拿不到是 None）
    Path(Option<String>),
    /// 后台 `refresh_catalog` 完成了
    RefreshDone {
        path: Option<String>,
        fetched: bool,
        fetch_error: Option<String>,
    },
    /// 后台 `install_backend` 完成了
    InstallDone {
        id: String,
        result: Result<PathBuf, String>,
        reply: Reply,
    },
}

/// 一个代理交给引擎、还没处理的事：最多这么多件、这么多字节。到了，驱动就在 [`Emit`] 里等。
/// 至少放一件，不然超过字节上限的一件永远交不出去。
const IN_EVENTS: usize = 256;
const IN_BYTES: usize = 8 << 20;

#[derive(Default)]
struct Budget {
    used: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl Budget {
    fn take(&self, len: usize) {
        let mut g = self.used.lock().unwrap();
        while g.0 > 0 && (g.0 + 1 > IN_EVENTS || g.1 + len > IN_BYTES) {
            g = self.cv.wait(g).unwrap();
        }
        g.0 += 1;
        g.1 += len;
    }

    fn give(&self, len: usize) {
        let mut g = self.used.lock().unwrap();
        g.0 -= 1;
        g.1 -= len;
        self.cv.notify_all();
    }
}

/// 对外的把手。能复制，能交给别的线程。
#[derive(Clone)]
pub struct Agent {
    tx: Sender<Msg>,
    /// 收到 bye 就打上：读存盘读到一半也能看到，不用等读完
    bye: Arc<AtomicBool>,
}

impl Agent {
    /// 起引擎线程。读存盘在那个线程上做，不占握手的时限；读完之前来的调用、订阅、bye 排着，读完按先后处理。
    pub fn start(cfg: Config, sink: Sink) -> std::io::Result<Agent> {
        let (tx, rx) = mpsc::channel();
        let mut e = Eng::new(cfg, sink, tx.clone())?;
        let bye = e.bye_flag.clone();
        std::thread::Builder::new().name("finyard-acp".into()).spawn(move || {
            e.load();
            e.run(rx)
        })?;
        Ok(Agent { tx, bye })
    }

    /// `reply` 在引擎线程上调。
    pub fn call(&self, method: &str, args: Value, reply: Reply) {
        if let Err(mpsc::SendError(Msg::Call(_, _, r, _))) = self.tx.send(Msg::Call(method.into(), args, reply, Instant::now())) {
            r(Err(down()));
        }
    }

    /// 等着拿回答，最多 30 秒。
    pub fn call_wait(&self, method: &str, args: Value) -> Result<Value, Err> {
        let (tx, rx) = mpsc::channel();
        self.call(method, args, Box::new(move |r| drop(tx.send(r))));
        rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| Err(err("down", "30 秒没回")))
    }

    /// 办一件核心交来的事，等办完。办的都是马上能完的；引擎还在读存盘的话等它读完。
    pub fn order(&self, o: Order) -> Result<Value, Err> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::Order(o, tx)).map_err(|_| down())?;
        rx.recv().unwrap_or_else(|_| Err(down()))
    }

    /// 订阅。`id` 由调用方给，之后的事件带着它。先回 `reply`，再发补的。
    pub fn sub(&self, id: u64, method: &str, args: Value, reply: Reply) {
        if let Err(mpsc::SendError(Msg::Sub(_, _, _, r))) = self.tx.send(Msg::Sub(id, method.into(), args, reply)) {
            r(Err(down()));
        }
    }

    pub fn unsub(&self, id: u64) {
        let _ = self.tx.send(Msg::Unsub(id));
    }

    /// 收到 `bye`：停掉全部代理，等它们和它们的后代都没了才返回。最多等 `wait`。
    pub fn shutdown(&self, wait: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.bye.store(true, Ordering::SeqCst);
        self.tx.send(Msg::Bye(tx)).is_ok() && rx.recv_timeout(wait).is_ok()
    }
}

fn down() -> Err {
    err("down", "外部代理插件在关")
}

const RESUMED: &str = "上次外部代理插件断了，这一轮没跑完。说『继续』能接着做";

#[derive(Clone, PartialEq)]
enum SubOn {
    Sessions,
    Conv(String),
}

enum Timer {
    /// 起得太久
    Init(String, u64),
    /// 打断以后还没停：会话、第几个代理、第几轮
    Interrupt(String, u64, u64),
}

/// 一种代理上次报的样子，存在 `acp.json` 里：没起代理也知道有哪些模型。
#[derive(Default)]
struct Known {
    version: String,
    models: Vec<Model>,
}

struct Eng {
    cfg: Config,
    sink: Sink,
    store: Store,
    tx: Sender<Msg>,
    convs: BTreeMap<String, Conv>,
    subs: BTreeMap<u64, SubOn>,
    /// 会话列表的修订号
    srev: u64,
    closing: bool,
    bye: Vec<Sender<()>>,
    /// 之后新起的会话用的空闲时长
    policy: Policy,
    known: BTreeMap<String, Known>,
    today_usd: f64,
    day: (i32, i32),
    info_sent: Value,
    timers: Vec<(Instant, Timer)>,
    /// 登录 shell 的 PATH：`None` 还在问；`Some(None)` 问完了没拿到
    path: Option<Option<String>>,
    path_cancel: Arc<AtomicBool>,
    /// 等 PATH 问完才能起代理的会话
    path_waiting: Vec<String>,
    touched: BTreeSet<String>,
    index_due: Option<Instant>,
    delta_due: Option<Instant>,
    delta_last: Instant,
    tick_due: Instant,
    bye_flag: Arc<AtomicBool>,
    /// 读存盘时收到 bye，没读完：内存里的会话不全，不回调用、不写索引
    load_aborted: bool,
    /// 插件这一次起来的记号，放进卡片的 `req`：插件重启以后，旧卡片不会撞上新卡片
    boot: String,
    /// 用户显式设置的默认代理名；`None` 时禁止回退首项
    default_backend: Option<String>,
    /// 最近一次解析出的完整目录项（供 `catalog` 只读返回）
    catalog_items: Vec<CatalogItem>,
    /// 官方注册表缓存的拉取时间（Unix 秒）
    registry_cached_at: Option<u64>,
    /// 上一次通过 `on_backends` 同步给 `host.coord/watch` 的后端名列表
    last_watched: Vec<String>,
    /// `refresh_catalog` 单飞防重入状态
    refresh_in_flight: bool,
    refresh_fetching: bool,
    refresh_need_fetch: bool,
    refresh_waiters: Vec<Reply>,
    /// 正在后台安装中的代理 ID（防同一代理并发安装）
    installing: BTreeSet<String>,
}

impl Eng {
    fn new(mut cfg: Config, sink: Sink, tx: Sender<Msg>) -> std::io::Result<Eng> {
        let store = Store::new(&cfg.data_dir)?;
        let path_cancel: Arc<AtomicBool> = Arc::default();
        let mut path = Some(None);
        if let Some(shell) = cfg.login_shell.clone() {
            path = None;
            let (cancel, wait, tx) = (path_cancel.clone(), cfg.timing.path_wait, tx.clone());
            std::thread::Builder::new().name("finyard-acp-path".into()).spawn(move || {
                let _ = tx.send(Msg::Path(proc::login_path_with(&shell, wait, &cancel)));
            })?;
        }
        let mut default_backend = cfg.default_backend.clone();
        let mut catalog_items = vec![];
        let mut registry_cached_at = None;
        if cfg.catalog_mode {
            let init_path = std::env::var("PATH").unwrap_or_default();
            let agents = cfg.agents_file.clone().unwrap_or_else(|| cfg.data_dir.join(registry::AGENTS));
            let resolved = backend::resolve_catalog(&cfg.data_dir, &agents, &init_path, path.is_some(), cfg.apply_env_overrides, &cfg.log);
            cfg.backends = resolved.backends;
            default_backend = resolved.default_backend;
            catalog_items = resolved.items;
            registry_cached_at = resolved.registry_cached_at;
        }
        let last_watched: Vec<String> = cfg.backends.iter().map(|b| b.name.clone()).collect();
        if let Some(cb) = &cfg.on_backends {
            cb(last_watched.clone());
        }
        Ok(Eng {
            cfg,
            sink,
            store,
            tx,
            convs: BTreeMap::new(),
            subs: BTreeMap::new(),
            srev: 1,
            closing: false,
            bye: vec![],
            policy: Policy::default(),
            known: BTreeMap::new(),
            today_usd: 0.0,
            day: local_day(now_ms()),
            info_sent: Value::Null,
            timers: vec![],
            path,
            path_cancel,
            path_waiting: vec![],
            touched: BTreeSet::new(),
            index_due: None,
            delta_due: None,
            delta_last: Instant::now(),
            tick_due: Instant::now() + Duration::from_secs(1),
            bye_flag: Arc::default(),
            load_aborted: false,
            boot: format!("{:x}{}", now_ms(), rand_hex(2)),
            default_backend,
            catalog_items,
            registry_cached_at,
            last_watched,
            refresh_in_flight: false,
            refresh_fetching: false,
            refresh_need_fetch: false,
            refresh_waiters: vec![],
            installing: BTreeSet::new(),
        })
    }

    fn log(&self, s: &str) {
        (self.cfg.log)(s)
    }

    fn conv(&mut self, id: &str) -> &mut Conv {
        self.convs.get_mut(id).expect("会话在才走到这里")
    }

    fn title(&self, id: &str) -> String {
        let name = self.convs[id].m("backend");
        self.cfg.backends.iter().find(|b| b.name == name).map_or(name, |b| b.title.clone())
    }

    // ───────────── 起来时

    fn load(&mut self) {
        let t = Instant::now();
        if let Some(own) = self.store.read_json(OWN) {
            self.policy = serde_json::from_value(own["policy"].clone()).unwrap_or_default();
            for (name, k) in own["backends"].as_object().into_iter().flatten() {
                let models = k["models"].as_array().into_iter().flatten();
                let known = Known {
                    version: s(k, "version"),
                    models: models
                        .map(|m| Model {
                            value: s(m, "value"),
                            name: s(m, "name"),
                            description: s(m, "description"),
                        })
                        .collect(),
                };
                self.known.insert(name.clone(), known);
            }
        }
        let index = self.store.read_json(INDEX).unwrap_or(Value::Null);
        let today = local_day(now_ms());
        let (mut read, mut rebuilt) = (0, 0);
        for (id, size, mtime) in self.store.list() {
            // 读两本底账之间看一次 bye：读得很慢时也能及时关
            if self.bye_flag.load(Ordering::SeqCst) {
                self.load_aborted = true;
                return self.log("读存盘时收到 bye，没读完");
            }
            let mut c = Conv::new(id.clone());
            let ix = Some(&index["convs"][&id]).filter(|e| e["upto"].as_u64() == Some(size));
            // 今天改过的要读：今天的花费从今天的 turn_end 加起来
            let fresh = local_day(mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)) == today;
            if let Some(e) = ix {
                c.from_index(&e["sum"]);
            }
            if ix.is_none() || fresh {
                let l = match self.store.read(&id) {
                    Ok(l) => l,
                    Err(e) => {
                        self.log(&format!("读不了会话 {id} 的底账，不列出来：{e}"));
                        continue;
                    }
                };
                read += 1;
                rebuilt += usize::from(ix.is_none());
                for it in l.items.values().filter(|it| it.get("kind") == Some(&"turn_end".into())) {
                    let n = |k: &str| it.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                    if local_day(n("at_ms") as u64) == today {
                        self.today_usd += n("turn_usd");
                    }
                }
                c.absorb_stats(&l.items);
                c.meta = l.meta;
            }
            c.upto = size;
            c.sum = c.summary();
            c.sum["rev"] = 1.into();
            self.convs.insert(id, c);
        }
        if rebuilt > 0 {
            self.index_due = Some(Instant::now());
        }
        self.log(&format!(
            "起来了：{} 个会话，读了 {read} 本底账，重建 {rebuilt} 个摘要，用了 {} ms；默认空闲 {} 秒停代理",
            self.convs.len(),
            t.elapsed().as_millis(),
            self.policy.idle_stop_secs
        ));
    }

    /// 用到才读进内存。读不了就回错，也不往底账追加：不能当成一本空底账，不然新条目从 n=1 写起，盖掉原来的。
    fn ensure_loaded(&mut self, id: &str) -> Result<(), Err> {
        let c = self.convs.get_mut(id).expect("会话在才走到这里");
        c.last_used = Instant::now();
        if c.items.is_some() {
            return Ok(());
        }
        let lg = self.store.read(id).map_err(|e| {
            (self.cfg.log)(&format!("读不了会话 {id} 的底账：{e}"));
            err("broken", format!("读不了这个会话的存盘：{e}"))
        })?;
        c.meta = lg.meta;
        if c.load_items(lg.items) {
            c.note("resumed", RESUMED);
        }
        self.touched.insert(id.into());
        Ok(())
    }

    // ───────────── 主循环

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let now = Instant::now();
            let next = self
                .timers
                .iter()
                .map(|t| t.0)
                .chain(self.index_due)
                .chain(self.delta_due)
                .chain([self.tick_due])
                .min()
                .unwrap_or(now);
            match rx.recv_timeout(next.saturating_duration_since(now)) {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.due();
            self.flush_all();
        }
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Call(_, _, reply, _) | Msg::Sub(_, _, _, reply) if self.load_aborted => reply(Err(down())),
            Msg::Call(method, args, reply, at) => {
                self.flush_all();
                let waited = at.elapsed();
                if !matches!(method.as_str(), "history" | "list" | "catalog") && waited >= self.cfg.timing.stale_call {
                    self.log(&format!("调用 {} 排了 {} ms 才轮到，不做", cut_chars(&method, 64), waited.as_millis()));
                    reply(Err(err("broken", "外部代理插件刚起来，这一条等太久没做，请再发一次")));
                    return;
                }
                match method.as_str() {
                    "refresh_catalog" => self.m_refresh_catalog(&args, reply),
                    "install_backend" => self.m_install_backend(&args, reply),
                    _ => {
                        let r = self.call(&method, &args);
                        reply(r);
                    }
                }
            }
            Msg::Sub(id, method, args, reply) => {
                self.flush_all();
                self.sub(id, &method, &args, reply);
            }
            Msg::Order(_, tx) if self.load_aborted => drop(tx.send(Err(down()))),
            Msg::Order(o, tx) => drop(tx.send(self.order(o))),
            Msg::Unsub(id) => {
                if let Some(SubOn::Conv(c)) = self.subs.remove(&id)
                    && let Some(c) = self.convs.get_mut(&c)
                {
                    c.last_used = Instant::now();
                }
            }
            Msg::Bye(tx) => self.on_bye(tx),
            Msg::Agent(id, no, ev, size, b) => {
                if size > 0 {
                    b.give(size);
                }
                // 换过代理以后，旧的那个迟到的事件不认
                if self.current(&id, no) {
                    self.on_event(&id, ev);
                    self.touched.insert(id);
                }
            }
            Msg::Path(p) => self.on_path(p),
            Msg::RefreshDone { path, fetched, fetch_error } => self.on_refresh_done(path, fetched, fetch_error),
            Msg::InstallDone { id, result, reply } => self.on_install_done(id, result, reply),
        }
    }

    /// 会话现在接着的还是不是第 `no` 个代理。
    fn current(&self, id: &str, no: u64) -> bool {
        self.convs.get(id).is_some_and(|c| c.live.is_some() && c.agent_gen == no)
    }

    fn due(&mut self) {
        let now = Instant::now();
        let (fire, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.timers).into_iter().partition(|t| t.0 <= now);
        self.timers = keep;
        for (_, t) in fire {
            match t {
                Timer::Init(id, no) => {
                    if self.current(&id, no) && self.convs[&id].live.as_ref().is_some_and(|l| !l.ready && l.stop.is_none()) {
                        self.init_late(&id);
                    }
                }
                Timer::Interrupt(id, no, turn) => {
                    let c = &self.convs[&id];
                    if self.current(&id, no) && c.busy && c.interrupted && c.turn_seq == turn {
                        self.conv(&id).note("exited", "打断没停下，结束了代理进程。再说话会接上原来的会话");
                        self.begin_stop(&id, Stop::Interrupt);
                    }
                }
            }
        }
        if now >= self.tick_due {
            self.tick_due = now + Duration::from_secs(1);
            self.tick();
        }
        if self.delta_due.is_some_and(|d| d <= now) {
            self.flush_deltas();
        }
        if self.index_due.is_some_and(|d| d <= now) {
            self.write_index();
        }
    }

    /// 每秒一次：空闲的停、从内存放掉、没写成的再写、动静条往左挪。
    fn tick(&mut self) {
        // 过了午夜：今天的花费从 0 起
        self.roll_day();
        let ids: Vec<String> = self.convs.keys().cloned().collect();
        for id in ids {
            self.reclaim(&id);
            let subbed = self.subs.values().any(|s| *s == SubOn::Conv(id.clone()));
            let c = self.conv(&id);
            // 轮次外面说的话（后台任务做完了）没有结束的信号：停了一秒就收住
            if !c.busy && c.open.is_some() && c.quiet_for(Duration::from_secs(1)) {
                c.close_text();
            }
            let unload = Duration::from_secs(c.policy().unload_secs);
            if c.items.is_some() && c.live.is_none() && !subbed && !c.busy && c.queue.is_empty() && c.all_saved() && c.last_used.elapsed() >= unload {
                c.unload();
            }
            if c.trim_act() || c.live.is_some() || !c.all_saved() || c.sum["bars"] != json!(vec![0; 20]) {
                self.touched.insert(id);
            }
        }
    }

    /// 能停就停。只有闲着的条件全部满足、又闲够了（一次性交办不用等）才停。
    fn reclaim(&mut self, id: &str) {
        let c = self.convs.get_mut(id).expect("会话在才走到这里");
        if self.closing || !c.at_rest() || !c.quiet_enough() {
            return;
        }
        // 有没收尾的工具调用：它起的东西还在跑，就是真的后台任务，不停。
        // 什么都没在跑、又一直没动静的，是代理忘了报收尾，不能让它把进程一直占着
        if let Some(t0) = c.tools.values().filter(|t| t.running).map(|t| t.t0_us).min() {
            let live = c.live.as_ref().expect("at_rest 查过");
            if live.driver.working_since(t0.saturating_sub(500_000)) {
                return;
            }
            c.note("exited", &format!("有 {} 个工具调用一直没收尾，它们起的命令也都不在了，不再等", c.bg()));
            c.cut_tools();
        }
        let kind = if c.flag("ephemeral") { Stop::Done } else { Stop::Idle };
        let secs = c.policy().idle_stop_secs;
        self.log(&match kind {
            Stop::Done => format!("会话 {id} 是一次性交办，这一轮完了，停代理"),
            _ => format!("会话 {id} 空闲满 {secs} 秒，停代理"),
        });
        self.begin_stop(id, kind);
    }

    // ───────────── 存盘、发事件

    fn emit(&self, on: &SubOn, name: &str, data: Value) {
        for (sub, _) in self.subs.iter().filter(|(_, o)| *o == on) {
            (self.sink)(*sub, name, data.clone());
        }
    }

    fn flush_all(&mut self) {
        for id in std::mem::take(&mut self.touched) {
            self.flush(&id);
        }
        let info = self.info();
        if info != self.info_sent {
            self.emit(&SubOn::Sessions, "info", info.clone());
            self.info_sent = info;
        }
    }

    /// 改过的条目：编修订号、写底账、发 `items`；摘要变了：编会话列表的修订号、发 `summaries`。
    fn flush(&mut self, id: &str) {
        let Some(c) = self.convs.get_mut(id) else { return };
        let mut out = vec![];
        for n in std::mem::take(&mut c.dirty) {
            c.rev += 1;
            c.pending.remove(&n);
            let rev = c.rev;
            let it = &mut c.items.as_mut().unwrap()[n as usize - 1];
            it.insert("rev".into(), rev.into());
            // 各字段都有上限，这里再兜一次：一个条目超过 128 KiB 就换成一行说明，不存、不发原样的
            if json_len(&Value::Object(it.clone())) > ITEM_MAX {
                let kind = it["kind"].as_str().unwrap_or("").to_string();
                (self.cfg.log)(&format!("会话 {id}：条目 {n}（{kind}）超过 128 KiB，换成说明"));
                let note =
                    json!({"n": n, "rev": rev, "kind": "note", "at_ms": now_ms(), "what": "error", "text": format!("这一条（{kind}）超过 128 KiB，没存")});
                *it = note.as_object().unwrap().clone();
            }
            c.unsaved.insert(n);
            if it["kind"] == "text"
                && let Some(t) = it["text"].as_str().filter(|t| !t.is_empty())
            {
                c.last = cut_chars(t, 80);
            }
            out.push(Value::Object(it.clone()));
        }
        let was_ok = c.save_err.is_none();
        c.save(&mut self.store);
        if was_ok && let Some(e) = c.save_err.clone() {
            (self.cfg.log)(&format!("写会话 {id} 的底账失败：{e}，留着重试"));
            if c.items.is_some() {
                c.note("error", &format!("存不进磁盘（{e}）。过一会儿会再试，在那之前别退出 finyard"));
                self.touched.insert(id.into());
            }
        }
        let mut sum = c.summary();
        sum["rev"] = c.sum["rev"].clone();
        let changed = sum != c.sum;
        if changed {
            self.srev += 1;
            sum["rev"] = self.srev.into();
            c.sum = sum.clone();
            self.index_due.get_or_insert(Instant::now() + self.cfg.timing.index_delay);
        }
        let on = SubOn::Conv(id.into());
        for b in batches(out) {
            let rev = b.iter().filter_map(|i| i["rev"].as_u64()).max().unwrap_or(0);
            self.emit(&on, "items", json!({"items": b, "rev": rev}));
        }
        if changed {
            self.emit(&on, "summaries", json!({"list": [sum.clone()]}));
            self.emit(&SubOn::Sessions, "summaries", json!({"list": [sum]}));
        }
    }

    fn flush_deltas(&mut self) {
        self.delta_due = None;
        self.delta_last = Instant::now();
        let mut out = vec![];
        for (id, c) in self.convs.iter_mut().filter(|(_, c)| !c.pending.is_empty()) {
            out.push((SubOn::Conv(id.clone()), c.take_deltas()));
        }
        for (on, deltas) in out {
            for d in deltas {
                self.emit(&on, "delta", d);
            }
        }
    }

    fn write_index(&mut self) {
        self.index_due = None;
        // 没读完的不写：会把没读进来的会话从索引里丢掉
        if self.load_aborted {
            return;
        }
        let convs: Map<String, Value> = self.convs.iter().map(|(k, c)| (k.clone(), json!({"sum": c.sum, "upto": c.upto}))).collect();
        if let Err(e) = self.store.write_json(INDEX, &json!({"convs": convs})) {
            self.log(&format!("写 {INDEX} 失败：{e}"));
        }
    }

    fn write_own(&self) {
        let backends: Map<String, Value> = self
            .known
            .iter()
            .map(|(name, k)| {
                (
                    name.clone(),
                    json!({"version": k.version, "models": k.models.iter().map(model_json).collect::<Vec<_>>()}),
                )
            })
            .collect();
        if let Err(e) = self.store.write_json(OWN, &json!({"policy": self.policy, "backends": backends})) {
            self.log(&format!("写 {OWN} 失败：{e}"));
        }
    }

    fn info(&self) -> Value {
        let mut models = vec![];
        let mut version = vec![];
        for b in &self.cfg.backends {
            let Some(k) = self.known.get(&b.name) else { continue };
            version.push(format!("{} {}", b.name, k.version));
            for m in &k.models {
                let mut v = model_json(m);
                // 每种代理的模型不一样：界面按会话的 backend 挑
                v["backend"] = b.name.clone().into();
                models.push(v);
            }
        }
        let default_backend = self.default_backend.clone().filter(|d| self.cfg.backends.iter().any(|b| b.name == *d));
        let ext = InfoExt {
            provider: Some(PROVIDER.into()),
            backends: self.cfg.backends.iter().map(|b| b.name.clone()).collect(),
            default_backend,
            capabilities: Capabilities {
                resume: true,
                set_model: true,
                // 只有报过美元的代理用过，花费才有意义
                budget_usd: self.convs.values().any(|c| c.total_usd > 0.0),
                // ACP 没有选择题这一种请求
                choices: false,
                mcp_inject: true,
                idle_stop_cfg: true,
            },
        };
        let mut v = json!({"today_usd": self.today_usd, "version": version.join(" · "), "models": models});
        if let (Value::Object(v), Ok(Value::Object(e))) = (&mut v, serde_json::to_value(ext)) {
            v.extend(e);
        }
        v
    }

    fn roll_day(&mut self) {
        let d = local_day(now_ms());
        if d != self.day {
            self.day = d;
            self.today_usd = 0.0;
        }
    }

    // ───────────── 调用

    fn conv_arg(&mut self, args: &Value) -> Result<String, Err> {
        let id = args["conv"].as_str().ok_or_else(|| err("bad_args", "缺 conv"))?;
        if !self.convs.contains_key(id) {
            return Err(err("no_conv", format!("没有会话 {}", cut_chars(id, 100))));
        }
        self.ensure_loaded(id)?;
        self.touched.insert(id.into());
        Ok(id.to_string())
    }

    fn call(&mut self, method: &str, a: &Value) -> Result<Value, Err> {
        match method {
            "start" => self.m_start(a),
            "list" => self.m_list(a),
            "set_policy" => self.m_set_policy(a),
            "catalog" => Ok(self.m_catalog()),
            "configure_backend" => self.m_configure_backend(a),
            "send" | "unqueue" | "interrupt" | "answer" | "set_model" | "rename" | "history" => {
                let id = self.conv_arg(a)?;
                match method {
                    "send" => self.m_send(&id, a),
                    "unqueue" => {
                        let qid = a["qid"].as_u64().ok_or_else(|| err("bad_args", "缺 qid"))?;
                        let q = &mut self.conv(&id).queue;
                        let i = q.iter().position(|q| q.qid == qid).ok_or_else(|| err("gone", "已经发出去了"))?;
                        if q[i].mail.is_some() {
                            return Err(err("unsupported", "这一句是别的代理交办、答复来的，撤不掉。不想让它做，等它开始了打断"));
                        }
                        q.remove(i);
                        Ok(json!({}))
                    }
                    "interrupt" => {
                        self.m_interrupt(&id);
                        Ok(json!({}))
                    }
                    "answer" => self.m_answer(&id, a),
                    "set_model" => {
                        let m = a["model"].as_str().unwrap_or("").to_string();
                        self.set_model(&id, &m)?;
                        Ok(json!({"model": m}))
                    }
                    "rename" => {
                        let t = a["title"].as_str().ok_or_else(|| err("bad_args", "缺 title"))?;
                        let c = self.conv(&id);
                        c.set_meta("title", cut_chars(t, 100).into());
                        c.set_meta("title_set", true.into());
                        Ok(json!({}))
                    }
                    _ => Ok(self.m_history(&id, a)),
                }
            }
            _ => Err(err("bad_args", format!("没有方法 {}", cut_chars(method, 64)))),
        }
    }

    fn m_start(&mut self, a: &Value) -> Result<Value, Err> {
        if self.closing {
            return Err(down());
        }
        let text = text_arg(a)?;
        let id = self.open_conv(text, a)?;
        // 起不来也回成功：会话已经有了，摘要写 broken，这一句排着，下次 send 时先发它
        let qid = match self.send_inner(&id, text, true) {
            Ok(r) => r["qid"].clone(),
            Err(_) => self.convs[&id].queue.front().map_or(Value::Null, |q| q.qid.into()),
        };
        Ok(json!({"conv": id, "qid": qid}))
    }

    /// 新开一个会话，还没说话。`a` 的写法和 `start` 的一样。
    fn open_conv(&mut self, text: &str, a: &Value) -> Result<String, Err> {
        let cwd = a["cwd"].as_str().ok_or_else(|| err("bad_args", "缺 cwd"))?;
        if cwd.len() > 1024 || !cwd.starts_with('/') || !Path::new(cwd).is_dir() {
            return Err(err("bad_args", "cwd 要是在的文件夹的完整路径，最长 1024 字节"));
        }
        let ext = StartExt::from_args(a).map_err(|e| err("bad_args", e))?;
        let backend = match &ext.backend {
            None => {
                let Some(def) = self.default_backend.as_deref() else {
                    return Err(err(
                        "no_default_backend",
                        "尚未设置默认代理，请前往代理管理探测、安装 ACP 代理，或手动启用内置 freehand",
                    ));
                };
                self.cfg.backends.iter().find(|b| b.name == def).ok_or_else(|| {
                    err(
                        "no_default_backend",
                        "尚未设置默认代理，请前往代理管理探测、安装 ACP 代理，或手动启用内置 freehand",
                    )
                })?
            }
            Some(n) => self
                .cfg
                .backends
                .iter()
                .find(|b| b.name == *n)
                .ok_or_else(|| err("bad_args", "backend 不在 info 的 backends 里"))?,
        }
        .name
        .clone();
        let id = format!("c{:x}{}", now_ms(), rand_hex(2));
        let mut c = Conv::new(id.clone());
        c.items = Some(vec![]);
        c.updated_ms = now_ms();
        c.set_meta("backend", backend.into());
        c.set_meta("cwd", cwd.into());
        c.set_meta("title", one_line(text, 20).into());
        // 时长在起会话时就定下来：之后改默认，已经有的会话不跟着变
        c.set_policy(Policy {
            idle_stop_secs: ext.idle_stop(self.policy.idle_stop_secs),
            unload_secs: self.policy.unload_secs,
        });
        if let Some(w) = ext.worktree {
            c.set_meta("worktree", w.into());
        }
        if ext.ephemeral {
            c.set_meta("ephemeral", true.into());
        }
        c.coord = ext.coord_env;
        self.convs.insert(id.clone(), c);
        self.touched.insert(id.clone());
        Ok(id)
    }

    fn m_send(&mut self, id: &str, a: &Value) -> Result<Value, Err> {
        let text = text_arg(a)?;
        // 只读顶层的 coord_env，别的可选字段是 start 的，这里不管
        let ext = StartExt::from_args(&json!({"coord_env": a["coord_env"]})).map_err(|e| err("bad_args", e))?;
        let c = self.conv(id);
        let old = c.coord.clone();
        if ext.coord_env.is_some() {
            c.coord = ext.coord_env;
        }
        let r = self.send_inner(id, text, false);
        if r.is_err() {
            // 回了错的那一次给的协调通道作废，不留着
            self.conv(id).coord = old;
        }
        r
    }

    /// `keep`：起不来时这一句留在排队里（start 用）。不留的话从排队里拿掉，错误回给调用方，它手里还有这句话。
    fn send_inner(&mut self, id: &str, text: &str, keep: bool) -> Result<Value, Err> {
        if self.closing {
            return Err(down());
        }
        too_long(text)?;
        let c = self.conv(id);
        let say = Say {
            qid: c.next_qid,
            text: text.into(),
            ..Say::default()
        };
        let qid = say.qid;
        if c.busy || c.closing || !c.queue.is_empty() {
            if c.queue.iter().filter(|q| q.mail.is_none()).count() >= QUEUE_MAX {
                return Err(err("too_many", format!("已经排了 {QUEUE_MAX} 条")));
            }
            c.next_qid += 1;
            c.queue.push_back(say);
            self.next(id, true);
            return Ok(json!({"queued": true, "qid": qid}));
        }
        c.next_qid += 1;
        if let Err(e) = self.dispatch(id, say) {
            if !keep {
                self.conv(id).queue.retain(|q| q.qid != qid);
            }
            return Err(e);
        }
        let queued = self.convs[id].queue.iter().any(|q| q.qid == qid);
        Ok(json!({"queued": queued, "qid": qid}))
    }

    /// 把一句话交给代理：占上「在忙」。代理在就说，不在就起（续上原来的会话）。
    /// 起不来：这一句放回排队的最前面（原来的号），摘要 broken。
    fn dispatch(&mut self, id: &str, mut say: Say) -> Result<(), Err> {
        let c = self.conv(id);
        let ready = c.live.as_ref().map(|l| l.ready);
        // 协调通道换了、断了：先停掉，起一个新的重新挂上，再说这一句
        if ready == Some(true) && (c.remount || c.live.as_ref().is_some_and(|l| l.coord != c.coord)) {
            if c.bg() == 0 && c.cards.is_empty() {
                c.queue.push_front(say);
                self.begin_stop(id, Stop::Remount);
                return Ok(());
            }
            // 重新挂要重启代理，会把后台任务一起停掉：这一句先照原样说，下一句再看
            c.note("mcp", "协调工具要重启代理才能挂上，现在有后台任务在跑或者有卡片没答，先不重启，等它们完了再挂");
        }
        c.busy = true;
        c.written = false;
        c.interrupted = false;
        c.turn_seq = c.turns + 1;
        c.turn_t0 = Instant::now();
        let waited = std::mem::take(&mut say.waited);
        let working = say.mail.clone().filter(|_| waited).map(|m| json!({"id": m, "turn_seq": c.turn_seq}));
        c.current = Some(say);
        c.handed_off = false;
        c.branch = proc::branch_of(Path::new(&c.m("cwd")));
        self.touched.insert(id.into());
        if let Some(w) = working {
            (self.cfg.facts)("working", w);
        }
        match ready {
            Some(true) => self.say(id),
            Some(false) => {}
            None => {
                if let Err(why) = self.spawn(id) {
                    self.fail_start(id, &why);
                    return Err(err("broken", why));
                }
            }
        }
        Ok(())
    }

    /// 放开「在忙」以后：有排着的就发下一条（压着的那一句还不能说，后面的也等它）。
    /// `force`：刚有新的话来，broken 也再试一次。
    fn next(&mut self, id: &str, force: bool) {
        let c = self.convs.get_mut(id).expect("会话在才走到这里");
        if self.closing || c.closing || c.busy || (c.broken.is_some() && !force) || c.queue.front().is_some_and(|q| q.held) {
            return;
        }
        if let Some(q) = c.queue.pop_front() {
            // 起不来的话 dispatch 已经把这一句放回去了，下次 send 再试
            let _ = self.dispatch(id, q);
        }
    }

    /// 还没交给代理的那一句放回排队的最前面。
    fn requeue(&mut self, id: &str) {
        let c = self.conv(id);
        if c.busy && !c.written {
            if let Some(cur) = c.current.take() {
                c.queue.push_front(cur);
            }
            self.release(id);
        }
    }

    fn release(&mut self, id: &str) {
        let c = self.conv(id);
        c.busy = false;
        c.written = false;
        c.interrupted = false;
        c.current = None;
        c.stir();
        self.path_waiting.retain(|w| w != id);
    }

    /// 真正说给代理的那一刻：记条目，发出去。
    fn say(&mut self, id: &str) {
        let c = self.conv(id);
        let Some(Say { text, .. }) = c.current.clone() else { return };
        let Some(l) = c.live.as_mut() else { return };
        if l.driver.start_turn(&text).is_err() {
            // 它正在停：话放回去，等它停完再起一个
            c.closing = true;
            return self.requeue(id);
        }
        c.written = true;
        c.add("user", json!({"text": text}));
        c.set_meta("resumable", true.into());
    }

    fn m_interrupt(&mut self, id: &str) {
        let c = self.conv(id);
        if !c.busy {
            return;
        }
        if !c.written {
            // 还在启动，话没交出去：不起这一轮了
            let text = c.current.take().unwrap_or_default().text;
            c.add("user", json!({"text": text}));
            c.add(
                "turn_end",
                json!({"result": "interrupted", "turn_usd": 0.0, "total_usd": c.total_usd, "ms": 0, "local": false}),
            );
            c.turns += 1;
            let fact = turn_fact(c, "interrupted");
            self.release(id);
            (self.cfg.facts)("turn_end", fact);
            self.next(id, false);
            return;
        }
        // 同一轮再点打断：照样发，等它停的时限不另算
        let again = std::mem::replace(&mut c.interrupted, true);
        let (no, turn) = (c.agent_gen, c.turn_seq);
        if let Some(l) = c.live.as_mut() {
            l.driver.cancel();
        }
        self.withdraw(id, "打断了这一轮");
        if !again {
            let at = Instant::now() + self.cfg.timing.interrupt_wait;
            self.timers.push((at, Timer::Interrupt(id.into(), no, turn)));
        }
    }

    fn m_answer(&mut self, id: &str, a: &Value) -> Result<Value, Err> {
        let req = a["req"].as_str().ok_or_else(|| err("bad_args", "缺 req"))?;
        let card = self.card(id, req, a)?;
        let allow = a["allow"].as_bool().ok_or_else(|| err("bad_args", "权限卡要给 allow"))?;
        self.reply_card(id, req, &card, if allow { Pick::Once } else { Pick::No })?;
        self.need_close(id, req, "在对话里答了");
        Ok(json!({}))
    }

    /// 人答的是哪张卡。带来的代次、轮次和那张卡的要对得上。
    fn card(&mut self, id: &str, req: &str, a: &Value) -> Result<Card, Err> {
        let bind = AnswerBind::from_args(a).map_err(|e| err("bad_args", e))?;
        let c = self.conv(id);
        // 没有这张卡时，拿现在的代次、轮次比：带着旧代次来的说清楚是旧卡
        let card = c.cards.get(req).cloned();
        let (no, turn) = card.as_ref().map_or((c.agent_gen, c.turn_seq), |k| (k.agent_gen, k.turn_seq));
        if !bind.matches(no, turn) {
            return Err(err("stale", "这张卡是以前的，代理已经换过或者轮次过了，刷新以后再答"));
        }
        card.ok_or_else(|| err("gone", "这张卡已经撤了"))
    }

    fn reply_card(&mut self, id: &str, req: &str, card: &Card, pick: Pick) -> Result<(), Err> {
        let c = self.conv(id);
        let l = c.live.as_mut().filter(|l| l.stop.is_none());
        l.ok_or_else(|| err("gone", "代理已经不在了"))?.driver.reply_permission(&card.key, pick)?;
        c.cards.remove(req);
        let state = if pick == Pick::No { "denied" } else { "allowed" };
        c.edit(card.n).insert("state".into(), state.into());
        Ok(())
    }

    // ───────────── 核心交来的

    fn order(&mut self, o: Order) -> Result<Value, Err> {
        self.flush_all();
        match o {
            Order::Mail(d) => self.m_mail(&d),
            Order::Go { conv, id } => {
                let c = self.convs.get_mut(&conv).ok_or_else(|| err("no_conv", "会话不在了"))?;
                let q = c.queue.iter_mut().find(|q| q.mail.as_ref() == Some(&id));
                q.ok_or_else(|| err("gone", "没有压着这一句"))?.held = false;
                self.touched.insert(conv.clone());
                // 起不来的，dispatch 已经把话放回去、报上去了
                self.next(&conv, true);
                Ok(json!({}))
            }
            Order::Drop { conv, id, why } => {
                let c = self.convs.get_mut(&conv).ok_or_else(|| err("no_conv", "会话不在了"))?;
                c.queue.retain(|q| q.mail.as_ref() != Some(&id));
                c.task = None;
                c.note("error", &format!("核心交来的一句话没做：{why}"));
                self.touched.insert(conv.clone());
                self.next(&conv, false);
                Ok(json!({}))
            }
            Order::Permit(a) => self.m_permit(&a),
        }
    }

    /// 核心交来的一句话：交办、下文、人的回答。先压着，等核心记下「送到了」（[`Order::Go`]）才说给代理。
    fn m_mail(&mut self, d: &Value) -> Result<Value, Err> {
        if self.closing {
            return Err(down());
        }
        let text = text_arg(d)?;
        too_long(text)?;
        let id = if d["conv"].is_null() {
            self.open_conv(text, d)?
        } else {
            let id = self.conv_arg(d)?;
            let ext = StartExt::from_args(&json!({"coord_env": d["coord_env"]})).map_err(|e| err("bad_args", e))?;
            let c = self.conv(&id);
            if c.queue.iter().filter(|q| q.mail.is_some()).count() >= MAIL_MAX {
                return Err(err("too_many", format!("这个会话已经排了 {MAIL_MAX} 条")));
            }
            if ext.coord_env.is_some() {
                c.coord = ext.coord_env;
            }
            id
        };
        let c = self.conv(&id);
        let queued = c.busy || c.closing || !c.queue.is_empty();
        // 下文是交办的一方收，别的都是接活的一方收
        if d["what"] != "reply"
            && let Some(t) = d["task_id"].as_str()
        {
            c.task = Some(t.into());
        }
        c.queue.push_back(Say {
            qid: c.next_qid,
            text: text.into(),
            mail: Some(s(d, "id")),
            held: true,
            waited: queued,
        });
        c.next_qid += 1;
        let turn_seq = (!queued).then_some(c.turns + 1);
        Ok(json!({"conv": id, "queued": queued, "turn_seq": turn_seq}))
    }

    /// 人在待处理里答了一张权限卡。核心收到「送到了」自己会了结那一件，这里不用再报撤卡。
    fn m_permit(&mut self, a: &Value) -> Result<Value, Err> {
        let id = self.conv_arg(a)?;
        let req = s(a, "req");
        let card = self.card(&id, &req, a)?;
        let pick = a["choice"].as_u64().and_then(|i| card.picks.get(i as usize)).copied();
        let pick = pick.ok_or_else(|| err("bad_args", "没有这个选项"))?;
        self.reply_card(&id, &req, &card, pick)?;
        // 权限卡只能选，另外说的那句排在这一轮后面说给它
        if let Some(note) = a["note"].as_str().filter(|n| !n.trim().is_empty()) {
            let c = self.conv(&id);
            let what = s(&Value::Object(c.item(card.n).clone()), "summary");
            c.queue.push_back(Say {
                qid: c.next_qid,
                text: format!("【人的回答】「{what}」选了「{}」，另外说：{note}", pick.label()),
                ..Say::default()
            });
            c.next_qid += 1;
            self.next(&id, false);
        }
        Ok(json!({}))
    }

    /// 换模型。代理接着：现在换，成了才记。正在起：起来以后再换。停着：记下，下次起来时换。
    fn set_model(&mut self, id: &str, m: &str) -> Result<(), Err> {
        if m.is_empty() || m.len() > 200 {
            return Err(err("bad_args", "model 要是 1 到 200 字节的字符串"));
        }
        let known = self.known.get(&self.convs[id].m("backend"));
        if known.is_some_and(|k| !k.models.is_empty() && !k.models.iter().any(|x| x.value == m)) {
            return Err(err("bad_args", format!("{} 没有模型 {m}", self.title(id))));
        }
        let c = self.conv(id);
        match c.live.as_mut().filter(|l| l.stop.is_none()) {
            Some(l) if l.ready => l.driver.set_model(m)?,
            Some(_) => {
                c.model_pending = Some(m.into());
                c.note("model", &format!("代理起来以后换成 {m}"));
            }
            None => {
                c.set_meta("model", m.into());
                c.note("model", &format!("下次起代理时用 {m}"));
            }
        }
        Ok(())
    }

    fn m_set_policy(&mut self, a: &Value) -> Result<Value, Err> {
        let p = SetPolicy::from_args(a).map_err(|e| err("bad_args", e))?;
        let apply = |old: Policy| Policy {
            idle_stop_secs: p.idle_stop_secs.unwrap_or(old.idle_stop_secs),
            unload_secs: p.unload_secs.unwrap_or(old.unload_secs),
        };
        let now = if p.conv.is_some() {
            let id = self.conv_arg(a)?;
            let c = self.conv(&id);
            let now = apply(c.policy());
            // 只问的不写：没有自己的时长的老会话接着跟默认
            if now != c.policy() {
                c.set_policy(now);
            }
            now
        } else {
            let now = apply(self.policy);
            if now != self.policy {
                self.policy = now;
                self.write_own();
            }
            now
        };
        serde_json::to_value(now).map_err(|e| err("broken", e.to_string()))
    }

    fn m_history(&mut self, id: &str, a: &Value) -> Value {
        let c = &self.convs[id];
        let before = a["before"].as_u64().unwrap_or(u64::MAX);
        let items = c.items.as_deref().unwrap_or_default();
        let end = items.len().min(before.saturating_sub(1).min(usize::MAX as u64) as usize);
        let mut out = page(a, items[..end].iter().rev().map(|it| c.snap(it)));
        out.reverse();
        let more = out.first().is_some_and(|f| f["n"].as_u64().unwrap_or(1) > 1);
        json!({"items": out, "rev": c.rev, "more": more})
    }

    fn m_list(&mut self, a: &Value) -> Result<Value, Err> {
        let bad = || err("bad_args", "before 是 [updated_ms, conv]");
        let before = match &a["before"] {
            Value::Null => None,
            b => Some((b[0].as_u64().ok_or_else(bad)?, b[1].as_str().ok_or_else(bad)?)),
        };
        fn key(s: &Value) -> (u64, &str) {
            (s["updated_ms"].as_u64().unwrap_or(0), s["conv"].as_str().unwrap_or(""))
        }
        let mut all: Vec<&Value> = self.convs.values().map(|c| &c.sum).filter(|s| before.is_none_or(|b| key(s) < b)).collect();
        all.sort_by(|a, b| key(b).cmp(&key(a)));
        let out = page(a, all.iter().map(|v| (*v).clone()));
        let more = all.len() > out.len();
        Ok(json!({"list": out, "rev": self.srev, "more": more}))
    }

    fn sub(&mut self, sid: u64, method: &str, a: &Value, reply: Reply) {
        let since = a["since"].as_u64().unwrap_or(0);
        let rev = |v: &Value| v["rev"].as_u64().unwrap_or(0);
        match method {
            "sessions" => {
                let mut back: Vec<Value> = self.convs.values().map(|c| c.sum.clone()).filter(|s| rev(s) > since).collect();
                back.sort_by_key(rev);
                if since > self.srev || !fits(&back) {
                    return reply(Err(err("too_far", "要补的太多，先用 list 拿")));
                }
                self.subs.insert(sid, SubOn::Sessions);
                reply(Ok(json!({"rev": self.srev})));
                (self.sink)(sid, "info", self.info());
                if !back.is_empty() {
                    (self.sink)(sid, "summaries", json!({"list": back}));
                }
            }
            "conv" => {
                let id = match self.conv_arg(a) {
                    Ok(id) => id,
                    Err(e) => return reply(Err(e)),
                };
                // 读进来时可能收了尾：先编好修订号
                self.flush_all();
                let c = &self.convs[&id];
                let items = c.items.as_deref().unwrap_or_default();
                let mut back: Vec<Value> = items.iter().map(|it| c.snap(it)).filter(|v| rev(v) > since).collect();
                back.sort_by_key(rev);
                if since > c.rev || !fits(&back) {
                    return reply(Err(err("too_far", "要补的太多，先用 history 拿")));
                }
                reply(Ok(json!({"rev": c.rev})));
                if let Some(last) = back.last().map(rev) {
                    (self.sink)(sid, "items", json!({"items": back, "rev": last}));
                }
                self.subs.insert(sid, SubOn::Conv(id));
            }
            _ => reply(Err(err("bad_args", format!("没有订阅 {}", cut_chars(method, 64))))),
        }
    }

    // ───────────── 代理目录管理（v1.2）与热重载

    fn agents_file(&self) -> PathBuf {
        self.cfg.agents_file.clone().unwrap_or_else(|| self.cfg.data_dir.join(registry::AGENTS))
    }

    fn effective_path(&self) -> String {
        match &self.path {
            Some(Some(p)) => p.clone(),
            _ => std::env::var("PATH").unwrap_or_default(),
        }
    }

    fn path_ready(&self) -> bool {
        self.path.is_some()
    }

    fn fetcher(&self) -> Arc<dyn registry::RegistryFetcher> {
        self.cfg.fetcher.clone().unwrap_or_else(|| Arc::new(registry::CurlFetcher))
    }

    /// 按三源规则热重载后端表，并在列表变化时同步 `host.coord/watch`（运行中的旧会话不受影响）。
    fn reload_backends(&mut self) {
        let path = self.effective_path();
        let agents = self.agents_file();
        let resolved = backend::resolve_catalog(
            &self.cfg.data_dir,
            &agents,
            &path,
            self.path_ready(),
            self.cfg.apply_env_overrides,
            &self.cfg.log,
        );
        self.cfg.backends = resolved.backends;
        self.default_backend = resolved.default_backend;
        self.catalog_items = resolved.items;
        self.registry_cached_at = resolved.registry_cached_at;
        let names: Vec<String> = self.cfg.backends.iter().map(|b| b.name.clone()).collect();
        if names != self.last_watched {
            self.last_watched = names.clone();
            if let Some(cb) = &self.cfg.on_backends {
                cb(names);
            }
        }
    }

    /// 纯只读返回完整代理目录：绝不联网、绝不拉起外部进程。
    fn m_catalog(&self) -> Value {
        let default_backend = self.default_backend.clone().filter(|d| self.cfg.backends.iter().any(|b| b.name == *d));
        let items: Vec<Value> = if self.cfg.catalog_mode || !self.catalog_items.is_empty() {
            self.catalog_items.iter().map(CatalogItem::to_json).collect()
        } else {
            self.cfg
                .backends
                .iter()
                .map(|b| {
                    let is_default = default_backend.as_deref() == Some(b.name.as_str());
                    json!({
                        "name": b.name,
                        "id": b.name,
                        "title": b.title,
                        "source": b.source.as_str(),
                        "installed": b.installed,
                        "enabled": b.enabled,
                        "via": b.via,
                        "bin_path": b.bin_path.as_ref().map(|p| p.display().to_string()),
                        "missing": b.missing,
                        "login": b.login,
                        "is_default": is_default,
                        "can_install": false,
                        "has_sha256": false,
                    })
                })
                .collect()
        };
        json!({
            "default_backend": default_backend,
            "path_ready": self.path_ready(),
            "registry_cached_at": self.registry_cached_at,
            "max_backends": registry::MAX_BACKENDS,
            "active_count": self.cfg.backends.len(),
            "items": items,
        })
    }

    /// 后台单飞重扫登录 shell `PATH`，按需刷新官方注册表缓存并热重载后端表。
    fn m_refresh_catalog(&mut self, a: &Value, reply: Reply) {
        if self.closing {
            return reply(Err(down()));
        }
        let fetch_registry = match a.get("fetch_registry") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return reply(Err(err("bad_args", "fetch_registry 必须是 true 或 false"))),
            },
        };
        if self.refresh_in_flight {
            if fetch_registry && !self.refresh_fetching {
                self.refresh_need_fetch = true;
            }
            self.refresh_waiters.push(reply);
            return;
        }
        self.refresh_in_flight = true;
        self.refresh_fetching = fetch_registry;
        self.refresh_waiters.push(reply);
        self.spawn_refresh(fetch_registry);
    }

    fn spawn_refresh(&mut self, fetch_registry: bool) {
        let tx = self.tx.clone();
        let data_dir = self.cfg.data_dir.clone();
        let shell = self.cfg.login_shell.clone();
        let wait = self.cfg.timing.path_wait;
        let cancel = self.path_cancel.clone();
        let log = self.cfg.log.clone();
        let fetcher = self.fetcher();
        let spawn = std::thread::Builder::new().name("finyard-acp-refresh".into()).spawn(move || {
            let path = shell.and_then(|sh| proc::login_path_with(&sh, wait, &cancel));
            let (fetched, fetch_error) = if fetch_registry && !cancel.load(Ordering::SeqCst) {
                let (cached, err) = registry::refresh_now(&data_dir, &*fetcher, registry::now_secs(), true, &log);
                (cached.is_some() && err.is_none(), err)
            } else {
                (false, None)
            };
            let _ = tx.send(Msg::RefreshDone { path, fetched, fetch_error });
        });
        if let Err(e) = spawn {
            self.refresh_in_flight = false;
            self.refresh_fetching = false;
            self.refresh_need_fetch = false;
            let msg = format!("起不了后台刷新线程：{e}");
            for r in self.refresh_waiters.drain(..) {
                r(Err(err("failed", msg.clone())));
            }
        }
    }

    fn on_refresh_done(&mut self, path: Option<String>, fetched: bool, fetch_error: Option<String>) {
        if self.closing {
            self.refresh_in_flight = false;
            self.refresh_fetching = false;
            self.refresh_need_fetch = false;
            for r in self.refresh_waiters.drain(..) {
                r(Err(down()));
            }
            return;
        }
        self.path = Some(path);
        self.cfg.catalog_mode = true;
        self.reload_backends();
        self.wake_path_waiting();
        if self.refresh_need_fetch {
            self.refresh_need_fetch = false;
            self.refresh_fetching = true;
            self.spawn_refresh(true);
            return;
        }
        self.refresh_in_flight = false;
        self.refresh_fetching = false;
        let mut resp = json!({
            "fetched_registry": fetched,
            "catalog": self.m_catalog(),
        });
        if let Some(e) = fetch_error {
            resp["fetch_error"] = e.into();
        }
        for r in self.refresh_waiters.drain(..) {
            r(Ok(resp.clone()));
        }
    }

    /// 后台调用 `registry::install_binary()` 安全安装指定官方注册表代理并热重载。
    fn m_install_backend(&mut self, a: &Value, reply: Reply) {
        if self.closing {
            return reply(Err(down()));
        }
        let Some(id) = a.get("id").and_then(Value::as_str).filter(|s| registry::id_ok(s)) else {
            return reply(Err(err("bad_args", "id 必须是合法的代理标识")));
        };
        let allow_unverified = match a.get("allow_unverified") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return reply(Err(err("bad_args", "allow_unverified 必须是 true 或 false"))),
            },
        };
        if self.installing.contains(id) {
            return reply(Err(err("busy", format!("{id} 正在安装中，请稍候"))));
        }
        let cached = match registry::Cached::load(&self.cfg.data_dir) {
            Ok(Some(c)) => c,
            Ok(None) => return reply(Err(err("not_found", "尚未拉取官方 ACP 注册表，请先刷新官方注册表"))),
            Err(e) => return reply(Err(err("broken", e))),
        };
        let Some(agent) = cached.doc.get(id).cloned() else {
            return reply(Err(err("not_found", format!("官方 ACP 注册表缓存里没有 {id}"))));
        };
        self.installing.insert(id.to_string());
        let id_owned = id.to_string();
        let data_dir = self.cfg.data_dir.clone();
        let platforms = registry::platforms();
        let fetcher = self.fetcher();
        let tx = self.tx.clone();
        let slot: Arc<Mutex<Option<Reply>>> = Arc::new(Mutex::new(Some(reply)));
        let slot2 = slot.clone();
        let spawn = std::thread::Builder::new().name(format!("finyard-acp-install-{id}")).spawn(move || {
            let result = registry::install_binary(&data_dir, &agent, &platforms, allow_unverified, &*fetcher);
            if let Some(reply) = slot2.lock().unwrap().take() {
                let _ = tx.send(Msg::InstallDone { id: id_owned, result, reply });
            }
        });
        if let Err(e) = spawn {
            self.installing.remove(id);
            if let Some(reply) = slot.lock().unwrap().take() {
                reply(Err(err("failed", format!("起不了安装线程：{e}"))));
            }
        }
    }

    fn on_install_done(&mut self, id: String, result: Result<PathBuf, String>, reply: Reply) {
        self.installing.remove(&id);
        if self.closing {
            return reply(Err(down()));
        }
        match result {
            Ok(bin_path) => {
                self.cfg.catalog_mode = true;
                self.reload_backends();
                reply(Ok(json!({
                    "id": id,
                    "bin_path": bin_path.display().to_string(),
                    "catalog": self.m_catalog(),
                })));
            }
            Err(why) => reply(Err(err("install_failed", why))),
        }
    }

    /// 原子更新 `agents.json` 并即时热重载（支持 `set_default` / `set_enabled` / `upsert_custom` / `remove_custom`）。
    fn m_configure_backend(&mut self, a: &Value) -> Result<Value, Err> {
        if self.closing {
            return Err(down());
        }
        let op = a.get("op").and_then(Value::as_str).ok_or_else(|| err("bad_args", "缺 op"))?;
        let agents_path = self.agents_file();
        let mut doc = registry::read_agents_raw(&agents_path).map_err(|e| err("broken", e))?;
        fn ensure_agents(doc: &mut Map<String, Value>) -> Result<&mut Vec<Value>, Err> {
            let entry = doc.entry("agents".to_string()).or_insert_with(|| json!([]));
            entry.as_array_mut().ok_or_else(|| err("broken", "agents.json 里的 agents 不是数组"))
        }
        let find_idx = |list: &[Value], id: &str| list.iter().position(|x| x.get("id").and_then(Value::as_str) == Some(id));

        match op {
            "set_default" => {
                let id = match a.get("id") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let s = v
                            .as_str()
                            .filter(|s| registry::id_ok(s))
                            .ok_or_else(|| err("bad_args", "id 必须是合法的代理标识或 null"))?;
                        Some(s.to_string())
                    }
                };
                if let Some(name) = &id {
                    if !self.cfg.backends.iter().any(|b| b.name == *name) {
                        return Err(err("not_found", format!("代理 {name} 未启用或不存在，不能设为默认")));
                    }
                    doc.insert("default_backend".into(), name.clone().into());
                } else {
                    doc.remove("default_backend");
                }
                registry::write_agents_file(&agents_path, &Value::Object(doc)).map_err(|e| err("io", e))?;
                self.cfg.catalog_mode = true;
                self.reload_backends();
                Ok(json!({
                    "op": op,
                    "default_backend": self.default_backend,
                    "catalog": self.m_catalog(),
                }))
            }
            "set_enabled" => {
                let id = a
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| registry::id_ok(s))
                    .ok_or_else(|| err("bad_args", "id 必须是合法的代理标识"))?;
                let enabled = a
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| err("bad_args", "enabled 必须是 true 或 false"))?;
                let list = ensure_agents(&mut doc)?;
                if let Some(i) = find_idx(list, id) {
                    if let Some(o) = list[i].as_object_mut() {
                        o.insert("enabled".into(), enabled.into());
                    } else {
                        list[i] = json!({"id": id, "enabled": enabled});
                    }
                } else {
                    list.push(json!({"id": id, "enabled": enabled}));
                }
                let mut cleared_default = false;
                if !enabled && (self.default_backend.as_deref() == Some(id) || doc.get("default_backend").and_then(Value::as_str) == Some(id)) {
                    doc.remove("default_backend");
                    cleared_default = true;
                }
                registry::write_agents_file(&agents_path, &Value::Object(doc)).map_err(|e| err("io", e))?;
                self.cfg.catalog_mode = true;
                self.reload_backends();
                Ok(json!({
                    "op": op,
                    "id": id,
                    "enabled": enabled,
                    "cleared_default": cleared_default,
                    "default_backend": self.default_backend,
                    "catalog": self.m_catalog(),
                }))
            }
            "upsert_custom" => {
                let id = a
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| registry::id_ok(s))
                    .ok_or_else(|| err("bad_args", "id 必须是合法的代理标识"))?;
                let preserve_env = a.get("preserve_env").and_then(Value::as_bool).unwrap_or(false);
                let mut entry = Map::new();
                entry.insert("id".into(), id.into());
                for k in ["enabled", "name", "command", "args", "extra_args", "env"] {
                    if let Some(v) = a.get(k)
                        && !v.is_null()
                    {
                        entry.insert(k.into(), v.clone());
                    }
                }
                if preserve_env
                    && !entry.contains_key("env")
                    && let Some(prev_env) = doc
                        .get("agents")
                        .and_then(Value::as_array)
                        .and_then(|list| find_idx(list, id).and_then(|i| list[i].get("env")))
                        .filter(|v| v.is_object())
                {
                    entry.insert("env".into(), prev_env.clone());
                }
                let entry_val = Value::Object(entry);
                let parsed = registry::LocalAgent::parse(id, &entry_val).map_err(|e| err("bad_args", e))?;
                let known_elsewhere = id == freehand::NAME
                    || backend::PATH_PROBES.iter().any(|p| p.id == id)
                    || registry::Cached::load(&self.cfg.data_dir)
                        .ok()
                        .flatten()
                        .is_some_and(|c| c.doc.get(id).is_some());
                if parsed.command.is_none() && !known_elsewhere {
                    return Err(err("bad_args", "自定义代理必须指定 command"));
                }
                let list = ensure_agents(&mut doc)?;
                if let Some(i) = find_idx(list, id) {
                    list[i] = entry_val;
                } else {
                    list.push(entry_val);
                }
                let mut cleared_default = false;
                if !parsed.enabled && (self.default_backend.as_deref() == Some(id) || doc.get("default_backend").and_then(Value::as_str) == Some(id)) {
                    doc.remove("default_backend");
                    cleared_default = true;
                }
                registry::write_agents_file(&agents_path, &Value::Object(doc)).map_err(|e| err("io", e))?;
                self.cfg.catalog_mode = true;
                self.reload_backends();
                Ok(json!({
                    "op": op,
                    "id": id,
                    "cleared_default": cleared_default,
                    "default_backend": self.default_backend,
                    "catalog": self.m_catalog(),
                }))
            }
            "remove_custom" => {
                let id = a
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| registry::id_ok(s))
                    .ok_or_else(|| err("bad_args", "id 必须是合法的代理标识"))?;
                let list = ensure_agents(&mut doc)?;
                let Some(i) = find_idx(list, id) else {
                    return Err(err("not_found", format!("agents.json 里没有 {id}")));
                };
                list.remove(i);
                let was_default = self.default_backend.as_deref() == Some(id) || doc.get("default_backend").and_then(Value::as_str) == Some(id);
                registry::write_agents_file(&agents_path, &Value::Object(doc.clone())).map_err(|e| err("io", e))?;
                self.cfg.catalog_mode = true;
                self.reload_backends();
                // 若删除的是当前默认代理且删除后它不再处于活跃可用列表，原子清空 default_backend
                let mut cleared_default = false;
                if was_default && !self.cfg.backends.iter().any(|b| b.name == id) {
                    doc.remove("default_backend");
                    registry::write_agents_file(&agents_path, &Value::Object(doc)).map_err(|e| err("io", e))?;
                    self.reload_backends();
                    cleared_default = true;
                }
                Ok(json!({
                    "op": op,
                    "id": id,
                    "cleared_default": cleared_default,
                    "default_backend": self.default_backend,
                    "catalog": self.m_catalog(),
                }))
            }
            _ => Err(err("bad_args", format!("不支持的操作 {}", cut_chars(op, 64)))),
        }
    }

    // ───────────── 起代理、停代理

    /// 登录 shell 的 PATH 问完了：在三源模式下先热重载后端表，再唤醒等着它的会话。
    fn on_path(&mut self, p: Option<String>) {
        self.log(&format!("登录 shell 的 PATH {}", if p.is_some() { "拿到了" } else { "没拿到，用自己的" }));
        self.path = Some(p);
        if self.cfg.catalog_mode {
            self.reload_backends();
        }
        self.wake_path_waiting();
        self.try_finish_bye();
    }

    fn wake_path_waiting(&mut self) {
        for id in std::mem::take(&mut self.path_waiting) {
            let c = &self.convs[&id];
            if self.closing || !c.busy || c.written || c.live.is_some() {
                continue;
            }
            if let Err(why) = self.spawn(&id) {
                self.fail_start(&id, &why);
            }
            self.touched.insert(id);
        }
    }

    /// 起代理。登录 shell 的 PATH 还没问完：记下来，问完再起，这里不等。
    fn spawn(&mut self, id: &str) -> Result<(), String> {
        let Some(login) = self.path.clone() else {
            if !self.path_waiting.iter().any(|w| w == id) {
                self.path_waiting.push(id.into());
            }
            return Ok(());
        };
        let path = login.or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        let c = self.convs.get_mut(id).expect("会话在才走到这里");
        let name = c.m("backend");
        let b = self.cfg.backends.iter().find(|b| b.name == name);
        let b = b.ok_or_else(|| format!("这个版本没有代理 {name}"))?;
        let (bin, mut env) = b.find(&path)?;
        env.push(("PATH".into(), path));
        if b.inside {
            env.push((freehand::DATA_DIR.into(), self.cfg.data_dir.to_string_lossy().into_owned()));
        }
        let cwd = PathBuf::from(c.m("cwd"));
        if !cwd.is_dir() {
            return Err(format!("会话的文件夹 {} 不在了", cwd.display()));
        }
        // 就在插件里跑的自己连核心，不用桥
        let bridge = if b.inside {
            Some(PathBuf::new())
        } else {
            self.cfg.bridges.iter().find(|p| proc::is_exec(p)).cloned()
        };
        let coord = c.coord.clone().zip(bridge).map(|(env, bridge)| Mount { bridge, env });
        if c.coord.is_some() && coord.is_none() {
            (self.cfg.log)(&format!("会话 {id}：找不到协调工具桥，这次不挂。找过：{:?}", self.cfg.bridges));
            c.note("mcp", "协调工具没挂上：找不到协调工具桥 finyard-mcp。别的照常");
        }
        c.agent_gen += 1;
        c.remount = false;
        let no = c.agent_gen;
        let (tx, conv, budget) = (self.tx.clone(), id.to_string(), Arc::<Budget>::default());
        let emit: Emit = Arc::new(move |ev, size| {
            if size > 0 {
                budget.take(size);
            }
            let _ = tx.send(Msg::Agent(conv.clone(), no, ev, size, budget.clone()));
        });
        let live = Live {
            ready: false,
            stop: None,
            coord: c.coord.clone(),
            mounted: coord.is_some(),
            since: Instant::now(),
            driver: (b.open)(Open {
                who: format!("会话 {id} 的 {name}（第 {no} 个）"),
                title: b.title.clone(),
                bin,
                args: b.args.clone(),
                env,
                cwd,
                // 说过话的才续：没说过的会话代理那边不一定存了
                session: Some(c.m("session")).filter(|s| !s.is_empty() && c.flag("resumable")),
                give_up: c.load_fails > 0,
                model: Some(c.m("model")).filter(|m| !m.is_empty()),
                coord,
                login: b.login.clone(),
                waits: self.cfg.timing.waits,
                log: self.cfg.log.clone(),
                emit,
                reap: self.cfg.reap.clone(),
            })?,
        };
        c.live = Some(live);
        c.stir();
        self.timers.push((Instant::now() + self.cfg.timing.init_wait, Timer::Init(id.into(), no)));
        Ok(())
    }

    /// 接不上：摘要 broken，写明为什么；没说出去的话放回排队。
    fn fail_start(&mut self, id: &str, why: &str) {
        self.log(&format!("会话 {id}：{why}"));
        let c = self.conv(id);
        c.broken = Some(why.into());
        c.note("broken", why);
        self.exited(id, why);
        self.requeue(id);
    }

    /// 做着核心交办的事，代理没了、起不来：告诉核心，让人来定。要在报这一轮结束之前。
    fn exited(&self, id: &str, why: &str) {
        let c = &self.convs[id];
        if c.task.is_some() {
            let f = json!({"kind": "anomaly", "anomaly": "exited", "conv": id, "agent_gen": c.agent_gen, "turn_seq": c.turn_seq, "text": cut_chars(why, 2000)});
            (self.cfg.facts)("need_open", f);
        }
    }

    /// 到点没起来：停掉，排着的留着，不算 broken，再说一句会重试。
    fn init_late(&mut self, id: &str) {
        let secs = self.cfg.timing.init_wait.as_secs();
        self.log(&format!("会话 {id}：{secs} 秒没接好，停掉它"));
        let why = format!("{} {secs} 秒没起来（机器很忙、MCP 服务很慢时会这样），再发一句会重试", self.title(id));
        self.conv(id).note("exited", &why);
        self.exited(id, &why);
        self.requeue(id);
        self.begin_stop(id, Stop::InitLate);
    }

    fn begin_stop(&mut self, id: &str, kind: Stop) {
        self.touched.insert(id.into());
        let c = self.conv(id);
        let Some(l) = c.live.as_mut() else { return };
        c.closing = true;
        if l.stop.is_none() || kind == Stop::Bye {
            l.stop = Some(kind);
        }
        l.driver.shutdown(match kind {
            Stop::Bye => Halt::Bye,
            Stop::Interrupt => Halt::Now,
            _ => Halt::Gentle,
        });
    }

    fn on_bye(&mut self, tx: Sender<()>) {
        self.closing = true;
        self.bye.push(tx);
        for r in self.refresh_waiters.drain(..) {
            r(Err(down()));
        }
        for id in std::mem::take(&mut self.path_waiting) {
            self.requeue(&id);
            self.touched.insert(id);
        }
        let live: Vec<String> = self.convs.iter().filter(|(_, c)| c.live.is_some()).map(|(k, _)| k.clone()).collect();
        self.log(&format!("收到 bye：停 {} 个代理", live.len()));
        for id in &live {
            self.begin_stop(id, Stop::Bye);
        }
        // 登录 shell 还在问：让它马上收掉，等那个线程回了才算退完
        self.path_cancel.store(true, Ordering::SeqCst);
        self.try_finish_bye();
    }

    /// 在关，全部代理都没了，登录 shell 也收了：存盘、回 bye。
    fn try_finish_bye(&mut self) {
        if self.bye.is_empty() || self.path.is_none() || self.convs.values().any(|c| c.live.is_some()) {
            return;
        }
        self.flush_all();
        self.write_index();
        for tx in self.bye.drain(..) {
            let _ = tx.send(());
        }
    }

    // ───────────── 代理的事件

    fn on_event(&mut self, id: &str, ev: Event) {
        match ev {
            Event::Ready(r) => self.on_ready(id, r),
            Event::StartFailed(why) => {
                let c = self.conv(id);
                c.load_fails += 1;
                if c.live.as_ref().is_some_and(|l| l.stop.is_none()) {
                    self.fail_start(id, &why);
                    self.begin_stop(id, Stop::Broken);
                }
            }
            Event::Text { msg, text } => {
                self.conv(id).append_text(msg, &text);
                // 离上一次发过了 33 毫秒就马上发，没到就等到点
                let at = Instant::now().max(self.delta_last + self.cfg.timing.delta_every);
                self.delta_due.get_or_insert(at);
            }
            Event::Active => self.conv(id).stir(),
            Event::Tool(up) => self.on_tool(id, up),
            Event::Ask(ask) => self.on_ask(id, ask),
            Event::TurnEnd(t) => self.on_turn_end(id, t),
            Event::ModelSet(r) => {
                let c = self.conv(id);
                match r {
                    Ok(m) => {
                        c.set_meta("model", m.clone().into());
                        c.set_meta("seen_model", m.clone().into());
                        c.note("model", &format!("换成了 {m}"));
                    }
                    Err(e) => c.note("model", &format!("换模型没成：{e}")),
                }
            }
            Event::ModelNow(m) => self.conv(id).set_meta("seen_model", m.into()),
            Event::Title(t) => {
                let c = self.conv(id);
                if !c.flag("title_set") {
                    c.set_meta("title", t.into());
                }
            }
            Event::Dying(why) => {
                let c = self.conv(id);
                c.closing = true;
                if let Some(l) = c.live.as_mut().filter(|l| l.stop.is_none()) {
                    l.stop = Some(Stop::Dying);
                    c.note("exited", &why);
                }
            }
            Event::Gone(status) => self.on_gone(id, &status),
        }
    }

    fn on_ready(&mut self, id: &str, r: Ready) {
        let name = self.convs[id].m("backend");
        let inside = self.cfg.backends.iter().any(|b| b.name == name && b.inside);
        let c = self.convs.get_mut(id).expect("会话在才走到这里");
        let Some(l) = c.live.as_mut() else { return };
        if l.stop.is_some() {
            return;
        }
        l.ready = true;
        let (secs, mounted) = (l.since.elapsed().as_secs_f32(), l.mounted);
        c.broken = None;
        c.load_fails = 0;
        c.stir();
        c.set_meta("session", r.session.into());
        c.set_meta("seen_model", r.model.into());
        // 唤醒了要说一声：接没接上、什么重新起过
        let coord = if mounted { "，协调工具重新挂上了" } else { "" };
        match (&r.how, c.stopped) {
            (How::New, _) => {}
            (How::Resumed, why) => {
                let from = match why {
                    Some(Stop::Idle) => "从空闲休眠唤醒",
                    Some(Stop::Done) => "交办做完时停过，现在唤醒",
                    Some(Stop::Remount) => "为了重新挂协调工具重启了代理",
                    _ => "代理重新启动了",
                };
                let again = if inside { "" } else { "，代理和它的 MCP 服务重新启动过" };
                let text = format!("{from}：接上了原来的会话{again}{coord}（用了 {secs:.1} 秒）");
                c.note("woke", &text);
            }
            (How::Lost(why), _) => {
                c.session_usd = 0.0;
                let text = format!("原来的会话接不上了（{why}），开了一个新会话{coord}。代理不记得前面说过的话，要接着做的话把要点再说一遍");
                c.note("context_lost", &text);
            }
        }
        if let Some(e) = r.model_err {
            c.note("model", &format!("没换成 {}，先用默认的模型：{e}", c.m("model")));
        }
        let backend = c.m("backend");
        let pending = c.model_pending.take();
        let known = self.known.entry(backend).or_default();
        if known.version != r.version || known.models != r.models {
            *known = Known {
                version: r.version,
                models: r.models,
            };
            self.write_own();
        }
        if let Some(m) = pending
            && let Err(e) = self.set_model(id, &m)
        {
            self.conv(id).note("model", &format!("换模型没成：{}", e.text));
        }
        if self.convs[id].busy {
            self.say(id);
        }
    }

    fn on_tool(&mut self, id: &str, up: ToolUp) {
        let c = self.conv(id);
        let state = up.state;
        let Some(n) = c.tool(up) else { return };
        let it = Value::Object(c.item(n).clone());
        // 只认工具的名字。命令、标题里碰巧有这些字的不算
        let name = s(&it, "name");
        if state == Some(ToolState::Done) {
            let is = |tool: &str| name == acp::mcp_name(acp::COORD_NAME, tool);
            if is("assign") {
                c.handed_off = true;
            }
            if is("report_result") || is("escalate") {
                c.task = None;
            }
        }
        let output = s(&it, "output");
        // 只看 MCP 工具：普通命令的输出里碰巧有这些字的，不能当成断了去重启代理
        if state == Some(ToolState::Failed) && name.starts_with("mcp__") && mcp_lost(&output) {
            let what = one_line(&output, 200);
            if name.starts_with(&acp::mcp_name(acp::COORD_NAME, "")) {
                c.remount = true;
                c.note("mcp", &format!("协调工具断开了（{what}）。下一句话之前会重新挂上"));
            } else {
                c.note("mcp", &format!("一个 MCP 服务断开了（{what}）"));
            }
        }
        // 后台任务收尾了：一次性交办不用再等
        if !self.convs[id].busy && self.convs[id].flag("ephemeral") {
            self.reclaim(id);
        }
    }

    fn on_ask(&mut self, id: &str, ask: Ask) {
        let req = format!("{}-{}-{}", self.boot, self.convs[id].agent_gen, ask.key);
        let c = self.conv(id);
        // 卡片上没写的，从它对应的工具调用那里拿
        let tool = c.tools.get(&ask.tool).map(|t| Value::Object(c.item(t.n).clone())).unwrap_or(Value::Null);
        let name = ask.name.unwrap_or_else(|| s(&tool, "name"));
        let summary = ask.summary.unwrap_or_else(|| s(&tool, "summary"));
        let (input, cut) = ask.input.unwrap_or_else(|| (s(&tool, "input"), tool["cut"] == true));
        c.close_text();
        let (agent_gen, turn_seq) = (c.agent_gen, c.turn_seq);
        let mut f = json!({"req": req, "tool": name, "summary": summary, "input": input, "state": "waiting",
            "agent_gen": agent_gen, "turn_seq": turn_seq});
        if cut {
            f["cut"] = true.into();
        }
        let n = c.add("permit", f);
        c.cards.insert(
            req.clone(),
            Card {
                n,
                key: ask.key,
                picks: ask.picks.clone(),
                agent_gen,
                turn_seq,
            },
        );
        let title = if summary.is_empty() { "代理要一个权限".into() } else { summary };
        let mut text = cut_chars(&input, 1700);
        if let Some(a) = ask.always.filter(|_| ask.picks.contains(&Pick::Always)) {
            text += &format!("\n\n选「{}」：{a}", Pick::Always.label());
        }
        let options: Vec<&str> = ask.picks.iter().map(|p| p.label()).collect();
        (self.cfg.facts)(
            "need_open",
            json!({"kind": "permit", "conv": id, "req": req, "agent_gen": agent_gen, "turn_seq": turn_seq,
                "title": cut_chars(&title, 200), "text": text.trim_start(), "options": options}),
        );
    }

    fn need_close(&self, id: &str, req: &str, reason: &str) {
        (self.cfg.facts)("need_close", json!({"conv": id, "req": req, "reason": reason}));
    }

    fn withdraw(&mut self, id: &str, reason: &str) {
        for req in self.conv(id).withdraw_cards() {
            self.need_close(id, &req, reason);
        }
    }

    fn on_turn_end(&mut self, id: &str, t: TurnEnd) {
        let c = self.conv(id);
        if !c.busy || !c.written {
            return;
        }
        // 这个会话的累计减去上一轮结束时的。比那时候还小：代理从头数了
        let usd = match t.cost_usd {
            Some(total) => {
                let was = std::mem::replace(&mut c.session_usd, total);
                if total >= was { total - was } else { total }
            }
            None => 0.0,
        };
        c.total_usd += usd;
        c.close_text();
        let result = match &t.stopped {
            Stopped::Done => "ok",
            Stopped::Cancelled => "interrupted",
            // 打断时有的代理回的是错，不是 cancelled
            Stopped::Failed(_) if c.interrupted => "interrupted",
            Stopped::Failed(why) => {
                c.note("error", why);
                "error"
            }
        };
        if result == "ok" {
            c.tools_to_bg()
        } else {
            c.cut_tools()
        }
        self.withdraw(id, "这一轮结束了");
        self.finish_turn(id, result, usd, t.tokens);
        self.roll_day();
        self.today_usd += usd;
        self.next(id, false);
        // 一次性交办：没有接着要说的，马上停，不等下一秒
        if self.convs[id].flag("ephemeral") {
            self.reclaim(id);
        }
    }

    fn finish_turn(&mut self, id: &str, result: &str, usd: f64, tokens: Option<(u64, u64)>) {
        let c = self.conv(id);
        let ms = c.turn_t0.elapsed().as_millis() as u64;
        let mut f = json!({"result": result, "turn_usd": usd, "total_usd": c.total_usd, "session_usd": c.session_usd, "ms": ms, "local": false});
        if let Some((i, o)) = tokens {
            f["tokens"] = json!({"input": i, "output": o});
        }
        c.add("turn_end", f);
        c.turns += 1;
        c.branch = proc::branch_of(Path::new(&c.m("cwd")));
        let fact = turn_fact(c, result);
        self.release(id);
        (self.cfg.facts)("turn_end", fact);
    }

    /// 代理和它的后代都没了：收拾这一轮、卡片、工具，有排着的就再起一个。
    fn on_gone(&mut self, id: &str, status: &str) {
        let c = self.conv(id);
        let Some(l) = c.live.take() else { return };
        c.close_text();
        c.last_used = Instant::now();
        c.stopped = l.stop;
        let own = matches!(l.stop, None | Some(Stop::Dying));
        let lost = own && (!l.ready || c.busy);
        if l.stop.is_none() {
            c.note("exited", &format!("代理进程自己退出了（{status}）"));
        }
        // 还没起来就退了、就关了输出或者不读输入：算接不上，不自己再起（不然一直起一直退），下次 send 再试
        if !l.ready {
            let why = match l.stop {
                None => Some("就退出了"),
                Some(Stop::Dying) => Some("就关了输出或者不读输入，停掉了"),
                _ => None,
            };
            if let Some(why) = why {
                c.broken = Some(format!("代理还没起来{why}（{status}）"));
            }
        }
        c.cut_tools();
        self.withdraw(id, "代理进程没了");
        if lost && !self.closing {
            self.exited(id, &format!("代理进程自己退出了（{status}）"));
        }
        self.requeue(id);
        if self.convs[id].busy {
            let result = if l.stop == Some(Stop::Interrupt) { "interrupted" } else { "error" };
            self.finish_turn(id, result, 0.0, None);
        }
        let c = self.conv(id);
        c.closing = false;
        c.model_pending = None;
        let ended = c.flag("ephemeral") && c.queue.is_empty();
        if self.closing {
            return self.try_finish_bye();
        }
        if ended {
            // 一次性的这一轮完了，进程停了。手上还有没完的事（问了人、交出去的还没下文）的，核心留着它，
            // 再交东西来时一起给协调通道
            self.conv(id).coord = None;
            (self.cfg.facts)("session_end", json!({"conv": id, "stopped": true}));
        }
        // 到点没起来的：排着的留着，等人再说一句
        if l.stop != Some(Stop::InitLate) {
            self.next(id, false);
        }
    }
}

fn text_arg(a: &Value) -> Result<&str, Err> {
    a["text"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| err("bad_args", "缺 text"))
}

fn turn_fact(c: &Conv, result: &str) -> Value {
    json!({"conv": c.id, "agent_gen": c.agent_gen, "turn_seq": c.turn_seq, "result": result})
}

fn model_json(m: &Model) -> Value {
    json!({"value": m.value, "name": m.name, "description": m.description})
}

/// 一页：最多 `max` 个（1 到 200）、160 KiB，至少一个。
fn page(a: &Value, it: impl Iterator<Item = Value>) -> Vec<Value> {
    let max = a["max"].as_u64().unwrap_or(PAGE_N as u64).clamp(1, PAGE_N as u64) as usize;
    let mut out = vec![];
    let mut bytes = 0;
    for v in it.take(max) {
        bytes += json_len(&v);
        if !out.is_empty() && bytes > BATCH_BYTES {
            break;
        }
        out.push(v);
    }
    out
}

/// MCP 工具调用失败是不是因为服务断了。各家代理的说法不一样，认几个常见的。
fn mcp_lost(output: &str) -> bool {
    let l = output.to_lowercase();
    l.contains("mcp") && ["disconnect", "not connected", "connection closed"].iter().any(|w| l.contains(w))
}

fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    // SAFETY: 缓冲有效，长度如实给出。
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), n) };
    b.iter().map(|x| format!("{x:02x}")).collect()
}
