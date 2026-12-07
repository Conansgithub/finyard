//! 管对话的那一个线程（Q 节）：调用、订阅、`claude` 的消息、定时的事都排进同一个通道，一件一件做。
//! 所以「补的那一批」「history 的内容和 rev」都是同一刻的样子（Q3）。
use crate::items::*;
use crate::proc;
use crate::store::{Store, merge_meta};
use finyard_core::procinfo::local_day;
use finyard_core::reap::{self, Ident, Look};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 回一个调用：从管对话的线程上调，`Ok` 或 `Err`。
pub type Reply = Box<dyn FnOnce(Result<Value, Err>) + Send>;
/// 发订阅事件：（订阅号，事件名，内容）。
pub type Sink = Arc<dyn Fn(u64, &str, Value) + Send + Sync>;
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// 插件的错误码（Q2）和小库的 `down`。
#[derive(Debug, Clone, PartialEq)]
pub struct Err {
    pub code: String,
    pub text: String,
}

fn err(code: &str, text: impl Into<String>) -> Err {
    Err {
        code: code.into(),
        text: text.into(),
    }
}

/// 各种等多久。测试改短。
#[derive(Clone, Debug)]
pub struct Timing {
    /// 空着多久停进程（Q6）
    pub idle_stop: Duration,
    /// 没人订阅、进程也停了，多久从内存放掉（Q1）
    pub unload: Duration,
    /// `initialize` 多久没回算接不上
    pub init_wait: Duration,
    /// 打断以后多久没 `result` 就停进程
    pub interrupt_wait: Duration,
    /// 关标准输入以后等多久再 `SIGTERM`
    pub stdin_wait: Duration,
    /// `SIGTERM` 以后等多久再收掉一棵树
    pub term_wait: Duration,
    /// 出字合并（Q3）
    pub delta_every: Duration,
    /// 索引晚写多久（Q1）
    pub index_delay: Duration,
    /// 问登录 shell 要 `PATH` 最多等多久
    pub path_wait: Duration,
    /// 测试入口：读存盘时每本底账之前先睡这么久（`FINYARD_CLAUDE_LOAD_DELAY_MS`，平常 0）
    pub load_delay: Duration,
    /// 会改东西的调用排了这么久才轮到，就不做了：调用方多半已经超时、把字还给人了（审查 r2 q2 第 3 条）
    pub stale_call: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            idle_stop: Duration::from_secs(30 * 60),
            unload: Duration::from_secs(5 * 60),
            init_wait: Duration::from_secs(30),
            interrupt_wait: Duration::from_secs(5),
            stdin_wait: Duration::from_secs(5),
            term_wait: Duration::from_secs(3),
            delta_every: Duration::from_millis(33),
            index_delay: Duration::from_secs(1),
            path_wait: Duration::from_secs(15),
            load_delay: Duration::ZERO,
            stale_call: Duration::from_secs(8),
        }
    }
}

pub struct Config {
    /// `$FINYARD_DATA_DIR`
    pub data_dir: PathBuf,
    /// `FINYARD_CLAUDE_BIN`：用这个，不找 `claude`
    pub claude_bin: Option<PathBuf>,
    /// `FINYARD_CLAUDE_ARGS`：加在启动参数后面
    pub extra_args: Vec<String>,
    /// 问哪个登录 shell 要 `PATH`。`None`：不问，用自己的
    pub login_shell: Option<PathBuf>,
    pub timing: Timing,
    /// 插件日志（插件里是标准错误）
    pub log: Log,
    /// 和 claude 之间的每一行（`>` 发出、`<` 收到）。只给真 claude 的先验用，插件里不开
    pub trace: Option<Log>,
}

impl Config {
    /// 插件用的：读 `FINYARD_CLAUDE_BIN`、`FINYARD_CLAUDE_ARGS`（Q9）。
    pub fn from_env(data_dir: PathBuf, log: Log) -> Config {
        // 相对的按插件现在的目录算：起 claude 时会换到对话的文件夹
        let claude_bin = std::env::var_os("FINYARD_CLAUDE_BIN")
            .filter(|v| !v.is_empty())
            .map(|v| proc::absolute(&PathBuf::from(v)));
        let extra_args = match std::env::var("FINYARD_CLAUDE_ARGS") {
            Ok(s) if !s.is_empty() => match serde_json::from_str::<Vec<String>>(&s) {
                Ok(v) => v,
                Err(e) => {
                    log(&format!("FINYARD_CLAUDE_ARGS 不是字符串的 JSON 数组（{e}），不用"));
                    vec![]
                }
            },
            _ => vec![],
        };
        let load_delay = std::env::var("FINYARD_CLAUDE_LOAD_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        Config {
            data_dir,
            claude_bin,
            extra_args,
            login_shell: std::env::var_os("SHELL").filter(|v| !v.is_empty()).map(PathBuf::from),
            timing: Timing {
                load_delay: Duration::from_millis(load_delay),
                ..Timing::default()
            },
            log,
            trace: None,
        }
    }
}

enum Msg {
    /// 最后一个是调用到的时刻
    Call(String, Value, Reply, Instant),
    Sub(u64, String, Value, Reply),
    Unsub(u64),
    Bye(Sender<()>),
    Line(String, u64, String, Arc<Budget>),
    Eof(String, u64),
    Exited(String, u64),
    /// 写线程写给 claude 失败了（EPIPE 等）
    WriteFailed(String, u64),
    /// 登录 shell 的 PATH 问完了（拿不到是 None）
    Path(Option<String>),
}

/// 读线程交给管对话的线程、还没处理的行：最多这么多条、这么多字节（审查 p2 第 4 条、p3 第 5 条）。
/// 到了读线程就停下等，不再读 claude 的标准输出：claude 写不进管道就慢下来，插件的内存不涨。
/// 至少放一行（一行最多 32 MiB），不然超过字节上限的一行永远交不出去。
const IN_LINES: usize = 256;
const IN_BYTES: usize = 8 << 20;

#[derive(Default)]
struct Budget {
    used: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl Budget {
    fn take(&self, len: usize) {
        let mut g = self.used.lock().unwrap();
        while g.0 > 0 && (g.0 + 1 > IN_LINES || g.1 + len > IN_BYTES) {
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
    /// 收到 bye 就打上：读存盘读到一半也能看到，不用等读完（审查 r2 q2 第 3 条）
    bye: Arc<AtomicBool>,
}

impl Agent {
    /// 起管对话的线程，读存盘（Q1「插件起来时」）在那个线程上做，不占握手的时限（审查 p3 第 9 条）。
    /// 读完之前来的调用、订阅、bye 在通道里排着，读完按先后处理。
    pub fn start(cfg: Config, sink: Sink) -> std::io::Result<Agent> {
        let (tx, rx) = mpsc::channel();
        let mut e = Eng::new(cfg, sink, tx.clone())?;
        let bye = e.bye_flag.clone();
        std::thread::Builder::new().name("finyard-claude".into()).spawn(move || {
            let t = Instant::now();
            let read = e.load();
            let cut = if e.load_aborted { "，收到 bye，没读完" } else { "" };
            e.log(&format!("读存盘用了 {} ms，读了 {read} 本底账{cut}", t.elapsed().as_millis()));
            e.run(rx)
        })?;
        Ok(Agent { tx, bye })
    }

    /// Q2、Q3 的方法。`reply` 在管对话的线程上调。
    pub fn call(&self, method: &str, args: Value, reply: Reply) {
        if let Err(mpsc::SendError(Msg::Call(_, _, r, _))) = self.tx.send(Msg::Call(method.into(), args, reply, Instant::now())) {
            r(Err(err("down", "管对话的线程没了")));
        }
    }

    /// 等着拿回答，最多 30 秒（测试和插件里同步用）。
    pub fn call_wait(&self, method: &str, args: Value) -> Result<Value, Err> {
        let (tx, rx) = mpsc::channel();
        self.call(method, args, Box::new(move |r| drop(tx.send(r))));
        rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| Err(err("down", "30 秒没回")))
    }

    /// 订阅（Q3）。`id` 由调用方给，之后的事件带着它。先回 `reply`，再发补的。
    pub fn sub(&self, id: u64, method: &str, args: Value, reply: Reply) {
        if let Err(mpsc::SendError(Msg::Sub(_, _, _, r))) = self.tx.send(Msg::Sub(id, method.into(), args, reply)) {
            r(Err(err("down", "管对话的线程没了")));
        }
    }

    pub fn sub_wait(&self, id: u64, method: &str, args: Value) -> Result<Value, Err> {
        let (tx, rx) = mpsc::channel();
        self.sub(id, method, args, Box::new(move |r| drop(tx.send(r))));
        rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| Err(err("down", "30 秒没回")))
    }

    pub fn unsub(&self, id: u64) {
        let _ = self.tx.send(Msg::Unsub(id));
    }

    /// 收到 `bye`（Q6）：打上「在关」，对每个 `claude` 发 `SIGTERM`，等它们全退了才返回。最多等 `wait`。
    pub fn shutdown(&self, wait: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.bye.store(true, Ordering::SeqCst);
        self.tx.send(Msg::Bye(tx)).is_ok() && rx.recv_timeout(wait).is_ok()
    }
}

// ───────────────────────────── 管对话的线程

const BASE_ARGS: [&str; 11] = [
    "--output-format",
    "stream-json",
    "--verbose",
    "--input-format",
    "stream-json",
    "--include-partial-messages",
    "--replay-user-messages",
    "--permission-prompt-tool",
    "stdio",
    "--setting-sources",
    "user,project,local",
];

/// 选择题只认给人看过的：最多 4 道题，每道最多 6 个选项（Q4，`shown_questions`）。
const SHOWN_QS: usize = 4;
const SHOWN_OPTS: usize = 6;
/// 选择题的答案合起来最多这么多字节。
const ANSWER_MAX: usize = 1 << 20;
/// claude 给的编号（`request_id`、工具的 `id`）最长这么多字节：要拿来对，不能截短，超了不认（审查 p2 第 6 条、p3 第 8 条）。
const ID_MAX: usize = 256;

/// Q8：不发的命令。
const BLOCKED: [&str; 25] = [
    "config",
    "permissions",
    "hooks",
    "memory",
    "login",
    "logout",
    "theme",
    "plugin",
    "mcp",
    "agents",
    "output-style",
    "fast",
    "effort",
    "autocompact",
    "auto-mode-setup",
    "color",
    "goal",
    "doctor",
    "focus",
    "heapdump",
    "team-onboarding",
    "insights",
    "__remote-workflow",
    "workflow-launch-exec",
    "run-skill-generator",
];

/// 自检过不过记在 `claude.json` 里，按插件的版本：改了插件才再试（Q6）。
const PLUGIN_VER: &str = env!("CARGO_PKG_VERSION");
const NOT_FOUND: &str = "找不到 claude。在终端里能用的话，告诉我们 `which claude` 的结果";
const RESUMED: &str = "上次 Claude Code 插件断了，这一轮没跑完。说『继续』能接着做";

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn gs<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stop {
    Idle,
    Interrupt,
    Eof,
    Bye,
    Broken,
    /// initialize 到点没回：不算 broken，排着的留着，等下一句再试
    InitLate,
    /// 写给它的排满了：它不读输入（Q6）
    Deaf,
}

enum Req {
    Init,
    Check,
    Interrupt,
    /// 成功了才记成选的模型（审查 p2 第 14 条）
    SetModel(String),
}

struct Proc {
    pg: u64,
    child: Child,
    stdin: Option<Writer>,
    ident: Ident,
    ready: bool,
    reqs: HashMap<String, Req>,
    stop: Option<Stop>,
    saved: Vec<Ident>,
    /// 进程退了、收完了：让读线程别再等（脱离出去的后代可能还拿着标准输出，审查 p3 第 13 条）
    read_cancel: Arc<AtomicBool>,
    termed: bool,
    eof: bool,
    exited: bool,
}

/// 一个文字块（Q5「全文校正」）：（api_message_id，块号）→ 哪几个 `n`。
struct Block {
    msg: String,
    index: u64,
    ns: Vec<u64>,
    full: bool,
}

struct Tool {
    n: u64,
    base: String,
    subs: u64,
    t0: Instant,
}

struct Conv {
    id: String,
    /// session、bases、model（选的）、seen_model（system/init 来的）、title、title_set、cwd、resumable
    meta: Map<String, Value>,
    /// 变了还没写进底账的 meta 字段
    meta_new: Map<String, Value>,
    /// 读进内存的条目，`n` 从 1 起，下标是 n-1。`None`：没读进来
    items: Option<Vec<Map<String, Value>>>,
    rev: u64,
    dirty: BTreeSet<u64>,
    /// 还没写进底账的条目（写盘失败了，留着重试，审查 p2 第 7 条、p3 第 1 条）
    unsaved: BTreeSet<u64>,
    /// 上一次写盘失败的原因；写成了就清掉
    save_err: Option<String>,
    /// 还没写成的结账：`turn_end` 的 n → 结账那一刻要一起写的 meta（Q5 第 1 步）。
    /// 每笔带着自己的基数，连着几轮写不进去也不会拆开（审查 r2 q2 第 1 条、q3 第 4 条）
    bills: BTreeMap<u64, Map<String, Value>>,
    pending: BTreeMap<u64, String>,
    turns: u64,
    total_usd: f64,
    last: String,
    updated_ms: u64,
    act: VecDeque<(u64, u32)>,
    sum: Value,
    upto: u64,
    blocks: Vec<Block>,
    tools: HashMap<String, Tool>,
    cards: HashMap<String, (u64, Value)>,
    /// Q7「在忙」
    busy: bool,
    written: bool,
    interrupted: bool,
    turn_seq: u64,
    turn_t0: Instant,
    /// 交给 claude 的这一句（排队号，字）：放回排队时用原来的号（审查 p2 第 12 条）
    current: Option<(u64, String)>,
    /// 启动中换的模型：起来以后按模型列表查过再发 set_model，成功了才记（审查 p2 第 13 条、r2 q2 第 4 条）
    model_pending: Option<String>,
    queue: VecDeque<(u64, String)>,
    next_qid: u64,
    proc: Option<Proc>,
    /// Q6 对话的「在关」
    closing: bool,
    broken: Option<String>,
    bg: u64,
    last_item: Instant,
    last_used: Instant,
}

impl Conv {
    fn new(id: String) -> Conv {
        Conv {
            id,
            meta: Map::new(),
            meta_new: Map::new(),
            items: None,
            rev: 1,
            dirty: BTreeSet::new(),
            unsaved: BTreeSet::new(),
            save_err: None,
            bills: BTreeMap::new(),
            pending: BTreeMap::new(),
            turns: 0,
            total_usd: 0.0,
            last: String::new(),
            updated_ms: 0,
            act: VecDeque::new(),
            sum: Value::Null,
            upto: 0,
            blocks: vec![],
            tools: HashMap::new(),
            cards: HashMap::new(),
            busy: false,
            written: false,
            interrupted: false,
            turn_seq: 0,
            turn_t0: Instant::now(),
            current: None,
            model_pending: None,
            queue: VecDeque::new(),
            next_qid: 1,
            proc: None,
            closing: false,
            broken: None,
            bg: 0,
            last_item: Instant::now(),
            last_used: Instant::now(),
        }
    }

    fn m(&self, k: &str) -> String {
        gs(&self.meta, k).to_string()
    }

    /// 只标成要写、要发，不算「动过」（读进来时收尾用）。
    fn mark(&mut self, n: u64) -> &mut Map<String, Value> {
        self.dirty.insert(n);
        &mut self.items.as_mut().expect("条目要先读进来")[n as usize - 1]
    }

    fn set_meta(&mut self, k: &str, v: Value) {
        if self.meta.get(k) != Some(&v) {
            self.meta.insert(k.into(), v.clone());
            self.meta_new.insert(k.into(), v);
        }
    }

    fn bump(&mut self, k: u32) {
        let min = now_ms() / 60_000;
        match self.act.back_mut() {
            Some((m, c)) if *m == min => *c += k,
            _ => self.act.push_back((min, k)),
        }
        while self.act.front().is_some_and(|(m, _)| *m + 20 <= min) {
            self.act.pop_front();
        }
    }

    fn bars(&self) -> Vec<u32> {
        let min = now_ms() / 60_000;
        (0..20)
            .map(|i| {
                let m = min + i - 19;
                bar_level(self.act.iter().find(|(x, _)| *x == m).map_or(0, |(_, c)| *c))
            })
            .collect()
    }

    fn touch(&mut self) {
        self.last_item = Instant::now();
        self.last_used = Instant::now();
        self.updated_ms = now_ms();
        self.bump(1);
    }

    fn add(&mut self, kind: &str, fields: Value) -> u64 {
        let items = self.items.as_mut().expect("条目要先读进来");
        let n = items.len() as u64 + 1;
        let mut m = Map::new();
        m.insert("n".into(), n.into());
        m.insert("rev".into(), 0.into());
        m.insert("kind".into(), kind.into());
        m.insert("at_ms".into(), now_ms().into());
        if let Value::Object(f) = fields {
            m.extend(f);
        }
        items.push(m);
        self.dirty.insert(n);
        self.touch();
        n
    }

    fn get(&mut self, n: u64) -> &mut Map<String, Value> {
        self.dirty.insert(n);
        self.touch();
        &mut self.items.as_mut().expect("条目要先读进来")[n as usize - 1]
    }

    fn item(&self, n: u64) -> &Map<String, Value> {
        &self.items.as_ref().expect("条目要先读进来")[n as usize - 1]
    }

    /// 给出去的样子：还没以 delta 发出去的那段字先去掉。条目的 rev 没算那段字，之后的 delta 带更大的 rev 接上，不重。
    fn snap(&self, it: &Map<String, Value>) -> Value {
        let mut v = Value::Object(it.clone());
        if let Some(p) = it.get("n").and_then(Value::as_u64).and_then(|n| self.pending.get(&n))
            && let Some(t) = it.get("text").and_then(Value::as_str)
            && let Some(head) = t.strip_suffix(p.as_str())
        {
            v["text"] = head.into();
        }
        v
    }

    /// 一行要让你看到的字，长的切成几条（Q4）。
    fn note(&mut self, what: &str, text: &str) {
        for seg in split_segs(text) {
            self.add("note", json!({"what": what, "text": seg}));
        }
    }

    /// 摘要（Q4）。
    fn summary(&self) -> Value {
        // cards 里只有还在等的卡片
        let state = match &self.proc {
            _ if self.broken.is_some() && self.proc.as_ref().is_none_or(|p| p.stop.is_some()) => "broken",
            // 在等登录 shell 的 PATH，还没起
            None if self.busy => "starting",
            None => "off",
            Some(p) if !p.ready => "starting",
            Some(_) if !self.cards.is_empty() => "waiting",
            Some(_) if self.busy && self.written => "running",
            Some(_) if self.busy => "starting",
            Some(_) => "idle",
        };
        let queued: Vec<Value> = self.queue.iter().map(|(q, t)| json!({"qid": q, "preview": cut_chars(t, 80)})).collect();
        json!({
            "conv": self.id,
            "title": cut_chars(&self.m("title"), 100),
            "cwd": cut_bytes(&self.m("cwd"), 1024).0,
            "state": state,
            "reason": cut_chars(self.broken.as_deref().unwrap_or(""), 200),
            "model": cut_chars(&self.m("seen_model"), 200),
            "queued": queued,
            "bg": self.bg,
            "turns": self.turns,
            "total_usd": self.total_usd,
            "updated_ms": self.updated_ms,
            "last": self.last,
            "bars": self.bars(),
        })
    }

    /// 读进来的底账算摘要用的数：轮数、一共花的、最后一段回答、最近动过的时刻、动静。
    fn absorb_stats(&mut self, items: &BTreeMap<u64, Map<String, Value>>) {
        self.turns = 0;
        self.total_usd = 0.0;
        self.last.clear();
        self.act.clear();
        let since = now_ms().saturating_sub(20 * 60_000);
        for it in items.values() {
            let v = Value::Object(it.clone());
            let at = v["at_ms"].as_u64().unwrap_or(0);
            self.updated_ms = self.updated_ms.max(at);
            match s(&v, "kind").as_str() {
                "turn_end" => {
                    if !v["local"].as_bool().unwrap_or(false) {
                        self.turns += 1;
                    }
                    self.total_usd = v["total_usd"].as_f64().unwrap_or(self.total_usd);
                }
                "text" if !s(&v, "text").is_empty() => self.last = cut_chars(&s(&v, "text"), 80),
                _ => {}
            }
            if at >= since {
                let min = at / 60_000;
                match self.act.iter_mut().find(|(m, _)| *m == min) {
                    Some((_, c)) => *c += 1,
                    None => self.act.push_back((min, 1)),
                }
            }
        }
        self.act.make_contiguous().sort();
    }
}

#[derive(Clone, PartialEq)]
enum SubOn {
    Sessions,
    Conv(String),
}

enum Timer {
    Init(String, u64),
    Term(String, u64),
    Tree(String, u64),
    IntWait(String, u64, u64),
    ExitGrace(String, u64),
}

struct Eng {
    cfg: Config,
    sink: Sink,
    store: Store,
    tx: Sender<Msg>,
    convs: BTreeMap<String, Conv>,
    subs: BTreeMap<u64, SubOn>,
    srev: u64,
    closing: bool,
    bye: Vec<Sender<()>>,
    version: String,
    models: Vec<Value>,
    commands: Vec<(String, Vec<String>)>,
    today_usd: f64,
    day: (i32, i32),
    info_sent: Value,
    cj: Map<String, Value>,
    timers: Vec<(Instant, Timer)>,
    /// 登录 shell 的 PATH：`None` 还在问；`Some(None)` 问完了没拿到
    path: Option<Option<String>>,
    /// 收到 bye 时让问 PATH 的那个线程马上收掉登录 shell（审查 p3 第 6 条）
    path_cancel: Arc<AtomicBool>,
    /// 等 PATH 问完才能起 claude 的对话（审查 p2 第 1 条：等它，但不卡住管对话的线程）
    path_waiting: Vec<String>,
    next_gen: u64,
    next_req: u64,
    touched: BTreeSet<String>,
    index_due: Option<Instant>,
    delta_due: Option<Instant>,
    /// 上一次发 delta 的时刻
    delta_last: Instant,
    tick_due: Instant,
    unknown: HashSet<String>,
    /// Agent::shutdown 打上的
    bye_flag: Arc<AtomicBool>,
    /// 读存盘时收到 bye，没读完：内存里的对话不全，不回调用、不写索引
    load_aborted: bool,
}

impl Eng {
    fn new(cfg: Config, sink: Sink, tx: Sender<Msg>) -> std::io::Result<Eng> {
        let store = Store::new(&cfg.data_dir)?;
        let path_cancel: Arc<AtomicBool> = Arc::default();
        let mut path = Some(None);
        if let Some(shell) = cfg.login_shell.clone() {
            path = None;
            let (cancel, wait, tx) = (path_cancel.clone(), cfg.timing.path_wait, tx.clone());
            std::thread::Builder::new().name("finyard-claude-path".into()).spawn(move || {
                let _ = tx.send(Msg::Path(proc::login_path_with(&shell, wait, &cancel)));
            })?;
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
            version: String::new(),
            models: vec![],
            commands: vec![],
            today_usd: 0.0,
            day: local_day(now_ms()),
            info_sent: Value::Null,
            cj: Map::new(),
            timers: vec![],
            path,
            path_cancel,
            path_waiting: vec![],
            next_gen: 1,
            next_req: 1,
            touched: BTreeSet::new(),
            index_due: None,
            delta_due: None,
            delta_last: Instant::now(),
            tick_due: Instant::now() + Duration::from_secs(1),
            unknown: HashSet::new(),
            bye_flag: Arc::default(),
            load_aborted: false,
        })
    }

    fn log(&self, s: &str) {
        (self.cfg.log)(s)
    }

    // ───────────── 起来时（Q1）

    /// 返回读了几本底账。
    fn load(&mut self) -> usize {
        if let Some(Value::Object(cj)) = self.store.read_json("claude.json") {
            self.cj = cj;
        }
        self.version = self.cj.get("version").and_then(Value::as_str).unwrap_or("").into();
        self.models = self.cj.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
        self.commands = parse_commands(self.cj.get("commands").unwrap_or(&Value::Null));
        let idx = match self.store.read_json("convs.json") {
            Some(Value::Object(m)) => m.get("convs").and_then(Value::as_object).cloned().unwrap_or_default(),
            _ => Map::new(),
        };
        let today = local_day(now_ms());
        let mut rebuilt = 0;
        let mut read = 0;
        for (id, size, mtime) in self.store.list() {
            // 测试入口：每本之前睡一会儿，演读得慢
            if !self.cfg.timing.load_delay.is_zero() {
                std::thread::sleep(self.cfg.timing.load_delay);
            }
            // 读两本底账之间看一次 bye：读得很慢时也能及时关（审查 r2 q2 第 3 条）
            if self.bye_flag.load(Ordering::SeqCst) {
                self.load_aborted = true;
                return read;
            }
            let mut c = Conv::new(id.clone());
            let ix = idx.get(&id).filter(|e| e["upto"].as_u64() == Some(size));
            let mut lg = None;
            match ix {
                Some(e) => {
                    let sm = &e["sum"];
                    for k in ["title", "cwd"] {
                        c.meta.insert(k.into(), sm[k].clone());
                    }
                    c.meta.insert("seen_model".into(), sm["model"].clone());
                    c.turns = sm["turns"].as_u64().unwrap_or(0);
                    c.total_usd = sm["total_usd"].as_f64().unwrap_or(0.0);
                    c.last = s(sm, "last");
                    c.updated_ms = sm["updated_ms"].as_u64().unwrap_or(0);
                }
                None => match self.store.read(&id) {
                    Ok(l) => {
                        read += 1;
                        rebuilt += 1;
                        c.meta = l.meta.clone();
                        c.absorb_stats(&l.items);
                        lg = Some(l);
                    }
                    Err(e) => {
                        self.log(&format!("读不了对话 {id} 的底账：{e}"));
                        continue;
                    }
                },
            }
            c.upto = size;
            // 今天的花费：今天改过的底账里，今天的 turn_end 加起来
            let mt = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            if local_day(mt) == today {
                let l = lg.take().or_else(|| {
                    read += 1;
                    self.store.read(&id).ok()
                });
                for it in l.iter().flat_map(|l| l.items.values()) {
                    let v = Value::Object(it.clone());
                    if s(&v, "kind") == "turn_end" && local_day(v["at_ms"].as_u64().unwrap_or(0)) == today {
                        self.today_usd += v["turn_usd"].as_f64().unwrap_or(0.0);
                    }
                }
            }
            c.sum = c.summary();
            c.sum["rev"] = 1.into();
            self.convs.insert(id, c);
        }
        self.log(&format!(
            "起来了：{} 个对话，重建了 {rebuilt} 个摘要，今天花了 ${:.4}",
            self.convs.len(),
            self.today_usd
        ));
        if rebuilt > 0 {
            self.index_due = Some(Instant::now());
        }
        read
    }

    /// 用到才读进内存。读进来时底账里没收尾的一律收尾（Q1）。
    /// 读不了就回错，这个对话不读进来、也不往底账追加：不能当成一本空底账，
    /// 不然新条目从 n=1 写起，以后重读时盖掉原来的（审查 p2 第 8 条、p3 第 2 条）。
    fn ensure_loaded(&mut self, id: &str) -> Result<(), Err> {
        let Some(c) = self.convs.get_mut(id) else { return Ok(()) };
        c.last_used = Instant::now();
        if c.items.is_some() {
            return Ok(());
        }
        let lg = match self.store.read(id) {
            Ok(l) => l,
            Err(e) => {
                (self.cfg.log)(&format!("读不了对话 {id} 的底账：{e}"));
                return Err(err("broken", format!("读不了这个对话的存盘：{e}")));
            }
        };
        c.meta = lg.meta.clone();
        c.absorb_stats(&lg.items);
        let rev = c.rev;
        let mut items: Vec<Map<String, Value>> = vec![];
        for (n, mut it) in lg.items {
            // 底账里 n 是连着的；万一有缺，补空的 note，保证下标就是 n-1
            while (items.len() as u64) + 1 < n {
                let k = items.len() as u64 + 1;
                items.push(
                    json!({"n": k, "rev": rev, "kind": "note", "at_ms": 0, "what": "resumed", "text": ""})
                        .as_object()
                        .unwrap()
                        .clone(),
                );
            }
            it.insert("rev".into(), rev.into());
            items.push(it);
        }
        c.items = Some(items);
        let mut fixed = false;
        let len = c.items.as_ref().unwrap().len() as u64;
        for n in 1..=len {
            let it = c.item(n);
            let to = match (gs(it, "kind"), gs(it, "state")) {
                ("text", _) if it.get("open") == Some(&Value::Bool(true)) => Some(("open", Value::Bool(false))),
                ("tool", "running") => Some(("state", "interrupted".into())),
                ("permit" | "choice", "waiting") => Some(("state", "withdrawn".into())),
                _ => None,
            };
            if let Some((k, val)) = to {
                c.mark(n).insert(k.into(), val);
                fixed = true;
            }
        }
        if fixed {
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
                .unwrap_or(now + Duration::from_secs(1));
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
            // 调用、订阅不提前发 delta（出字合并照样 33 毫秒一条，审查 p2 第 17 条）：
            // 给出去的条目去掉还没发的那段字，那段字之后照样以 delta 接上（`snap`）
            Msg::Call(_, _, reply, _) | Msg::Sub(_, _, _, reply) if self.load_aborted => {
                reply(Err(err("down", "Claude Code 插件在关")));
            }
            Msg::Call(method, args, reply, at) => {
                self.flush_all();
                // 会改东西的调用排得太久（读存盘慢、机器很忙）：调用方的时限多半已经过了，字已经还给人，
                // 再做就发两遍。不做，回 broken，对话插件把字还到输入框、弹「没发出去」（审查 r2 q2 第 3 条）
                let waited = at.elapsed();
                let r = if !matches!(method.as_str(), "history" | "list") && waited >= self.cfg.timing.stale_call {
                    self.log(&format!("调用 {method} 排了 {} ms 才轮到，不做", waited.as_millis()));
                    Err(err("broken", "Claude Code 插件刚起来，这一条等太久没做，请再发一次"))
                } else {
                    self.call(&method, &args)
                };
                reply(r);
            }
            Msg::Sub(id, method, args, reply) => {
                self.flush_all();
                self.sub(id, &method, &args, reply);
            }
            Msg::Unsub(id) => {
                if let Some(SubOn::Conv(c)) = self.subs.remove(&id)
                    && let Some(c) = self.convs.get_mut(&c)
                {
                    c.last_used = Instant::now();
                }
            }
            Msg::Bye(tx) => self.on_bye(tx),
            Msg::Line(id, pg, line, b) => {
                b.give(line.len());
                self.on_line(&id, pg, &line)
            }
            Msg::Eof(id, pg) => self.on_eof(&id, pg),
            Msg::Exited(id, pg) => self.on_exited(&id, pg),
            Msg::WriteFailed(id, pg) => {
                let live = self
                    .convs
                    .get(&id)
                    .and_then(|c| c.proc.as_ref())
                    .is_some_and(|p| p.pg == pg && p.stop.is_none());
                if live {
                    self.log(&format!("对话 {id}：写不进 claude 的输入，停掉它"));
                    self.convs.get_mut(&id).unwrap().note("exited", "写不进 Claude 的输入，结束了");
                    self.begin_stop(&id, Stop::Deaf);
                }
            }
            Msg::Path(p) => self.on_path(p),
        }
    }

    fn due(&mut self) {
        let now = Instant::now();
        let (fire, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.timers).into_iter().partition(|t| t.0 <= now);
        self.timers = keep;
        for (_, t) in fire {
            match t {
                Timer::Init(id, pg) => {
                    if self.proc_gen(&id) == Some(pg) && !self.convs[&id].proc.as_ref().unwrap().ready {
                        self.init_late(&id);
                    }
                }
                Timer::Term(id, pg) => {
                    if self.proc_gen(&id) == Some(pg) {
                        self.term(&id);
                    }
                }
                Timer::Tree(id, pg) => {
                    if self.proc_gen(&id) == Some(pg) {
                        let p = self.convs[&id].proc.as_ref().unwrap();
                        if !p.exited {
                            let rep = proc::reap_tree(&p.ident);
                            self.log(&format!(
                                "对话 {id} 的 claude（进程号 {}）SIGTERM 后没退，收掉一棵树：{}",
                                p.ident.pid,
                                rep.line()
                            ));
                        }
                    }
                }
                Timer::IntWait(id, pg, seq) => {
                    let c = &self.convs[&id];
                    if self.proc_gen(&id) == Some(pg) && c.busy && c.turn_seq == seq {
                        let c = self.convs.get_mut(&id).unwrap();
                        c.note("exited", "打断没停下，结束了 Claude 进程");
                        self.touched.insert(id.clone());
                        self.begin_stop(&id, Stop::Interrupt);
                    }
                }
                Timer::ExitGrace(id, pg) => {
                    if self.proc_gen(&id) == Some(pg) {
                        self.finish_exit(&id);
                    }
                }
            }
        }
        if now >= self.tick_due {
            self.tick_due = now + Duration::from_secs(1);
            self.tick();
        }
        if self.delta_due.is_some_and(|d| d <= now) {
            self.flush_deltas_all();
        }
        if self.index_due.is_some_and(|d| d <= now) {
            self.write_index();
        }
    }

    fn proc_gen(&self, id: &str) -> Option<u64> {
        self.convs.get(id)?.proc.as_ref().map(|p| p.pg)
    }

    /// 每秒一次：空着停、从内存放掉、动静条往左挪。
    fn tick(&mut self) {
        // 过了午夜：今天的花费从 0 起，info 变了会发出去（审查 p2 第 16 条）
        self.roll_day();
        let t = self.cfg.timing.clone();
        let ids: Vec<String> = self.convs.keys().cloned().collect();
        for id in ids {
            let subbed = self.subs.values().any(|s| *s == SubOn::Conv(id.clone()));
            let c = self.convs.get_mut(&id).unwrap();
            let idle = c.proc.as_ref().is_some_and(|p| p.ready && p.stop.is_none())
                && !self.closing
                && !c.busy
                && c.cards.is_empty()
                && c.bg == 0
                && c.queue.is_empty()
                && c.last_item.elapsed() >= t.idle_stop;
            if idle {
                (self.cfg.log)(&format!("对话 {id} 空着 {} 秒，停 claude", t.idle_stop.as_secs()));
                self.begin_stop(&id, Stop::Idle);
                continue;
            }
            if c.items.is_some()
                && c.proc.is_none()
                && !subbed
                && !c.busy
                && c.queue.is_empty()
                && c.dirty.is_empty()
                && c.unsaved.is_empty()
                // 只有 meta 没存成也不放：下次读回来会是旧的（审查 r2 q2 第 6 条）
                && c.meta_new.is_empty()
                && c.bills.is_empty()
                && c.save_err.is_none()
                && c.last_used.elapsed() >= t.unload
            {
                c.items = None;
                c.blocks.clear();
                c.tools.clear();
                c.cards.clear();
                c.pending.clear();
            }
            self.touched.insert(id);
        }
    }

    // ───────────── 存盘、发事件

    fn emit(&self, on: &SubOn, name: &str, data: Value) {
        for (sub, o) in &self.subs {
            if o == on {
                (self.sink)(*sub, name, data.clone());
            }
        }
    }

    /// 改过的条目：编修订号、写底账、发 `items`；摘要变了：编会话列表的修订号、发 `summaries`。
    fn flush_all(&mut self) {
        for id in std::mem::take(&mut self.touched) {
            self.flush(&id);
        }
        let info = self.info();
        if info != self.info_sent {
            self.info_sent = info.clone();
            self.emit(&SubOn::Sessions, "info", info);
        }
    }

    fn flush(&mut self, id: &str) {
        let Some(c) = self.convs.get_mut(id) else { return };
        let mut out = vec![];
        for n in std::mem::take(&mut c.dirty) {
            c.rev += 1;
            let rev = c.rev;
            c.pending.remove(&n);
            let it = &mut c.items.as_mut().unwrap()[n as usize - 1];
            it.insert("rev".into(), rev.into());
            // 各字段都有上限（Q4），这里再兜一次：一个条目超过 128 KiB 就换成一行说明，不存、不发原样的（审查 p2 第 6 条、p3 第 8 条）
            if json_len(&Value::Object(it.clone())) > ITEM_MAX {
                let kind = gs(it, "kind").to_string();
                (self.cfg.log)(&format!("对话 {id}：条目 {n}（{kind}）超过 128 KiB，换成说明"));
                *it = json!({"n": n, "rev": rev, "kind": "note", "at_ms": now_ms(), "what": "error", "text": format!("这一条（{kind}）超过 128 KiB，没存")})
                    .as_object()
                    .unwrap()
                    .clone();
            }
            let it = Value::Object(it.clone());
            c.unsaved.insert(n);
            if s(&it, "kind") == "text" && !s(&it, "text").is_empty() {
                c.last = cut_chars(&s(&it, "text"), 80);
            }
            out.push(it);
        }
        let was_ok = c.save_err.is_none();
        save(&mut self.store, id, c);
        if was_ok && let Some(e) = c.save_err.clone() {
            (self.cfg.log)(&format!("写对话 {id} 的底账失败：{e}，留着重试"));
            c.note("error", &format!("存不进磁盘（{e}）。过一会儿会再试，在那之前别退出 finyard"));
            self.touched.insert(id.into());
        }
        let mut sum = c.summary();
        let mut old = c.sum.clone();
        if let Value::Object(o) = &mut old {
            o.remove("rev");
        }
        let changed = sum != old;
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

    fn flush_deltas_all(&mut self) {
        self.delta_due = None;
        self.delta_last = Instant::now();
        let ids: Vec<String> = self.convs.iter().filter(|(_, c)| !c.pending.is_empty()).map(|(k, _)| k.clone()).collect();
        for id in ids {
            let c = self.convs.get_mut(&id).unwrap();
            let on = SubOn::Conv(id.clone());
            let mut out = vec![];
            for (n, text) in std::mem::take(&mut c.pending) {
                c.rev += 1;
                c.items.as_mut().unwrap()[n as usize - 1].insert("rev".into(), c.rev.into());
                out.push(json!({"n": n, "text": text, "rev": c.rev}));
            }
            c.bump(out.len() as u32);
            for d in out {
                self.emit(&on, "delta", d);
            }
        }
    }

    fn write_index(&mut self) {
        self.index_due = None;
        // 没读完的不写：会把没读进来的对话从索引里丢掉
        if self.load_aborted {
            return;
        }
        let convs: Map<String, Value> = self.convs.iter().map(|(k, c)| (k.clone(), json!({"sum": c.sum, "upto": c.upto}))).collect();
        if let Err(e) = self.store.write_json("convs.json", &json!({"convs": convs})) {
            self.log(&format!("写 convs.json 失败：{e}"));
        }
    }

    fn info(&self) -> Value {
        let models: Vec<Value> = self
            .models
            .iter()
            .map(|m| json!({"value": s(m, "value"), "name": s(m, "displayName"), "description": s(m, "description")}))
            .collect();
        json!({"today_usd": self.today_usd, "version": self.version, "models": models})
    }

    fn roll_day(&mut self) {
        let d = local_day(now_ms());
        if d != self.day {
            self.day = d;
            self.today_usd = 0.0;
        }
    }

    fn add_today(&mut self, usd: f64) {
        self.roll_day();
        self.today_usd += usd;
    }

    fn save_cj(&mut self) {
        if let Err(e) = self.store.write_json("claude.json", &Value::Object(self.cj.clone())) {
            self.log(&format!("写 claude.json 失败：{e}"));
        }
    }

    // ───────────── 调用（Q2、Q3）

    fn conv_arg(&mut self, args: &Value) -> Result<String, Err> {
        let id = args.get("conv").and_then(Value::as_str).ok_or_else(|| err("bad_args", "缺 conv"))?;
        if !self.convs.contains_key(id) {
            return Err(err("no_conv", format!("没有对话 {id}")));
        }
        self.ensure_loaded(id)?;
        Ok(id.to_string())
    }

    fn call(&mut self, method: &str, a: &Value) -> Result<Value, Err> {
        match method {
            "start" => self.m_start(a),
            "send" => {
                let id = self.conv_arg(a)?;
                let text = a
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| err("bad_args", "缺 text"))?;
                self.m_send(&id, text)
            }
            "unqueue" => {
                let id = self.conv_arg(a)?;
                let qid = a.get("qid").and_then(Value::as_u64).ok_or_else(|| err("bad_args", "缺 qid"))?;
                let c = self.convs.get_mut(&id).unwrap();
                let i = c.queue.iter().position(|(q, _)| *q == qid).ok_or_else(|| err("gone", "已经发出去了"))?;
                c.queue.remove(i);
                self.touched.insert(id);
                Ok(json!({}))
            }
            "interrupt" => {
                let id = self.conv_arg(a)?;
                self.m_interrupt(&id);
                Ok(json!({}))
            }
            "answer" => {
                let id = self.conv_arg(a)?;
                self.m_answer(&id, a)
            }
            "set_model" => {
                let id = self.conv_arg(a)?;
                let m = a.get("model").and_then(Value::as_str).unwrap_or("").to_string();
                self.set_model(&id, &m)?;
                Ok(json!({"model": m}))
            }
            "rename" => {
                let id = self.conv_arg(a)?;
                let t = a.get("title").and_then(Value::as_str).ok_or_else(|| err("bad_args", "缺 title"))?;
                let c = self.convs.get_mut(&id).unwrap();
                c.set_meta("title", cut_chars(t, 100).into());
                c.set_meta("title_set", true.into());
                self.touched.insert(id);
                Ok(json!({}))
            }
            "history" => {
                let id = self.conv_arg(a)?;
                Ok(self.m_history(&id, a))
            }
            "list" => self.m_list(a),
            _ => Err(err("bad_args", format!("没有方法 {method}"))),
        }
    }

    fn m_start(&mut self, a: &Value) -> Result<Value, Err> {
        if self.closing {
            return Err(err("down", "Claude Code 插件在关"));
        }
        let cwd = a.get("cwd").and_then(Value::as_str).ok_or_else(|| err("bad_args", "缺 cwd"))?;
        if cwd.len() > 1024 || !std::path::Path::new(cwd).is_dir() {
            return Err(err("bad_args", "cwd 要是在的文件夹，最长 1024 字节"));
        }
        let text = a
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| err("bad_args", "缺 text"))?;
        too_long(text)?;
        let mut b = [0u8; 2];
        // SAFETY: 缓冲有效，长度如实给出。
        unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), 2) };
        let id = format!("c{:x}{:02x}{:02x}", now_ms(), b[0], b[1]);
        let mut c = Conv::new(id.clone());
        c.items = Some(vec![]);
        c.updated_ms = now_ms();
        c.set_meta("session", proc::uuid4().into());
        c.set_meta("cwd", cwd.into());
        c.set_meta("title", cut_chars(text.trim(), 20).into());
        c.set_meta("model", "".into());
        self.convs.insert(id.clone(), c);
        self.touched.insert(id.clone());
        // 起不来也回成功：对话已经有了，摘要写 broken，这一句排着（摘要的 queued 里看得到），下次 send 时先发它。
        // qid 照 send 的样子：这一句的号；插件自己处理掉的命令（/help 这类）是 null（r2 q4 第 7 条）
        let qid = match self.send_inner(&id, text, true) {
            Ok(r) => r["qid"].clone(),
            Err(e) => {
                self.log(&format!("新对话 {id} 第一句没发出去，排着：{}", e.text));
                self.convs[&id].queue.front().map_or(Value::Null, |(q, _)| (*q).into())
            }
        };
        Ok(json!({"conv": id, "qid": qid}))
    }

    fn m_send(&mut self, id: &str, text: &str) -> Result<Value, Err> {
        self.send_inner(id, text, false)
    }

    /// `keep`：起不来时这一句留在排队里（start 用）。不留的话从排队里拿掉，错误回给调用方，它手里还有这句话。
    fn send_inner(&mut self, id: &str, text: &str, keep: bool) -> Result<Value, Err> {
        if self.closing {
            return Err(err("down", "Claude Code 插件在关"));
        }
        too_long(text)?;
        if let Some(r) = self.slash(id, text) {
            return Ok(r);
        }
        let c = self.convs.get_mut(id).unwrap();
        c.last_used = Instant::now();
        let qid = c.next_qid;
        c.next_qid += 1;
        self.touched.insert(id.into());
        if c.busy || c.closing || !c.queue.is_empty() {
            if c.queue.len() >= 5 {
                return Err(err("too_many", "已经排了 5 条"));
            }
            c.queue.push_back((qid, text.to_string()));
            let wait = c.busy || c.closing;
            if !wait {
                self.next(id, true);
            }
            return Ok(json!({"queued": true, "qid": qid}));
        }
        match self.dispatch(id, (qid, text.to_string())) {
            Ok(()) => Ok(json!({"queued": false, "qid": qid})),
            Err(e) => {
                if !keep {
                    self.convs.get_mut(id).unwrap().queue.retain(|(q, _)| *q != qid);
                }
                Err(e)
            }
        }
    }

    /// Q8：认出命令再查表。返回 `Some`：这一句不发给 claude。
    fn slash(&mut self, id: &str, text: &str) -> Option<Value> {
        let (canon, rest) = self.slash_canon(text)?;
        let rest = rest.as_str();
        let c = self.convs.get_mut(id).unwrap();
        match canon.as_str() {
            "model" if rest.is_empty() => c.note("model", "点标题下的模型名换"),
            "model" => {
                let m = rest.to_string();
                if let Err(e) = self.set_model(id, &m) {
                    self.convs.get_mut(id).unwrap().note("model", &format!("换模型没成：{}", e.text));
                }
            }
            "help" => {
                let names: Vec<String> = self.commands.iter().map(|(n, _)| format!("/{n}")).collect();
                c.note("blocked", &format!("这里不能用 /help。能用的命令：{}", names.join("、")));
            }
            n if intercepted(n) => c.note("blocked", "这条会改你的 Claude 设置，或者在这里用不了。要用的话在终端里的 claude 里用。"),
            _ => return None,
        }
        self.touched.insert(id.into());
        Some(json!({"queued": false, "qid": Value::Null}))
    }

    /// `/` 开头的：按现在的命令表认出是哪条命令（别名换成名字），和后面的字。
    fn slash_canon(&self, text: &str) -> Option<(String, String)> {
        let t = text.trim_start().strip_prefix('/')?;
        let mut w = t.splitn(2, char::is_whitespace);
        let name = w.next().unwrap_or("");
        let rest = w.next().unwrap_or("").trim().to_string();
        let canon = self
            .commands
            .iter()
            .find(|(n, al)| n == name || al.iter().any(|a| a == name))
            .map_or(name.to_string(), |(n, _)| n.clone());
        Some((canon, rest))
    }

    /// 把一句话交给 claude：占上「在忙」。进程在就写，不在就起（续上）。
    /// 起不来：这一句放回排队的最前面（原来的号），摘要 broken（审查 p2 第 3 条、p3 第 10 条）。
    fn dispatch(&mut self, id: &str, text: (u64, String)) -> Result<(), Err> {
        let c = self.convs.get_mut(id).unwrap();
        c.busy = true;
        c.written = false;
        c.interrupted = false;
        c.turn_seq += 1;
        c.turn_t0 = Instant::now();
        c.current = Some(text);
        self.touched.insert(id.into());
        match c.proc.as_ref().map(|p| p.ready) {
            Some(true) => {
                self.write_user(id);
                Ok(())
            }
            Some(false) => Ok(()),
            None => self.spawn(id).map_err(|why| {
                self.spawn_failed(id, &why);
                err("broken", why)
            }),
        }
    }

    fn spawn_failed(&mut self, id: &str, why: &str) {
        self.log(&format!("对话 {id}：起不了 claude：{why}"));
        let c = self.convs.get_mut(id).unwrap();
        c.broken = Some(why.into());
        c.note("broken", why);
        if let Some(cur) = c.current.take() {
            c.queue.push_front(cur);
        }
        self.release(id);
    }

    /// 放开「在忙」以后：有排着的就发下一条。`force`：人刚 send 过，broken 也再试一次。
    fn next(&mut self, id: &str, force: bool) {
        let c = self.convs.get_mut(id).unwrap();
        if self.closing || c.closing || c.busy || (c.broken.is_some() && !force) {
            return;
        }
        let Some(q) = c.queue.pop_front() else { return };
        // 接不上：dispatch 已经把这一句放回去了，下次 send 再试
        let _ = self.dispatch(id, q);
    }

    fn release(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        c.busy = false;
        c.written = false;
        c.interrupted = false;
        c.current = None;
        c.turn_seq += 1;
        self.touched.insert(id.into());
        self.path_waiting.retain(|w| w != id);
    }

    fn m_interrupt(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        if !c.busy {
            return;
        }
        if !c.written {
            // 还在启动、没写进管道：不起这一轮了（Q7）
            let text = c.current.take().unwrap_or_default().1;
            c.add("user", json!({"text": text}));
            c.add(
                "turn_end",
                json!({"result": "interrupted", "turn_usd": 0.0, "total_usd": c.total_usd, "ms": 0, "local": false}),
            );
            c.turns += 1;
            self.release(id);
            self.next(id, false);
            return;
        }
        // 同一轮再点打断：照样发，等 result 的时限不另算（不然点多少次就攒多少个定时）
        let again = std::mem::replace(&mut c.interrupted, true);
        let seq = c.turn_seq;
        let Some(pg) = c.proc.as_ref().map(|p| p.pg) else { return };
        self.request(id, "interrupt", json!({}), Req::Interrupt);
        if !again {
            self.timers
                .push((Instant::now() + self.cfg.timing.interrupt_wait, Timer::IntWait(id.into(), pg, seq)));
        }
    }

    fn m_answer(&mut self, id: &str, a: &Value) -> Result<Value, Err> {
        let req = a.get("req").and_then(Value::as_str).ok_or_else(|| err("bad_args", "缺 req"))?;
        let c = self.convs.get_mut(id).unwrap();
        let (n, raw) = c.cards.get(req).cloned().ok_or_else(|| err("gone", "这张卡已经撤了"))?;
        if c.proc.as_ref().is_none_or(|p| p.stdin.is_none() || p.stop.is_some()) {
            return Err(err("gone", "claude 进程已经不在了"));
        }
        let kind = gs(c.item(n), "kind").to_string();
        let (resp, state, shown) = if kind == "permit" {
            let allow = a.get("allow").and_then(Value::as_bool).ok_or_else(|| err("bad_args", "权限卡要给 allow"))?;
            if allow {
                (json!({"behavior": "allow", "updatedInput": raw}), "allowed", None)
            } else {
                (json!({"behavior": "deny", "message": "用户拒绝了"}), "denied", None)
            }
        } else {
            let ans = a
                .get("answers")
                .and_then(Value::as_array)
                .ok_or_else(|| err("bad_args", "选择题要给 answers"))?;
            let qs = raw.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
            // 只认给人看过的题和选项（最多 4 道、每道 6 个，Q4）；序号不许重复；单选只许一个（审查 p2 第 5 条）
            if ans.is_empty() || ans.len() > qs.len().min(SHOWN_QS) {
                return Err(err("bad_args", "answers 的个数不对"));
            }
            let mut map = Map::new();
            let mut shown = vec![];
            let mut total = 0usize;
            for (q, an) in qs.iter().zip(ans) {
                let val = if let Some(picks) = an.get("pick").and_then(Value::as_array) {
                    let opts = q.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
                    let multi = q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
                    if picks.is_empty() || (!multi && picks.len() > 1) {
                        return Err(err("bad_args", "pick 是空的，或者单选题选了几个"));
                    }
                    let mut seen = BTreeSet::new();
                    let mut labels = vec![];
                    for p in picks {
                        let i = p
                            .as_u64()
                            .map(|i| i as usize)
                            .filter(|&i| i < opts.len().min(SHOWN_OPTS) && seen.insert(i))
                            .ok_or_else(|| err("bad_args", "选项的序号越界或者重复"))?;
                        labels.push(s(&opts[i], "label"));
                    }
                    labels.join(", ")
                } else if let Some(t) = an.get("text").and_then(Value::as_str) {
                    t.to_string()
                } else {
                    return Err(err("bad_args", "每个答案是 {pick:[…]} 或 {text:…}"));
                };
                // 拼之前先算总大小：回给 claude 的那一行要写得进去，卡片还没撤
                total += val.len();
                if total > ANSWER_MAX {
                    return Err(err("too_long", "答案合起来太长了"));
                }
                shown.push(Value::from(cut_chars(&val, 500)));
                map.insert(s(q, "question"), val.into());
            }
            let mut input = raw.clone();
            input["answers"] = Value::Object(map);
            (json!({"behavior": "allow", "updatedInput": input}), "answered", Some(shown))
        };
        // 整个回包先算大小，装得下才撤卡：回包带着原题、原来的输入，可能比答案大得多（审查 r2 q2 第 5 条）
        let msg = json!({"type": "control_response", "response": {"subtype": "success", "request_id": req, "response": resp}});
        if json_len(&msg) + 1 > RESP_MAX {
            return Err(err("too_long", "回给 Claude 的这一条太大了，卡片留着"));
        }
        c.cards.remove(req);
        let it = c.get(n);
        it.insert("state".into(), state.into());
        if let Some(sh) = shown {
            it.insert("answers".into(), sh.into());
        }
        self.touched.insert(id.into());
        self.write(id, &msg);
        Ok(json!({}))
    }

    /// 换模型（Q2）。`model` 要是模型列表里的 `value`（还没拿到过列表时只查长度）；`set_model` 和 `/model` 都走这里（审查 p2 第 14 条）。
    /// 进程在跑：发 set_model，成功了才记下。正在启动：先记下，起来以后先发 set_model 再发话（审查 p2 第 13 条）。停着：记下，下次带 `--model`。
    fn set_model(&mut self, id: &str, m: &str) -> Result<(), Err> {
        if m.is_empty() || m.len() > 200 {
            return Err(err("bad_args", "model 要是 1 到 200 字节的字符串"));
        }
        if !self.models.is_empty() && !self.models.iter().any(|x| s(x, "value") == m) {
            return Err(err("bad_args", format!("模型列表里没有 {m}")));
        }
        let c = self.convs.get_mut(id).unwrap();
        self.touched.insert(id.into());
        match c.proc.as_ref().filter(|p| p.stop.is_none() && !p.exited) {
            Some(p) if p.ready => self.request(id, "set_model", json!({"model": m}), Req::SetModel(m.into())),
            Some(_) => {
                c.model_pending = Some(m.into());
                c.note("model", &format!("Claude 起来以后换成 {m}"));
            }
            None => {
                c.set_meta("model", m.into());
                c.note("model", &format!("下次启动 Claude 时用 {m}"));
            }
        }
        Ok(())
    }

    fn m_history(&mut self, id: &str, a: &Value) -> Value {
        let c = &self.convs[id];
        let items = c.items.as_ref().unwrap();
        let before = a.get("before").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let max = a.get("max").and_then(Value::as_u64).unwrap_or(PAGE_N as u64).clamp(1, PAGE_N as u64) as usize;
        let mut out = vec![];
        let mut bytes = 0;
        for it in items.iter().rev().filter(|it| it["n"].as_u64().unwrap_or(0) < before) {
            let v = c.snap(it);
            let l = json_len(&v);
            if !out.is_empty() && (out.len() >= max || bytes + l > BATCH_BYTES) {
                break;
            }
            bytes += l;
            out.push(v);
        }
        out.reverse();
        let more = out.first().is_some_and(|f| f["n"].as_u64().unwrap_or(1) > 1);
        json!({"items": out, "rev": c.rev, "more": more})
    }

    fn sorted_sums(&self) -> Vec<&Value> {
        let mut v: Vec<&Value> = self.convs.values().map(|c| &c.sum).collect();
        v.sort_by(|a, b| key(b).cmp(&key(a)));
        v
    }

    fn m_list(&mut self, a: &Value) -> Result<Value, Err> {
        let max = a.get("max").and_then(Value::as_u64).unwrap_or(PAGE_N as u64).clamp(1, PAGE_N as u64) as usize;
        let before = match a.get("before") {
            None | Some(Value::Null) => None,
            Some(b) => Some((
                b.get(0)
                    .and_then(Value::as_u64)
                    .ok_or_else(|| err("bad_args", "before 是 [updated_ms, conv]"))?,
                b.get(1)
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("bad_args", "before 是 [updated_ms, conv]"))?
                    .to_string(),
            )),
        };
        let all: Vec<Value> = self
            .sorted_sums()
            .into_iter()
            .filter(|s| before.as_ref().is_none_or(|b| key(s) < (b.0, b.1.as_str())))
            .cloned()
            .collect();
        let mut out = vec![];
        let mut bytes = 0;
        for v in &all {
            let l = json_len(v);
            if !out.is_empty() && (out.len() >= max || bytes + l > BATCH_BYTES) {
                break;
            }
            bytes += l;
            out.push(v.clone());
        }
        let more = all.len() > out.len();
        Ok(json!({"list": out, "rev": self.srev, "more": more}))
    }

    fn sub(&mut self, sid: u64, method: &str, a: &Value, reply: Reply) {
        let since = a.get("since").and_then(Value::as_u64).unwrap_or(0);
        match method {
            "sessions" => {
                let mut back: Vec<Value> = self
                    .convs
                    .values()
                    .map(|c| c.sum.clone())
                    .filter(|s| s["rev"].as_u64().unwrap_or(0) > since)
                    .collect();
                back.sort_by_key(|s| s["rev"].as_u64());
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
                let c = &self.convs[&id];
                let mut back: Vec<Value> = c
                    .items
                    .as_ref()
                    .unwrap()
                    .iter()
                    .filter(|it| it["rev"].as_u64().unwrap_or(0) > since)
                    .map(|it| c.snap(it))
                    .collect();
                back.sort_by_key(|it| it["rev"].as_u64());
                if since > c.rev || !fits(&back) {
                    return reply(Err(err("too_far", "要补的太多，先用 history 拿")));
                }
                self.subs.insert(sid, SubOn::Conv(id.clone()));
                reply(Ok(json!({"rev": c.rev})));
                if !back.is_empty() {
                    let rev = back.iter().filter_map(|i| i["rev"].as_u64()).max().unwrap_or(0);
                    (self.sink)(sid, "items", json!({"items": back, "rev": rev}));
                }
            }
            _ => reply(Err(err("bad_args", format!("没有订阅 {method}")))),
        }
    }

    // ───────────── 进程（Q6）

    /// 登录 shell 的 PATH 问完了：等着它的对话现在起 claude。
    fn on_path(&mut self, p: Option<String>) {
        self.log(&format!("登录 shell 的 PATH {}", if p.is_some() { "拿到了" } else { "没拿到，用自己的" }));
        self.path = Some(p);
        for id in std::mem::take(&mut self.path_waiting) {
            let Some(c) = self.convs.get(&id) else { continue };
            // 等的时候打断了、插件在关：不起
            if self.closing || !c.busy || c.written || c.current.is_none() || c.proc.is_some() {
                continue;
            }
            if let Err(why) = self.spawn(&id) {
                self.spawn_failed(&id, &why);
            }
            self.touched.insert(id);
        }
        self.try_finish_bye();
    }

    /// 起 claude。登录 shell 的 PATH 还没问完：记下来，问完再起（Q6「等它问完」），这里不等。
    fn spawn(&mut self, id: &str) -> Result<(), String> {
        if self.closing {
            return Err("Claude Code 插件在关".into());
        }
        let Some(login) = self.path.clone() else {
            if !self.path_waiting.iter().any(|w| w == id) {
                self.path_waiting.push(id.into());
            }
            self.touched.insert(id.into());
            return Ok(());
        };
        let path = login.or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        let bin = match &self.cfg.claude_bin {
            Some(b) => b.clone(),
            None => proc::find_in_path("claude", &path).ok_or_else(|| NOT_FOUND.to_string())?,
        };
        let c = self.convs.get_mut(id).unwrap();
        let cwd = c.m("cwd");
        if !std::path::Path::new(&cwd).is_dir() {
            return Err(format!("对话的文件夹 {cwd} 不在了"));
        }
        let mut args: Vec<String> = BASE_ARGS.iter().map(|s| s.to_string()).collect();
        let session = c.m("session");
        if c.meta.get("resumable") == Some(&Value::Bool(true)) {
            args.extend(["--resume".into(), session]);
        } else {
            args.extend(["--session-id".into(), session]);
        }
        let model = c.m("model");
        if !model.is_empty() {
            args.extend(["--model".into(), model]);
        }
        args.extend(self.cfg.extra_args.iter().cloned());
        // Q9：每次启动写一行：实际用的可执行文件和全部参数
        (self.cfg.log)(&format!("启动 claude：{} {}", bin.display(), serde_json::to_string(&args).unwrap_or_default()));
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(proc::dropped_env) {
                cmd.env_remove(k);
            }
        }
        cmd.env("PATH", &path);
        let mut child = cmd.spawn().map_err(|e| format!("起不了 claude（{}）：{e}", bin.display()))?;
        let pid = child.id() as i32;
        // 起到一半不成（查不到身份、线程起不来）：收掉、回收，再回失败（审查 p2 第 19 条、p3 第 14 条）。
        // 查到了身份：照 Q6 收整棵树，换过会话的后代一起（审查 r2 q2 第 8 条、q3 第 5 条）；查不到只能杀它自己
        let log = self.cfg.log.clone();
        let undo = |mut child: Child, ident: Option<&Ident>, why: String| {
            match ident {
                Some(i) => log(&format!("claude 起到一半不成，收掉一棵树：{}", proc::reap_tree(i).line())),
                None => log("claude 起到一半不成，查不到身份，只杀它自己，它的后代管不到"),
            }
            let _ = child.kill();
            let _ = child.wait();
            why
        };
        let ident = match reap::look(pid) {
            Look::Found(i) => i,
            other => return Err(undo(child, None, format!("claude 刚起就查不到身份（{other:?}）"))),
        };
        let pg = self.next_gen;
        self.next_gen += 1;
        let out = child.stdout.take().unwrap();
        let w = child.stdin.take().unwrap();
        let (tx, tx2, id1, id2) = (self.tx.clone(), self.tx.clone(), id.to_string(), id.to_string());
        let stdin = match Writer::start(w, self.cfg.log.clone(), self.tx.clone(), id.to_string(), pg) {
            Ok(w) => Some(w),
            Err(e) => return Err(undo(child, Some(&ident), format!("起不了写线程：{e}"))),
        };
        let log = self.cfg.log.clone();
        let budget: Arc<Budget> = Arc::default();
        let cancel: Arc<AtomicBool> = Arc::default();
        let cancel2 = cancel.clone();
        let out = Cancellable { out, cancel: cancel.clone() };
        let reader = std::thread::Builder::new().name("claude-read".into()).spawn(move || {
            let mut r = BufReader::with_capacity(64 * 1024, out);
            let mut buf = vec![];
            loop {
                buf.clear();
                match read_line(&mut r, &mut buf, LINE_MAX) {
                    Ok(None) => break,
                    Ok(Some(dropped)) if dropped > 0 => {
                        log(&format!("对话 {id1}：claude 的一行 {dropped} 字节，超过 {} MiB，丢掉", LINE_MAX >> 20));
                    }
                    Ok(Some(_)) => {
                        let l = String::from_utf8_lossy(&buf).trim_end().to_string();
                        if l.is_empty() {
                            continue;
                        }
                        // 管对话的线程手里排着的太多：等它处理掉一些再交
                        budget.take(l.len());
                        if tx.send(Msg::Line(id1.clone(), pg, l, budget.clone())).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            if cancel2.load(Ordering::SeqCst) {
                log(&format!("对话 {id1}：第 {pg} 个 claude 已经收完，读线程不等它的标准输出了"));
            }
            let _ = tx.send(Msg::Eof(id1, pg));
        });
        if let Err(e) = reader {
            // 写线程跟着 stdin 一起丢掉就结束
            drop(stdin);
            return Err(undo(child, Some(&ident), format!("起不了读线程：{e}")));
        }
        let waiter = std::thread::Builder::new().name("claude-wait".into()).spawn(move || {
            // 等它退出，不回收：回收留给管对话的线程，补杀记下的后代之后再做，进程号不会被别人占
            reap::wait_exit_no_reap(pid);
            let _ = tx2.send(Msg::Exited(id2, pg));
        });
        if let Err(e) = waiter {
            drop(stdin);
            // 读线程已经起来了：叫它别等（后代可能还拿着标准输出）。它发的 Eof 那时这一代已经不在了，丢掉
            cancel.store(true, Ordering::SeqCst);
            return Err(undo(child, Some(&ident), format!("起不了等退出的线程：{e}")));
        }
        (self.cfg.log)(&format!("claude 起来了：对话 {id}，进程号 {pid}，第 {pg} 个"));
        let c = self.convs.get_mut(id).unwrap();
        c.proc = Some(Proc {
            pg,
            child,
            stdin,
            ident,
            ready: false,
            reqs: HashMap::new(),
            stop: None,
            saved: vec![],
            read_cancel: cancel,
            termed: false,
            eof: false,
            exited: false,
        });
        c.last_item = Instant::now();
        self.touched.insert(id.into());
        self.request(id, "initialize", json!({}), Req::Init);
        self.timers.push((Instant::now() + self.cfg.timing.init_wait, Timer::Init(id.into(), pg)));
        Ok(())
    }

    fn write(&mut self, id: &str, v: &Value) {
        let Some(p) = self.convs.get_mut(id).and_then(|c| c.proc.as_mut()) else {
            return;
        };
        let Some(w) = p.stdin.as_ref() else { return };
        let mut line = serde_json::to_string(v).unwrap_or_default();
        if let Some(t) = &self.cfg.trace {
            t(&format!("> {id} {line}"));
        }
        line.push('\n');
        // 交给这个 claude 的写线程，不在这里写：它不读输入时不卡住别的对话（Q6）
        let r = w.push(line);
        if p.stop.is_some() {
            return;
        }
        match r {
            Push::Ok => {}
            Push::Full => {
                self.log(&format!(
                    "对话 {id}：写给 claude 的排满了（{WRITE_MSGS} 条或 {} MiB），它不读输入，停掉它",
                    WRITE_BYTES >> 20
                ));
                self.convs.get_mut(id).unwrap().note("exited", "claude 不读输入，结束了");
                self.begin_stop(id, Stop::Deaf);
            }
            // 写线程已经写失败退了（审查 p2 第 10 条、p3 第 15 条）：这一句没发到
            Push::Dead => {
                self.log(&format!("对话 {id}：写线程已经没了，写不进 claude 的输入，停掉它"));
                self.convs.get_mut(id).unwrap().note("exited", "写不进 Claude 的输入，结束了");
                self.begin_stop(id, Stop::Deaf);
            }
        }
    }

    fn request(&mut self, id: &str, subtype: &str, extra: Value, kind: Req) {
        let rid = format!("fy-{subtype}-{}", self.next_req);
        self.next_req += 1;
        let mut req = json!({"subtype": subtype});
        if let (Value::Object(r), Value::Object(e)) = (&mut req, extra) {
            r.extend(e);
        }
        if let Some(p) = self.convs.get_mut(id).and_then(|c| c.proc.as_mut()) {
            p.reqs.insert(rid.clone(), kind);
        }
        self.write(id, &json!({"type": "control_request", "request_id": rid, "request": req}));
    }

    fn write_user(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        let Some((_, text)) = c.current.clone() else { return };
        // 命令表可能是这个进程刚回的：写进管道之前按它再认一次（Q8，审查 p2 第 2 条：没有 claude.json 时 /settings 这类别名漏过去）
        if self.slash_canon(&text).is_some_and(|(n, _)| intercepted(&n)) {
            self.release(id);
            self.slash(id, &text);
            self.next(id, false);
            return;
        }
        let c = self.convs.get_mut(id).unwrap();
        let msg = json!({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": null, "session_id": c.m("session")});
        c.written = true;
        // 真发给 claude 那一刻才记（Q4）
        c.add("user", json!({"text": text}));
        c.set_meta("resumable", true.into());
        self.touched.insert(id.into());
        self.write(id, &msg);
    }

    /// 接不上（Q6）：摘要 broken、note broken、停掉这个进程。还没写进去的那一句放回排队的最前面。
    fn fail_start(&mut self, id: &str, why: &str) {
        self.log(&format!("对话 {id}：{why}"));
        let c = self.convs.get_mut(id).unwrap();
        c.broken = Some(why.into());
        c.note("broken", why);
        if c.busy
            && !c.written
            && let Some(t) = c.current.take()
        {
            c.queue.push_front(t);
        }
        self.release(id);
        self.begin_stop(id, Stop::Broken);
    }

    /// initialize 到点没回（Q6）：照停法停掉，note exited，摘要 off，排着的留着，不算 broken。
    fn init_late(&mut self, id: &str) {
        let secs = self.cfg.timing.init_wait.as_secs();
        self.log(&format!("对话 {id}：claude {secs} 秒没回 initialize，停掉它"));
        let c = self.convs.get_mut(id).unwrap();
        c.note("exited", &format!("claude {secs} 秒没起来（机器很忙时会这样），再发一句会重试"));
        if c.busy
            && !c.written
            && let Some(t) = c.current.take()
        {
            c.queue.push_front(t);
        }
        self.release(id);
        self.begin_stop(id, Stop::InitLate);
    }

    fn begin_stop(&mut self, id: &str, kind: Stop) {
        let c = self.convs.get_mut(id).unwrap();
        let Some(p) = c.proc.as_mut() else { return };
        c.closing = true;
        if p.stop.is_none() || kind == Stop::Bye {
            p.stop = Some(kind);
        }
        self.touched.insert(id.into());
        match kind {
            Stop::Bye | Stop::Interrupt => self.term(id),
            _ => {
                p.stdin = None;
                let pg = p.pg;
                self.timers.push((Instant::now() + self.cfg.timing.stdin_wait, Timer::Term(id.into(), pg)));
            }
        }
    }

    /// 先记下后代，只对 claude 的进程号发 SIGTERM，3 秒后还在就收掉一棵树。
    fn term(&mut self, id: &str) {
        let p = self.convs.get_mut(id).unwrap().proc.as_mut().unwrap();
        if p.termed || p.exited {
            return;
        }
        p.termed = true;
        p.stdin = None;
        let d = proc::descendants(&p.ident);
        p.saved = d.ids;
        let r = reap::sig_checked(&p.ident, libc::SIGTERM);
        let (pg, pid, n) = (p.pg, p.ident.pid, p.saved.len());
        let warn = d.incomplete.map_or(String::new(), |w| format!("（没找全：{w}）"));
        self.log(&format!("对话 {id}：对 claude（进程号 {pid}）发 SIGTERM：{r:?}，先记下后代 {n} 个{warn}"));
        self.timers.push((Instant::now() + self.cfg.timing.term_wait, Timer::Tree(id.into(), pg)));
    }

    fn on_eof(&mut self, id: &str, pg: u64) {
        if self.proc_gen(id) != Some(pg) {
            return;
        }
        let p = self.convs.get_mut(id).unwrap().proc.as_mut().unwrap();
        p.eof = true;
        if p.exited {
            return self.finish_exit(id);
        }
        // 读到头不等于进程退了：不是我们停的，照停法停掉，等它真的退出（Q5 表最后一行）
        if p.stop.is_none() {
            self.log(&format!("对话 {id}：claude 的标准输出读到头了，停掉它"));
            self.begin_stop(id, Stop::Eof);
        }
    }

    fn on_exited(&mut self, id: &str, pg: u64) {
        if self.proc_gen(id) != Some(pg) {
            return;
        }
        let c = self.convs.get_mut(id).unwrap();
        // 知道它退了：这个对话马上算「在关」，不再把话交给它；退完、收完再续上（审查 p2 第 11 条）
        c.closing = true;
        let p = c.proc.as_mut().unwrap();
        p.exited = true;
        if p.eof {
            self.finish_exit(id);
        } else {
            // 读线程可能还有几行没交过来（最后的 result）：等它读到头，最多半秒
            self.timers.push((Instant::now() + Duration::from_millis(500), Timer::ExitGrace(id.into(), pg)));
        }
    }

    /// 进程真退了：补杀记下的后代、回收、收尾、摘要 off（Q5 表最后一行、Q6）。
    fn finish_exit(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        let Some(mut p) = c.proc.take() else { return };
        p.read_cancel.store(true, Ordering::SeqCst);
        let (killed, failed) = proc::kill_leftovers(&p.saved);
        let st = p.child.wait().map_or_else(|e| format!("回收出错：{e}"), |s| s.to_string());
        let failed = if failed.is_empty() {
            String::new()
        } else {
            format!("，发信号失败：{}", failed.join("、"))
        };
        (self.cfg.log)(&format!(
            "对话 {id}：claude（进程号 {}）退了：{st}；停法 {:?}；补杀记下的后代 {killed} 个{failed}",
            p.ident.pid, p.stop
        ));
        drop(p.stdin.take());
        // 还没写进管道的那一句先放回排队，再收拾：不然下面的收尾放掉「在忙」时把它也丢了（审查 r2 q2 第 2 条）
        if c.busy && !c.written {
            if let Some(t) = c.current.take() {
                c.queue.push_front(t);
            }
            c.busy = false;
            // 不是我们停的、还没起来就退了：算接不上，不自己再起（不然一直起一直退），下次 send 再试
            if matches!(p.stop, None | Some(Stop::Eof)) && !p.ready {
                c.broken = Some("Claude Code 还没起来就退了".into());
            }
        }
        match p.stop {
            None | Some(Stop::Eof) => {
                c.note("exited", &format!("Claude Code 进程退出了（{st}）"));
                if c.busy {
                    self.abort_turn(id, "error");
                }
            }
            Some(Stop::Deaf) if c.busy => self.abort_turn(id, "error"),
            Some(Stop::Interrupt) if c.busy => self.abort_turn(id, "interrupted"),
            _ => {}
        }
        let c = self.convs.get_mut(id).unwrap();
        c.busy = false;
        c.closing = false;
        c.model_pending = None;
        c.bg = 0;
        c.cards.clear();
        self.release(id);
        if self.closing {
            self.try_finish_bye();
        } else if p.stop != Some(Stop::InitLate) {
            // initialize 没回的那种：排着的留着，等人再发一句（m_send 会先把排着的发出去）
            self.next(id, false);
        }
    }

    fn on_bye(&mut self, tx: Sender<()>) {
        self.closing = true;
        self.bye.push(tx);
        let ids: Vec<String> = self.convs.iter().filter(|(_, c)| c.proc.is_some()).map(|(k, _)| k.clone()).collect();
        self.log(&format!("收到 bye：停 {} 个 claude", ids.len()));
        // 在等 PATH、还没起的：不起了，这一句放回排队
        for id in std::mem::take(&mut self.path_waiting) {
            let c = self.convs.get_mut(&id).unwrap();
            if c.proc.is_none()
                && let Some(cur) = c.current.take()
            {
                c.queue.push_front(cur);
                self.release(&id);
            }
        }
        for id in &ids {
            self.begin_stop(id, Stop::Bye);
        }
        // 登录 shell 还在问：让它马上收掉，等那个线程回了才算退完（审查 p3 第 6 条）
        self.path_cancel.store(true, Ordering::SeqCst);
        self.try_finish_bye();
    }

    /// 在关，全部 claude 都退了，登录 shell 也收了：存盘、回 bye。
    fn try_finish_bye(&mut self) {
        if !self.closing || self.bye.is_empty() || self.path.is_none() || self.convs.values().any(|c| c.proc.is_some()) {
            return;
        }
        self.flush_all();
        self.write_index();
        for tx in self.bye.drain(..) {
            let _ = tx.send(());
        }
    }

    // ───────────── claude 的消息（Q5）

    fn on_line(&mut self, id: &str, pg: u64, line: &str) {
        if self.proc_gen(id) != Some(pg) {
            return;
        }
        if let Some(t) = &self.cfg.trace {
            t(&format!("< {id} {line}"));
        }
        let Ok(m) = serde_json::from_str::<Value>(line) else {
            self.unknown_once("读不成 JSON 的行");
            return;
        };
        self.touched.insert(id.into());
        let ty = s(&m, "type");
        // 会话号变了就换（/clear 以后）
        if !ty.starts_with("control")
            && let Some(sid) = m.get("session_id").and_then(Value::as_str)
        {
            let c = self.convs.get_mut(id).unwrap();
            if c.m("session") != sid {
                c.set_meta("session", sid.into());
            }
        }
        // claude 自己开的一轮（后台命令跑完时，任务 4 的真 claude 实测）：不在忙时来了 system/init、system/status、
        // 流里的消息、assistant，就占上「在忙」，到它的 result 照常收尾再放开。这期间来的 send 排队，不写进它那一轮
        let starts = matches!(ty.as_str(), "stream_event" | "assistant")
            || (ty == "system" && matches!(m.get("subtype").and_then(Value::as_str), Some("init" | "status")));
        let c = self.convs.get_mut(id).unwrap();
        if starts && !c.busy && !c.closing && c.proc.as_ref().is_some_and(|p| p.ready && p.stop.is_none()) {
            (self.cfg.log)(&format!("对话 {id}：claude 自己开了一轮（{ty} {}）", s(&m, "subtype")));
            c.busy = true;
            c.written = true;
            c.interrupted = false;
            c.turn_seq += 1;
            c.turn_t0 = Instant::now();
        }
        match ty.as_str() {
            "control_response" => self.on_ctrl_resp(id, &m),
            "control_request" => self.on_ctrl_req(id, &m),
            "control_cancel_request" => {
                let rid = s(&m, "request_id");
                let c = self.convs.get_mut(id).unwrap();
                if let Some((n, _)) = c.cards.remove(&rid) {
                    c.get(n).insert("state".into(), "withdrawn".into());
                }
            }
            "user" => self.on_user(id, &m),
            "assistant" => self.on_assistant(id, &m),
            "stream_event" => self.on_stream(id, &m),
            "result" => self.on_result(id, &m),
            "conversation_reset" => self.convs.get_mut(id).unwrap().note("cleared", "清空了上下文（/clear）"),
            "system" => self.on_system(id, &m),
            "rate_limit_event" | "command_lifecycle" => {}
            other => self.unknown_once(&format!("消息 {other}")),
        }
    }

    fn unknown_once(&mut self, what: &str) {
        if self.unknown.insert(what.to_string()) {
            self.log(&format!("不认识的 claude 消息，不用：{what}"));
        }
    }

    fn on_system(&mut self, id: &str, m: &Value) {
        let c = self.convs.get_mut(id).unwrap();
        match s(m, "subtype").as_str() {
            "init" => {
                if let Some(model) = m.get("model").and_then(Value::as_str) {
                    c.set_meta("seen_model", model.into());
                }
            }
            "compact_boundary" => {
                let md = &m["compact_metadata"];
                c.note("compacted", &format!("压缩了上下文：{} → {} token", md["pre_tokens"], md["post_tokens"]));
            }
            "background_tasks_changed" => {
                // 没有 tasks、或者读不懂：保持原来的数（Q4）
                if let Some(t) = m.get("tasks").and_then(Value::as_array) {
                    c.bg = t.len() as u64;
                }
            }
            "session_title_changed" => {
                if c.meta.get("title_set") != Some(&Value::Bool(true))
                    && let Some(t) = m.get("title").and_then(Value::as_str)
                {
                    c.set_meta("title", cut_chars(t, 100).into());
                }
            }
            "status" | "hook_started" | "hook_response" | "hook_progress" | "thinking_tokens" => {}
            other => {
                let w = format!("system/{other}");
                self.unknown_once(&w);
            }
        }
    }

    fn on_ctrl_resp(&mut self, id: &str, m: &Value) {
        let r = &m["response"];
        let rid = s(r, "request_id");
        let Some(p) = self.convs.get_mut(id).unwrap().proc.as_mut() else { return };
        // 我们回 can_use_tool 的回显（--replay-user-messages）不在 reqs 里，不用
        let Some(kind) = p.reqs.remove(&rid) else { return };
        let ok = s(r, "subtype") == "success";
        let body = r.get("response").cloned().unwrap_or(Value::Null);
        match kind {
            Req::Init => self.on_init(id, ok, &body),
            Req::Check => {
                if ok {
                    let mut list = self.cj.get("ok").and_then(Value::as_array).cloned().unwrap_or_default();
                    list.push(self.version.clone().into());
                    self.cj.insert("ok".into(), list.into());
                    self.save_cj();
                    self.log(&format!("claude {} 自检过了", self.version));
                    self.ready(id);
                } else {
                    self.check_failed(id);
                }
            }
            Req::Interrupt => {}
            Req::SetModel(want) => {
                let c = self.convs.get_mut(id).unwrap();
                if ok {
                    c.set_meta("model", want.clone().into());
                    let model = body.get("model").and_then(Value::as_str).map_or(want, str::to_string);
                    c.set_meta("seen_model", model.clone().into());
                    c.note("model", &format!("换成了 {model}"));
                } else {
                    c.note("model", &format!("换模型没成：{}", s(r, "error")));
                }
            }
        }
    }

    fn on_init(&mut self, id: &str, ok: bool, body: &Value) {
        if !ok {
            return self.fail_start(id, "claude 回 initialize 出错，接不上");
        }
        let ver = s(body, "claude_code_version");
        if !ver.is_empty() {
            self.version = ver.clone();
            self.cj.insert("version".into(), ver.clone().into());
        }
        if let Some(ms) = body.get("models").and_then(Value::as_array) {
            self.models = ms.clone();
            self.cj.insert("models".into(), ms.clone().into());
        }
        if let Some(cs) = body.get("commands") {
            self.commands = parse_commands(cs);
            let short: Vec<Value> = self.commands.iter().map(|(n, a)| json!({"name": n, "aliases": a})).collect();
            self.cj.insert("commands".into(), short.into());
        }
        self.save_cj();
        let c = &self.convs[id];
        // 「在关」：迟到的 initialize 回复只做保存
        if self.closing || c.closing {
            return;
        }
        let checked = self
            .cj
            .get("ok")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(&ver)));
        if checked {
            return self.ready(id);
        }
        let bad = self.cj.get("bad").is_some_and(|b| s(b, "version") == ver && s(b, "plugin") == PLUGIN_VER);
        let fields_ok = !ver.is_empty()
            && body.get("commands").is_some_and(Value::is_array)
            && body
                .get("models")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(|m| m.get("value").is_some_and(Value::is_string)));
        if bad || !fields_ok {
            return self.check_failed(id);
        }
        // 新版本自检第 2 项：闲着时发一次 interrupt，回成功（这时还没写你的话，算闲着）
        self.log(&format!("claude 新版本 {ver}，自检"));
        self.request(id, "interrupt", json!({}), Req::Check);
    }

    fn check_failed(&mut self, id: &str) {
        self.cj.insert("bad".into(), json!({"version": self.version, "plugin": PLUGIN_VER}));
        self.save_cj();
        let why = format!("claude 升级到 {} 后接不上，先用终端里的 claude", self.version);
        self.fail_start(id, &why);
    }

    fn ready(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        let Some(p) = c.proc.as_mut() else { return };
        p.ready = true;
        c.broken = None;
        self.touched.insert(id.into());
        if c.closing {
            return;
        }
        // 启动中换过模型：先换，再发话。同一根管道，claude 按先后处理
        if let Some(m) = c.model_pending.take() {
            // 换的时候可能还没有模型列表：现在有了，再查一次
            if !self.models.is_empty() && !self.models.iter().any(|x| s(x, "value") == m) {
                c.note("model", &format!("换模型没成：模型列表里没有 {m}"));
            } else {
                self.request(id, "set_model", json!({"model": m.clone()}), Req::SetModel(m));
            }
        }
        let c = self.convs.get_mut(id).unwrap();
        if c.busy && !c.written && c.current.is_some() {
            self.write_user(id);
        }
    }

    fn on_ctrl_req(&mut self, id: &str, m: &Value) {
        let rid = s(m, "request_id");
        let r = &m["request"];
        if rid.is_empty() || rid.len() > ID_MAX {
            self.log(&format!(
                "对话 {id}：control_request 的 request_id 是空的或者超过 {ID_MAX} 字节（{} 字节），不理",
                rid.len()
            ));
            return;
        }
        if s(r, "subtype") != "can_use_tool" {
            let sub = s(r, "subtype");
            self.unknown_once(&format!("control_request {sub}"));
            self.write(
                id,
                &json!({"type": "control_response", "response": {"subtype": "error", "request_id": rid, "error": format!("finyard 不支持 {sub}")}}),
            );
            return;
        }
        let tool = s(r, "tool_name");
        let input = r.get("input").cloned().unwrap_or(json!({}));
        let c = self.convs.get_mut(id).unwrap();
        let tool = if tool == "AskUserQuestion" { tool } else { cut_chars(&tool, 200) };
        let n = if tool == "AskUserQuestion" {
            c.add("choice", json!({"req": rid, "questions": shown_questions(&input), "state": "waiting"}))
        } else {
            let (shown, cut) = shown_json(&input, PERMIT_IN);
            let mut f = json!({"req": rid, "tool": tool, "summary": tool_summary(&tool, &input), "input": shown, "state": "waiting"});
            if cut {
                f["cut"] = true.into();
            }
            c.add("permit", f)
        };
        c.cards.insert(rid, (n, input));
    }

    fn on_user(&mut self, id: &str, m: &Value) {
        let c = self.convs.get_mut(id).unwrap();
        let content = &m["message"]["content"];
        if m.get("isReplay").and_then(Value::as_bool) == Some(true) {
            return; // 这一轮开始：user 条目发的时候就记了；摘要 running 按「在忙且已写进管道」算
        }
        if !m["parent_tool_use_id"].is_null() {
            return;
        }
        let Some(parts) = content.as_array() else { return };
        for p in parts.iter().filter(|p| s(p, "type") == "tool_result") {
            let Some(t) = c.tools.get(&s(p, "tool_use_id")) else { continue };
            let (n, ms) = (t.n, t.t0.elapsed().as_millis() as u64);
            let out = match &p["content"] {
                Value::String(s) => s.clone(),
                Value::Array(a) => a
                    .iter()
                    .map(|x| if s(x, "type") == "image" { "[图片]".to_string() } else { s(x, "text") })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            let (out, cut) = cut_bytes(&out, TOOL_OUT);
            let err = p["is_error"].as_bool() == Some(true);
            let it = c.get(n);
            it.insert("state".into(), (if err { "error" } else { "done" }).into());
            it.insert("output".into(), out.into());
            it.insert("ms".into(), ms.into());
            if cut {
                it.insert("cut".into(), true.into());
            }
        }
    }

    fn on_assistant(&mut self, id: &str, m: &Value) {
        let msg = &m["message"];
        if s(msg, "model") == "<synthetic>" {
            return; // 本地命令的回显，结果从 result.result 取
        }
        let parent = m["parent_tool_use_id"].as_str().map(str::to_string);
        let mid = s(msg, "id");
        let Some(content) = msg["content"].as_array() else { return };
        for b in content {
            match s(b, "type").as_str() {
                "text" if parent.is_none() => self.full_text(id, &mid, &s(b, "text")),
                "tool_use" => {
                    let c = self.convs.get_mut(id).unwrap();
                    if let Some(par) = &parent {
                        // 子 agent 里的工具不单列，只在父工具的摘要后面加一句
                        if let Some(t) = c.tools.get_mut(par) {
                            t.subs += 1;
                            let (n, line) = (t.n, cut_chars(&format!("{}（子 agent 用了 {} 个工具）", t.base, t.subs), 200));
                            c.get(n).insert("summary".into(), line.into());
                        }
                        continue;
                    }
                    let tid = s(b, "id");
                    if tid.len() > ID_MAX {
                        (self.cfg.log)(&format!("对话 {id}：tool_use 的 id 超过 {ID_MAX} 字节（{} 字节），不记", tid.len()));
                        continue;
                    }
                    let (name, input) = (cut_chars(&s(b, "name"), 200), b.get("input").cloned().unwrap_or(json!({})));
                    let base = tool_summary(&name, &input);
                    let (shown, cut) = shown_json(&input, TOOL_IN);
                    let mut f = json!({"id": s(b, "id"), "name": name, "summary": base, "input": shown, "state": "running", "output": "", "ms": 0});
                    if cut {
                        f["cut"] = true.into();
                    }
                    let n = c.add("tool", f);
                    c.tools.insert(
                        s(b, "id"),
                        Tool {
                            n,
                            base,
                            subs: 0,
                            t0: Instant::now(),
                        },
                    );
                }
                _ => {}
            }
        }
    }

    fn on_stream(&mut self, id: &str, m: &Value) {
        if !m["parent_tool_use_id"].is_null() {
            return;
        }
        let e = &m["event"];
        let mid = s(m, "api_message_id");
        let index = e["index"].as_u64().unwrap_or(0);
        let c = self.convs.get_mut(id).unwrap();
        match s(e, "type").as_str() {
            "content_block_start" if s(&e["content_block"], "type") == "text" => c.blocks.push(Block {
                msg: mid,
                index,
                ns: vec![],
                full: false,
            }),
            "content_block_delta" if s(&e["delta"], "type") == "text_delta" => {
                let text = s(&e["delta"], "text");
                let bi = match c.blocks.iter().position(|b| b.msg == mid && b.index == index && !b.full) {
                    Some(i) => i,
                    None => {
                        c.blocks.push(Block {
                            msg: mid,
                            index,
                            ns: vec![],
                            full: false,
                        });
                        c.blocks.len() - 1
                    }
                };
                append_text(c, bi, &text);
                if self.delta_due.is_none() {
                    // 离上一次发过了 33 毫秒就马上发，没到就等到点：最多每 33 毫秒一条，字最多攒 33 毫秒（Q3）
                    self.delta_due = Some(Instant::now().max(self.delta_last + self.cfg.timing.delta_every));
                }
            }
            _ => {}
        }
    }

    /// 全文校正（Q5）：对上同一个 message.id 里最早开始、还没收到全文的文字块，按 16 KiB 重新切、依次替换。
    fn full_text(&mut self, id: &str, mid: &str, text: &str) {
        let c = self.convs.get_mut(id).unwrap();
        let bi = c.blocks.iter().position(|b| b.msg == mid && !b.full);
        let bi = match bi {
            Some(i) => i,
            // 只看流事件建的块（index 不是 MAX）：纯全文的消息每个文字块各建一个（审查 p2 第 20 条）
            None if c.blocks.iter().any(|b| b.msg == mid && b.index != u64::MAX) => {
                // 全文比文字块多：不校正，留着增量拼出来的字
                (self.cfg.log)(&format!("对话 {id}：消息 {mid} 的全文比文字块多，不校正"));
                return;
            }
            None => {
                // 没收到过增量（没开 partial 的情况）：直接按全文记
                if text.is_empty() {
                    return;
                }
                c.blocks.push(Block {
                    msg: mid.into(),
                    index: u64::MAX,
                    ns: vec![],
                    full: false,
                });
                c.blocks.len() - 1
            }
        };
        let pieces = split_segs(text);
        let mut ns = c.blocks[bi].ns.clone();
        if ns.is_empty() && text.is_empty() {
            c.blocks[bi].full = true;
            return;
        }
        for i in 0..pieces.len().max(ns.len()) {
            let piece = pieces.get(i).cloned().unwrap_or_default();
            match ns.get(i) {
                Some(&n) => {
                    c.pending.remove(&n);
                    let it = c.get(n);
                    it.insert("text".into(), piece.into());
                    it.insert("open".into(), false.into());
                }
                None => ns.push(c.add("text", json!({"text": piece, "open": false}))),
            }
        }
        c.blocks[bi].ns = ns;
        c.blocks[bi].full = true;
    }

    /// 收尾第 2 步：open 的 text 收住；没收到结果的 tool 改 interrupted；还在等的卡片撤掉。
    fn tidy(&mut self, id: &str) {
        let c = self.convs.get_mut(id).unwrap();
        if c.blocks.iter().any(|b| !b.full) {
            (self.cfg.log)(&format!("对话 {id}：这一轮有文字块没等到全文，留着增量拼出来的字"));
        }
        let ns: Vec<u64> = c.blocks.iter().flat_map(|b| b.ns.clone()).collect();
        for n in ns {
            if c.item(n).get("open") == Some(&Value::Bool(true)) {
                c.get(n).insert("open".into(), false.into());
            }
        }
        let tools: Vec<u64> = c.tools.values().map(|t| t.n).collect();
        for n in tools {
            if c.item(n).get("state") == Some(&"running".into()) {
                c.get(n).insert("state".into(), "interrupted".into());
            }
        }
        for (_, (n, _)) in std::mem::take(&mut c.cards) {
            if c.item(n).get("state") == Some(&"waiting".into()) {
                c.get(n).insert("state".into(), "withdrawn".into());
            }
        }
        c.blocks.clear();
        c.tools.clear();
    }

    /// 没有 result 的收尾（进程退了）：第 2 到 4 步，不结账。
    fn abort_turn(&mut self, id: &str, result: &str) {
        self.tidy(id);
        let c = self.convs.get_mut(id).unwrap();
        // 任务 4 实测：续上后的累计花费不含没出 result 的那一段
        c.note("error", "这一轮花了多少没拿到");
        let ms = c.turn_t0.elapsed().as_millis() as u64;
        c.add(
            "turn_end",
            json!({"result": result, "turn_usd": 0.0, "total_usd": c.total_usd, "ms": ms, "local": false}),
        );
        c.turns += 1;
        self.release(id);
    }

    /// 一轮收尾（Q5）。
    fn on_result(&mut self, id: &str, r: &Value) {
        // 1. 结账：新的基数和 turn_end 写在同一行
        let c = self.convs.get_mut(id).unwrap();
        let session = c.m("session");
        let base = c.meta.get("bases").and_then(|b| b.get(&session)).and_then(Value::as_f64).unwrap_or(0.0);
        // 累计花费没有、不是数、是负的：这一轮花了多少不知道，基数不动（审查 p2 第 15 条）。
        // 比基数小的照原来的算：当成累计从头数了
        let usd = match r["total_cost_usd"].as_f64().filter(|t| t.is_finite() && *t >= 0.0) {
            Some(total) => {
                merge_meta(&mut c.meta, json!({"bases": {session.clone(): total}}).as_object().unwrap().clone());
                merge_meta(&mut c.meta_new, json!({"bases": {session: total}}).as_object().unwrap().clone());
                if total >= base { total - base } else { total }
            }
            None => {
                (self.cfg.log)(&format!("对话 {id}：result 的 total_cost_usd 不对（{}），这一轮的钱不算", r["total_cost_usd"]));
                c.note("error", "这一轮花了多少没拿到");
                0.0
            }
        };
        c.total_usd += usd;
        self.add_today(usd);
        // 2. 收尾
        self.tidy(id);
        // 3. 记条目
        let c = self.convs.get_mut(id).unwrap();
        let local = r["num_turns"].as_u64() == Some(0);
        let text = s(r, "result");
        if local && !text.is_empty() {
            c.note("command", &text);
        }
        let sub = s(r, "subtype");
        let result = if sub == "success" {
            "ok"
        } else if sub == "error_max_budget_usd" {
            "budget"
        } else if c.interrupted || s(r, "terminal_reason").starts_with("aborted_") {
            "interrupted"
        } else {
            "error"
        };
        if result == "error" {
            let errs: Vec<String> = r["errors"]
                .as_array()
                .map(|a| a.iter().map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string)).collect())
                .unwrap_or_default();
            let why = if !errs.is_empty() {
                errs.join("\n")
            } else if !text.is_empty() {
                text.clone()
            } else {
                format!("claude 报错：{sub}")
            };
            c.note("error", &why);
        }
        let ms = r["duration_ms"].as_u64().unwrap_or_else(|| c.turn_t0.elapsed().as_millis() as u64);
        let n = c.add(
            "turn_end",
            json!({"result": result, "turn_usd": usd, "total_usd": c.total_usd, "ms": ms, "local": local}),
        );
        let snap = std::mem::take(&mut c.meta_new);
        c.bills.insert(n, snap);
        if !local {
            c.turns += 1;
        }
        // 4、5. 放开「在忙」，有排着的就发
        self.release(id);
        self.next(id, false);
    }
}

/// 写底账：没存上的按 n 从小到大写，失败就停，留到下一次（最晚每秒一次的 tick）从这里接着写。
/// 失败时 `Store` 会在下一次追加前重新修尾巴，写出的半行不会和新的一行拼在一起。
/// 结账那一行（`turn_end` 带它自己那一刻的 `meta`，Q5 第 1 步）一起写；`meta` 有变、又没有在等的结账行，单写一行。
fn save(store: &mut Store, id: &str, c: &mut Conv) {
    while let Some(&n) = c.unsaved.first() {
        let mut line = json!({"item": Value::Object(c.item(n).clone())});
        if let Some(m) = c.bills.get(&n) {
            line["meta"] = Value::Object(m.clone());
        }
        match store.append(id, &line) {
            Ok(len) => {
                c.upto = len;
                c.unsaved.remove(&n);
                c.bills.remove(&n);
            }
            Err(e) => {
                c.save_err = Some(e.to_string());
                return;
            }
        }
    }
    // 结账行都写成了才单写：后改的 meta 不能排到前面的结账行前头
    if !c.meta_new.is_empty() && c.bills.is_empty() {
        match store.append(id, &json!({"meta": Value::Object(c.meta_new.clone())})) {
            Ok(len) => {
                c.upto = len;
                c.meta_new.clear();
            }
            Err(e) => {
                c.save_err = Some(e.to_string());
                return;
            }
        }
    }
    c.save_err = None;
}

/// 往文字块 `bi` 接一段字：接到它正在出字的 text 条目上，没有就新建；到 16 KiB 收住另起一段。
fn append_text(c: &mut Conv, bi: usize, text: &str) {
    let mut rest = text;
    while !rest.is_empty() {
        let open = c.blocks[bi].ns.last().copied().filter(|&n| c.item(n).get("open") == Some(&Value::Bool(true)));
        let n = match open {
            Some(n) => n,
            None => {
                let n = c.add("text", json!({"text": "", "open": true}));
                c.blocks[bi].ns.push(n);
                n
            }
        };
        let have = c.item(n)["text"].as_str().unwrap_or("").len();
        let (head, cut) = cut_bytes(rest, SEG - have);
        let items = c.items.as_mut().unwrap();
        let it = &mut items[n as usize - 1];
        let mut t = it["text"].as_str().unwrap_or("").to_string();
        t.push_str(head);
        it.insert("text".into(), t.into());
        c.pending.entry(n).or_default().push_str(head);
        c.last_item = Instant::now();
        if !cut {
            break;
        }
        c.get(n).insert("open".into(), false.into());
        rest = &rest[head.len()..];
    }
}

/// Q8 表里不发给 claude 的命令。
fn intercepted(name: &str) -> bool {
    name == "model" || name == "help" || BLOCKED.contains(&name)
}

fn too_long(text: &str) -> Result<(), Err> {
    let probe = json!({"n": u64::MAX, "rev": u64::MAX, "kind": "user", "at_ms": u64::MAX, "text": text});
    if json_len(&probe) > ITEM_MAX {
        return Err(err("too_long", "这句话太长了，超过 128 KiB"));
    }
    Ok(())
}

fn parse_commands(v: &Value) -> Vec<(String, Vec<String>)> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|c| {
                    let al = c
                        .get("aliases")
                        .and_then(Value::as_array)
                        .map(|x| x.iter().filter_map(|y| y.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    (s(c, "name"), al)
                })
                .filter(|(n, _)| !n.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn key(s: &Value) -> (u64, &str) {
    (s["updated_ms"].as_u64().unwrap_or(0), s["conv"].as_str().unwrap_or(""))
}

/// 装得进一批：最多 50 个、160 KiB。
fn fits(v: &[Value]) -> bool {
    v.len() <= BATCH_N && v.iter().map(json_len).sum::<usize>() <= BATCH_BYTES
}

/// 切成一批批：每批最多 50 个、160 KiB，至少一个。
fn batches(v: Vec<Value>) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = vec![];
    let mut bytes = 0;
    for it in v {
        let l = json_len(&it);
        match out.last_mut() {
            Some(b) if b.len() < BATCH_N && bytes + l <= BATCH_BYTES => {
                bytes += l;
                b.push(it);
            }
            _ => {
                bytes = l;
                out.push(vec![it]);
            }
        }
    }
    out
}

// ───────────── 和 claude 之间的管道（Q6）

/// 写给一个 claude 的：排队最多这么多条、这么多字节，满了算它不读输入。
const WRITE_MSGS: usize = 64;
const WRITE_BYTES: usize = 4 << 20;
/// 答卡片的一行最多这么大：写线程排着的上限的一半，留出地方给排在它前面的
const RESP_MAX: usize = WRITE_BYTES / 2;
/// 读 claude 的一行最长这么多，超了丢掉。
const LINE_MAX: usize = 32 << 20;

/// 每个 claude 一个写线程，前面一个有上限的队列。丢掉它就是关标准输入：写线程写完排着的再关。
struct Writer {
    tx: mpsc::SyncSender<String>,
    bytes: Arc<AtomicUsize>,
}

enum Push {
    Ok,
    /// 排满了（条数或字节）：它不读输入
    Full,
    /// 写线程写失败退了
    Dead,
}

impl Writer {
    /// 写失败时告诉管对话的线程（带这是第几个 claude），由它停掉这个进程（审查 p2 第 10 条、p3 第 15 条）。
    fn start(mut w: ChildStdin, log: Log, to: Sender<Msg>, id: String, pg: u64) -> std::io::Result<Writer> {
        let (tx, rx) = mpsc::sync_channel::<String>(WRITE_MSGS);
        let bytes = Arc::new(AtomicUsize::new(0));
        let b2 = bytes.clone();
        std::thread::Builder::new().name("claude-write".into()).spawn(move || {
            for line in rx {
                let r = w.write_all(line.as_bytes());
                b2.fetch_sub(line.len(), Ordering::SeqCst);
                if let Err(e) = r {
                    log(&format!("对话 {id}：写给 claude 失败：{e}"));
                    let _ = to.send(Msg::WriteFailed(id, pg));
                    return;
                }
            }
        })?;
        Ok(Writer { tx, bytes })
    }

    /// 放进队列。满了、写线程没了都不放，字节数退回去。
    fn push(&self, line: String) -> Push {
        let n = line.len();
        if self.bytes.fetch_add(n, Ordering::SeqCst) + n > WRITE_BYTES {
            self.bytes.fetch_sub(n, Ordering::SeqCst);
            return Push::Full;
        }
        match self.tx.try_send(line) {
            Ok(()) => Push::Ok,
            Err(e) => {
                self.bytes.fetch_sub(n, Ordering::SeqCst);
                match e {
                    mpsc::TrySendError::Full(_) => Push::Full,
                    mpsc::TrySendError::Disconnected(_) => Push::Dead,
                }
            }
        }
    }
}

/// claude 的标准输出：每 100 毫秒看一次要不要停，停了当读到头。有字时 `poll` 马上醒，不添延迟。
struct Cancellable {
    out: std::process::ChildStdout,
    cancel: Arc<AtomicBool>,
}

impl std::io::Read for Cancellable {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Ok(0);
            }
            let mut pfd = libc::pollfd {
                fd: self.out.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: 一个有效的 pollfd。
            if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
                return self.out.read(buf);
            }
        }
    }
}

/// 读一行（不带换行放进 `buf`）。`Ok(None)` 读到头；`Ok(Some(0))` 读到一行；
/// `Ok(Some(字节数))` 这一行超了 `max`，读到换行为止丢掉了，不先读进内存。
fn read_line(r: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> std::io::Result<Option<usize>> {
    let mut dropped = 0usize;
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            // 读到头：最后半行照常交出去（超长的照样丢）
            return Ok(if dropped > 0 {
                Some(dropped)
            } else if buf.is_empty() {
                None
            } else {
                Some(0)
            });
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if dropped == 0 && buf.len() + take <= max {
            buf.extend_from_slice(&chunk[..take]);
        } else {
            dropped += buf.len() + take;
            buf.clear();
        }
        r.consume(take);
        if done {
            return Ok(Some(dropped));
        }
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    /// 审查 p2 第 4 条、p3 第 5 条：读线程交出来、管对话的线程还没处理的行有上限。到了读线程就等，处理掉一行才接着交。
    #[test]
    fn budget_blocks_reader() {
        let b: Arc<Budget> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let b2 = b.clone();
        std::thread::spawn(move || {
            for i in 0..IN_LINES + 10 {
                b2.take(10);
                let _ = tx.send(i);
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(rx.try_iter().count(), IN_LINES, "排到 {IN_LINES} 行就停");
        b.give(10);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(IN_LINES));
        // 字节上限：一行 8 MiB 放得下（至少一行），再来一行就等
        let c: Arc<Budget> = Arc::default();
        c.take(IN_BYTES);
        let (tx, rx) = mpsc::channel();
        let c2 = c.clone();
        std::thread::spawn(move || {
            c2.take(1);
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "字节满了要等");
        c.give(IN_BYTES);
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    /// 审查 p2 第 16 条：过了午夜（这里把记着的日期改成别的一天来演），每秒一次的 tick 把今天的花费清零。
    #[test]
    fn day_rolls_over_in_tick() {
        let d = std::env::temp_dir().join(format!("fyc-day-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cfg = Config {
            data_dir: d.clone(),
            claude_bin: None,
            extra_args: vec![],
            login_shell: None,
            timing: Timing::default(),
            log: Arc::new(|_| {}),
            trace: None,
        };
        let (tx, _rx) = mpsc::channel();
        let mut e = Eng::new(cfg, Arc::new(|_, _, _| {}), tx).unwrap();
        e.today_usd = 1.5;
        e.tick();
        assert_eq!(e.today_usd, 1.5, "同一天不清");
        e.day = (1999, 1);
        e.tick();
        assert_eq!(e.today_usd, 0.0);
        assert_eq!(e.info()["today_usd"], 0.0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 审查 r2 q2 第 6 条：只有 meta 没存成（改名后写盘失败）时，过了放掉的时限也不从内存放掉。
    #[test]
    fn unsaved_meta_not_unloaded() {
        let d = std::env::temp_dir().join(format!("fyc-unload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cfg = Config {
            data_dir: d.clone(),
            claude_bin: None,
            extra_args: vec![],
            login_shell: None,
            timing: Timing {
                unload: Duration::ZERO,
                ..Timing::default()
            },
            log: Arc::new(|_| {}),
            trace: None,
        };
        let (tx, _rx) = mpsc::channel();
        let mut e = Eng::new(cfg, Arc::new(|_, _, _| {}), tx).unwrap();
        let mut c = Conv::new("a".into());
        c.items = Some(vec![]);
        c.set_meta("title", "新名字".into());
        c.save_err = Some("磁盘满了".into());
        e.convs.insert("a".into(), c);
        e.tick();
        assert!(e.convs["a"].items.is_some(), "有没存的 meta，不放");
        let c = e.convs.get_mut("a").unwrap();
        c.meta_new.clear();
        c.save_err = None;
        e.tick();
        assert!(e.convs["a"].items.is_none(), "都存了，照常放");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_line_drops_long_lines() {
        let data = format!("ab\n{}\ncd\nef", "x".repeat(100));
        let mut r = std::io::BufReader::with_capacity(8, data.as_bytes());
        let mut buf = vec![];
        let mut got = vec![];
        loop {
            buf.clear();
            match read_line(&mut r, &mut buf, 10).unwrap() {
                None => break,
                Some(0) => got.push(String::from_utf8_lossy(&buf).trim_end().to_string()),
                Some(n) => got.push(format!("dropped {n}")),
            }
        }
        assert_eq!(got, ["ab", "dropped 101", "cd", "ef"]);
    }
}
