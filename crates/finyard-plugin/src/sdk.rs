//! 小库的运行部分：接管标准输入输出、握手、主循环、发消息前先查上限、`call`。

use crate::chan;
use crate::proto::{CallError, HOST_CONTEXT_CB, Level, Limits, ListOp, Outcome, PluginMsg, json_len, p2p, rows, short_ok};
use crate::proto::{HostMsg, PROTOCOL};
use serde::Serialize;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::ops::Deref;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// 插件在 `hello` 里报的小库名字和版本。
pub const SDK: &str = concat!("finyard-plugin ", env!("CARGO_PKG_VERSION"));
/// `call` 默认等多久（C9）。
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// 这个视图没开着，或已经关了。
    ViewClosed(u64),
    /// 整行超过 `line_bytes`。
    LineTooLong { bytes: u64, max: u64 },
    /// 一个属性的值超过 `value_bytes`。
    ValueTooLarge { bytes: u64, max: u64 },
    /// 行数超过 `list_rows`。
    TooManyRows { rows: u64, max: u64 },
    /// 值编不成 JSON，或换整张给的不是数组。
    Encode(String),
    /// `call` 的超时不在 1 到 60 秒之间。
    BadTimeout,
    /// `call` 到点没等到回包。
    Timeout,
    /// 主程序回了 `err`。
    Remote(CallError),
    /// 和主程序之间的管道断了。
    Closed,
    /// 短字符串（方法名、事件名、原因、错误码）不合规则（P2）。
    BadName(String),
    /// 插件给插件的内容超了 192 KiB（P5）。
    TooLarge { bytes: u64, max: u64 },
    /// 发出队列满了（`try_send`），这一条没发。
    Full,
    /// 要连接的调用（`call_to_conn`）回了 `ok`，却没带连接。
    NoConn,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::ViewClosed(v) => write!(f, "视图 {v} 没开着"),
            Error::LineTooLong { bytes, max } => write!(f, "一行 {bytes} 字节，上限 {max}"),
            Error::ValueTooLarge { bytes, max } => write!(f, "属性值 {bytes} 字节，上限 {max}"),
            Error::TooManyRows { rows, max } => write!(f, "列表 {rows} 行，上限 {max}"),
            Error::Encode(e) => write!(f, "编不成消息：{e}"),
            Error::BadTimeout => write!(f, "call 的超时只能是 1 到 60 秒"),
            Error::Timeout => write!(f, "call 超时"),
            Error::Remote(e) => write!(f, "主程序回错误 {}：{}", e.code, e.text.as_deref().unwrap_or("")),
            Error::Closed => write!(f, "和主程序的管道断了"),
            Error::BadName(n) => write!(f, "名字不合规则：{n}"),
            Error::TooLarge { bytes, max } => write!(f, "内容 {bytes} 字节，上限 {max}"),
            Error::Full => write!(f, "发出队列满了"),
            Error::NoConn => write!(f, "回包没带连接"),
        }
    }
}

impl std::error::Error for Error {}

/// 确认框的回答（C8）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// 点了第几个按钮。
    Button(u32),
    /// 这个视图已经有一个确认框开着。
    Busy,
    /// 框还没答视图就关了；或者发的时候视图已经不在了。
    ViewClosed,
    /// 主程序不肯弹：按钮是空的，或者多于 4 个。
    Invalid,
    /// `answer` 是 `null`，原因不认识。
    Other(Option<String>),
}

/// 提供方现在怎么样（P4 的 `peer`）。`state`：`up`、`stuck`、`down`、`off`、`gone`。
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub caps: Vec<String>,
    pub state: String,
}

/// 提供方收到的一次调用（P8）。`id` 是核心编的号，回话、发事件都用它。
#[derive(Debug, Clone, PartialEq)]
pub struct Req {
    pub id: u64,
    pub from: String,
    /// 使用方的代次：会话要绑在（`from`，`from_gen`）上
    pub from_gen: u64,
    pub cap: String,
    pub method: String,
    pub args: Value,
    /// 是订阅：回 `ok` 就是接了，之后用 `emit(id, …)` 发事件
    pub sub: bool,
    /// 要一条连接：处理函数里用 [`Ctx::take_fd`] 拿走它，回 `ok` 以后另一头交给使用方
    pub conn: bool,
}

/// 提供方的处理函数怎么回。
pub enum Serve {
    /// 当场回
    Now(Result<Value, CallError>),
    /// 之后从任何线程用 [`Sender::served`] 回
    Later,
}

static TAKEN: AtomicBool = AtomicBool::new(false);
static FDS: OnceLock<(RawFd, RawFd)> = OnceLock::new();

/// 小库留着的两个协议描述符：（读主程序的，写给主程序的）。初始化之前是 `None`。
pub fn proto_fds() -> Option<(RawFd, RawFd)> {
    FDS.get().copied()
}

/// C1：把协议管道挪到带「执行时关闭」的新号上，0 换成 `/dev/null`，1 换成标准错误。
/// 这样插件里的 `println!` 进日志，子进程也拿不到协议管道。
fn take_stdio() -> io::Result<(File, File)> {
    let _ = io::stdout().flush();
    let fail = || Err(io::Error::last_os_error());
    // SAFETY: 只对 0、1、2 和自己刚开的描述符做 fcntl、open、dup2、close。
    unsafe {
        let r = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3);
        if r < 0 {
            return fail();
        }
        let w = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if w < 0 {
            return fail();
        }
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null < 0 || libc::dup2(null, 0) < 0 || libc::dup2(2, 1) < 0 {
            return fail();
        }
        libc::close(null);
        Ok((File::from_raw_fd(r), File::from_raw_fd(w)))
    }
}

enum Out {
    Line(String),
    Flush(mpsc::Sender<()>),
}

/// 使用方的订阅：一个号同一时刻最多在 `wait`、`live` 里的一个。
#[derive(Default)]
struct SubState {
    /// 发了 `sub`、还在等回包的
    wait: HashSet<u64>,
    /// 接通了的。读线程按 `wait`、`live` 决定哪些事件、`unsub` 往下交（P8）
    live: HashSet<u64>,
    /// 读线程已经交了断开（对方的 `unsub`，或者攒满了的 `slow`）、主循环还没处理到的号。
    /// 主循环交订阅事件只认 `live` 和这里的，交 `on_unsub` 只认这里的；本地撤销三样都清，排着的全丢
    ended: HashSet<u64>,
}

impl SubState {
    /// 本地不要了（`unsub` 或者超时撤销）：三样都清，排着的事件和断开都不交。
    fn drop_sub(&mut self, id: u64) {
        self.wait.remove(&id);
        self.live.remove(&id);
        self.ended.remove(&id);
    }
}

/// 别的线程在等的回包，连同经通道带来的描述符。
type Answered = (Outcome, Option<OwnedFd>);
type ViewMeta = (Option<String>, Option<Value>);

struct Shared {
    out: SyncSender<Out>,
    /// 开着的视图 → (`pane`, 初始 `context`)
    views: Mutex<BTreeMap<u64, ViewMeta>>,
    /// 别的线程在等的 `call`。读到输入结束后是 `None`，新来的 `call` 当场返回 `Closed`。
    /// 回包经通道来的（转交连接），连同带来的描述符一起交过去。
    calls: Mutex<Option<HashMap<u64, mpsc::Sender<Answered>>>>,
    next_id: AtomicU64,
    limits: OnceLock<Limits>,
    /// 使用方订阅的状态。三样用同一把锁，每次转换拿着锁一步做完，别的线程看不到一半。
    /// 锁里只改集合；发消息、调回调都在放锁以后。
    subs: Mutex<SubState>,
    /// 读线程交给主循环、还没处理的订阅事件：条数、字节数（P8 的上限）
    sub_backlog: Mutex<(usize, usize)>,
    /// 提供方：收到了、还没回的 `serve`；还没断的订阅（含还没回的）
    serving: Mutex<HashSet<u64>>,
    serve_subs: Mutex<HashSet<u64>>,
    /// 读线程交给主循环、还没处理的全部消息：条数、字节数。到了总上限读线程停下不读（P8）
    queued: Mutex<(usize, usize)>,
    queued_cv: std::sync::Condvar,
    /// 标准输入读到结尾或者收到 `bye`：主循环每取一条之前先看它
    ended: AtomicBool,
    /// 收进队列里、还没处理的描述符（通道来的）。到了 [`QUEUED_FDS`] 通道线程丢掉新来的
    fds_queued: AtomicUsize,
}

/// 收进队列里的一条。`Msg` 大、`End` 小：`End` 一次运行只有一个，不装箱。
#[allow(clippy::large_enum_variant)]
enum In {
    /// 消息、读进来时的字节数、通道带来的描述符
    Msg(HostMsg, usize, Option<OwnedFd>),
    /// 标准输入读到结尾或者 `bye`（标记已经先置上了）
    End,
}

type Queued = (HostMsg, usize, Option<OwnedFd>);

/// 小库全部攒着的消息的总上限（P8）：到了读线程停下不读。
const QUEUED_MSGS: usize = 4096;
const QUEUED_BYTES: usize = 32 * 1024 * 1024;
/// 排着没处理的描述符的上限。满了通道线程丢掉新来的，描述符跟着关。
const QUEUED_FDS: usize = 16;

impl Shared {
    fn new(out: SyncSender<Out>) -> Shared {
        Shared {
            out,
            views: Mutex::default(),
            calls: Mutex::new(Some(HashMap::new())),
            next_id: AtomicU64::new(1),
            limits: OnceLock::new(),
            subs: Mutex::default(),
            sub_backlog: Mutex::default(),
            serving: Mutex::default(),
            serve_subs: Mutex::default(),
            queued: Mutex::default(),
            queued_cv: std::sync::Condvar::new(),
            ended: AtomicBool::new(false),
            fds_queued: AtomicUsize::new(0),
        }
    }

    /// 这个号排着的事件还交不交。
    fn sub_live(&self, sub: u64) -> bool {
        let st = self.subs.lock().unwrap();
        st.live.contains(&sub) || st.ended.contains(&sub)
    }

    fn sub_waiting(&self, id: u64) {
        self.subs.lock().unwrap().wait.insert(id);
    }

    /// 主循环处理掉一条（`sz` 是读进来时的字节数，`fd`：带着描述符）。
    fn took(&self, sz: usize, fd: bool) {
        if fd {
            self.fds_queued.fetch_sub(1, Ordering::SeqCst);
        }
        let mut q = self.queued.lock().unwrap();
        q.0 = q.0.saturating_sub(1);
        q.1 = q.1.saturating_sub(sz);
        self.queued_cv.notify_one();
    }
}

/// 发消息的把手。能复制，能交给别的线程。所有消息都经同一个写线程，一条一次写完整一行。
#[derive(Clone)]
pub struct Sender {
    inner: Arc<Shared>,
}

impl Sender {
    fn limits(&self) -> Limits {
        self.inner.limits.get().copied().unwrap_or_default()
    }

    fn next_id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn check_open(&self, view: u64) -> Result<(), Error> {
        if self.inner.views.lock().unwrap().contains_key(&view) {
            Ok(())
        } else {
            Err(Error::ViewClosed(view))
        }
    }

    fn check_value(&self, v: &Value) -> Result<(), Error> {
        let l = self.limits();
        let n = rows(v);
        if n > l.list_rows {
            return Err(Error::TooManyRows { rows: n, max: l.list_rows });
        }
        let bytes = serde_json::to_string(v).map_err(|e| Error::Encode(e.to_string()))?.len() as u64;
        if bytes > l.value_bytes {
            return Err(Error::ValueTooLarge { bytes, max: l.value_bytes });
        }
        Ok(())
    }

    /// 发一条消息。整行超过上限就当场返回错误，不发出去。
    pub fn send(&self, msg: &PluginMsg) -> Result<(), Error> {
        let mut line = serde_json::to_string(msg).map_err(|e| Error::Encode(e.to_string()))?;
        line.push('\n');
        let max = self.limits().line_bytes;
        if line.len() as u64 > max {
            return Err(Error::LineTooLong { bytes: line.len() as u64, max });
        }
        self.inner.out.send(Out::Line(line)).map_err(|_| Error::Closed)
    }

    /// 同 [`Sender::send`]，但不等：发出队列满了当场返回 [`Error::Full`]。
    pub fn try_send(&self, msg: &PluginMsg) -> Result<(), Error> {
        let mut line = serde_json::to_string(msg).map_err(|e| Error::Encode(e.to_string()))?;
        line.push('\n');
        let max = self.limits().line_bytes;
        if line.len() as u64 > max {
            return Err(Error::LineTooLong { bytes: line.len() as u64, max });
        }
        self.inner.out.try_send(Out::Line(line)).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => Error::Full,
            mpsc::TrySendError::Disconnected(_) => Error::Closed,
        })
    }

    /// 测试用：原样发一行（不核对、不编码），造不守规矩的消息。不进文档。
    #[doc(hidden)]
    pub fn send_raw_line(&self, line: &str) -> Result<(), Error> {
        self.inner.out.send(Out::Line(format!("{line}\n"))).map_err(|_| Error::Closed)
    }

    /// 写剪贴板（W3）：`token` 是 `copy` 回调带来的凭条号。
    pub fn clip(&self, view: u64, token: u64, text: &str) -> Result<(), Error> {
        self.try_send(&PluginMsg::Clip {
            view,
            token,
            text: text.to_string(),
        })
    }

    /// 等已经交给写线程的消息都写出去，最多等 `timeout`。
    pub fn flush(&self, timeout: Duration) {
        let (tx, rx) = mpsc::channel();
        if self.inner.out.send(Out::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(timeout);
        }
    }

    /// 现在开着的视图。
    pub fn views(&self) -> Vec<u64> {
        self.inner.views.lock().unwrap().keys().copied().collect()
    }

    /// 这个视图在哪一块分区：「布局号-分区号」。同一块分区换了插件、再换回来，号不变；
    /// 布局坏了重建以后布局号换了，当成新分区。视图没开、老的主程序没带：`None`（当成「不记这一块」）。
    pub fn pane_of(&self, view: u64) -> Option<String> {
        self.inner.views.lock().unwrap().get(&view).and_then(|(p, _)| p.clone())
    }

    /// 视图打开时壳层随 `view_open` 下发的初始上下文。老的主程序或未附带时为 `None`。
    pub fn view_context(&self, view: u64) -> Option<Value> {
        self.inner.views.lock().unwrap().get(&view).and_then(|(_, c)| c.clone())
    }

    /// 向工作台壳层发送定向导航事件（如侧栏选中工作区、打开会话、在工作区新建对话）。
    pub fn navigate(&self, action: &str, payload: impl Serialize) -> Result<(), Error> {
        let payload = to_value(payload)?;
        self.send(&PluginMsg::Navigate {
            action: action.into(),
            payload,
        })
    }

    /// 设属性（C4）。
    pub fn set(&self, view: u64, name: &str, value: impl Serialize) -> Result<(), Error> {
        self.check_open(view)?;
        let value = to_value(value)?;
        self.check_value(&value)?;
        self.send(&PluginMsg::Set {
            view,
            name: name.into(),
            value,
        })
    }

    /// 列表换整张。`rows` 必须编成 JSON 数组。
    pub fn list_reset(&self, view: u64, name: &str, rows: impl Serialize) -> Result<(), Error> {
        self.check_open(view)?;
        let value = to_value(rows)?;
        self.check_value(&value)?;
        let Value::Array(reset) = value else {
            return Err(Error::Encode("换整张要给数组".into()));
        };
        self.send(&PluginMsg::List {
            view,
            name: name.into(),
            op: ListOp::Reset { reset },
        })
    }

    /// 列表改一行。
    pub fn list_row(&self, view: u64, name: &str, row: u32, value: impl Serialize) -> Result<(), Error> {
        self.check_open(view)?;
        let value = to_value(value)?;
        self.check_value(&value)?;
        self.send(&PluginMsg::List {
            view,
            name: name.into(),
            op: ListOp::Row { row, value },
        })
    }

    /// 列表往后加几行（R1）。`rows` 必须编成 JSON 数组。加完以后的行数、大小由主程序核对，超了整条丢掉、回 `warn`。
    pub fn list_append(&self, view: u64, name: &str, rows: impl Serialize) -> Result<(), Error> {
        self.check_open(view)?;
        let value = to_value(rows)?;
        self.check_value(&value)?;
        let Value::Array(append) = value else {
            return Err(Error::Encode("往后加要给数组".into()));
        };
        self.send(&PluginMsg::List {
            view,
            name: name.into(),
            op: ListOp::Append { append },
        })
    }

    /// 声明式界面：把一个视图换成这棵树（`docs/decl-ui.md`）。每次给整棵，变了哪些由主程序比；
    /// 正在打的字、滚到哪由主程序留着。没变就别发，省得白白比一遍。
    pub fn ui(&self, view: u64, root: impl Serialize) -> Result<(), Error> {
        self.check_open(view)?;
        let root = to_value(root)?;
        let bytes = json_len(&root) as u64;
        let max = self.limits().value_bytes;
        if bytes > max {
            return Err(Error::ValueTooLarge { bytes, max });
        }
        self.send(&PluginMsg::Ui { view, root })
    }

    /// 发给我所有视图：设属性。
    pub fn set_all(&self, name: &str, value: impl Serialize) -> Result<(), Error> {
        let value = to_value(value)?;
        self.views().into_iter().try_for_each(|v| self.set(v, name, &value))
    }

    /// 发给我所有视图：列表换整张。
    pub fn list_reset_all(&self, name: &str, rows: impl Serialize) -> Result<(), Error> {
        let value = to_value(rows)?;
        self.views().into_iter().try_for_each(|v| self.list_reset(v, name, &value))
    }

    /// 通知条（C8）。没有回答。
    pub fn notify(&self, level: Level, text: &str) -> Result<(), Error> {
        self.send(&PluginMsg::Notify { level, text: text.into() })
    }

    /// 用主程序提供的能力（C9），等 10 秒。
    pub fn call(&self, cap: &str, method: &str, args: impl Serialize) -> Result<Value, Error> {
        self.call_timeout(cap, method, args, CALL_TIMEOUT)
    }

    /// 同 `call`，自己定超时，1 到 60 秒。超时之后才到的回包丢掉。
    /// 这是给别的线程用的：只等回包。处理函数里用 `Ctx` 上同名的，它等的时候照常回 `pong`。
    pub fn call_timeout(&self, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<Value, Error> {
        let (id, msg) = self.call_msg(cap, method, args, timeout)?;
        self.ask_wait(id, &msg, timeout)
    }

    fn call_msg(&self, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<(u64, PluginMsg), Error> {
        self.ask_msg(None, false, cap, method, args, timeout)
    }

    /// `call`（`to` 是 `None` 时调核心）或 `sub` 的消息。
    fn ask_msg(&self, to: Option<&str>, sub: bool, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<(u64, PluginMsg), Error> {
        if !(Duration::from_secs(1)..=Duration::from_secs(60)).contains(&timeout) {
            return Err(Error::BadTimeout);
        }
        let id = self.next_id();
        let (cap, method, args) = (cap.into(), method.into(), to_value(args)?);
        Ok((
            id,
            match (to, sub) {
                (Some(to), true) => PluginMsg::Sub {
                    id,
                    cap,
                    to: to.into(),
                    method,
                    args,
                    conn: false,
                },
                (to, _) => PluginMsg::Call {
                    id,
                    cap,
                    to: to.map(Into::into),
                    method,
                    args,
                    conn: false,
                },
            },
        ))
    }

    /// 发出去，等这个号的回包（别的线程用）。
    fn ask_wait(&self, id: u64, msg: &PluginMsg, timeout: Duration) -> Result<Value, Error> {
        self.ask_wait_fd(id, msg, timeout).map(|(v, _)| v)
    }

    /// 同 `ask_wait`，回包经通道带来的描述符一起返回。
    fn ask_wait_fd(&self, id: u64, msg: &PluginMsg, timeout: Duration) -> Result<(Value, Option<OwnedFd>), Error> {
        // 截止从调用开始算：发出队列满了等的那一段也算在里面
        let end = Instant::now() + timeout;
        let (tx, rx) = mpsc::channel();
        match self.inner.calls.lock().unwrap().as_mut() {
            Some(m) => m.insert(id, tx),
            None => return Err(Error::Closed),
        };
        // 发出去就过了截止（发出队列满了等了太久）：不再收，照超时（之后到的回包没人等，连接关掉）
        let got = self.send(msg).map(|_| match end.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => rx.recv_timeout(left),
            _ => Err(RecvTimeoutError::Timeout),
        });
        if let Some(m) = self.inner.calls.lock().unwrap().as_mut() {
            m.remove(&id);
        }
        match got? {
            Ok((o, fd)) => outcome(o).map(|v| (v, fd)),
            Err(RecvTimeoutError::Timeout) => Err(Error::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(Error::Closed),
        }
    }

    /// 调别的插件提供的能力（P8），等 10 秒。给别的线程用；处理函数里用 `Ctx` 上同名的。
    pub fn call_to(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<Value, Error> {
        self.call_to_timeout(to, cap, method, args, CALL_TIMEOUT)
    }

    /// 同 `call_to`，自己定超时，1 到 60 秒。
    pub fn call_to_timeout(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<Value, Error> {
        let (id, msg) = self.ask_msg(Some(to), false, cap, method, args, timeout)?;
        self.ask_wait(id, &msg, timeout)
    }

    /// 调别的插件、要一条转交的连接，等 10 秒。回 `ok` 时连同连接一起返回；
    /// 连接是本机的字节流套接字，带「执行时关闭」。给别的线程用；处理函数里用 `Ctx` 上同名的。
    pub fn call_to_conn(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<(Value, OwnedFd), Error> {
        self.call_to_conn_timeout(to, cap, method, args, CALL_TIMEOUT)
    }

    pub fn call_to_conn_timeout(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<(Value, OwnedFd), Error> {
        let (id, msg) = self.conn_msg(to, cap, method, args, timeout)?;
        let (v, fd) = self.ask_wait_fd(id, &msg, timeout)?;
        Ok((v, fd.ok_or(Error::NoConn)?))
    }

    /// 要连接的 `call`：和 `call_to` 一样，多带 `"conn":true`。
    fn conn_msg(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<(u64, PluginMsg), Error> {
        let (id, mut msg) = self.ask_msg(Some(to), false, cap, method, args, timeout)?;
        if let PluginMsg::Call { conn, .. } = &mut msg {
            *conn = true;
        }
        Ok((id, msg))
    }

    /// 订阅（P8）：等到提供方接了才返回订阅的号，默认等 10 秒。等超时了自己发 `unsub`。
    /// 之后的事件交给 `on_sub_event`，断了交给 `on_unsub`。给别的线程用；处理函数里用 `Ctx` 上同名的。
    pub fn sub(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<u64, Error> {
        self.sub_timeout(to, cap, method, args, CALL_TIMEOUT)
    }

    pub fn sub_timeout(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<u64, Error> {
        let (id, msg) = self.ask_msg(Some(to), true, cap, method, args, timeout)?;
        self.inner.sub_waiting(id);
        let r = self.ask_wait(id, &msg, timeout);
        self.sub_done(id, r)
    }

    /// 订阅的回包到了（或者没等到）：没接通的从「在等」里拿掉；超时了自己发 `unsub`（P2：从申请那一刻起就算数）。
    fn sub_done(&self, id: u64, r: Result<Value, Error>) -> Result<u64, Error> {
        let mut st = self.inner.subs.lock().unwrap();
        match r {
            Ok(_) => {
                st.wait.remove(&id);
                Ok(id)
            }
            Err(e) => {
                if e == Error::Timeout {
                    // 拿着锁撤：读线程要么已经把它接通（这里撤掉，连排着的断开一起），要么之后看它不在等、不接通
                    st.drop_sub(id);
                    drop(st);
                    let _ = self.send(&PluginMsg::Unsub { sub: id, reason: None });
                } else {
                    st.wait.remove(&id);
                }
                Err(e)
            }
        }
    }

    /// 不要这个订阅了。没接通的也可以撤。之后不会再收到它的事件，也不调 `on_unsub`。
    pub fn unsub(&self, sub: u64) -> Result<(), Error> {
        self.inner.subs.lock().unwrap().drop_sub(sub);
        self.send(&PluginMsg::Unsub { sub, reason: None })
    }

    /// 提供方回一个 `serve`（[`Serve::Later`] 的那种），任何线程都能调。一个号只发第一次；
    /// 已经收到这个号的 `unsub` 的也不发了。`err.code` 不合规则、内容超了 192 KiB 当场返回错误。
    pub fn served(&self, id: u64, result: Result<Value, CallError>) -> Result<(), Error> {
        let (bytes, code) = match &result {
            Ok(v) => (json_len(v), None),
            Err(e) => (serde_json::to_string(e).map_or(usize::MAX, |s| s.len()), Some(e.code.as_str())),
        };
        if let Some(c) = code.filter(|c| !short_ok(c)) {
            return Err(Error::BadName(c.into()));
        }
        check_content(bytes)?;
        if !self.inner.serving.lock().unwrap().remove(&id) {
            return Ok(());
        }
        let is_sub = self.inner.serve_subs.lock().unwrap().contains(&id);
        if is_sub && result.is_err() {
            self.inner.serve_subs.lock().unwrap().remove(&id);
        }
        let result = match result {
            Ok(v) => Outcome::Ok(v),
            Err(e) => Outcome::Err(e),
        };
        self.send(&PluginMsg::Served { id, result })
    }

    /// 提供方给一个已经接了的订阅发事件，任何线程都能调。名字不合规则、内容超了 192 KiB 当场返回错误，不发出去。
    /// 订阅已经断了（收到过 `unsub`、自己结束过）的不发，返回 `Ok`。
    pub fn emit(&self, sub: u64, name: &str, data: impl Serialize) -> Result<(), Error> {
        if !short_ok(name) {
            return Err(Error::BadName(name.into()));
        }
        let data = to_value(data)?;
        check_content(json_len(&data))?;
        if !self.inner.serve_subs.lock().unwrap().contains(&sub) {
            return Ok(());
        }
        self.send(&PluginMsg::Emit { sub, name: name.into(), data })
    }

    /// 提供方结束一个订阅，`reason` 原样转给使用方。
    pub fn end_sub(&self, sub: u64, reason: &str) -> Result<(), Error> {
        if !short_ok(reason) {
            return Err(Error::BadName(reason.into()));
        }
        if !self.inner.serve_subs.lock().unwrap().remove(&sub) {
            return Ok(());
        }
        self.inner.serving.lock().unwrap().remove(&sub);
        self.send(&PluginMsg::Unsub {
            sub,
            reason: Some(reason.into()),
        })
    }
}

fn check_content(bytes: usize) -> Result<(), Error> {
    if bytes > p2p::CONTENT_BYTES {
        return Err(Error::TooLarge {
            bytes: bytes as u64,
            max: p2p::CONTENT_BYTES as u64,
        });
    }
    Ok(())
}

fn outcome(o: Outcome) -> Result<Value, Error> {
    match o {
        Outcome::Ok(v) => Ok(v),
        Outcome::Err(e) => Err(Error::Remote(e)),
    }
}

fn to_value(v: impl Serialize) -> Result<Value, Error> {
    serde_json::to_value(v).map_err(|e| Error::Encode(e.to_string()))
}

type Then<S> = Box<dyn FnOnce(&mut S, &Ctx<S>, Answer) -> Result<(), Error>>;
type ThenPick<S> = Box<dyn FnOnce(&mut S, &Ctx<S>, Result<String, String>) -> Result<(), Error>>;
type ThenCall<S> = Box<dyn FnOnce(&mut S, &Ctx<S>, Result<Value, Error>) -> Result<(), Error>>;
type OnTick<S> = Box<dyn FnMut(&mut S, &Ctx<S>) -> Result<(), Error>>;

/// 处理函数拿到的把手：能发消息（见 `Sender`），也能弹确认框。只在主循环里用。
pub struct Ctx<S> {
    tx: Sender,
    confirms: RefCell<HashMap<u64, Then<S>>>,
    picks: RefCell<HashMap<u64, ThenPick<S>>>,
    /// 不等回包的 `call`：回包到了（或到点、断了）主循环调 `then`。值是截止的时刻
    later_calls: RefCell<HashMap<u64, (Instant, ThenCall<S>)>>,
    rx: Receiver<In>,
    /// 等 `call` 回包时到的别的消息，先排在这里，处理函数返回后按顺序处理。
    backlog: RefCell<VecDeque<Queued>>,
    /// 正在处理的这一条带来的描述符（通道来的）。处理函数用 [`Ctx::take_fd`] 拿走；没拿走的处理完就关
    cur_fd: RefCell<Option<OwnedFd>>,
}

impl<S> Deref for Ctx<S> {
    type Target = Sender;
    fn deref(&self) -> &Sender {
        &self.tx
    }
}

impl<S> Ctx<S> {
    /// 输入结束了（标准输入读到结尾或者收到 `bye`）。
    fn ended(&self) -> bool {
        self.inner.ended.load(Ordering::SeqCst)
    }

    /// 下一条要处理的消息。输入结束了返回 `None`：先看结束标记，不排在普通消息后面。
    fn next(&self) -> Option<HostMsg> {
        self.next_until(None).ok().flatten()
    }

    /// 同 `next`，最多等到 `until`。到点返回 `Err(())`；输入结束返回 `Ok(None)`。
    fn next_until(&self, until: Option<Instant>) -> Result<Option<HostMsg>, ()> {
        if self.ended() {
            return Ok(None);
        }
        let queued = self.backlog.borrow_mut().pop_front();
        if let Some(m) = queued {
            return Ok(Some(self.took(m)));
        }
        let got = match until {
            None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(t) => self.rx.recv_timeout(t.saturating_duration_since(Instant::now())),
        };
        match got {
            Ok(In::Msg(m, sz, fd)) if !self.ended() => Ok(Some(self.took((m, sz, fd)))),
            Ok(In::Msg(m, sz, fd)) => {
                drop(self.took((m, sz, fd)));
                self.cur_fd.borrow_mut().take();
                Ok(None)
            }
            Ok(In::End) | Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => Err(()),
        }
    }

    /// 取出来要处理了：还配额，带来的描述符放进 `cur_fd` 给处理函数拿。
    fn took(&self, (m, sz, fd): Queued) -> HostMsg {
        self.inner.took(sz, fd.is_some());
        *self.cur_fd.borrow_mut() = fd;
        m
    }

    /// 正在处理的这一条经通道带来的描述符，拿走所有权。
    /// 只能拿一次；处理函数没拿走的，这一条处理完就关。不是通道来的消息返回 `None`。
    pub fn take_fd(&self) -> Option<OwnedFd> {
        self.cur_fd.borrow_mut().take()
    }

    /// 主循环结束：队列里剩下的连同描述符全部丢掉（描述符跟着关），在等的同步调用回「断了」。
    fn drain(&self) {
        self.cur_fd.borrow_mut().take();
        for (_, sz, fd) in self.backlog.borrow_mut().drain(..) {
            self.inner.took(sz, fd.is_some());
        }
        while let Ok(i) = self.rx.try_recv() {
            if let In::Msg(_, sz, fd) = i {
                self.inner.took(sz, fd.is_some());
            }
        }
        *self.inner.calls.lock().unwrap() = None;
    }

    /// 不等回包的 `call`（C9）：发出去就返回这次的 `id`，处理函数照常往下走、返回。
    /// 回包到了，主循环在同一个线程上调 `then`；10 秒没到调 `then(Err(Timeout))`。
    /// 等的期间别的消息照常处理，不排队。
    pub fn call_then(
        &self,
        cap: &str,
        method: &str,
        args: impl Serialize,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<Value, Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        self.call_then_timeout(cap, method, args, CALL_TIMEOUT, then)
    }

    /// 同 `call_then`，自己定超时，1 到 60 秒。
    pub fn call_then_timeout(
        &self,
        cap: &str,
        method: &str,
        args: impl Serialize,
        timeout: Duration,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<Value, Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        let (id, msg) = self.call_msg(cap, method, args, timeout)?;
        self.send(&msg)?;
        self.later_calls.borrow_mut().insert(id, (Instant::now() + timeout, Box::new(then)));
        Ok(id)
    }

    /// 不等回包地调别的插件（P8）：回包到了，主循环在同一个线程上调 `then`。有界面的插件尽量用这个。
    pub fn call_to_then(
        &self,
        to: &str,
        cap: &str,
        method: &str,
        args: impl Serialize,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<Value, Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        self.call_to_then_timeout(to, cap, method, args, CALL_TIMEOUT, then)
    }

    pub fn call_to_then_timeout(
        &self,
        to: &str,
        cap: &str,
        method: &str,
        args: impl Serialize,
        timeout: Duration,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<Value, Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        let (id, msg) = self.ask_msg(Some(to), false, cap, method, args, timeout)?;
        self.send(&msg)?;
        self.later_calls.borrow_mut().insert(id, (Instant::now() + timeout, Box::new(then)));
        Ok(id)
    }

    /// 不等的订阅：发出去就返回号，接通了（或没接通、到点）主循环调 `then`。
    /// 接通以后的事件照旧交给 `on_sub_event`。到点没接通，小库自己发 `unsub`（P2）。
    pub fn sub_then(
        &self,
        to: &str,
        cap: &str,
        method: &str,
        args: impl Serialize,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<u64, Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        let (id, msg) = self.ask_msg(Some(to), true, cap, method, args, CALL_TIMEOUT)?;
        self.inner.sub_waiting(id);
        // 没发出去：撤回刚记下的「在等」，不然这个号永远没人清
        if let Err(e) = self.send(&msg) {
            self.inner.subs.lock().unwrap().wait.remove(&id);
            return Err(e);
        }
        let f: ThenCall<S> = Box::new(move |s, cx, r| {
            let r = cx.tx.sub_done(id, r);
            then(s, cx, r)
        });
        self.later_calls.borrow_mut().insert(id, (Instant::now() + CALL_TIMEOUT, f));
        Ok(id)
    }

    /// 请主程序弹系统的文件夹选择框（R2）。选好了 `then(Ok(路径))`；
    /// 没选（`cancel`），或者没弹（`busy`、`view_closed`、`invalid`），`then(Err(原因))`。返回这次的 `req`。
    pub fn pick_folder(
        &self,
        view: u64,
        title: &str,
        start: Option<&str>,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<String, String>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        self.pick(view, "folder", title, start, Box::new(then))
    }

    /// 同 `pick_folder`，选的是一个文件：只能选文件、只能选一个，应用包这类目录选不了。
    /// 拿到的路径之后可能已经挪走、换了类型：读的时候照读文件出错处理。
    pub fn pick_file(
        &self,
        view: u64,
        title: &str,
        start: Option<&str>,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<String, String>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        self.pick(view, "file", title, start, Box::new(then))
    }

    fn pick(&self, view: u64, kind: &str, title: &str, start: Option<&str>, then: ThenPick<S>) -> Result<u64, Error> {
        self.check_open(view)?;
        let req = self.next_id();
        self.send(&PluginMsg::Pick {
            req,
            view,
            kind: kind.into(),
            title: title.into(),
            start: start.map(Into::into),
        })?;
        self.picks.borrow_mut().insert(req, then);
        Ok(req)
    }

    /// 调别的插件提供的能力（P8），等 10 秒。等的时候和 `call` 一样照常回 `pong`、别的消息排着。
    pub fn call_to(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<Value, Error> {
        self.call_to_timeout(to, cap, method, args, CALL_TIMEOUT)
    }

    pub fn call_to_timeout(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<Value, Error> {
        let (id, msg) = self.ask_msg(Some(to), false, cap, method, args, timeout)?;
        self.wait_reply(id, &msg, timeout)
    }

    /// 调别的插件、要一条转交的连接，等 10 秒。等的时候照常回 `pong`、别的消息排着。
    pub fn call_to_conn(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<(Value, OwnedFd), Error> {
        let (id, msg) = self.tx.conn_msg(to, cap, method, args, CALL_TIMEOUT)?;
        let (v, fd) = self.wait_reply_fd(id, &msg, CALL_TIMEOUT)?;
        Ok((v, fd.ok_or(Error::NoConn)?))
    }

    /// 不等回包地要一条转交的连接：回包到了（或到点、断了）主循环调 `then`。有界面的插件用这个。
    pub fn call_to_conn_then(
        &self,
        to: &str,
        cap: &str,
        method: &str,
        args: impl Serialize,
        then: impl FnOnce(&mut S, &Ctx<S>, Result<(Value, OwnedFd), Error>) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        let (id, msg) = self.tx.conn_msg(to, cap, method, args, CALL_TIMEOUT)?;
        // 不等：截止从调用开始算；发出队列满了当场回 `Full`，不挡主循环
        let end = Instant::now() + CALL_TIMEOUT;
        self.try_send(&msg)?;
        // 回包带来的连接是正在处理的这一条的描述符
        let f: ThenCall<S> = Box::new(move |s, cx, r| {
            let r = r.and_then(|v| cx.take_fd().map(|fd| (v, fd)).ok_or(Error::NoConn));
            then(s, cx, r)
        });
        self.later_calls.borrow_mut().insert(id, (end, f));
        Ok(id)
    }

    /// 订阅（P8）：等到提供方接了才返回订阅的号，默认 10 秒；等超时了自己发 `unsub`。
    pub fn sub(&self, to: &str, cap: &str, method: &str, args: impl Serialize) -> Result<u64, Error> {
        self.sub_timeout(to, cap, method, args, CALL_TIMEOUT)
    }

    pub fn sub_timeout(&self, to: &str, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<u64, Error> {
        let (id, msg) = self.ask_msg(Some(to), true, cap, method, args, timeout)?;
        self.inner.sub_waiting(id);
        let r = self.wait_reply(id, &msg, timeout);
        self.tx.sub_done(id, r)
    }

    /// 用主程序提供的能力（C9），等 10 秒。
    pub fn call(&self, cap: &str, method: &str, args: impl Serialize) -> Result<Value, Error> {
        self.call_timeout(cap, method, args, CALL_TIMEOUT)
    }

    /// 同 `call`，自己定超时，1 到 60 秒。超时之后才到的回包丢掉。
    /// 等的时候照常回 `pong`（等主程序不算卡住）；别的消息先排着，处理函数返回后再处理。
    /// 输入结束或收到 `bye`：马上返回 `Closed`。
    pub fn call_timeout(&self, cap: &str, method: &str, args: impl Serialize, timeout: Duration) -> Result<Value, Error> {
        let (id, msg) = self.call_msg(cap, method, args, timeout)?;
        self.wait_reply(id, &msg, timeout)
    }

    /// 发出去，在主循环这个线程上等这个号的回包。
    fn wait_reply(&self, id: u64, msg: &PluginMsg, timeout: Duration) -> Result<Value, Error> {
        self.wait_reply_fd(id, msg, timeout).map(|(v, _)| v)
    }

    /// 同 `wait_reply`，回包经通道带来的描述符（`call_to_conn` 要的）一起返回。
    fn wait_reply_fd(&self, id: u64, msg: &PluginMsg, timeout: Duration) -> Result<(Value, Option<OwnedFd>), Error> {
        let end = Instant::now() + timeout;
        self.send(msg)?;
        loop {
            if self.ended() {
                return Err(Error::Closed);
            }
            // 过了截止：排着的回包也不收了（发出队列满了等了太久、别的消息一直来）
            if Instant::now() >= end {
                return Err(Error::Timeout);
            }
            match self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(In::Msg(HostMsg::Reply { id: got, result, .. }, sz, fd)) if got == id => {
                    self.inner.took(sz, fd.is_some());
                    return outcome(result).map(|v| (v, fd));
                }
                Ok(In::Msg(HostMsg::Ping { n }, sz, fd)) => {
                    self.inner.took(sz, fd.is_some());
                    self.send(&PluginMsg::Pong { n })?
                }
                // 别的（含 `call_then` 在等的回包）排着，处理函数返回后交给主循环
                Ok(In::Msg(m, sz, fd)) => self.backlog.borrow_mut().push_back((m, sz, fd)),
                Ok(In::End) => return Err(Error::Closed),
                Err(RecvTimeoutError::Timeout) => return Err(Error::Timeout),
                Err(RecvTimeoutError::Disconnected) => return Err(Error::Closed),
            }
        }
    }

    /// 请主程序弹确认框（C8）。回答到了，主循环调 `then`。返回这次的 `req`。
    #[allow(clippy::too_many_arguments)]
    pub fn confirm(
        &self,
        view: u64,
        title: &str,
        text: &str,
        buttons: &[&str],
        danger: Option<u32>,
        cancel: Option<u32>,
        then: impl FnOnce(&mut S, &Ctx<S>, Answer) -> Result<(), Error> + 'static,
    ) -> Result<u64, Error> {
        self.check_open(view)?;
        let req = self.next_id();
        let buttons = buttons.iter().map(|b| b.to_string()).collect();
        self.send(&PluginMsg::Confirm {
            req,
            view,
            title: title.into(),
            text: text.into(),
            buttons,
            danger,
            cancel,
        })?;
        self.confirms.borrow_mut().insert(req, Box::new(then));
        Ok(req)
    }
}

type OnCb<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64, &[Value]) -> Result<(), Error>>;
type OnView<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64, u32, u32) -> Result<(), Error>>;
type OnClose<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64) -> Result<(), Error>>;
type OnTheme<S> = Box<dyn FnMut(&mut S, &Ctx<S>, &Map<String, Value>) -> Result<(), Error>>;
type OnEvent<S> = Box<dyn FnMut(&mut S, &Ctx<S>, &str, &str, &Value) -> Result<(), Error>>;
type OnSubEvent<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64, &str, &Value) -> Result<(), Error>>;
type OnUnsub<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64, &str) -> Result<(), Error>>;
type OnPeer<S> = Box<dyn FnMut(&mut S, &Ctx<S>, &Peer) -> Result<(), Error>>;
type OnServe<S> = Box<dyn FnMut(&mut S, &Ctx<S>, &Req) -> Serve>;
type OnCloseCheck<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64) -> Guard>;
type OnGeom<S> = Box<dyn FnMut(&mut S, &Ctx<S>, u64, &str, u32, u32, f64) -> Result<(), Error>>;
type OnBuf<S> = Box<dyn FnMut(&mut S, &Ctx<S>, crate::surface::CanvasReply) -> Result<(), Error>>;
type OnAck<S> = Box<dyn FnMut(&mut S, &Ctx<S>, crate::surface::Ack) -> Result<(), Error>>;
type OnExit<S> = Box<dyn FnMut(&mut S, &Ctx<S>)>;

/// 关之前问一声的回答（W3）。`text` 是 `None`：这一刻里面没有在跑的。`state` 是插件自己的记号，说的是问的这一刻里面是什么。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Guard {
    pub text: Option<String>,
    pub state: String,
    /// 查不出
    pub unknown: bool,
}

/// 一个插件。`main` 里第一件事就建它：建的时候接管标准输入输出（C1）。
pub struct App<S> {
    state: S,
    cx: Ctx<S>,
    callbacks: HashMap<String, OnCb<S>>,
    on_open: Option<OnView<S>>,
    on_resize: Option<OnView<S>>,
    on_close: Option<OnClose<S>>,
    on_theme: Option<OnTheme<S>>,
    on_event: Option<OnEvent<S>>,
    on_sub_event: Option<OnSubEvent<S>>,
    on_unsub: Option<OnUnsub<S>>,
    on_peer: Option<OnPeer<S>>,
    serves: HashMap<String, OnServe<S>>,
    /// 定时回调：间隔、下一次的时刻、回调
    timers: Vec<(Duration, Instant, OnTick<S>)>,
    on_close_check: Option<OnCloseCheck<S>>,
    on_canvas_geom: Option<OnGeom<S>>,
    on_canvas_buf: Option<OnBuf<S>>,
    on_canvas_ack: Option<OnAck<S>>,
    on_exit: Option<OnExit<S>>,
}

impl<S> App<S> {
    /// 一个进程只能建一次。
    pub fn new(state: S) -> App<S> {
        assert!(!TAKEN.swap(true, Ordering::SeqCst), "finyard-plugin：App 只能建一次");
        // 通道要在接管标准流之前认：接管时可能把协议管道复制到 3 号
        let chan = take_chan();
        let (rd, wr) = take_stdio().expect("finyard-plugin：接管标准输入输出失败");
        let _ = FDS.set((rd.as_raw_fd(), wr.as_raw_fd()));
        let (out_tx, out_rx) = mpsc::sync_channel(256);
        thread::Builder::new()
            .name("finyard-write".into())
            .spawn(move || write_loop(wr, out_rx))
            .expect("起写线程");
        let shared = Arc::new(Shared::new(out_tx));
        let (in_tx, rx) = mpsc::channel();
        if let Some(c) = chan {
            let (sh, tx) = (shared.clone(), in_tx.clone());
            thread::Builder::new()
                .name("finyard-chan".into())
                .spawn(move || chan_loop(c, tx, sh))
                .expect("起通道线程");
        }
        let sh = shared.clone();
        thread::Builder::new()
            .name("finyard-read".into())
            .spawn(move || read_loop(rd, in_tx, sh))
            .expect("起读线程");
        App::with(state, shared, rx)
    }

    fn with(state: S, shared: Arc<Shared>, rx: Receiver<In>) -> App<S> {
        App {
            state,
            cx: Ctx {
                tx: Sender { inner: shared },
                confirms: RefCell::default(),
                picks: RefCell::default(),
                later_calls: RefCell::default(),
                rx,
                backlog: RefCell::default(),
                cur_fd: RefCell::default(),
            },
            callbacks: HashMap::new(),
            on_open: None,
            on_resize: None,
            on_close: None,
            on_theme: None,
            on_event: None,
            on_sub_event: None,
            on_unsub: None,
            on_peer: None,
            serves: HashMap::new(),
            timers: vec![],
            on_close_check: None,
            on_canvas_geom: None,
            on_canvas_buf: None,
            on_canvas_ack: None,
            on_exit: None,
        }
    }

    /// 关之前问一声（W3）：主程序要关这个视图（点 ×、换插件、退出）时调，当场回答。注册了 `hello` 就带 `close_check`。
    pub fn on_close_check(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64) -> Guard + 'static) -> Self {
        self.on_close_check = Some(Box::new(f));
        self
    }

    /// 画布的大小（W1）：视图、画布名、物理像素宽高、缩放倍数。
    pub fn on_canvas_geom(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64, &str, u32, u32, f64) -> Result<(), Error> + 'static) -> Self {
        self.on_canvas_geom = Some(Box::new(f));
        self
    }

    /// 要的段到了（或者没要成）。成功的小库已经映射好了。
    pub fn on_canvas_buf(mut self, f: impl FnMut(&mut S, &Ctx<S>, crate::surface::CanvasReply) -> Result<(), Error> + 'static) -> Self {
        self.on_canvas_buf = Some(Box::new(f));
        self
    }

    /// 一帧的结局。
    pub fn on_canvas_ack(mut self, f: impl FnMut(&mut S, &Ctx<S>, crate::surface::Ack) -> Result<(), Error> + 'static) -> Self {
        self.on_canvas_ack = Some(Box::new(f));
        self
    }

    /// 定时回调：握手以后每隔 `every` 在主循环里调一次，和别的处理函数同一个线程，不会同时跑。
    /// 处理函数占着主循环时不打断它，到点的等它返回再调；不补调错过的。
    pub fn every(mut self, every: Duration, f: impl FnMut(&mut S, &Ctx<S>) -> Result<(), Error> + 'static) -> Self {
        self.timers.push((every, Instant::now() + every, Box::new(f)));
        self
    }

    /// 给别的线程用的发消息把手。
    pub fn sender(&self) -> Sender {
        self.cx.tx.clone()
    }

    /// 界面文件里名叫 `name` 的回调。参数：状态、把手、视图、回调的参数。
    pub fn on(mut self, name: &str, f: impl FnMut(&mut S, &Ctx<S>, u64, &[Value]) -> Result<(), Error> + 'static) -> Self {
        self.callbacks.insert(name.into(), Box::new(f));
        self
    }

    /// 开了一个视图：视图、宽、高。处理函数返回后小库自己发 `view_ready`。
    pub fn on_open(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64, u32, u32) -> Result<(), Error> + 'static) -> Self {
        self.on_open = Some(Box::new(f));
        self
    }

    pub fn on_resize(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64, u32, u32) -> Result<(), Error> + 'static) -> Self {
        self.on_resize = Some(Box::new(f));
        self
    }

    /// 视图关了。调的时候它已经不算开着，再往它发会返回错误。
    pub fn on_close(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64) -> Result<(), Error> + 'static) -> Self {
        self.on_close = Some(Box::new(f));
        self
    }

    /// 主题：握手时调一次，之后每次换主题再调。
    pub fn on_theme(mut self, f: impl FnMut(&mut S, &Ctx<S>, &Map<String, Value>) -> Result<(), Error> + 'static) -> Self {
        self.on_theme = Some(Box::new(f));
        self
    }

    /// 能力发来的事件：能力、事件名、数据。
    pub fn on_event(mut self, f: impl FnMut(&mut S, &Ctx<S>, &str, &str, &Value) -> Result<(), Error> + 'static) -> Self {
        self.on_event = Some(Box::new(f));
        self
    }

    /// 订阅的事件（P8）：订阅的号、事件名、数据。`on_event` 照旧只收 `host.plugins` 的。
    pub fn on_sub_event(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64, &str, &Value) -> Result<(), Error> + 'static) -> Self {
        self.on_sub_event = Some(Box::new(f));
        self
    }

    /// 订阅断了：号、原因。使用方、提供方都用：提供方收到时这个号算没了，不许再留着它的状态（P2）。
    /// 小库自己攒的订阅事件超了上限时也走这里，原因是 `slow`（P8）。
    pub fn on_unsub(mut self, f: impl FnMut(&mut S, &Ctx<S>, u64, &str) -> Result<(), Error> + 'static) -> Self {
        self.on_unsub = Some(Box::new(f));
        self
    }

    /// 提供方的状态变了（P4）。
    pub fn on_peer(mut self, f: impl FnMut(&mut S, &Ctx<S>, &Peer) -> Result<(), Error> + 'static) -> Self {
        self.on_peer = Some(Box::new(f));
        self
    }

    /// 提供能力 `cap`（P8）：有人调就调 `f`。回 [`Serve::Now`] 当场回，回 [`Serve::Later`] 之后用 [`Sender::served`] 回。
    pub fn serve(mut self, cap: &str, f: impl FnMut(&mut S, &Ctx<S>, &Req) -> Serve + 'static) -> Self {
        self.serves.insert(cap.into(), Box::new(f));
        self
    }

    /// 主循环。读到输入结束或收到 `bye` 就返回，`main` 跟着返回，进程退出码 0。
    /// 主程序报的版本不对：回自己的版本，以退出码 1 退出。
    /// 返回之前，排着没处理的消息丢掉，经通道收到的描述符都关掉，别的线程在等的 `call` 回 `Closed`。
    /// 要结束了（收到 `bye`、标准输入读到结尾，两种都调）：`run` 返回之前调一次。在这里收尾要快，
    /// 主程序给 `bye` 1 秒，之后就关掉进程。
    pub fn on_exit(mut self, f: impl FnMut(&mut S, &Ctx<S>) + 'static) -> Self {
        self.on_exit = Some(Box::new(f));
        self
    }

    pub fn run(mut self) {
        self.run_loop();
        if let Some(f) = self.on_exit.as_mut() {
            f(&mut self.state, &self.cx);
        }
        self.cx.drain();
    }

    fn run_loop(&mut self) {
        loop {
            match self.cx.next() {
                None | Some(HostMsg::Bye) => return,
                Some(HostMsg::Hello { protocol, limits, theme, .. }) => {
                    let _ = self.cx.send(&PluginMsg::Hello {
                        protocol: PROTOCOL,
                        sdk: SDK.into(),
                        close_check: self.on_close_check.is_some(),
                    });
                    if protocol != PROTOCOL {
                        eprintln!("finyard-plugin：主程序的协议版本是 {protocol}，我只认 {PROTOCOL}，退出");
                        self.cx.flush(Duration::from_secs(1));
                        std::process::exit(1);
                    }
                    let _ = self.cx.tx.inner.limits.set(limits);
                    self.dispatch(HostMsg::Theme { theme });
                    break;
                }
                Some(_) => {} // 握手前不该有别的消息
            }
        }
        let now = Instant::now();
        for t in &mut self.timers {
            t.1 = now + t.0;
        }
        loop {
            let until = self.timers.iter().map(|t| t.1).chain(self.cx.later_calls.borrow().values().map(|c| c.0)).min();
            match self.cx.next_until(until) {
                Ok(None) => return,
                Ok(Some(m)) => {
                    let go = self.dispatch(m);
                    // 处理函数没拿走的描述符：处理完就关
                    self.cx.cur_fd.borrow_mut().take();
                    if !go {
                        return;
                    }
                }
                Err(()) => {}
            }
            self.due();
        }
    }

    /// 到点的定时回调、到点没等到回包的 `call_then`。
    fn due(&mut self) {
        let now = Instant::now();
        let late: Vec<u64> = self.cx.later_calls.borrow().iter().filter(|(_, c)| c.0 <= now).map(|(id, _)| *id).collect();
        for id in late {
            let then = self.cx.later_calls.borrow_mut().remove(&id);
            if let Some((_, f)) = then
                && let Err(e) = f(&mut self.state, &self.cx, Err(Error::Timeout))
            {
                eprintln!("finyard-plugin：{e}");
            }
        }
        for i in 0..self.timers.len() {
            if self.timers[i].1 <= now {
                self.timers[i].1 = now + self.timers[i].0;
                let (s, cx) = (&mut self.state, &self.cx);
                if let Err(e) = (self.timers[i].2)(s, cx) {
                    eprintln!("finyard-plugin：{e}");
                }
            }
        }
    }

    /// 处理一条。收到 `bye` 返回 false。
    fn dispatch(&mut self, m: HostMsg) -> bool {
        let App {
            state: s,
            cx,
            callbacks,
            on_open,
            on_resize,
            on_close,
            on_theme,
            on_event,
            on_sub_event,
            on_unsub,
            on_peer,
            serves,
            on_close_check,
            on_canvas_geom,
            on_canvas_buf,
            on_canvas_ack,
            ..
        } = self;
        let r = match m {
            HostMsg::Bye => return false,
            HostMsg::Ping { n } => cx.send(&PluginMsg::Pong { n }),
            HostMsg::ViewOpen { view, w, h, pane, context } => {
                cx.inner.views.lock().unwrap().insert(view, (pane, context));
                let r = on_open.as_mut().map_or(Ok(()), |f| f(s, cx, view, w, h));
                r.and(cx.send(&PluginMsg::ViewReady { view }))
            }
            HostMsg::ViewResize { view, w, h } => on_resize.as_mut().map_or(Ok(()), |f| f(s, cx, view, w, h)),
            HostMsg::ViewClose { view } => {
                cx.inner.views.lock().unwrap().remove(&view);
                on_close.as_mut().map_or(Ok(()), |f| f(s, cx, view))
            }
            HostMsg::Cb { view, name, args } => match callbacks.get_mut(&name) {
                Some(f) => f(s, cx, view, &args),
                None if name == HOST_CONTEXT_CB => Ok(()),
                None => {
                    eprintln!("finyard-plugin：没有处理函数的回调 {name}");
                    Ok(())
                }
            },
            HostMsg::Theme { theme } => on_theme.as_mut().map_or(Ok(()), |f| f(s, cx, &theme)),
            HostMsg::CloseCheck { view, req } => match on_close_check.as_mut() {
                Some(f) => {
                    let g = f(s, cx, view);
                    cx.try_send(&PluginMsg::CloseGuard {
                        view,
                        req,
                        text: g.text,
                        state: Some(g.state).filter(|s| !s.is_empty()),
                        unknown: g.unknown,
                    })
                }
                None => Ok(()),
            },
            HostMsg::CanvasGeom { view, name, w, h, scale } => on_canvas_geom.as_mut().map_or(Ok(()), |f| f(s, cx, view, &name, w, h, scale)),
            HostMsg::CanvasBuf {
                view,
                name,
                req,
                buf,
                w,
                h,
                row_h,
                rows,
                err,
                text,
            } => {
                let result = match (buf, w, h, row_h, rows, cx.take_fd()) {
                    (Some(buf), Some(w), Some(h), Some(row_h), Some(rows), Some(fd)) => {
                        crate::surface::Mem::map(fd, buf, w, h, row_h, rows).map_err(|e| ("map".to_string(), e.to_string()))
                    }
                    _ => Err((err.unwrap_or_else(|| "bad".into()), text.unwrap_or_default())),
                };
                let r = crate::surface::CanvasReply { view, name, req, result };
                on_canvas_buf.as_mut().map_or(Ok(()), |f| f(s, cx, r))
            }
            HostMsg::CanvasAck { view, name, buf, seq, ok, why } => {
                let a = crate::surface::Ack { view, name, buf, seq, ok, why };
                on_canvas_ack.as_mut().map_or(Ok(()), |f| f(s, cx, a))
            }
            HostMsg::Event {
                sub: Some(sub), name, data, ..
            } => {
                let mut b = cx.inner.sub_backlog.lock().unwrap();
                b.0 = b.0.saturating_sub(1);
                b.1 = b.1.saturating_sub(name.len() + json_len(&data));
                drop(b);
                // 本地 unsub 过的：排着的丢掉（配额上面已经还了）
                let live = cx.inner.sub_live(sub);
                match on_sub_event.as_mut().filter(|_| live) {
                    Some(f) => f(s, cx, sub, &name, &data),
                    None => Ok(()),
                }
            }
            HostMsg::Event { cap, name, data, .. } => on_event.as_mut().map_or(Ok(()), |f| f(s, cx, &cap, &name, &data)),
            HostMsg::Unsub { sub, reason } => {
                let ended = cx.inner.subs.lock().unwrap().ended.remove(&sub);
                match on_unsub.as_mut().filter(|_| ended) {
                    Some(f) => f(s, cx, sub, &reason),
                    None => Ok(()),
                }
            }
            HostMsg::Peer { id, name, caps, state } => {
                let p = Peer { id, name, caps, state };
                on_peer.as_mut().map_or(Ok(()), |f| f(s, cx, &p))
            }
            HostMsg::Serve {
                id,
                from,
                from_gen,
                cap,
                method,
                args,
                sub,
                conn,
            } => {
                let req = Req {
                    id,
                    from,
                    from_gen,
                    cap,
                    method,
                    args,
                    sub,
                    conn,
                };
                let r = match serves.get_mut(&req.cap) {
                    Some(f) => f(s, cx, &req),
                    None => Serve::Now(Err(CallError {
                        code: "unknown_cap".into(),
                        text: Some(format!("没有能力 {}", req.cap)),
                    })),
                };
                match r {
                    Serve::Now(r) => cx.served(id, r),
                    Serve::Later => Ok(()),
                }
            }
            HostMsg::ConfirmResult { req, answer, reason } => {
                let then = cx.confirms.borrow_mut().remove(&req);
                let a = match (answer, reason.as_deref()) {
                    (Some(i), _) => Answer::Button(i),
                    (None, Some("busy")) => Answer::Busy,
                    (None, Some("view_closed")) => Answer::ViewClosed,
                    (None, Some("invalid")) => Answer::Invalid,
                    (None, _) => Answer::Other(reason),
                };
                // 没人等的回答（不是经 `confirm` 发的）：记一行，方便查
                if then.is_none() {
                    eprintln!("finyard-plugin：没人等的确认框回答 req={req} {a:?}");
                }
                then.map_or(Ok(()), |f| f(s, cx, a))
            }
            HostMsg::PickResult { req, path, reason } => {
                let then = cx.picks.borrow_mut().remove(&req);
                let r = path.ok_or_else(|| reason.unwrap_or_default());
                if then.is_none() {
                    eprintln!("finyard-plugin：没人等的选择框回答 req={req} {r:?}");
                }
                then.map_or(Ok(()), |f| f(s, cx, r))
            }
            HostMsg::Warn { code, view, name } => {
                eprintln!("finyard-plugin：主程序警告 code={code} view={view:?} name={name:?}");
                Ok(())
            }
            HostMsg::Reply { id, result, .. } => {
                let then = cx.later_calls.borrow_mut().remove(&id);
                match then {
                    // 过了截止才到（主循环忙、还没扫到期的）：照超时交，带来的连接关掉
                    Some((end, f)) if Instant::now() >= end => {
                        drop(cx.take_fd());
                        f(s, cx, Err(Error::Timeout))
                    }
                    Some((_, f)) => f(s, cx, outcome(result)),
                    // 没人等的（等的 call 已经超时）丢掉
                    None => Ok(()),
                }
            }
            // 只握一次手
            HostMsg::Hello { .. } => Ok(()),
        };
        if let Err(e) = r {
            eprintln!("finyard-plugin：{e}");
        }
        true
    }
}

fn write_loop(mut w: File, rx: Receiver<Out>) {
    for m in rx {
        match m {
            Out::Line(l) => {
                if w.write_all(l.as_bytes()).is_err() {
                    return;
                }
            }
            Out::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

/// 读线程先过一遍插件给插件的消息（P8）。返回 `None` 的不往下交。
/// - 订阅事件：不是接通着的订阅的丢掉；收进来还没处理的超了上限，这个订阅后面的都丢掉，自己发 `unsub`，交一条 `unsub slow`。
/// - `unsub`：只交还记着的（使用方的订阅、提供方的号），交一次。
/// - `serve`：记下还没回的号。
/// - 订阅的回包：成功就记成接通了（在它的第一条事件之前）。
fn gate(sh: &Shared, m: HostMsg) -> Option<HostMsg> {
    match &m {
        HostMsg::Event {
            sub: Some(sub), name, data, ..
        } => {
            // 先 subs 后 sub_backlog；查、转「断了还没交」都在 subs 锁里一步做完
            let mut st = sh.subs.lock().unwrap();
            if !st.live.contains(sub) {
                return None;
            }
            let sz = name.len() + json_len(data);
            let mut b = sh.sub_backlog.lock().unwrap();
            if b.0 < p2p::SUB_BACKLOG_MSGS && b.1 + sz <= p2p::SUB_BACKLOG_BYTES {
                b.0 += 1;
                b.1 += sz;
                return Some(m);
            }
            drop(b);
            let sub = *sub;
            st.live.remove(&sub);
            st.ended.insert(sub);
            drop(st);
            let mut line = serde_json::to_string(&PluginMsg::Unsub { sub, reason: None }).unwrap_or_default();
            line.push('\n');
            let _ = sh.out.send(Out::Line(line));
            Some(HostMsg::Unsub { sub, reason: "slow".into() })
        }
        HostMsg::Unsub { sub, .. } => {
            // 拿掉「接通」、记下「断了还没交」在同一把锁里一步做完
            let mut st = sh.subs.lock().unwrap();
            let mine = st.live.remove(sub) || st.wait.contains(sub);
            #[cfg(test)]
            tests::MID_END.with(|f| f.borrow_mut().as_mut().map(|f| f()));
            let served = sh.serve_subs.lock().unwrap().remove(sub) | sh.serving.lock().unwrap().remove(sub);
            if mine || served {
                st.ended.insert(*sub);
            }
            (mine || served).then_some(m)
        }
        HostMsg::Serve { id, sub, .. } => {
            sh.serving.lock().unwrap().insert(*id);
            if *sub {
                sh.serve_subs.lock().unwrap().insert(*id);
            }
            Some(m)
        }
        HostMsg::Reply {
            id, result: Outcome::Ok(_), ..
        } => {
            // 拿着锁一起改：等的那边超时撤销插不进中间
            let mut st = sh.subs.lock().unwrap();
            if st.wait.remove(id) {
                #[cfg(test)]
                tests::MID_ACCEPT.with(|f| f.borrow_mut().as_mut().map(|f| f()));
                st.live.insert(*id);
            }
            Some(m)
        }
        _ => Some(m),
    }
}

/// 读线程：切行、解析，排进主循环。
fn read_loop(rd: File, tx: mpsc::Sender<In>, sh: Arc<Shared>) {
    let mut r = BufReader::new(rd);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        match serde_json::from_slice::<HostMsg>(&buf) {
            // 结束不排队、不用等队列有空位
            Ok(HostMsg::Bye) => break,
            Ok(m) => {
                let Some(m) = gate(&sh, m) else { continue };
                // 别的线程在等的 reply 直接交过去；其余的（含主循环自己等的 reply）排进主循环。
                let m = match m {
                    HostMsg::Reply { id, result, conn } => match sh.calls.lock().unwrap().as_mut().and_then(|c| c.remove(&id)) {
                        Some(w) => {
                            let _ = w.send((result, None));
                            continue;
                        }
                        None => HostMsg::Reply { id, result, conn },
                    },
                    m => m,
                };
                // 全部攒着的到了总上限：停下不读，等主循环处理掉一些（P8）。空着的时候再大的一条也放
                let sz = buf.len();
                {
                    let mut q = sh.queued.lock().unwrap();
                    while q.0 > 0 && (q.0 >= QUEUED_MSGS || q.1 + sz > QUEUED_BYTES) {
                        q = sh.queued_cv.wait(q).unwrap();
                    }
                    q.0 += 1;
                    q.1 += sz;
                }
                if tx.send(In::Msg(m, sz, None)).is_err() {
                    break;
                }
            }
            // 不认识的 `t` 也走这里：忽略。
            Err(e) => eprintln!("finyard-plugin：忽略一条消息：{e}"),
        }
    }
    // 先置标记、再放「结束」：主循环取下一条之前就看得到，不排在普通消息后面
    sh.ended.store(true, Ordering::SeqCst);
    let _ = tx.send(In::End);
    // 让正在等的 call 马上知道断了。
    *sh.calls.lock().unwrap() = None;
}

/// 测试钩子：通道线程收到描述符、还没设「执行时关闭」时调。只给 testkit 用。
static CHAN_HOOK: OnceLock<fn(RawFd)> = OnceLock::new();

/// 测试钩子：通道上来的回包一律丢掉。只给 testkit 用。
static CHAN_DROP_REPLY: AtomicBool = AtomicBool::new(false);

fn chan_test_drop_reply() -> bool {
    CHAN_DROP_REPLY.load(Ordering::SeqCst)
}

/// 只给测试用（testkit）：见 [`CHAN_DROP_REPLY`]。
#[doc(hidden)]
pub fn test_chan_drop_reply() {
    CHAN_DROP_REPLY.store(true, Ordering::SeqCst);
}

/// 测试钩子：通道上来的 `serve` 当成收进队列满了丢掉（V3 `p2p_conn_lost_serve`）。只给 testkit 用。
static CHAN_DROP_SERVE: AtomicBool = AtomicBool::new(false);

/// 只给测试用（testkit）：见 [`CHAN_DROP_SERVE`]。
#[doc(hidden)]
pub fn test_chan_drop_serve() {
    CHAN_DROP_SERVE.store(true, Ordering::SeqCst);
}

/// 只给测试用（testkit）：这个号还算不算「在等回」。
#[doc(hidden)]
pub fn test_serving(tx: &Sender, id: u64) -> bool {
    tx.inner.serving.lock().unwrap().contains(&id)
}

/// 只给测试用（testkit）：见 [`CHAN_HOOK`]。要在 [`App::new`] 之前设。
#[doc(hidden)]
pub fn test_chan_hook(f: fn(RawFd)) {
    let _ = CHAN_HOOK.set(f);
}

/// 认通道：环境里有 `FINYARD_CHAN=3`，核对 3 号是本机数据报套接字，复制到带「执行时关闭」的新号上，
/// 关掉 3 号，从环境里删掉这个变量。没有这个变量不碰 3 号（老的主程序下 3 号是空的）。核对不过：写日志，关掉 3 号，当没有通道。
fn take_chan() -> Option<OwnedFd> {
    std::env::var_os(chan::ENV)?;
    let ok = std::env::var_os(chan::ENV).is_some_and(|v| v == "3") && chan::is_local_dgram(3);
    // SAFETY: 删环境变量：小库要求在起别的线程之前建 App（见 App::new）；只对 3 号做 fcntl、close。
    let fd = unsafe {
        std::env::remove_var(chan::ENV);
        let fd = if ok { libc::fcntl(3, libc::F_DUPFD_CLOEXEC, 4) } else { -1 };
        libc::close(3);
        fd
    };
    if !ok {
        eprintln!("finyard-plugin：FINYARD_CHAN 不对，或者 3 号不是本机的数据报套接字：当没有通道");
        return None;
    }
    if fd < 0 {
        eprintln!("finyard-plugin：复制通道失败：{}，当没有通道", io::Error::last_os_error());
        return None;
    }
    // SAFETY: 刚复制出来的，只归这里。
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// 通道线程：收一条、查、交进收进队列。坏的、排不进的：描述符全关、写日志，接着收下一条。
/// 不因为队列满了停下（那样主程序那头会塞满）：满了就丢。
fn chan_loop(c: OwnedFd, tx: mpsc::Sender<In>, sh: Arc<Shared>) {
    loop {
        let got = match chan::recv(c.as_raw_fd(), CHAN_HOOK.get().copied()) {
            Ok(Some(g)) => g,
            // 主程序关了它那头，或者出错：不再收。主循环的结束只看标准输入那条路
            Ok(None) | Err(_) => return,
        };
        let chan::Got { data, mut fds, bad } = got;
        let why = bad.or_else(|| match serde_json::from_slice::<Value>(&data) {
            Ok(v) if matches!(v.get("t").and_then(Value::as_str), Some("serve" | "reply" | "canvas_buf")) => None,
            Ok(_) => Some("t 不是通道上走的那几种"),
            Err(_) => Some("JSON 解不开"),
        });
        let m = match why {
            Some(w) => Err(w),
            None => serde_json::from_slice::<HostMsg>(&data).map_err(|_| "JSON 对不上消息"),
        };
        let m = match m {
            Ok(m) => m,
            Err(w) => {
                eprintln!("finyard-plugin：通道上丢掉一条（{w}），收到的 {} 个描述符都关了", fds.len());
                continue;
            }
        };
        let fd = fds.pop();
        let Some(m) = gate(&sh, m) else { continue };
        let m = match m {
            // 别的线程在等的：回包连同描述符交过去
            HostMsg::Reply { id, result, conn } => match sh.calls.lock().unwrap().as_mut().and_then(|c| c.remove(&id)) {
                Some(w) => {
                    if chan_test_drop_reply() {
                        eprintln!("finyard-plugin：测试钩子：丢掉通道上来的回包 {id}，描述符关了");
                        continue;
                    }
                    let _ = w.send((result, fd));
                    continue;
                }
                None => HostMsg::Reply { id, result, conn },
            },
            m => m,
        };
        if matches!(m, HostMsg::Reply { .. }) && chan_test_drop_reply() {
            eprintln!("finyard-plugin：测试钩子：丢掉通道上来的回包，描述符关了");
            continue;
        }
        // 测试钩子：丢掉通道上来的 `serve`，走和收进队列满了一样的那条路（撤号、关描述符）
        let full = CHAN_DROP_SERVE.load(Ordering::SeqCst) && matches!(m, HostMsg::Serve { .. });
        let sz = data.len();
        {
            let mut q = sh.queued.lock().unwrap();
            if full || (q.0 > 0 && (q.0 >= QUEUED_MSGS || q.1 + sz > QUEUED_BYTES)) || sh.fds_queued.load(Ordering::SeqCst) >= QUEUED_FDS {
                drop(q);
                // `gate` 记下的号一起撤：这个 `serve` 不会再有人回
                if let HostMsg::Serve { id, .. } = &m {
                    sh.serving.lock().unwrap().remove(id);
                    sh.serve_subs.lock().unwrap().remove(id);
                }
                eprintln!("finyard-plugin：收进队列满了，通道上丢掉一条，描述符关了");
                continue;
            }
            q.0 += 1;
            q.1 += sz;
            sh.fds_queued.fetch_add(1, Ordering::SeqCst);
        }
        if tx.send(In::Msg(m, sz, fd)).is_err() {
            return;
        }
    }
}

/// `<sys/proc_info.h>` 的 `proc_uniqidentifierinfo`。
#[repr(C)]
struct UniqInfo {
    p_uuid: [u8; 16],
    p_uniqueid: u64,
    p_puniqueid: u64,
    p_idversion: i32,
    p_orig_ppidversion: i32,
    p_reserve3: u64,
    p_reserve4: u64,
}

/// 进程的（唯一编号，父亲的唯一编号）。僵尸、已经没了：`Err(ESRCH)`。主程序收后代用的也是这一份。
#[doc(hidden)]
pub fn proc_ids(pid: i32) -> Result<(u64, u64), i32> {
    proc_ids_ver(pid).map(|v| (v.0, v.1))
}

/// 再加上（进程版本号，fork 那一刻父亲的进程版本号）。进程版本号全系统递增、每次 exec 换新的；
/// 后一个 exec、过继都不变。
#[doc(hidden)]
pub fn proc_ids_ver(pid: i32) -> Result<(u64, u64, i32, i32), i32> {
    const PROC_PIDUNIQIDENTIFIERINFO: i32 = 17;
    // SAFETY: 全零是这个结构的合法值。
    let mut u: UniqInfo = unsafe { std::mem::zeroed() };
    let size = size_of::<UniqInfo>() as i32;
    // SAFETY: 缓冲大小和 size 一致。
    let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, 0, (&mut u as *mut UniqInfo).cast(), size) };
    if n == size {
        Ok((u.p_uniqueid, u.p_puniqueid, u.p_idversion, u.p_orig_ppidversion))
    } else {
        Err(io::Error::last_os_error().raw_os_error().filter(|&e| e != 0).unwrap_or(libc::ESRCH))
    }
}

/// 进程的唯一编号：起了子进程马上记下，它退了以后就查不到了。
pub fn proc_uid(pid: u32) -> Option<u64> {
    proc_ids(pid as i32).ok().map(|u| u.0)
}

/// 起子进程时在 `pre_exec` 里调：关掉 3 号以后没带「执行时关闭」的描述符。
/// 小库收描述符和给它设上「执行时关闭」之间有一个很小的空当，这时别的线程起子进程，子进程会多拿到它；
/// 用了画布、转交连接的插件起子进程时要调。带标记的不动（标准库靠一条带标记的管道回报 exec 失败）。
/// 不分配内存（缓冲是静态的）；列不全（描述符超过 4096 个、系统调用失败）返回错误，子进程不 exec。
///
/// ```no_run
/// use std::os::unix::process::CommandExt;
/// let mut c = std::process::Command::new("/bin/ls");
/// unsafe { c.pre_exec(finyard_plugin::close_leaked_fds) };
/// ```
pub fn close_leaked_fds() -> io::Result<()> {
    const N: usize = 4096;
    static mut LIST: [libc::proc_fdinfo; N] = [libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; N];
    let size = (N * size_of::<libc::proc_fdinfo>()) as i32;
    // SAFETY: fork 之后只有这一个线程在用这块静态缓冲；只关列出来的、没带标记的号。
    unsafe {
        let buf = &raw mut LIST;
        let got = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, buf.cast(), size);
        if got <= 0 {
            return Err(io::Error::last_os_error());
        }
        if got >= size {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        let n = got as usize / size_of::<libc::proc_fdinfo>();
        for i in 0..n {
            let fd = (*buf)[i].proc_fd;
            if fd >= 3 {
                let fl = libc::fcntl(fd, libc::F_GETFD);
                if fl >= 0 && fl & libc::FD_CLOEXEC == 0 {
                    libc::close(fd);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    thread_local! {
        /// 读线程把「在等」的订阅改成「接通」的中间调一下
        pub(super) static MID_ACCEPT: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
        /// 读线程收到对方的 `unsub`，把号从「接通」转到「断了还没交」的中间调一下
        pub(super) static MID_END: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }

    /// 不接管标准输入输出的一套：发出的行从 `out` 收。
    fn rig<S>(state: S) -> (App<S>, Receiver<Out>, mpsc::Sender<In>) {
        let (out_tx, out) = mpsc::sync_channel(256);
        let (in_tx, rx) = mpsc::channel();
        (App::with(state, Arc::new(Shared::new(out_tx)), rx), out, in_tx)
    }

    fn ev(sub: u64) -> HostMsg {
        HostMsg::Event {
            cap: String::new(),
            sub: Some(sub),
            name: "items".into(),
            data: Value::Null,
        }
    }

    /// 07-p1-4：读线程刚把号从「在等」里拿出来、还没放进「接通」，等的那边这时超时撤销。
    /// 撤销要么排在接通之后把它撤掉，要么接通时看到它已经不在等：最后都不能留在「接通」里。
    #[test]
    fn timeout_cannot_interleave_accept() {
        let (app, _out, _in) = rig(());
        let sh = app.cx.tx.inner.clone();
        sh.subs.lock().unwrap().wait.insert(7);
        let tx = app.cx.tx.clone();
        let done = Arc::new(AtomicBool::new(false));
        let waiter: Rc<RefCell<Option<thread::JoinHandle<()>>>> = Rc::default();
        let (d2, w2) = (done.clone(), waiter.clone());
        MID_ACCEPT.with(|f| {
            *f.borrow_mut() = Some(Box::new(move || {
                let (tx, d3) = (tx.clone(), d2.clone());
                *w2.borrow_mut() = Some(thread::spawn(move || {
                    let _ = tx.sub_done(7, Err(Error::Timeout));
                    d3.store(true, Ordering::SeqCst);
                }));
                // 撤销进得来就等它做完（改之前就是这样）；进不来，300 毫秒后接着走
                let end = Instant::now() + Duration::from_millis(300);
                while !d2.load(Ordering::SeqCst) && Instant::now() < end {
                    thread::sleep(Duration::from_millis(2));
                }
            }))
        });
        gate(
            &sh,
            HostMsg::Reply {
                id: 7,
                result: Outcome::Ok(Value::Null),
                conn: false,
            },
        );
        MID_ACCEPT.with(|f| f.borrow_mut().take());
        waiter.borrow_mut().take().expect("钩子没调").join().unwrap();
        assert!(!sh.subs.lock().unwrap().live.contains(&7), "超时撤掉的订阅又成了接通的");
        assert!(sh.subs.lock().unwrap().wait.is_empty());
    }

    /// 07-p1-5：读线程已经交过来的事件、断开，本地 `unsub` 以后不再交给插件。
    /// 对方先断的：断之前排着的事件照样交，再交 `on_unsub`。
    #[test]
    fn unsub_drops_queued_events() {
        let seen = Rc::new(Cell::new((0, 0)));
        let (s1, s2) = (seen.clone(), seen.clone());
        let (app, _out, _in) = rig(());
        let mut app = app
            .on_sub_event(move |_, _, _, _, _| {
                s1.set((s1.get().0 + 1, s1.get().1));
                Ok(())
            })
            .on_unsub(move |_, _, _, _| {
                s2.set((s2.get().0, s2.get().1 + 1));
                Ok(())
            });
        let sh = app.cx.tx.inner.clone();
        // 本地撤：排着的一条事件、一条对方的断开都不交
        sh.subs.lock().unwrap().live.insert(1);
        let e = gate(&sh, ev(1)).unwrap();
        let u = gate(&sh, HostMsg::Unsub { sub: 1, reason: "down".into() }).unwrap();
        app.cx.unsub(1).unwrap();
        app.dispatch(e);
        app.dispatch(u);
        assert_eq!(seen.get(), (0, 0), "unsub 以后还交了");
        assert_eq!(*sh.sub_backlog.lock().unwrap(), (0, 0), "丢掉的事件没还配额");
        assert!(sh.subs.lock().unwrap().ended.is_empty());
        // 对方断：断之前的事件照样交，再交断开
        sh.subs.lock().unwrap().live.insert(2);
        let e = gate(&sh, ev(2)).unwrap();
        let u = gate(&sh, HostMsg::Unsub { sub: 2, reason: "down".into() }).unwrap();
        app.dispatch(e);
        app.dispatch(u);
        assert_eq!(seen.get(), (1, 1));
        assert!(sh.subs.lock().unwrap().ended.is_empty(), "交完断开还记着");
    }

    /// 07-p1-6：`sub_then` 发不出去（整行超了），不留「在等」的记录。
    #[test]
    fn sub_then_send_fail_leaves_nothing() {
        let (app, _out, _in) = rig(());
        let big = "x".repeat(2 * 1024 * 1024);
        let r = app.cx.sub_then("p", "agent", "conv", json_big(&big), |_, _, _| Ok(()));
        assert!(matches!(r, Err(Error::LineTooLong { .. })), "{r:?}");
        assert!(app.cx.tx.inner.subs.lock().unwrap().wait.is_empty(), "发不出去还记着在等");
        assert!(app.cx.later_calls.borrow().is_empty());
    }

    /// 在 MID_END 那一刻另起线程跑 `f`；`f` 进得来就等它做完，进不来 300 毫秒后接着走。返回线程。
    fn at_mid_end(f: impl FnOnce() + Send + 'static) -> Rc<RefCell<Option<thread::JoinHandle<()>>>> {
        let h: Rc<RefCell<Option<thread::JoinHandle<()>>>> = Rc::default();
        let h2 = h.clone();
        let mut f = Some(f);
        MID_END.with(|m| {
            *m.borrow_mut() = Some(Box::new(move || {
                let f = f.take().unwrap();
                let done = Arc::new(AtomicBool::new(false));
                let d2 = done.clone();
                *h2.borrow_mut() = Some(thread::spawn(move || {
                    f();
                    d2.store(true, Ordering::SeqCst);
                }));
                let end = Instant::now() + Duration::from_millis(300);
                while !done.load(Ordering::SeqCst) && Instant::now() < end {
                    thread::sleep(Duration::from_millis(2));
                }
            }))
        });
        h
    }

    fn counting(app: App<()>) -> (App<()>, Rc<Cell<(u32, u32)>>) {
        let seen = Rc::new(Cell::new((0, 0)));
        let (s1, s2) = (seen.clone(), seen.clone());
        let app = app
            .on_sub_event(move |_, _, _, _, _| {
                s1.set((s1.get().0 + 1, s1.get().1));
                Ok(())
            })
            .on_unsub(move |_, _, _, _| {
                s2.set((s2.get().0, s2.get().1 + 1));
                Ok(())
            });
        (app, seen)
    }

    /// r2-q1-1：对方 `unsub` 转换到一半时，主循环查这个号是不是还能交。
    /// 转换不能被看到一半：查的那边要么看到「接通」，要么看到「断了还没交」，都能交，事件不丢。
    #[test]
    fn remote_end_is_one_step_for_delivery() {
        let (app, _out, _in) = rig(());
        let sh = app.cx.tx.inner.clone();
        sh.subs.lock().unwrap().live.insert(2);
        let seen = Arc::new(AtomicBool::new(false));
        let (sh2, s2) = (sh.clone(), seen.clone());
        let h = at_mid_end(move || s2.store(sh2.sub_live(2), Ordering::SeqCst));
        gate(&sh, HostMsg::Unsub { sub: 2, reason: "down".into() }).unwrap();
        MID_END.with(|f| f.borrow_mut().take());
        h.borrow_mut().take().expect("钩子没调").join().unwrap();
        assert!(seen.load(Ordering::SeqCst), "转换到一半，排着的事件被当成没人要");
    }

    /// r2-q1-1：对方 `unsub` 转换到一半时本地 `unsub`。本地撤了的，排着的事件和断开都不能再交。
    #[test]
    fn local_unsub_mid_remote_end() {
        let (app, _out, _in) = rig(());
        let (mut app, seen) = counting(app);
        let sh = app.cx.tx.inner.clone();
        sh.subs.lock().unwrap().live.insert(1);
        let e = gate(&sh, ev(1)).unwrap();
        let tx = app.cx.tx.clone();
        let h = at_mid_end(move || tx.unsub(1).unwrap());
        let u = gate(&sh, HostMsg::Unsub { sub: 1, reason: "down".into() }).unwrap();
        MID_END.with(|f| f.borrow_mut().take());
        h.borrow_mut().take().expect("钩子没调").join().unwrap();
        app.dispatch(e);
        app.dispatch(u);
        assert_eq!(seen.get(), (0, 0), "本地撤了以后还交了");
    }

    /// r2-q1-2：接通、来了事件、对方断了都排着，这时等的那边超时自己撤。排着的都不能再交。
    #[test]
    fn timeout_drops_queued_end() {
        let (app, _out, _in) = rig(());
        let (mut app, seen) = counting(app);
        let sh = app.cx.tx.inner.clone();
        sh.subs.lock().unwrap().wait.insert(3);
        gate(
            &sh,
            HostMsg::Reply {
                id: 3,
                result: Outcome::Ok(Value::Null),
                conn: false,
            },
        );
        let e = gate(&sh, ev(3)).unwrap();
        let u = gate(&sh, HostMsg::Unsub { sub: 3, reason: "down".into() }).unwrap();
        let _ = app.cx.tx.sub_done(3, Err(Error::Timeout));
        app.dispatch(e);
        app.dispatch(u);
        assert_eq!(seen.get(), (0, 0), "超时撤了以后还交了");
    }

    fn json_big(s: &str) -> Value {
        serde_json::json!({ "pad": s })
    }

    /// 测试里直接 `sendmsg`：任意长度、任意个描述符（`chan::send` 守着「恰好一个、最多 8 KiB」，造不出坏的）。
    fn raw_send(c: RawFd, data: &[u8], fds: &[RawFd]) {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        #[repr(C, align(8))]
        struct Cb([u8; 64]);
        let mut cb = Cb([0; 64]);
        // SAFETY: 控制区够大、对齐。
        unsafe {
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            if !fds.is_empty() {
                let n = std::mem::size_of_val(fds) as u32;
                m.msg_control = cb.0.as_mut_ptr().cast();
                m.msg_controllen = libc::CMSG_SPACE(n) as _;
                let h = libc::CMSG_FIRSTHDR(&m);
                (*h).cmsg_level = libc::SOL_SOCKET;
                (*h).cmsg_type = libc::SCM_RIGHTS;
                (*h).cmsg_len = libc::CMSG_LEN(n) as _;
                for (i, fd) in fds.iter().enumerate() {
                    std::ptr::write_unaligned(libc::CMSG_DATA(h).cast::<RawFd>().add(i), *fd);
                }
            }
            assert!(libc::sendmsg(c, &m, 0) >= 0, "{}", io::Error::last_os_error());
        }
    }

    fn eof_soon(r: &mut std::io::PipeReader) -> bool {
        use std::io::Read;
        // SAFETY: 设非阻塞再读。
        unsafe {
            let fl = libc::fcntl(r.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(r.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        let mut b = [0u8; 16];
        for _ in 0..200 {
            match r.read(&mut b) {
                Ok(0) => return true,
                Ok(_) => return false,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
        false
    }

    /// `v_chan_bad`：没带描述符、带两个、JSON 坏了、`t` 不认识、被截断：收到的描述符全关了，通道线程照常收下一条；
    /// 好的那一条连同描述符交进收进队列。
    #[test]
    fn chan_bad_datagrams_closed() {
        let (host, plug) = chan::pair().unwrap();
        let (app, _out, tx) = rig(());
        let sh = app.cx.tx.inner.clone();
        thread::spawn(move || chan_loop(plug, tx, sh));
        let h = host.as_raw_fd();
        let good = br#"{"t":"serve","id":1,"from":"x","cap":"test.fd","method":"w","args":{}}"#;
        let pipe = || std::io::pipe().unwrap();
        // 没带描述符
        raw_send(h, good, &[]);
        // 带两个
        let ((mut r1, w1), (mut r2, w2)) = (pipe(), pipe());
        raw_send(h, good, &[w1.as_raw_fd(), w2.as_raw_fd()]);
        drop((w1, w2));
        assert!(eof_soon(&mut r1) && eof_soon(&mut r2), "带两个的没全关");
        // JSON 坏了、t 不认识、被截断
        for (what, data) in [
            ("JSON 坏了", b"{not json".to_vec()),
            ("t 不认识", br#"{"t":"cb","view":1,"name":"x","args":[]}"#.to_vec()),
            ("被截断", vec![b' '; chan::MAX + 100]),
        ] {
            let (mut r, w) = pipe();
            raw_send(h, &data, &[w.as_raw_fd()]);
            drop(w);
            assert!(eof_soon(&mut r), "{what}：描述符没关");
        }
        // 好的：照常收
        let (mut r, w) = pipe();
        raw_send(h, good, &[w.as_raw_fd()]);
        drop(w);
        match app.cx.rx.recv_timeout(Duration::from_secs(2)) {
            Ok(In::Msg(HostMsg::Serve { id: 1, .. }, _, Some(fd))) => drop(fd),
            _ => panic!("好的那一条没交进队列"),
        }
        assert!(eof_soon(&mut r));
        assert!(app.cx.rx.try_recv().is_err(), "坏的也交进去了");
    }
}
