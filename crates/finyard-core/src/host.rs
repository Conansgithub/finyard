//! 插件进程从起到收（D1–D5、D8、C5–C7）。
//!
//! 对外只有两样（A1）：发出去的事件 [`Event`]（都带插件和代次），收进来的请求 [`Request`]。
//! 另外三个入口给调用方的线程用，都不阻塞：
//! - [`Host::tick`]：每 250 毫秒来叫一次，发 `ping`、查没响应（D3）。核心不为它另开定时线程。
//! - [`Host::pop_msg`]：按到达顺序取插件发来的消息（C6），各插件轮流。取走才算「已应用」。
//! - [`Host::send`]：发消息给插件这一代（C7）。
//!
//! 线程：一个管家线程办所有插件的状态（每个插件的管家是一份状态，不是一个线程）；
//! 起插件、收插件这两件会等的事各自在短命线程上做，所以几个插件一起起、一起收都不排队。
//! 每一代 4 个线程（等、读、写、日志）；全程序一个回收线程。
use crate::keeper::{self, KMsg, KeeperHandle, WatcherEvent, set_nonblock};
use crate::log::Rotating;
use crate::procinfo::mono_ms;
use crate::reap::{self, Ident, Look};
use finyard_plugin::proto::{HostMsg, Limits, PROTOCOL, PluginMsg};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{PipeReader, PipeWriter, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HANDSHAKE: Duration = Duration::from_millis(1500);
const RECOVER: Duration = Duration::from_secs(3);
/// 握手完、等界面报「到位」的：3 秒截止，多等 200 毫秒再判，给界面那边已经画完、还在排队的 `Arrived`。
/// 到位不到位按 `Arrived` 带的时刻和截止比，余量只给排队用。
const ARRIVE_GRACE: Duration = Duration::from_millis(200);
/// 收掉自己起的后台进程。不经界面：读线程交给插件表核对，再交给这一代自己的跟的线程。
pub const PROCS_CAP: &str = "host.procs";

/// 「3 秒内没恢复」什么时候判。
fn recover_due(p: &Plug) -> Option<Instant> {
    p.recover_by.map(|t| if p.handshaken { t + ARRIVE_GRACE } else { t })
}
const PING_EVERY: Duration = Duration::from_secs(1);
const PONG_LATE: Duration = Duration::from_secs(3);
const BYE_WAIT: Duration = Duration::from_secs(1);
const TERM_WAIT: Duration = Duration::from_secs(1);
const DRAIN: Duration = Duration::from_secs(1);
const STUCK_AFTER: Duration = Duration::from_secs(3);
const CRASH_WINDOW: Duration = Duration::from_secs(60);
const PLUGIN_LOG_MAX: u64 = 1 << 20;
/// 没回结论的登记最多等这么久：看门进程最多连死 3 次、每次 5 秒（D1），再留一点。
const REG_WAIT_MAX: Duration = Duration::from_secs(20);
/// 等看门管家说「删了」最多这么久。管家自己 5 秒内一定回（不回话的看门进程 5 秒被换掉）；这个只防管家本身出毛病
const DONE_WAIT: Duration = Duration::from_secs(6);
/// 管家到点没回：自己杀掉看门进程以后，最多等它退出这么久（R2-1）。所以一代从根进程退出到回收最多晚 6 + 2 = 8 秒
const WATCHER_KILL_WAIT: Duration = Duration::from_secs(2);
/// 还没回的 ping 最多记这么多条
const PING_KEEP: usize = 16;
/// 收尾线程起不来时，隔多久再起一次
const STOPPER_RETRY: Duration = Duration::from_millis(100);

/// 起一个插件要的东西。找插件、读清单是的事，这里直接给。
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub id: String,
    pub dir: PathBuf,
    pub exe: PathBuf,
    pub args: Vec<String>,
    /// 带界面的插件：崩溃、重启后的「到位」不算到握手完，要等调用方报 [`Request::Arrived`]（D4）。
    pub wait_arrival: bool,
    /// 跟住后代（清单的 `detached = "reap"`，默认）。`false` 是 `keep`：照第 1 步，什么都不变。
    pub track: bool,
}

/// B3 里和进程有关的几种。
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    Running,
    Unresponsive,
    Stopped,
    Error(String),
}

#[derive(Debug)]
pub enum Request {
    Start(Spec),
    Stop(String),
    Restart(String),
    /// 清单变了但还是好的：这一代照旧跑，下一代（人点重启、崩溃后自动重启）用这一份（B3）。
    Spec(Spec),
    /// 主程序正常退出：全部插件一起收，收完发 [`Event::ShutdownDone`]。
    Shutdown,
    /// 换主题：以后的 `hello` 带新的；给每个握手完的插件发一条 `theme`（C2）。
    Theme(Map<String, Value>),
    /// 这一代的每个视图都画出来了（D4 的「到位」）。不是当前这一代就不管。
    /// `at`：画完的那一刻。核心拿它和截止比，不拿收到的时刻比。
    Arrived {
        id: String,
        generation: u64,
        at: Instant,
    },
    /// 只给测试用：核心线程睡到这一刻，模拟它正忙。
    #[doc(hidden)]
    TestStall(Instant),
}

/// 事件交给谁。调用方的通道之外，核心自己的插件表也要看。
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// 时间都是单调钟毫秒（`procinfo::mono_ms`），测试程序能对。
#[derive(Debug, Clone)]
pub enum Event {
    State {
        id: String,
        generation: u64,
        state: State,
    },
    /// 起了闸门。
    Spawned {
        id: String,
        generation: u64,
        pid: i32,
    },
    /// 登记确认、放行。`ms`：从起闸门到放行。
    Released {
        id: String,
        generation: u64,
        ms: f64,
    },
    /// `ms`：从放行到握手完。`dir`：这一代是从哪个文件夹起的。
    /// `close_check`：`hello` 里说了关的时候愿意被问（W3）。
    Handshake {
        id: String,
        generation: u64,
        ms: f64,
        dir: PathBuf,
        close_check: bool,
    },
    /// `ms`：从放行到第一个 `pong`。
    FirstPong {
        id: String,
        generation: u64,
        ms: f64,
    },
    /// 这一代转入结束。`crash`：意外结束，计入崩溃次数。
    GenEnd {
        id: String,
        generation: u64,
        reason: String,
        crash: bool,
        /// 判定的时刻
        at: f64,
    },
    /// 根进程退出（kqueue 通知那一刻）并已回收。
    Exited {
        id: String,
        generation: u64,
        at: f64,
        status: String,
    },
    /// 跟后代出的问题：跟丢、表满、收不掉这类。插件表记进 `health` 的 `track`。
    Track {
        id: String,
        generation: u64,
        why: String,
    },
    /// 主程序这边的先冻后杀（D5）的结果。
    Reaped {
        ids: Vec<String>,
        report: reap::Report,
    },
    Watcher(WatcherEvent),
    ThreadStuck {
        id: String,
        generation: u64,
    },
    ShutdownDone,
}

enum Internal {
    Req(Request),
    Spawned(Arc<Gen>),
    Released(Arc<Gen>),
    StartFailed(Arc<Gen>, String),
    Hello(Arc<Gen>, u64),
    Pong(Arc<Gen>, u64),
    /// 心跳定时器判出来的：true 没响应，false 回来了。管家核对代次后才发出去
    Health(Arc<Gen>, bool),
    /// 意外结束：管道关了、写失败、发得太多、不读输入
    End(Arc<Gen>, String),
    Warn(Arc<Gen>, &'static str),
    Exited(Arc<Gen>, Instant, String),
    Track(Arc<Gen>, String),
    TotalOver,
    Keeper(WatcherEvent),
    Stopped,
}

/// 发出队列里能原地替换的三种（C7），和转发产生的小消息（P5）。
#[derive(PartialEq, Clone)]
enum Kind {
    Ping,
    Resize(u64),
    Theme,
    Bye,
    Other,
    /// 转发产生的小消息（`unsub`、`peer`、小的 `err`、`warn`）：不算进 C7 的 128 条、1 MiB，另有自己的上限（P5）。
    /// `peer` 不原地替换：`down`、`up` 两条都要送到
    Small,
}

/// 小消息自己的上限（P5）：每个插件已经放进去、还没写出去的。
const SMALL_MSGS: usize = 1024;
const SMALL_BYTES: usize = 256 * 1024;

impl Kind {
    fn small(&self) -> bool {
        *self == Kind::Small
    }
}

#[derive(Default)]
struct Outbox {
    /// 第三项：`FINYARD_TRACE` 时插件给插件的事件在主程序读线程读到的时刻（量核心这一段，P3）
    q: VecDeque<(Kind, Vec<u8>, Option<f64>)>,
    bytes: usize,
    /// 其中小消息的条数、字节数（P5）。C7 的上限只看别的
    small_n: usize,
    small_bytes: usize,
}

impl Outbox {
    /// 按 C7 算的条数、字节数：不含小消息。
    fn counted(&self) -> (usize, usize) {
        (self.q.len() - self.small_n, self.bytes - self.small_bytes)
    }

    fn pop(&mut self) -> Option<(Vec<u8>, Option<f64>)> {
        let (k, l, at) = self.q.pop_front()?;
        self.bytes -= l.len();
        if k.small() {
            self.small_n -= 1;
            self.small_bytes -= l.len();
        }
        Some((l, at))
    }
}

/// 转发放进对方发出队列的结果（P5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fwd {
    Sent,
    /// 对方发出队列现在没空位
    NoRoom,
    /// 整行超过 256 KiB
    TooLarge,
    /// 那一代不在了、在结束、还没放行
    Gone,
}

/// 分出去的一条占着的收进配额（P3「走哪条路」）。插件表处理完丢掉它才减；那一代已经在结束就什么都不做。
pub struct Held {
    g: Arc<Gen>,
    sz: usize,
    /// `FINYARD_TRACE` 时：读线程读到这条的时刻（单调钟毫秒）
    pub at: Option<f64>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut ib = lock(&self.g.inbox);
        // 在结束：转入结束时已经整个清空、减过合计
        if self.g.ending() {
            return;
        }
        ib.held -= 1;
        ib.bytes -= self.sz;
        self.g.ctx.total_inbox.fetch_sub(self.sz, Ordering::Relaxed);
    }
}

/// 读线程直接交给插件表的消息（插件给插件那几种）：插件、代次、消息、占着的配额。
pub type Route = Arc<dyn Fn(String, u64, PluginMsg, Held) + Send + Sync>;

/// 读线程交给主程序的画布帧（W2）：插件、代次、整条消息、占着的配额。认不出返回 `false`（读线程回 `warn` `canvas`）。
/// 在读线程上调：要快，不等界面线程。
pub type CanvasHook = Arc<dyn Fn(&str, u64, Value, Held) -> bool + Send + Sync>;

impl Held {
    /// 发给这一条来自的那一代（W2 的 `canvas_ack`）。那一代在结束就不发；发出队列满了照 C7 结束它。
    pub fn send(&self, msg: &HostMsg) {
        if self.g.ending() {
            return;
        }
        if !self.g.push(msg) {
            let _ = self.g.ctx.tx.send(Internal::End(self.g.clone(), "不读输入".into()));
        }
    }

    /// 那一代还活着（没在结束）。
    pub fn alive(&self) -> bool {
        !self.g.ending()
    }
}

#[derive(Default)]
struct Ping {
    active: bool,
    seq: u64,
    acked: u64,
    next: Option<Instant>,
    /// 还没回的 ping：编号、进发出队列的时刻
    outstanding: VecDeque<(u64, Instant)>,
    unresponsive: bool,
    first_pong: bool,
}

impl Ping {
    /// 放了一个 ping。只留最近 `PING_KEEP` 条：再早的并进最早那一条，时刻用最早的。
    /// 并进去的都是十几秒前发的，早就超过 3 秒，判不判没响应和全留着一样；回了它们之后的 pong 才会清掉这一条。
    fn sent(&mut self, n: u64, at: Instant) {
        self.outstanding.push_back((n, at));
        if self.outstanding.len() > PING_KEEP {
            let (_, first) = self.outstanding.pop_front().expect("有");
            self.outstanding.front_mut().expect("有").1 = first;
        }
    }

    /// 认了一个 pong：它和它之前的都算回了。不认的返回 false。
    fn acked(&mut self, n: u64) -> bool {
        if n <= self.acked || n > self.seq {
            return false;
        }
        self.acked = n;
        while self.outstanding.front().is_some_and(|&(s, _)| s <= n) {
            self.outstanding.pop_front();
        }
        true
    }
}

#[derive(Default)]
struct Inbox {
    q: VecDeque<(PluginMsg, usize)>,
    /// 含分出去、还没处理完的
    bytes: usize,
    /// 分出去、还没处理完的条数（[`Held`]）
    held: usize,
}

struct Ending {
    reason: String,
}

/// 丢掉的消息，读线程计数，管家线程每秒汇总一条日志（C6）。
#[derive(Default)]
struct Drops {
    long_line: AtomicU64,
    bad_json: AtomicU64,
    unknown: AtomicU64,
    bad_shape: AtomicU64,
    after_end: AtomicU64,
    /// 握手完成之前发来的插件给插件的消息
    early: AtomicU64,
    /// 没响应期间界面自己触发、被丢掉的回调（C7）。界面线程来计
    cb_unresponsive: AtomicU64,
}

/// 一代。所有内部事件都带着它，所以都知道是哪个插件的哪一代（D2）。
struct Gen {
    id: String,
    generation: u64,
    ident: OnceLock<Ident>,
    log: Arc<Rotating>,
    ctx: Arc<Ctx>,
    end: Mutex<Option<Ending>>,
    /// 等登记结论时，取消从这里送进去
    reg_reply: Mutex<Option<Sender<keeper::RegReply>>>,
    spawned_at: OnceLock<Instant>,
    released: OnceLock<Instant>,
    outbox: Mutex<Outbox>,
    wake_w: PipeWriter,
    wake_r: Mutex<Option<PipeReader>>,
    cancel_w: Mutex<Option<PipeWriter>>,
    cancel_r: PipeReader,
    inbox: Mutex<Inbox>,
    ping: Mutex<Ping>,
    /// true：根进程已回收。发信号给根和它的组之前拿着这把锁，所以不会打到重用了这个号的别人
    reaped: Mutex<bool>,
    exited: AtomicBool,
    /// 读线程读到结尾了：它要交给管家的都已经交了
    out_eof: AtomicBool,
    /// 握手事件已经发出去了。之后 `pop_msg` 才给这一代的消息：调用方先知道有这一代，再收到它的消息
    shaken: AtomicBool,
    /// 配 `end` 这把锁：握手有了结论（`shaken` 或转入结束）时叫醒读线程
    shake_cv: Condvar,
    threads: Mutex<Vec<JoinHandle<()>>>,
    reaped_at: OnceLock<Instant>,
    stuck: AtomicBool,
    drops: Drops,
    /// `hello` 里带的是第几版主题。握手时不是最新的就补发一条 `theme`
    theme_ver: u64,
    /// 递描述符的通道，主程序这头。起闸门时放进来，取消管道关的时候一起关
    chan: Mutex<Option<OwnedFd>>,
    /// 给跟的线程交命令
    track: Arc<crate::track::Ctl>,
    /// 有一个 `reap` 在办：同一代同时只办一个
    reaping: AtomicBool,
    /// `hello` 里带了 `close_check`（W3）
    close_check: AtomicBool,
}

/// 各处共用的。
struct Ctx {
    tx: Sender<Internal>,
    events: Sink,
    live: Mutex<Vec<Arc<Gen>>>,
    rr: AtomicUsize,
    total_inbox: AtomicUsize,
    stuck: AtomicUsize,
    limits: Limits,
    /// 插件给插件的消息交给谁（插件表）。没设的话这几种照别的消息走收进队列
    route: OnceLock<Route>,
    /// 画布的帧交给谁（主程序，W2）
    canvas: OnceLock<CanvasHook>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Gen {
    fn new(id: &str, generation: u64, log: Arc<Rotating>, ctx: Arc<Ctx>, theme_ver: u64) -> std::io::Result<Gen> {
        let (wake_r, wake_w) = std::io::pipe()?;
        let (cancel_r, cancel_w) = std::io::pipe()?;
        set_nonblock(wake_r.as_fd())?;
        set_nonblock(wake_w.as_fd())?;
        Ok(Gen {
            id: id.into(),
            generation,
            ident: OnceLock::new(),
            log,
            ctx,
            end: Mutex::new(None),
            reg_reply: Mutex::new(None),
            spawned_at: OnceLock::new(),
            released: OnceLock::new(),
            outbox: Mutex::default(),
            wake_w,
            wake_r: Mutex::new(Some(wake_r)),
            cancel_w: Mutex::new(Some(cancel_w)),
            cancel_r,
            inbox: Mutex::default(),
            ping: Mutex::default(),
            reaped: Mutex::new(false),
            exited: AtomicBool::new(false),
            out_eof: AtomicBool::new(false),
            shaken: AtomicBool::new(false),
            shake_cv: Condvar::new(),
            threads: Mutex::default(),
            reaped_at: OnceLock::new(),
            stuck: AtomicBool::new(false),
            drops: Drops::default(),
            theme_ver,
            chan: Mutex::new(None),
            track: Arc::default(),
            reaping: AtomicBool::new(false),
            close_check: AtomicBool::new(false),
        })
    }

    fn pid(&self) -> Option<i32> {
        self.ident.get().map(|i| i.pid)
    }

    fn ending(&self) -> bool {
        lock(&self.end).is_some()
    }

    /// 读线程等管家对 `hello` 下结论：握手完，或者转入结束。管家握手不碰管道，不会反过来等读线程。
    /// 最多等 30 秒（握手本来也有时限，到点会转入结束），万一没等到照「发早了」办。
    fn wait_shake(&self) {
        let end = Instant::now() + Duration::from_secs(30);
        let mut e = lock(&self.end);
        while e.is_none() && !self.shaken.load(Ordering::SeqCst) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            e = self.shake_cv.wait_timeout(e, left).unwrap_or_else(|x| x.into_inner()).0;
        }
    }

    /// 标结束（mark_end 的第一步）。已经在结束的返回 false。
    fn begin_end(&self, why: &str) -> bool {
        let mut e = lock(&self.end);
        if let Some(old) = e.as_ref() {
            // 锁里只复制原因，放了锁再写日志：写日志慢不挡查 `ending` 的界面线程
            let old = old.reason.clone();
            drop(e);
            self.say(&format!("已经在结束（{old}），又来一次：{why}"));
            return false;
        }
        *e = Some(Ending { reason: why.into() });
        self.shake_cv.notify_all();
        // 还在等登记结论：送一个「取消」进去，起插件的线程撤销登记、杀掉闸门
        if let Some(tx) = lock(&self.reg_reply).take() {
            let _ = tx.send(Err(format!("取消：{why}")));
        }
        true
    }

    fn say(&self, msg: &str) {
        self.log.line(&format!("[主程序] 第 {} 代：{msg}", self.generation));
    }

    /// 对这一代的进程组发信号。根进程回收之后不发。
    fn signal_group(&self, s: i32) -> Option<reap::Sent> {
        let reaped = lock(&self.reaped);
        let pid = self.pid()?;
        (!*reaped).then(|| reap::sigpg(pid, s))
    }

    /// 放进发出队列（C7）。队列满了返回 false，调用方结束这一代（「不读输入」）。
    fn push(&self, msg: &HostMsg) -> bool {
        let kind = match msg {
            HostMsg::Peer { .. } | HostMsg::Unsub { .. } => Kind::Small,
            HostMsg::Ping { .. } => Kind::Ping,
            HostMsg::ViewResize { view, .. } => Kind::Resize(*view),
            HostMsg::Theme { .. } => Kind::Theme,
            HostMsg::Bye => Kind::Bye,
            _ => Kind::Other,
        };
        let mut line = serde_json::to_vec(msg).unwrap_or_default();
        line.push(b'\n');
        if line.len() as u64 > self.ctx.limits.host_line_bytes {
            // 超了是主程序的错（C7）。回包改成一条有上限的错误，别的记日志丢掉。
            crate::log::log(&format!(
                "{} 第 {} 代：主程序要发的一条有 {} 字节，超了上限",
                self.id,
                self.generation,
                line.len()
            ));
            match msg {
                HostMsg::Reply { id, .. } => {
                    line = format!("{{\"t\":\"reply\",\"id\":{id},\"err\":{{\"code\":\"too_large\"}}}}\n").into_bytes();
                }
                _ => return true,
            }
        }
        self.put(kind, line, None, None)
    }

    /// 放进发出队列。`room`：带内容的转发，对方队列（按 C7 算的）不到这么多条、加上这一条不到这么多字节才放，
    /// 查和放在同一把锁里（P5）。放不进返回 false。小消息不受 C7 的数限制。
    fn put(&self, kind: Kind, line: Vec<u8>, room: Option<(usize, usize)>, at: Option<f64>) -> bool {
        let mut ob = lock(&self.outbox);
        let slot = matches!(kind, Kind::Ping | Kind::Resize(_) | Kind::Theme)
            .then(|| ob.q.iter().position(|(k, _, _)| *k == kind))
            .flatten();
        let small = kind.small();
        if let Some(i) = slot {
            ob.bytes += line.len();
            if small {
                ob.small_bytes += line.len();
            }
            let old = std::mem::replace(&mut ob.q[i].1, line);
            ob.bytes -= old.len();
            if small {
                ob.small_bytes -= old.len();
            }
        } else {
            let l = &self.ctx.limits;
            let (n, bytes) = ob.counted();
            if let Some((max_n, max_bytes)) = room {
                if n >= max_n || bytes + line.len() >= max_bytes {
                    return false;
                }
            } else if small {
                if ob.small_n >= SMALL_MSGS || ob.small_bytes + line.len() > SMALL_BYTES {
                    return false;
                }
            } else if n as u64 >= l.outbox_msgs || (bytes + line.len()) as u64 > l.outbox_bytes {
                // `bye` 放不进去就跳过，按 D5 的时间表往下走
                return kind == Kind::Bye;
            }
            ob.bytes += line.len();
            if small {
                ob.small_n += 1;
                ob.small_bytes += line.len();
            }
            ob.q.push_back((kind, line, at));
        }
        drop(ob);
        let _ = (&self.wake_w).write(&[1]);
        true
    }

    /// 带内容的转发（P5）：整行（含换行）超 256 KiB 不走 C7 那条路，回 `TooLarge`；对方没空位回 `NoRoom`。
    fn forward(&self, msg: &HostMsg, at: Option<f64>) -> Fwd {
        let mut line = serde_json::to_vec(msg).unwrap_or_default();
        line.push(b'\n');
        if line.len() as u64 > self.ctx.limits.host_line_bytes {
            return Fwd::TooLarge;
        }
        let room = (finyard_plugin::proto::p2p::ROOM_MSGS, finyard_plugin::proto::p2p::ROOM_BYTES);
        if self.put(Kind::Other, line, Some(room), at) {
            Fwd::Sent
        } else {
            Fwd::NoRoom
        }
    }

    /// 关掉取消管道的写端：读、写、日志三个线程都看到读到结尾（D2）。
    fn cancel(&self) {
        lock(&self.cancel_w).take();
        lock(&self.chan).take();
    }

    /// 读线程分出去一条（交给插件表）：占着收进配额，不进队列。返回同 [`Gen::enqueue`]。
    fn hold(&self, sz: usize) -> Option<(bool, usize)> {
        let lim = &self.ctx.limits;
        let mut ib = lock(&self.inbox);
        if self.ending() {
            return None;
        }
        ib.held += 1;
        ib.bytes += sz;
        let total = self.ctx.total_inbox.fetch_add(sz, Ordering::Relaxed) + sz;
        Some(((ib.q.len() + ib.held) as u64 > lim.inbox_msgs || ib.bytes as u64 > lim.inbox_bytes, total))
    }

    /// 读线程把一条放进收进队列。返回（这一代超了没有，全部插件的合计）；这一代已经在结束就不收，返回 None。
    /// 看结束、放进去、加合计都在收进队列这把锁里：转入结束时清空、取走时减合计也拿这把锁，
    /// 所以清空以后不会再进来一条没人减的，合计也不会先减后加、减成负的。
    fn enqueue(&self, m: PluginMsg, sz: usize) -> Option<(bool, usize)> {
        let lim = &self.ctx.limits;
        // （T1）：钩子在拿锁以前。看结束要在锁里：挪到这里（锁外）的话，钩子这时结束、清空，后面照样放进去
        #[cfg(test)]
        tests::run(&tests::BEFORE_LOCK);
        let r = {
            let mut ib = lock(&self.inbox);
            if self.ending() {
                return None;
            }
            ib.q.push_back((m, sz));
            ib.bytes += sz;
            #[cfg(test)]
            tests::run(&tests::BEFORE_ADD);
            let total = self.ctx.total_inbox.fetch_add(sz, Ordering::Relaxed) + sz;
            ((ib.q.len() + ib.held) as u64 > lim.inbox_msgs || ib.bytes as u64 > lim.inbox_bytes, total)
        };
        #[cfg(test)]
        tests::AFTER_ENQUEUE.with(|f| {
            if let Some(f) = f.borrow_mut().as_mut() {
                f()
            }
        });
        Some(r)
    }
}

/// 一个插件的管家：一份状态，由管家线程改。
struct Plug {
    spec: Spec,
    log: Arc<Rotating>,
    cur: Option<Arc<Gen>>,
    state: State,
    crashes: VecDeque<Instant>,
    /// 当前这一代结束后做什么
    next: Next,
    restart_at: Option<Instant>,
    /// 崩溃恢复、人点重启的 3 秒绝对截止（D4）
    recover_by: Option<Instant>,
    handshake_by: Option<Instant>,
    handshaken: bool,
    /// 当前这一代的截止从起闸门算（人点重启）
    recover_from_spawn: bool,
}

#[derive(Clone, PartialEq)]
enum Next {
    CrashRestart,
    Stopped,
    Restart,
    Error(String),
}

/// 主程序这头。`Drop` 不收插件：要收发 [`Request::Shutdown`]。
#[derive(Clone)]
pub struct Host {
    ctx: Arc<Ctx>,
}

impl Host {
    /// 起看门管家和管家线程。必须在拿到单实例锁以后调（A3）。
    /// `watcher`：`finyard-watcher` 的路径；`theme`：发给插件的主题（C2）。
    pub fn start(root: &Path, watcher: &Path, theme: Map<String, Value>) -> std::io::Result<(Host, Receiver<Event>)> {
        let (etx, erx) = mpsc::channel();
        let host = Host::start_with(
            root,
            watcher,
            theme,
            Arc::new(move |e| {
                let _ = etx.send(e);
            }),
        )?;
        Ok((host, erx))
    }

    /// 同 [`Host::start`]，事件交给 `sink`。`sink` 在发事件的那个线程上同步调用，不能等。
    pub fn start_with(root: &Path, watcher: &Path, theme: Map<String, Value>, sink: Sink) -> std::io::Result<Host> {
        // 起闸门时工作目录是插件文件夹，相对路径会找错
        let watcher = &watcher.canonicalize()?;
        let (tx, rx) = mpsc::channel();
        let ctx = Arc::new(Ctx {
            tx: tx.clone(),
            events: sink,
            live: Mutex::default(),
            rr: AtomicUsize::new(0),
            total_inbox: AtomicUsize::new(0),
            stuck: AtomicUsize::new(0),
            limits: Limits::DEFAULT,
            route: OnceLock::new(),
            canvas: OnceLock::new(),
        });
        std::fs::create_dir_all(root.join("logs"))?;
        let ktx = tx.clone();
        let keeper = keeper::start(watcher.to_path_buf(), root.join("logs/watcher.log"), move |e| {
            let _ = ktx.send(Internal::Keeper(e));
        })?;
        let reaper_list: Arc<Mutex<Vec<Arc<Gen>>>> = Arc::default();
        let sup = Sup {
            ctx: ctx.clone(),
            root: root.to_path_buf(),
            watcher: watcher.to_path_buf(),
            theme,
            theme_ver: 0,
            keeper,
            plugs: BTreeMap::new(),
            next_gen: 1,
            closes: vec![],
            reaper: reaper_list.clone(),
            shutting_down: false,
            keeper_closing: false,
            stoppers: 0,
            stop_retry: vec![],
            last_summary: Instant::now(),
            warned: BTreeMap::new(),
        };
        std::thread::Builder::new().name("finyard-host".into()).spawn(move || sup.run(rx))?;
        let c = ctx.clone();
        std::thread::Builder::new()
            .name("finyard-reaper".into())
            .spawn(move || reaper(reaper_list, c))?;
        Ok(Host { ctx })
    }

    pub fn request(&self, r: Request) {
        let _ = self.ctx.tx.send(Internal::Req(r));
    }

    /// 发给这个插件的这一代（C7）。不是当前这一代就丢掉。发出队列满了就结束这一代（「不读输入」）。
    pub fn send(&self, id: &str, generation: u64, msg: &HostMsg) {
        let g = lock(&self.ctx.live).iter().find(|g| g.id == id && g.generation == generation).cloned();
        if let Some(g) = g.filter(|g| !g.ending() && g.released.get().is_some())
            && !g.push(msg)
        {
            let _ = self.ctx.tx.send(Internal::End(g, "不读输入".into()));
        }
    }

    /// 经通道递一个描述符和它的消息。不等：成功就是两样都进了插件的内核缓冲；
    /// 失败当场返回，什么都没递过去，这一代照常（由调用的地方处理）。`fd` 调用方自己关。
    /// 这一代不在、在结束、还没放行：`NotFound`。
    pub fn send_fd(&self, id: &str, generation: u64, msg: &HostMsg, fd: std::os::fd::BorrowedFd) -> std::io::Result<()> {
        let g = self
            .live_gen(id, generation)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "这一代不在"))?;
        let line = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
        let ch = lock(&g.chan);
        let c = ch.as_ref().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "通道关了"))?;
        finyard_plugin::chan::send(c.as_fd(), &line, fd)
    }

    /// `host.procs` 的 `reap`：交给这一代自己的跟的线程，办完它自己回 `reply`。
    /// 同一代已经有一个在办：`Err("busy")`；这一代不在、没在跟（`keep`）：`Err("not_found")`。
    pub fn procs_reap(&self, id: &str, generation: u64, call: u64, pid: i32, uid: u64) -> Result<(), &'static str> {
        let g = self.live_gen(id, generation).ok_or("not_found")?;
        if g.reaping.swap(true, Ordering::SeqCst) {
            return Err("busy");
        }
        if !g.track.push(crate::track::ReapCmd { call, pid, uid }) {
            g.reaping.store(false, Ordering::SeqCst);
            return Err("not_found");
        }
        Ok(())
    }

    /// 这一代有没有一个 `reap` 在办（P5 的 16 个里算它一个）。
    pub fn reaping(&self, id: &str, generation: u64) -> bool {
        self.live_gen(id, generation).is_some_and(|g| g.reaping.load(Ordering::SeqCst))
    }

    /// 插件给插件的消息交给谁。起插件之前设，只能设一次。
    pub fn set_route(&self, r: Route) {
        let _ = self.ctx.route.set(r);
    }

    /// 画布的帧交给谁（W2）。只能设一次；没设的话 `canvas_frame` 当成不认识的消息丢掉。
    pub fn set_canvas_hook(&self, h: CanvasHook) {
        let _ = self.ctx.canvas.set(h);
    }

    fn live_gen(&self, id: &str, generation: u64) -> Option<Arc<Gen>> {
        // 先复制出来、放了 `ctx.live` 再查 `ending`：一代的 `end` 被拿着时不挡别的插件
        let g = lock(&self.ctx.live).iter().find(|g| g.id == id && g.generation == generation).cloned();
        g.filter(|g| !g.ending() && g.released.get().is_some())
    }

    /// 这一代还活着：在、没在结束、已经放行（P3 第 0 条）。
    pub fn alive(&self, id: &str, generation: u64) -> bool {
        self.live_gen(id, generation).is_some()
    }

    /// 带内容的转发（`serve`、转过去的 `reply`、`event`）：对方有空位才放，查和放一起做（P5）。放不进不结束对方。
    /// `at`：`FINYARD_TRACE` 时这条在发来那一头的读线程读到的时刻（[`Held::at`]）。写线程写完时打 `P2P_CORE ms=…`。
    pub fn forward(&self, id: &str, generation: u64, msg: &HostMsg, at: Option<f64>) -> Fwd {
        match self.live_gen(id, generation) {
            Some(g) => g.forward(msg, at),
            None => Fwd::Gone,
        }
    }

    /// 转发产生的小消息（`unsub`、`peer`、小的 `err`、`warn`）：不算进 C7 的 128 条、1 MiB；
    /// 自己的上限（1024 条、256 KiB）满了说明对方根本不读，照 C7 结束那一代（P5）。
    pub fn send_small(&self, id: &str, generation: u64, msg: &HostMsg) {
        if let Some(g) = self.live_gen(id, generation) {
            let mut line = serde_json::to_vec(msg).unwrap_or_default();
            line.push(b'\n');
            if !g.put(Kind::Small, line, None, None) {
                let _ = self.ctx.tx.send(Internal::End(g, "不读输入".into()));
            }
        }
    }

    /// 没响应期间丢掉了一个回调（C7）：记到这一代头上，和别的丢弃一起每秒汇总进它的日志。
    pub fn cb_dropped(&self, id: &str, generation: u64) {
        if let Some(g) = lock(&self.ctx.live).iter().find(|g| g.id == id && g.generation == generation) {
            g.drops.cb_unresponsive.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// D3 的两个定时器合成一个入口：调用方每 250 毫秒来叫一次。
    /// 每一代握手后每 1 秒放一个 `ping`；最早一个没回的超过 3 秒就是没响应。
    pub fn tick(&self) {
        let now = Instant::now();
        let live = lock(&self.ctx.live).clone();
        for g in live {
            if g.ending() {
                continue;
            }
            let mut p = lock(&g.ping);
            if !p.active {
                continue;
            }
            if p.next.is_some_and(|t| now >= t) {
                p.seq += 1;
                let n = p.seq;
                // 进发出队列那一刻起算；队列里原地替换也不重新计时（最早的那条还在 outstanding 里）
                p.sent(n, now);
                let next = p.next.map_or(now, |t| t + PING_EVERY);
                p.next = Some(if next <= now { now + PING_EVERY } else { next });
                if !g.push(&HostMsg::Ping { n }) {
                    let _ = self.ctx.tx.send(Internal::End(g.clone(), "不读输入".into()));
                    continue;
                }
            }
            let late = p.outstanding.front().is_some_and(|&(_, t)| now - t > PONG_LATE);
            if late != p.unresponsive {
                p.unresponsive = late;
                drop(p);
                if let Some(d) = test_tick_pause() {
                    std::thread::sleep(d);
                }
                // 不在这里直接发：交给管家，管家核对这一代还是不是当前的、是不是在结束（D2）
                let _ = self.ctx.tx.send(Internal::Health(g.clone(), late));
            }
        }
    }

    /// 取一条插件发来的消息：各插件轮流，同一个插件按到达顺序。只给当前、没在结束、已握手的那一代的；
    /// 这一代的 `Handshake` 事件一定已经在事件通道里了。
    pub fn pop_msg(&self) -> Option<(String, u64, PluginMsg)> {
        let live = lock(&self.ctx.live).clone();
        let n = live.len();
        let start = self.ctx.rr.load(Ordering::Relaxed);
        for i in 0..n {
            let g = &live[(start + i) % n];
            if g.ending() || !g.shaken.load(Ordering::SeqCst) {
                continue;
            }
            let mut ib = lock(&g.inbox);
            if let Some((m, sz)) = ib.q.pop_front() {
                ib.bytes -= sz;
                self.ctx.total_inbox.fetch_sub(sz, Ordering::Relaxed);
                self.ctx.rr.store(start + i + 1, Ordering::Relaxed);
                return Some((g.id.clone(), g.generation, m));
            }
        }
        None
    }

    /// 到现在为止记过几次 `THREAD_STUCK`（D2）。
    pub fn thread_stuck(&self) -> usize {
        self.ctx.stuck.load(Ordering::Relaxed)
    }
}

struct Sup {
    ctx: Arc<Ctx>,
    root: PathBuf,
    watcher: PathBuf,
    theme: Map<String, Value>,
    /// 换一次主题加一
    theme_ver: u64,
    keeper: KeeperHandle,
    plugs: BTreeMap<String, Plug>,
    next_gen: u64,
    /// 根进程退出 1 秒后关取消管道（D2 收尾顺序）
    closes: Vec<(Instant, Arc<Gen>)>,
    reaper: Arc<Mutex<Vec<Arc<Gen>>>>,
    shutting_down: bool,
    keeper_closing: bool,
    stoppers: usize,
    /// 收尾线程没起来的：隔一会儿再起
    stop_retry: Vec<(Instant, Vec<Arc<Gen>>, bool)>,
    last_summary: Instant,
    /// 同一个插件同一种 `warn` 每分钟最多回一次
    warned: BTreeMap<(String, &'static str), Instant>,
}

impl Sup {
    fn emit(&self, e: Event) {
        (self.ctx.events)(e);
    }

    fn run(mut self, rx: Receiver<Internal>) {
        loop {
            // 先把已经排着的处理完再看到期的：「到位」已经排着时，不先判它超时。一次最多 1000 条，不饿着计时
            for _ in 0..1000 {
                match rx.try_recv() {
                    Ok(m) => {
                        if self.handle(m) {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let now = Instant::now();
            self.timers(now);
            if now - self.last_summary >= Duration::from_secs(1) {
                self.summary();
                self.last_summary = now;
            }
            let next = self
                .next_timer()
                .map_or(Duration::from_secs(1), |t| t.saturating_duration_since(Instant::now()));
            match rx.recv_timeout(next.min(Duration::from_secs(1))) {
                Ok(m) => {
                    if self.handle(m) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn next_timer(&self) -> Option<Instant> {
        self.plugs
            .values()
            .flat_map(|p| [p.restart_at, recover_due(p), p.handshake_by])
            .flatten()
            .chain(self.closes.iter().map(|(t, _)| *t))
            .chain(self.stop_retry.iter().map(|r| r.0))
            .min()
    }

    fn timers(&mut self, now: Instant) {
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.closes).into_iter().partition(|(t, _)| *t <= now);
        self.closes = rest;
        for (_, g) in due {
            g.cancel();
        }
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.stop_retry).into_iter().partition(|r| r.0 <= now);
        self.stop_retry = rest;
        for (_, gens, polite) in due {
            self.spawn_stopper(gens, polite);
        }
        let ids: Vec<String> = self.plugs.keys().cloned().collect();
        for id in ids {
            let p = self.plugs.get_mut(&id).expect("刚列出来的");
            if p.restart_at.is_some_and(|t| now >= t) {
                p.restart_at = None;
                if p.cur.is_none() && p.next == Next::CrashRestart {
                    self.start_gen(&id);
                }
            }
            let p = self.plugs.get_mut(&id).expect("刚列出来的");
            if recover_due(p).is_some_and(|t| now >= t) {
                p.recover_by = None;
                p.handshake_by = None;
                p.restart_at = None;
                let why = "3 秒内没恢复".to_string();
                // 握手完还在计时的，只有等界面到位的那种（wait_arrival）
                match p.cur.clone() {
                    Some(g) => self.end_gen(&g, &why, false, Some(Next::Error(why.clone()))),
                    None => self.set_state(&id, 0, State::Error(why)),
                }
            }
            let p = self.plugs.get_mut(&id).expect("刚列出来的");
            if p.handshake_by.is_some_and(|t| now >= t) {
                p.handshake_by = None;
                if let Some(g) = p.cur.clone().filter(|_| !p.handshaken) {
                    let why = "握手超时".to_string();
                    self.end_gen(&g, &why, false, Some(Next::Error(why.clone())));
                }
            }
        }
    }

    fn summary(&self) {
        for p in self.plugs.values() {
            let Some(g) = &p.cur else { continue };
            let d = &g.drops;
            let n = [
                ("超长的行", d.long_line.swap(0, Ordering::Relaxed)),
                ("坏 JSON", d.bad_json.swap(0, Ordering::Relaxed)),
                ("不认识的 t", d.unknown.swap(0, Ordering::Relaxed)),
                ("字段不对", d.bad_shape.swap(0, Ordering::Relaxed)),
                ("这一代已在结束", d.after_end.swap(0, Ordering::Relaxed)),
                ("握手前的插件给插件消息", d.early.swap(0, Ordering::Relaxed)),
                ("没响应时的回调", d.cb_unresponsive.swap(0, Ordering::Relaxed)),
            ];
            let parts: Vec<String> = n.iter().filter(|(_, c)| *c > 0).map(|(w, c)| format!("{w} {c}")).collect();
            if !parts.is_empty() {
                g.say(&format!("这一秒丢掉：{}", parts.join("，")));
            }
        }
    }

    fn set_state(&mut self, id: &str, generation: u64, state: State) {
        let Some(p) = self.plugs.get_mut(id) else { return };
        let generation = p.cur.as_ref().map_or(generation, |g| g.generation);
        p.state = state.clone();
        if let State::Error(why) = &state {
            p.log.line(&format!("[主程序] 出错：{why}"));
        }
        self.emit(Event::State {
            id: id.into(),
            generation,
            state,
        });
    }

    /// 返回 true：退出管家线程。
    fn handle(&mut self, m: Internal) -> bool {
        match m {
            Internal::Req(r) => self.request(r),
            Internal::Spawned(g) => {
                let pid = g.pid().unwrap_or(0);
                g.say(&format!("起了，进程号 {pid}"));
                if let Some(p) = self.plugs.get_mut(&g.id).filter(|p| p.recover_from_spawn && is_cur(p, &g)) {
                    p.recover_by = Some(Instant::now() + RECOVER);
                    p.recover_from_spawn = false;
                }
                self.emit(Event::Spawned {
                    id: g.id.clone(),
                    generation: g.generation,
                    pid,
                });
            }
            Internal::Released(g) => {
                let ms = match (g.released.get(), g.spawned_at.get()) {
                    (Some(r), Some(s)) => (*r - *s).as_secs_f64() * 1e3,
                    _ => 0.0,
                };
                if let Some(p) = self.plugs.get_mut(&g.id).filter(|p| is_cur(p, &g)) {
                    let mut by = Instant::now() + HANDSHAKE;
                    if let Some(r) = p.recover_by {
                        by = by.min(r);
                    }
                    p.handshake_by = Some(by);
                }
                self.emit(Event::Released {
                    id: g.id.clone(),
                    generation: g.generation,
                    ms,
                });
            }
            Internal::StartFailed(g, why) => {
                g.say(&format!("没起来：{why}"));
                if !g.ending() {
                    self.mark_end(&g, &why, false, Some(Next::Error(why.clone())));
                }
                self.gen_gone(&g, None);
            }
            Internal::Hello(g, protocol) => self.hello(&g, protocol),
            Internal::Health(g, late) => {
                g.say(if late {
                    "最早一个没回的 ping 超过 3 秒：没响应"
                } else {
                    "pong 回来了：在跑"
                });
                // 应用的那一刻核对代次：旧一代、在结束的那一代判出来的，丢掉
                if !g.ending() && self.plugs.get(&g.id).is_some_and(|p| is_cur(p, &g)) {
                    let state = if late { State::Unresponsive } else { State::Running };
                    self.set_state(&g.id, g.generation, state);
                }
            }
            Internal::Pong(g, n) => {
                let mut p = lock(&g.ping);
                if p.acked(n) && !p.first_pong {
                    p.first_pong = true;
                    let ms = g.released.get().map_or(0.0, |r| r.elapsed().as_secs_f64() * 1e3);
                    drop(p);
                    self.emit(Event::FirstPong {
                        id: g.id.clone(),
                        generation: g.generation,
                        ms,
                    });
                }
            }
            Internal::End(g, why) => self.end_gen(&g, &why, true, None),
            Internal::Warn(g, code) => {
                let key = (g.id.clone(), code);
                let what = match code {
                    "line" => "超长的一行",
                    "early" => "握手完成之前发来的插件给插件的消息",
                    _ => "解析不了的 JSON",
                };
                g.say(&format!("丢掉{what}"));
                if !self.warned.get(&key).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
                    self.warned.insert(key, Instant::now());
                    if !g.push(&HostMsg::Warn {
                        code: code.into(),
                        view: None,
                        name: None,
                    }) {
                        self.end_gen(&g, "不读输入", true, None);
                    }
                }
            }
            Internal::Track(g, why) => {
                g.say(&format!("跟后代：{why}"));
                self.emit(Event::Track {
                    id: g.id.clone(),
                    generation: g.generation,
                    why,
                });
            }
            Internal::Exited(g, at, status) => {
                if !g.ending() {
                    self.end_gen(&g, &format!("进程退出（{status}）"), true, None);
                }
                self.emit(Event::Exited {
                    id: g.id.clone(),
                    generation: g.generation,
                    at: mono_at(at),
                    status: status.clone(),
                });
                g.say(&format!("根进程退出：{status}"));
                self.closes.push((at + DRAIN, g.clone()));
                self.gen_gone(&g, Some(at));
            }
            Internal::TotalOver => {
                if let Some(d) = test_total_over_delay() {
                    std::thread::sleep(d);
                }
                // 合计超了：结束还没应用字节数最多的那个插件（C5）。排着的旧通知不算数，处理时重新看合计
                // 前面一条已经结束了一个、合计降下来了，这一条就什么都不做
                if self.ctx.total_inbox.load(Ordering::Relaxed) as u64 > self.ctx.limits.inbox_total_bytes {
                    let live = lock(&self.ctx.live).clone();
                    if let Some(g) = live.iter().filter(|g| !g.ending()).max_by_key(|g| lock(&g.inbox).bytes) {
                        self.end_gen(g, "发得太多", true, None);
                    }
                } else {
                    crate::log::log("排着的「合计超了」到处理时合计已经不超了：不结束谁");
                }
            }
            Internal::Keeper(WatcherEvent::Exited) => {
                self.emit(Event::Watcher(WatcherEvent::Exited));
                self.emit(Event::ShutdownDone);
                return true;
            }
            Internal::Keeper(e) => self.keeper_event(e),
            Internal::Stopped => self.stoppers -= 1,
        }
        self.shutdown_done()
    }

    /// 全部插件收完了，再让看门管家关看门进程；它报 `Exited` 后管家线程结束。
    fn shutdown_done(&mut self) -> bool {
        if self.shutting_down && !self.keeper_closing && self.stoppers == 0 && self.stop_retry.is_empty() && self.plugs.values().all(|p| p.cur.is_none()) {
            self.keeper_closing = true;
            self.keeper.send(KMsg::Shutdown);
        }
        false
    }

    fn keeper_event(&mut self, e: WatcherEvent) {
        match &e {
            WatcherEvent::Unwatched(ids) => {
                // 新看门进程没接管：标出错，不自动重启（D5）。同一批一起先冻后杀，共用一个截止（REVIEW-3 第 2 条）。
                // 走普通收尾（R2-2）：拿着各代的回收锁杀，已经回收了的跳过。不在 live 里的已经回收了，不能再按旧身份去找
                let gens: Vec<Arc<Gen>> = lock(&self.ctx.live)
                    .iter()
                    .filter(|g| g.ident.get().is_some_and(|i| ids.contains(i)))
                    .cloned()
                    .collect();
                let why = "看门进程没接管".to_string();
                let ending: Vec<Arc<Gen>> = gens
                    .into_iter()
                    .filter(|g| self.mark_end(g, &why, false, Some(Next::Error(why.clone()))))
                    .collect();
                crate::log::log(&format!("看门进程没接管 {} 个插件，一起先冻后杀", ending.len()));
                self.spawn_stopper(ending, false);
            }
            WatcherEvent::GaveUp { .. } => crate::log::log("主程序被强杀时这些插件收不掉"),
            _ => {}
        }
        self.emit(Event::Watcher(e));
    }

    fn request(&mut self, r: Request) {
        match r {
            Request::Start(spec) => {
                if self.shutting_down {
                    return;
                }
                if self.plugs.get(&spec.id).is_some_and(|p| p.cur.is_some()) {
                    crate::log::log(&format!("{} 已经有一代在了，不再起", spec.id));
                    return;
                }
                let id = spec.id.clone();
                let log = Arc::new(Rotating::new(self.root.join("logs/plugins").join(format!("{id}.log")), PLUGIN_LOG_MAX));
                self.plugs.insert(
                    id.clone(),
                    Plug {
                        spec,
                        log,
                        cur: None,
                        state: State::Starting,
                        crashes: VecDeque::new(),
                        next: Next::CrashRestart,
                        restart_at: None,
                        recover_by: None,
                        handshake_by: None,
                        handshaken: false,
                        recover_from_spawn: false,
                    },
                );
                self.start_gen(&id);
            }
            Request::Stop(id) => {
                let Some(p) = self.plugs.get_mut(&id) else { return };
                p.restart_at = None;
                p.recover_by = None;
                p.handshake_by = None;
                p.next = Next::Stopped;
                match p.cur.clone() {
                    Some(g) => self.end_gen(&g, "停用", false, Some(Next::Stopped)),
                    None => self.set_state(&id, 0, State::Stopped),
                }
            }
            Request::Restart(id) => {
                let Some(p) = self.plugs.get_mut(&id) else { return };
                p.restart_at = None;
                p.recover_by = None;
                p.handshake_by = None;
                p.crashes.clear();
                p.next = Next::Restart;
                match p.cur.clone() {
                    Some(g) => self.end_gen(&g, "重启", false, Some(Next::Restart)),
                    None => {
                        self.plugs.get_mut(&id).expect("有").recover_from_spawn = true;
                        self.start_gen(&id);
                    }
                }
            }
            Request::Spec(spec) => {
                if let Some(p) = self.plugs.get_mut(&spec.id) {
                    p.spec = spec;
                }
            }
            Request::Shutdown => {
                self.shutting_down = true;
                let mut gens = vec![];
                for p in self.plugs.values_mut() {
                    p.restart_at = None;
                    p.recover_by = None;
                    p.handshake_by = None;
                    p.next = Next::Stopped;
                    if let Some(g) = &p.cur {
                        gens.push(g.clone());
                    }
                }
                let mut fresh = vec![];
                for g in gens {
                    if self.mark_end(&g, "主程序退出", false, Some(Next::Stopped)) {
                        fresh.push(g);
                    }
                }
                // 多个插件一起收：一个收尾线程，三步对全部插件同时做，共用一个截止（D5）
                self.spawn_stopper(fresh, true);
            }
            Request::Arrived { id, generation, at } => {
                if let Some(p) = self.plugs.get_mut(&id)
                    && p.handshaken
                    && p.cur.as_ref().is_some_and(|g| g.generation == generation)
                    && p.recover_by.is_none_or(|t| at <= t)
                {
                    p.recover_by = None;
                }
            }
            Request::TestStall(t) => std::thread::sleep(t.saturating_duration_since(Instant::now())),
            Request::Theme(theme) => {
                let live = lock(&self.ctx.live).clone();
                for g in live.iter().filter(|g| g.shaken.load(Ordering::SeqCst) && !g.ending()) {
                    if !g.push(&HostMsg::Theme { theme: theme.clone() }) {
                        self.end_gen(g, "不读输入", true, None);
                    }
                }
                self.theme = theme;
                self.theme_ver += 1;
            }
        }
    }

    fn start_gen(&mut self, id: &str) {
        let generation = self.next_gen;
        self.next_gen += 1;
        let p = self.plugs.get_mut(id).expect("有");
        let made = Gen::new(id, generation, p.log.clone(), self.ctx.clone(), self.theme_ver);
        let g = match made {
            Ok(g) => Arc::new(g),
            Err(e) => {
                let why = format!("起不来：{e}");
                self.set_state(id, generation, State::Error(why));
                return;
            }
        };
        p.cur = Some(g.clone());
        p.handshaken = false;
        p.handshake_by = None;
        p.next = Next::CrashRestart;
        let spec = p.spec.clone();
        lock(&self.ctx.live).push(g.clone());
        let deadline = p.recover_by;
        let job = StartJob {
            g: g.clone(),
            spec,
            watcher: self.watcher.clone(),
            data: self.root.join("data").join(id),
            keeper: self.keeper.clone(),
            deadline,
            hello: HostMsg::Hello {
                protocol: PROTOCOL,
                host: env!("CARGO_PKG_VERSION").into(),
                plugin_id: id.into(),
                limits: self.ctx.limits,
                theme: self.theme.clone(),
            },
        };
        match std::thread::Builder::new().name(format!("fy-wait-{id}")).spawn(move || job.run()) {
            Ok(h) => lock(&g.threads).push(h),
            Err(e) => {
                let why = format!("起不来：{e}");
                self.end_gen(&g, &why, false, Some(Next::Error(why.clone())));
                g.exited.store(true, Ordering::SeqCst);
                self.gen_gone(&g, None);
                return;
            }
        }
        self.set_state(id, generation, State::Starting);
    }

    fn hello(&mut self, g: &Arc<Gen>, protocol: u64) {
        let Some(p) = self.plugs.get_mut(&g.id).filter(|p| is_cur(p, g)) else {
            return;
        };
        if g.ending() || p.handshaken {
            return;
        }
        if protocol != u64::from(PROTOCOL) {
            let why = format!("版本不对：主程序 {PROTOCOL}，插件 {protocol}");
            self.end_gen(g, &why, false, Some(Next::Error(why.clone())));
            return;
        }
        p.handshaken = true;
        p.handshake_by = None;
        let dir = p.spec.dir.clone();
        // 带界面的插件「到位」要等视图画出来（D4），由调用方报 Arrived；别的算到握手完
        if !p.spec.wait_arrival {
            p.recover_by = None;
        }
        {
            let mut ping = lock(&g.ping);
            ping.active = true;
            ping.next = Some(Instant::now());
        }
        let ms = g.released.get().map_or(0.0, |r| r.elapsed().as_secs_f64() * 1e3);
        g.say(&format!("握手完，{ms:.1} ms"));
        self.emit(Event::Handshake {
            id: g.id.clone(),
            generation: g.generation,
            ms,
            dir,
            close_check: g.close_check.load(Ordering::SeqCst),
        });
        self.set_state(&g.id.clone(), g.generation, State::Running);
        // 起这一代之后换过主题：hello 里的是旧的，补发（C2）
        if g.theme_ver != self.theme_ver && !g.push(&HostMsg::Theme { theme: self.theme.clone() }) {
            self.end_gen(g, "不读输入", true, None);
            return;
        }
        if let Some(d) = test_hello_pause() {
            std::thread::sleep(d);
        }
        g.shaken.store(true, Ordering::SeqCst);
        // 拿着锁再叫：读线程查完「还没结论」、睡下之前，这里进不来，叫不丢
        let _e = lock(&g.end);
        g.shake_cv.notify_all();
    }

    /// 转入结束（D2「只算一次」），然后收掉进程。
    /// 意外结束（发得太多、不读输入、管道关了、写失败）：它已经不守规矩或说不了话，直接先冻后杀。
    /// 主程序要它退的（停用、重启、握手不成等）：先 `bye`、`SIGTERM`。
    fn end_gen(&mut self, g: &Arc<Gen>, why: &str, crash: bool, next: Option<Next>) {
        if self.mark_end(g, why, crash, next) {
            self.spawn_stopper(vec![g.clone()], !crash);
        }
    }

    /// 第一次转入结束返回 true。原因、是不是意外在这一刻定下，崩溃计数只加这一次。
    fn mark_end(&mut self, g: &Arc<Gen>, why: &str, crash: bool, next: Option<Next>) -> bool {
        if !g.begin_end(why) {
            return false;
        }
        // 收进队列随这一代作废
        let dropped = {
            let mut ib = lock(&g.inbox);
            let n = ib.q.len();
            self.ctx.total_inbox.fetch_sub(ib.bytes, Ordering::Relaxed);
            *ib = Inbox::default();
            n
        };
        g.say(&format!("转入结束：{why}{}；收进队列作废 {dropped} 条", if crash { "（意外）" } else { "" }));
        let mut crash_next = None;
        if let Some(p) = self.plugs.get_mut(&g.id).filter(|p| is_cur(p, g)) {
            if crash {
                let now = Instant::now();
                p.crashes.push_back(now);
                while p.crashes.front().is_some_and(|&t| now - t > CRASH_WINDOW) {
                    p.crashes.pop_front();
                }
                crash_next = Some(if p.crashes.len() >= 3 {
                    Next::Error(format!("1 分钟内意外结束 3 次，最后一次：{why}"))
                } else {
                    Next::CrashRestart
                });
            }
            // 人点的停用、重启盖过意外结束的安排
            if let Some(n) = next.or(crash_next)
                && !(matches!(p.next, Next::Stopped | Next::Restart) && n == Next::CrashRestart)
            {
                p.next = n;
            }
            p.handshake_by = None;
        }
        self.emit(Event::GenEnd {
            id: g.id.clone(),
            generation: g.generation,
            reason: why.into(),
            crash,
            at: mono_ms(),
        });
        true
    }

    fn spawn_stopper(&mut self, gens: Vec<Arc<Gen>>, polite: bool) {
        if gens.is_empty() {
            return;
        }
        let ctx = self.ctx.clone();
        let g2 = gens.clone();
        let r = if test_stopper_fail() {
            Err(std::io::Error::other("测试入口：假装起不来"))
        } else {
            std::thread::Builder::new().name("finyard-stop".into()).spawn(move || {
                stop_many(&g2, &ctx, polite);
                let _ = ctx.tx.send(Internal::Stopped);
            })
        };
        match r {
            Ok(_) => self.stoppers += 1,
            Err(e) => {
                // 这一代已经标了「在结束」，再点停用、重启都不会再安排：不能丢，隔一会儿再起
                crate::log::log(&format!("起不了收尾线程：{e}；{} 毫秒后再起", STOPPER_RETRY.as_millis()));
                for g in &gens {
                    g.say(&format!("起不了收尾线程：{e}，过一会儿再起"));
                }
                self.stop_retry.push((Instant::now() + STOPPER_RETRY, gens, polite));
            }
        }
    }

    /// 这一代的根进程退出并回收了，或者根本没起来。
    fn gen_gone(&mut self, g: &Arc<Gen>, exited_at: Option<Instant>) {
        lock(&self.ctx.live).retain(|x| !Arc::ptr_eq(x, g));
        lock(&self.reaper).push(g.clone());
        let Some(p) = self.plugs.get_mut(&g.id).filter(|p| is_cur(p, g)) else {
            return;
        };
        p.cur = None;
        p.handshake_by = None;
        let id = g.id.clone();
        match p.next.clone() {
            Next::CrashRestart => {
                let at = exited_at.unwrap_or_else(Instant::now);
                // D4：起点是旧一代根进程退出；第 1 次等 0.2 秒，第 2 次 0.5 秒；3 秒是绝对截止
                let wait = if p.crashes.len() <= 1 { 200 } else { 500 };
                p.restart_at = Some(at + Duration::from_millis(wait));
                p.recover_by = Some(at + RECOVER);
                self.set_state(&id, g.generation, State::Starting);
            }
            Next::Restart => {
                p.recover_from_spawn = true;
                p.recover_by = None;
                self.start_gen(&id);
            }
            Next::Stopped => self.set_state(&id, g.generation, State::Stopped),
            Next::Error(why) => {
                p.recover_by = None;
                self.set_state(&id, g.generation, State::Error(why));
            }
        }
    }
}

fn is_cur(p: &Plug, g: &Arc<Gen>) -> bool {
    p.cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, g))
}

fn mono_at(t: Instant) -> f64 {
    mono_ms() - t.elapsed().as_secs_f64() * 1e3
}

struct StartJob {
    g: Arc<Gen>,
    spec: Spec,
    watcher: PathBuf,
    data: PathBuf,
    keeper: KeeperHandle,
    deadline: Option<Instant>,
    hello: HostMsg,
}

/// 跟的线程往外说的事，落到这一代、看门管家、管家线程上。
struct GenSink {
    g: Arc<Gen>,
    keeper: KeeperHandle,
}

impl crate::track::Sink for GenSink {
    fn dreg(&self, pid: i32, uid: u64) {
        self.g.say(&format!("后代 {pid}（编号 {uid}）脱离了，交给看门进程登记"));
        self.keeper.send(KMsg::DReg(pid, uid));
    }

    fn ddone(&self, pid: i32, uid: u64) {
        self.keeper.send(KMsg::DDone(pid, uid));
    }

    fn confirmed(&self, pid: i32, uid: u64) -> bool {
        self.keeper.dconfirmed(pid, uid)
    }

    fn problem(&self, why: &str) {
        let _ = self.g.ctx.tx.send(Internal::Track(self.g.clone(), why.to_string()));
    }

    fn reply(&self, call: u64, r: Result<Value, (&'static str, String)>) {
        let result = match r {
            Ok(v) => finyard_plugin::proto::Outcome::Ok(v),
            Err((code, text)) => finyard_plugin::proto::Outcome::Err(finyard_plugin::proto::CallError {
                code: code.into(),
                text: Some(text),
            }),
        };
        self.g.say(&format!("host.procs reap 回 {call}：{result:?}"));
        self.g.push(&HostMsg::Reply { id: call, result, conn: false });
        self.g.reaping.store(false, Ordering::SeqCst);
    }
}

impl StartJob {
    /// 起闸门、登记、放行，然后变成这一代的「等」线程（D1、D2）。
    fn run(self) {
        let g = self.g.clone();
        let tx = g.ctx.tx.clone();
        let mut child = match self.spawn_gate() {
            Ok(c) => c,
            Err(e) => {
                g.exited.store(true, Ordering::SeqCst);
                let _ = tx.send(Internal::StartFailed(g, format!("起不来：{e}")));
                return;
            }
        };
        let pid = child.id() as i32;
        // `reg`：登记已经交给看门管家了，回收之前要先等它说删了（D5）。结论当场报（D1 第 4 步不等），回收在删完以后
        let fail = |child: &mut Child, why: String, reg: Option<Ident>| {
            // 先撤销登记（D1 第 4 步），再杀闸门、报结论，等删完再回收
            let undone = reg.map(|id| self.send_done(id));
            // 闸门还没换成插件，是没回收的直接子进程，进程号不会被别人占，直接杀不会杀错
            {
                let _reaped = lock(&g.reaped);
                let _ = child.kill();
            }
            g.exited.store(true, Ordering::SeqCst);
            let _ = tx.send(Internal::StartFailed(g.clone(), why));
            if let Some(rx) = undone
                && !self.wait_done(rx)
            {
                return; // 留成僵尸，见 wait_done
            }
            let mut reaped = lock(&g.reaped);
            let _ = child.wait();
            *reaped = true;
        };
        // 直接子进程在被回收之前进程号不会被重用，这里读到的启动时间一定是它的
        let ident = match reap::look(pid) {
            Look::Found(i) => i,
            other => return fail(&mut child, format!("查不到刚起的闸门：{other:?}"), None),
        };
        let _ = g.ident.set(ident);
        let _ = g.spawned_at.set(Instant::now());
        let _ = tx.send(Internal::Spawned(g.clone()));

        // 登记。看门管家一定给结论；这里另有自己的期限，到点或被取消就撤销登记（D1 第 4 步）
        let (rtx, rrx) = mpsc::channel();
        {
            let e = lock(&g.end);
            if let Some(reason) = e.as_ref().map(|e| e.reason.clone()) {
                drop(e);
                return fail(&mut child, format!("取消：{reason}"), None);
            }
            *lock(&g.reg_reply) = Some(rtx.clone());
        }
        self.keeper.send(KMsg::Reg(ident, rtx));
        let limit = self.deadline.unwrap_or_else(|| Instant::now() + REG_WAIT_MAX);
        let r = rrx.recv_timeout(limit.saturating_duration_since(Instant::now()));
        lock(&g.reg_reply).take();
        let ok = matches!(r, Ok(Ok(()))) && !g.ending();
        if !ok {
            // 先撤销登记，再杀闸门。撤销之后才到的确认找不到等着的记录，不放行
            let why = match r {
                Ok(Err(e)) if e.starts_with("取消") => e,
                Ok(Err(e)) if e == "看门进程起不来" => e,
                Ok(Err(e)) => format!("看门进程没确认：{e}"),
                Ok(Ok(())) => lock(&g.end).as_ref().map_or_else(|| "取消".into(), |e| format!("取消：{}", e.reason)),
                Err(_) if self.deadline.is_some() => "3 秒内没恢复".into(),
                Err(_) => "看门进程没确认：等不到结论".into(),
            };
            return fail(&mut child, why, Some(ident));
        }

        // 跟住后代：登记成功之后、写 `go` 之前挂上根。挂不上明确降级：照第 1 步等退出，这一代不跟
        let sink = GenSink {
            g: g.clone(),
            keeper: self.keeper.clone(),
        };
        let mut tracker = None;
        if self.spec.track {
            match crate::track::Tracker::start(pid, g.track.clone(), &sink) {
                Ok(t) => tracker = Some(t),
                Err(e) => crate::track::Sink::problem(&sink, &format!("这一代不跟：{e}")),
            }
        }

        // 放行：插件读到的第一行就是 hello
        let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return fail(&mut child, "管道不全".into(), Some(ident));
        };
        if stdin.write_all(b"go\n").is_err() {
            return fail(&mut child, "放行时写失败".into(), Some(ident));
        }
        let _ = g.released.set(Instant::now());
        let stdin: OwnedFd = stdin.into();
        let _ = set_nonblock(stdin.as_fd());
        let wake_r = lock(&g.wake_r).take();
        let threads = [
            (
                "read",
                Box::new({
                    let g = g.clone();
                    move || read_loop(&g, stdout.into())
                }) as Box<dyn FnOnce() + Send>,
            ),
            (
                "write",
                Box::new({
                    let g = g.clone();
                    move || {
                        if let Some(w) = wake_r {
                            write_loop(&g, stdin, w)
                        }
                    }
                }),
            ),
            (
                "log",
                Box::new({
                    let g = g.clone();
                    move || log_loop(&g, stderr.into())
                }),
            ),
        ];
        for (name, f) in threads {
            match std::thread::Builder::new().name(format!("fy-{name}-{}", g.id)).spawn(f) {
                Ok(h) => lock(&g.threads).push(h),
                Err(e) => {
                    let _ = tx.send(Internal::End(g.clone(), format!("起不了线程：{e}")));
                }
            }
        }
        g.push(&self.hello);
        let _ = tx.send(Internal::Released(g.clone()));

        // 等根进程退出，先不回收；退出后立刻对进程组发 SIGKILL，收后代，删登记，然后才回收
        let at = match tracker.as_mut() {
            Some(t) => t.run(),
            None => {
                reap::wait_exit_no_reap(pid);
                Instant::now()
            }
        };
        {
            let _reaped = lock(&g.reaped);
            reap::sigpg(pid, libc::SIGKILL);
        }
        let track_done = tracker.as_mut().map(|t| t.finish(at));
        drop(tracker);
        // 先删登记、后回收：看门进程说删了才回收。等的时候根进程还是僵尸，进程号还占着
        let status = if !self.unregister(ident) {
            // 没法确认看门进程手里没有它的登记：不回收，见 wait_done
            let _ = g.reaped_at.set(Instant::now());
            "没回收：看门进程可能还拿着登记".to_string()
        } else {
            let mut reaped = lock(&g.reaped);
            let st = child.wait();
            *reaped = true;
            let _ = g.reaped_at.set(Instant::now());
            match st {
                Ok(s) => format!("{s}"),
                Err(e) => format!("回收出错：{e}"),
            }
        };
        g.exited.store(true, Ordering::SeqCst);
        // 让读线程先把话说完：插件回了 hello（比如版本不对）马上退出时，管家要先看到 hello，再看到退出。
        // 后代拿着输出管道不放时读不到结尾，最多等 100 毫秒。
        let t = Instant::now();
        while !g.out_eof.load(Ordering::SeqCst) && t.elapsed() < Duration::from_millis(100) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let status = match track_done {
            Some(d) => format!("{status}；{}", d.line()),
            None => status,
        };
        let _ = tx.send(Internal::Exited(g, at, status));
    }

    /// 删登记（或撤销还没结论的登记），等看门管家说删了。看门管家一定回：看门进程回了「删了」；
    /// 或者它死了、5 秒不回话被杀掉换新的（死了的手里什么都没有）；或者看门进程已经放弃不起了（D5）。
    fn unregister(&self, ident: Ident) -> bool {
        let rx = self.send_done(ident);
        self.wait_done(rx)
    }

    fn send_done(&self, ident: Ident) -> Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.keeper.send(KMsg::Done(ident, tx));
        rx
    }

    /// 返回 true：可以回收了。
    /// 只有看门管家自己出了毛病（卡住超过 6 秒，或者线程没了）才会到点（R2-1）。这时看门进程手里可能还有这个登记，
    /// 不能直接回收：先自己杀掉看门进程、等它退出。2 秒内还没退出（几乎不会：SIGKILL 挡不住）就返回 false，
    /// 根进程不回收、留成僵尸占着进程号，这一代照样算结束（不会永远收不完），只是漏一个僵尸。
    fn wait_done(&self, rx: Receiver<()>) -> bool {
        let Err(e) = rx.recv_timeout(DONE_WAIT) else { return true };
        let gone = self.keeper.kill_watcher(WATCHER_KILL_WAIT);
        let why = if gone {
            format!("看门管家 {} 秒没回删登记（{e:?}），杀了看门进程再回收", DONE_WAIT.as_secs())
        } else {
            format!("看门管家 {} 秒没回删登记（{e:?}），看门进程也杀不掉：不回收，留成僵尸", DONE_WAIT.as_secs())
        };
        crate::log::log(&format!("{} 第 {} 代：{why}", self.g.id, self.g.generation));
        self.g.say(&why);
        gone
    }

    fn spawn_gate(&self) -> std::io::Result<Child> {
        // D1：可执行文件解开软链接后必须还在插件文件夹里
        let dir = self.spec.dir.canonicalize()?;
        let exe = self.spec.exe.canonicalize()?;
        if !exe.starts_with(&dir) {
            return Err(std::io::Error::other(format!("{} 不在插件文件夹里", exe.display())));
        }
        std::fs::create_dir_all(&self.data)?;
        let mut cmd = Command::new(&self.watcher);
        cmd.arg("--gate")
            .arg(&exe)
            .args(&self.spec.args)
            .current_dir(&dir)
            .env("FINYARD_PLUGIN_ID", &self.spec.id)
            .env("FINYARD_PLUGIN_DIR", &dir)
            .env("FINYARD_DATA_DIR", &self.data)
            .env("FINYARD_PROTOCOL", PROTOCOL.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("FINYARD_TEST_")) {
                cmd.env_remove(k);
            }
        }
        // 测试入口：闸门列描述符时第几次调用失败。闸门换成插件之前自己删掉这个变量
        if let Ok(n) = std::env::var("FINYARD_TEST_GATE_LIST_FAIL") {
            cmd.env("FINYARD_GATE_TEST_LIST_FAIL", n);
        }
        // 递描述符的通道：插件那头在子进程里放到 3 号
        let (host_end, plug_end) = finyard_plugin::chan::pair()?;
        let pfd = plug_end.as_raw_fd();
        cmd.env(finyard_plugin::chan::ENV, "3");
        // SAFETY: fork 之后、exec 之前只调 dup2、fcntl。
        unsafe {
            cmd.pre_exec(move || {
                // 本来就在 3 号时 dup2(3, 3) 不清「执行时关闭」，要自己清
                let r = if pfd == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(pfd, 3) };
                if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            });
        }
        let child = cmd.spawn();
        drop(plug_end);
        let child = child?;
        *lock(&self.g.chan) = Some(host_end);
        Ok(child)
    }
}

/// 等 `fd` 可读，或取消。返回 false：取消了。
fn wait_readable(fd: i32, cancel: i32) -> bool {
    let mut fds = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: cancel,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: fds 是有效的数组。
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return fds[1].revents == 0;
    }
}

fn read_some(fd: i32, buf: &mut [u8]) -> isize {
    loop {
        // SAFETY: 读进有效的缓冲。
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return n;
    }
}

/// 读线程只做四件事：切行、查行长、解析 JSON、数配额（C6）。不碰文件，从不因为队列满而停读。
fn read_loop(g: &Arc<Gen>, out: OwnedFd) {
    let tx = &g.ctx.tx;
    let lim = g.ctx.limits;
    let mut buf = vec![0u8; 64 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut skipping = false;
    let mut flooded = false;
    // 读到过 hello：之后转给插件表的要等握手的结论
    let mut said_hello = false;
    let mut tokens = lim.rate_burst as f64;
    let mut last = Instant::now();
    let mut warned: BTreeMap<&'static str, Instant> = BTreeMap::new();
    let mut warn = |code: &'static str| {
        // 同一种每分钟只交一次给管家，免得坏行刷满管家的队列
        if !warned.get(code).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            warned.insert(code, Instant::now());
            let _ = tx.send(Internal::Warn(g.clone(), code));
        }
    };
    loop {
        if !wait_readable(out.as_raw_fd(), g.cancel_r.as_raw_fd()) {
            return;
        }
        let n = read_some(out.as_raw_fd(), &mut buf);
        if n <= 0 {
            let _ = tx.send(Internal::End(g.clone(), "管道关了".into()));
            g.out_eof.store(true, Ordering::SeqCst);
            return;
        }
        let mut rest = &buf[..n as usize];
        while !rest.is_empty() {
            let (chunk, done) = match rest.iter().position(|&c| c == b'\n') {
                Some(i) => (&rest[..i], Some(i + 1)),
                None => (rest, None),
            };
            rest = done.map_or(&[][..], |i| &rest[i..]);
            if !skipping {
                line.extend_from_slice(chunk);
                // 含换行不超过 line_bytes
                if line.len() as u64 + 1 > lim.line_bytes {
                    skipping = true;
                    line = Vec::new();
                    g.drops.long_line.fetch_add(1, Ordering::Relaxed);
                    warn("line");
                }
            }
            if done.is_none() {
                break;
            }
            if skipping {
                skipping = false;
                continue;
            }
            let l = std::mem::take(&mut line);
            // 速率：每一行都算，坏行也算
            let now = Instant::now();
            tokens = (tokens + (now - last).as_secs_f64() * lim.rate_per_sec as f64).min(lim.rate_burst as f64);
            last = now;
            if flooded || g.ending() {
                g.drops.after_end.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            tokens -= 1.0;
            if tokens < 0.0 {
                flooded = true;
                let _ = tx.send(Internal::End(g.clone(), "发得太多".into()));
                continue;
            }
            let v: Value = match serde_json::from_slice(&l) {
                Ok(v) => v,
                Err(_) => {
                    g.drops.bad_json.fetch_add(1, Ordering::Relaxed);
                    warn("type");
                    continue;
                }
            };
            let t = v.get("t").and_then(Value::as_str).unwrap_or("").to_string();
            match t.as_str() {
                "hello" => {
                    let p = v.get("protocol").and_then(Value::as_u64).unwrap_or(0);
                    g.close_check.store(v.get("close_check") == Some(&Value::Bool(true)), Ordering::SeqCst);
                    let _ = tx.send(Internal::Hello(g.clone(), p));
                    said_hello = true;
                    continue;
                }
                "pong" => {
                    if let Some(n) = v.get("n").and_then(Value::as_u64) {
                        let _ = tx.send(Internal::Pong(g.clone(), n));
                    }
                    continue;
                }
                _ => {}
            }
            // 画布的一帧（W2）不进收进队列：读线程经主程序挂的钩子认，核心不碰像素
            if t == "canvas_frame"
                && let Some(hook) = g.ctx.canvas.get()
            {
                if said_hello && !g.shaken.load(Ordering::SeqCst) {
                    g.wait_shake();
                }
                if !g.shaken.load(Ordering::SeqCst) {
                    g.drops.early.fetch_add(1, Ordering::Relaxed);
                    warn("early");
                    continue;
                }
                let Some((over, total)) = g.hold(l.len() + 1) else {
                    g.drops.after_end.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let held = Held {
                    g: g.clone(),
                    sz: l.len() + 1,
                    at: None,
                };
                if !hook(&g.id, g.generation, v, held) {
                    warn("canvas");
                }
                if over {
                    flooded = true;
                    let _ = tx.send(Internal::End(g.clone(), "发得太多".into()));
                } else if total as u64 > lim.inbox_total_bytes {
                    let _ = tx.send(Internal::TotalOver);
                }
                continue;
            }
            let m: PluginMsg = match serde_json::from_value(v) {
                Ok(m) => m,
                Err(_)
                    if !matches!(
                        t.as_str(),
                        "set"
                            | "list"
                            | "ui"
                            | "view_ready"
                            | "confirm"
                            | "notify"
                            | "call"
                            | "sub"
                            | "unsub"
                            | "served"
                            | "emit"
                            | "canvas_size"
                            | "clip"
                            | "close_guard"
                            | "navigate"
                    ) =>
                {
                    g.drops.unknown.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Err(_) => {
                    g.drops.bad_shape.fetch_add(1, Ordering::Relaxed);
                    warn("type");
                    continue;
                }
            };
            // 插件给插件的几种直接交给插件表（P3「走哪条路」），配额照样占着。不带 `to` 的 `call` 照旧排队
            let routed = matches!(
                &m,
                PluginMsg::Sub { .. } | PluginMsg::Unsub { .. } | PluginMsg::Served { .. } | PluginMsg::Emit { .. }
            ) || matches!(&m, PluginMsg::Call { to: Some(_), .. })
                || matches!(&m, PluginMsg::Call { to: None, cap, .. } if cap == PROCS_CAP);
            let route = g.ctx.route.get().filter(|_| routed);
            if let Some(route) = route {
                // 排在 hello 后面的：等管家对 hello 下了结论再看，不靠两个线程谁先跑
                if said_hello && !g.shaken.load(Ordering::SeqCst) {
                    g.wait_shake();
                }
                if !g.shaken.load(Ordering::SeqCst) {
                    g.drops.early.fetch_add(1, Ordering::Relaxed);
                    warn("early");
                    continue;
                }
                let Some((over, total)) = g.hold(l.len() + 1) else {
                    g.drops.after_end.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let at = trace_on().then(mono_ms);
                route(
                    g.id.clone(),
                    g.generation,
                    m,
                    Held {
                        g: g.clone(),
                        sz: l.len() + 1,
                        at,
                    },
                );
                if over {
                    flooded = true;
                    let _ = tx.send(Internal::End(g.clone(), "发得太多".into()));
                } else if total as u64 > lim.inbox_total_bytes {
                    let _ = tx.send(Internal::TotalOver);
                }
                continue;
            }
            let Some((over, total)) = g.enqueue(m, l.len() + 1) else {
                g.drops.after_end.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if over {
                flooded = true;
                let _ = tx.send(Internal::End(g.clone(), "发得太多".into()));
            } else if total as u64 > lim.inbox_total_bytes {
                let _ = tx.send(Internal::TotalOver);
            }
        }
    }
}

/// 写线程：等的东西全在 poll 里——取消、「队列里有东西了」、标准输入可写（D2）。
fn write_loop(g: &Arc<Gen>, stdin: OwnedFd, wake: PipeReader) {
    let mut cur: Option<(Vec<u8>, usize, Option<f64>)> = None;
    let mut broken = false;
    loop {
        if cur.is_none() && !broken {
            let mut ob = lock(&g.outbox);
            if let Some((l, at)) = ob.pop() {
                cur = Some((l, 0, at));
            }
        }
        let mut fds = vec![
            libc::pollfd {
                fd: g.cancel_r.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if cur.is_some() {
            fds.push(libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            });
        }
        // SAFETY: fds 是有效的数组。
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            continue;
        }
        if fds[0].revents != 0 {
            return;
        }
        if fds[1].revents != 0 {
            let mut b = [0u8; 256];
            while read_some(wake.as_raw_fd(), &mut b) > 0 {}
        }
        if fds.len() > 2 && fds[2].revents != 0 {
            let (l, off, at) = cur.as_mut().expect("有才等可写");
            // SAFETY: 写缓冲里有效的字节。描述符是不阻塞的。
            let n = unsafe { libc::write(stdin.as_raw_fd(), l[*off..].as_ptr().cast(), l.len() - *off) };
            if n > 0 {
                *off += n as usize;
                if *off == l.len() {
                    // 核心这一段：发来那一头的读线程读到，到这里整条写进对方管道（P3，只在 FINYARD_TRACE 时）
                    if let Some(t) = at {
                        println!("P2P_CORE ms={:.3}", mono_ms() - *t);
                    }
                    cur = None;
                }
            } else if !matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
                broken = true;
                cur = None;
                let _ = g.ctx.tx.send(Internal::End(g.clone(), "写失败".into()));
            }
        }
    }
}

/// 日志线程：标准错误逐行加时间写进插件日志，一行最多 8192 字节（C5、D8）。
fn log_loop(g: &Arc<Gen>, err: OwnedFd) {
    let max = g.ctx.limits.stderr_line_bytes as usize;
    let mut buf = vec![0u8; 16 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut cut = false;
    loop {
        if !wait_readable(err.as_raw_fd(), g.cancel_r.as_raw_fd()) {
            return;
        }
        let n = read_some(err.as_raw_fd(), &mut buf);
        if n <= 0 {
            if !line.is_empty() {
                g.log.line(&String::from_utf8_lossy(&line));
            }
            return;
        }
        for &c in &buf[..n as usize] {
            if c == b'\n' {
                g.log.line(&String::from_utf8_lossy(&line));
                line.clear();
                cut = false;
            } else if line.len() < max {
                line.push(c);
            } else if !cut {
                cut = true;
            }
        }
    }
}

/// 主程序要收（D5 第一行）：`bye`；1 秒后对还在的组发 SIGTERM；再 1 秒后先冻后杀，共用一个截止。
/// 多个插件一起收时这三步对全部插件同时做。
/// `polite` 为 false：跳过前两步，直接先冻后杀。
fn stop_many(gens: &[Arc<Gen>], ctx: &Arc<Ctx>, polite: bool) {
    let gone = |gens: &[Arc<Gen>]| gens.iter().all(|g| g.exited.load(Ordering::SeqCst));
    let wait = |d: Duration| {
        let t = Instant::now();
        while t.elapsed() < d && !gone(gens) {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if polite {
        for g in gens {
            g.push(&HostMsg::Bye);
        }
        wait(BYE_WAIT);
        for g in gens.iter().filter(|g| !g.exited.load(Ordering::SeqCst)) {
            if let Some(r) = g.signal_group(libc::SIGTERM) {
                g.say(&format!("1 秒没退，对进程组发 SIGTERM：{r:?}"));
            }
        }
        wait(TERM_WAIT);
    }
    let rest: Vec<&Arc<Gen>> = gens.iter().filter(|g| !g.exited.load(Ordering::SeqCst) && g.ident.get().is_some()).collect();
    if rest.is_empty() {
        return;
    }
    if let Some(d) = test_stop_pause() {
        std::thread::sleep(d);
    }
    // 拿着每一代的回收锁：先冻后杀期间根进程不会被回收，进程号不会被别人重用
    let guards: Vec<MutexGuard<bool>> = rest.iter().map(|g| lock(&g.reaped)).collect();
    let roots: Vec<Ident> = rest
        .iter()
        .zip(&guards)
        .filter(|(_, r)| !***r)
        .filter_map(|(g, _)| g.ident.get().copied())
        .collect();
    if roots.is_empty() {
        return; // 都已经回收了：进程号可能已经转手，什么都不能碰
    }
    let report = reap::reap_all(&roots, Instant::now() + keeper::REAP_BUDGET);
    drop(guards);
    for g in &rest {
        g.say(&format!("先冻后杀：{}", report.line()));
    }
    (ctx.events)(Event::Reaped {
        ids: rest.iter().map(|g| g.id.clone()).collect(),
        report,
    });
}

/// 回收线程（D2）：每 100 毫秒看一遍，哪个线程结束了就收哪个，从不在没结束的线程上等。
fn reaper(list: Arc<Mutex<Vec<Arc<Gen>>>>, ctx: Arc<Ctx>) {
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let gens = lock(&list).clone();
        for g in &gens {
            let mut ths = lock(&g.threads);
            let (done, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *ths).into_iter().partition(|h| h.is_finished());
            *ths = rest;
            for h in done {
                let _ = h.join();
            }
            if ths.is_empty() {
                drop(ths);
                lock(&list).retain(|x| !Arc::ptr_eq(x, g));
            } else if g.reaped_at.get().is_some_and(|t| t.elapsed() > STUCK_AFTER) && !g.stuck.swap(true, Ordering::SeqCst) {
                ctx.stuck.fetch_add(1, Ordering::Relaxed);
                g.say("THREAD_STUCK：根进程回收 3 秒后还有线程没结束");
                (ctx.events)(Event::ThreadStuck {
                    id: g.id.clone(),
                    generation: g.generation,
                });
            }
        }
    }
}

/// `FINYARD_TRACE=1` 时打开的计时（进程起来时读一次）。
fn trace_on() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var_os("FINYARD_TRACE").is_some_and(|v| v == "1"))
}

/// 测试入口（F1）：`FINYARD_TEST_*` 只在测试里设，进程起来时读一次。
fn test_ms(key: &str) -> Option<Duration> {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).map(Duration::from_millis)
}

/// 先冻后杀拿回收锁之前停这么久（R2-2 的先后：这期间根进程自己退出、被回收）。
fn test_stop_pause() -> Option<Duration> {
    static D: OnceLock<Option<Duration>> = OnceLock::new();
    *D.get_or_init(|| test_ms("FINYARD_TEST_STOP_PAUSE_MS"))
}

/// 心跳定时器判出状态变化以后、交给管家之前停这么久。
fn test_tick_pause() -> Option<Duration> {
    static D: OnceLock<Option<Duration>> = OnceLock::new();
    *D.get_or_init(|| test_ms("FINYARD_TEST_TICK_PAUSE_MS"))
}

/// 管家握手时，发完 `Handshake`、标「握手完」之前停这么久。
fn test_hello_pause() -> Option<Duration> {
    static D: OnceLock<Option<Duration>> = OnceLock::new();
    *D.get_or_init(|| test_ms("FINYARD_TEST_HELLO_PAUSE_MS"))
}

/// 管家处理「合计超了」之前停这么久，让后面的「合计超了」排起来。
fn test_total_over_delay() -> Option<Duration> {
    static D: OnceLock<Option<Duration>> = OnceLock::new();
    *D.get_or_init(|| test_ms("FINYARD_TEST_TOTAL_OVER_DELAY_MS"))
}

/// 前几次起收尾线程假装起不来。
fn test_stopper_fail() -> bool {
    static N: OnceLock<AtomicUsize> = OnceLock::new();
    let n = N.get_or_init(|| AtomicUsize::new(std::env::var("FINYARD_TEST_STOPPER_FAIL").ok().and_then(|v| v.parse().ok()).unwrap_or(0)));
    n.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    type Hook = RefCell<Option<Box<dyn FnMut()>>>;

    thread_local! {
        /// 读线程放进收进队列、放开锁以后马上调它：测试在这里插一步「界面线程取走」，造出3-2 的先后
        pub(super) static AFTER_ENQUEUE: Hook = RefCell::new(None);
        /// （C4）：放进队列以后、加合计以前
        pub(super) static BEFORE_ADD: Hook = RefCell::new(None);
        /// （T1）：拿收进队列的锁以前（错的写法在这之前看结束）
        pub(super) static BEFORE_LOCK: Hook = RefCell::new(None);
    }

    pub(super) fn run(h: &'static std::thread::LocalKey<Hook>) {
        h.with(|f| {
            if let Some(f) = f.borrow_mut().as_mut() {
                f()
            }
        });
    }

    /// 照 mark_end 的做法：先标结束，再拿收进队列的锁清空、减合计。
    fn end_and_clear(host: &Host, g: &Gen) {
        *lock(&g.end) = Some(Ending { reason: "测试".into() });
        let mut ib = lock(&g.inbox);
        host.ctx.total_inbox.fetch_sub(ib.bytes, Ordering::Relaxed);
        *ib = Inbox::default();
    }

    /// （C4）：读线程放进队列以后、加合计以前停 5 毫秒（钩子），另一个线程一直在取。
    /// 加合计在锁里，取的线程等着锁，合计不会先减后加、减成回绕的大数；最后是 0。
    #[test]
    fn total_never_wraps_with_concurrent_pop() {
        use std::sync::atomic::AtomicBool;
        let (host, g, _rx) = rig();
        let (stop, wrapped) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let popper = {
            let (host, stop, wrapped) = (host.clone(), stop.clone(), wrapped.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if host.pop_msg().is_some() && host.ctx.total_inbox.load(Ordering::SeqCst) > usize::MAX / 2 {
                        wrapped.store(true, Ordering::SeqCst);
                    }
                }
            })
        };
        BEFORE_ADD.with(|f| *f.borrow_mut() = Some(Box::new(|| std::thread::sleep(Duration::from_millis(5)))));
        for _ in 0..40 {
            assert!(g.enqueue(msg(), 500).is_some());
        }
        BEFORE_ADD.with(|f| f.borrow_mut().take());
        let end = Instant::now() + Duration::from_secs(2);
        while !lock(&g.inbox).q.is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::SeqCst);
        popper.join().unwrap();
        assert!(lock(&g.inbox).q.is_empty(), "2 秒没取完");
        assert!(!wrapped.load(Ordering::SeqCst), "取走以后合计回绕了");
        assert_eq!(host.ctx.total_inbox.load(Ordering::SeqCst), 0);
    }

    /// （C5）、（T1）：读线程拿收进队列的锁以前停住（钩子），另一个线程这时标结束、清空，清完钩子才放行。
    /// 看结束在锁里：拿到锁看到已经在结束，不放进去，合计不留残值，队列是空的。
    /// 把看结束挪到锁外（钩子前面），这时看到的是「没在结束」，清空以后照样放进去：合计留 1000，队列里有一条。
    #[test]
    fn end_during_enqueue_leaves_nothing() {
        use std::sync::atomic::AtomicBool;
        let (host, g, _rx) = rig();
        let (checked, cleared) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let ender = {
            let (host, g, checked, cleared) = (host.clone(), g.clone(), checked.clone(), cleared.clone());
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(2);
                while !checked.load(Ordering::SeqCst) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(1));
                }
                end_and_clear(&host, &g);
                cleared.store(true, Ordering::SeqCst);
            })
        };
        let (c2, d2) = (checked.clone(), cleared.clone());
        BEFORE_LOCK.with(|f| {
            *f.borrow_mut() = Some(Box::new(move || {
                c2.store(true, Ordering::SeqCst);
                let end = Instant::now() + Duration::from_secs(2);
                while !d2.load(Ordering::SeqCst) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }))
        });
        let r = g.enqueue(msg(), 1000);
        BEFORE_LOCK.with(|f| f.borrow_mut().take());
        ender.join().unwrap();
        assert!(checked.load(Ordering::SeqCst) && cleared.load(Ordering::SeqCst), "没造出先后");
        assert!(r.is_none(), "拿锁时已经在结束，不该放进去");
        assert_eq!(host.ctx.total_inbox.load(Ordering::SeqCst), 0, "合计留了残值");
        assert!(lock(&g.inbox).q.is_empty(), "清空以后队列里还有");
    }

    fn rig() -> (Host, Arc<Gen>, Receiver<Internal>) {
        let (tx, rx) = mpsc::channel();
        let ctx = Arc::new(Ctx {
            tx,
            events: Arc::new(|_| {}),
            live: Mutex::default(),
            rr: AtomicUsize::new(0),
            total_inbox: AtomicUsize::new(0),
            stuck: AtomicUsize::new(0),
            limits: Limits::DEFAULT,
            route: OnceLock::new(),
            canvas: OnceLock::new(),
        });
        let log = Arc::new(Rotating::new(
            std::env::temp_dir().join(format!("fy-host-unit-{}.log", std::process::id())),
            1 << 20,
        ));
        let g = Arc::new(Gen::new("t", 1, log, ctx.clone(), 0).unwrap());
        g.shaken.store(true, Ordering::SeqCst);
        lock(&ctx.live).push(g.clone());
        (Host { ctx }, g, rx)
    }

    fn msg() -> PluginMsg {
        PluginMsg::ViewReady { view: 1 }
    }

    /// 等另一个线程进到 `IN_SLOW`（慢写盘的钩子）。
    fn wait_slow() {
        let end = Instant::now() + Duration::from_secs(5);
        while !crate::log::tests::IN_SLOW.load(Ordering::SeqCst) {
            assert!(Instant::now() < end, "慢线程 5 秒没进到写盘");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// r2-q5-7（`mark_end`）：插件日志写得慢 500 毫秒时，又一次转入结束不能拿着 `g.end` 等日志，
    /// 界面线程查这一代（`send`、`tick`、`pop_msg` 都查 `ending()`）不超过 5 毫秒。
    #[test]
    fn repeat_end_does_not_hold_end_while_logging() {
        let (host, g, _rx) = rig();
        g.released.set(Instant::now()).unwrap();
        assert!(g.begin_end("第一次"));
        let slow = {
            let g = g.clone();
            std::thread::spawn(move || {
                crate::log::tests::SLOW_MS.with(|s| s.set(500));
                g.say("慢的一行");
            })
        };
        wait_slow();
        let again = {
            let g = g.clone();
            std::thread::spawn(move || assert!(!g.begin_end("第二次")))
        };
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        host.send("t", 1, &HostMsg::Ping { n: 1 });
        let took = t0.elapsed();
        slow.join().unwrap();
        again.join().unwrap();
        assert!(took < Duration::from_millis(5), "界面线程等了 {took:?}");
    }

    /// r2-q5-7（`live_gen`）：一代的 `g.end` 被拿着 500 毫秒时，有线程在查它；
    /// 界面线程给另一个插件 `send` 不能跟着在 `ctx.live` 上等，不超过 5 毫秒。
    #[test]
    fn live_gen_does_not_hold_live_while_checking_end() {
        let (host, g, _rx) = rig();
        g.released.set(Instant::now()).unwrap();
        let log = Arc::new(Rotating::new(
            std::env::temp_dir().join(format!("fy-host-unit2-{}.log", std::process::id())),
            1 << 20,
        ));
        let g2 = Arc::new(Gen::new("u", 1, log, host.ctx.clone(), 0).unwrap());
        g2.released.set(Instant::now()).unwrap();
        lock(&host.ctx.live).push(g2.clone());
        let (held_tx, held_rx) = mpsc::channel();
        let holder = {
            let g = g.clone();
            std::thread::spawn(move || {
                let _e = lock(&g.end);
                held_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(500));
            })
        };
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let checker = {
            let host = host.clone();
            std::thread::spawn(move || host.alive("t", 1))
        };
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        host.send("u", 1, &HostMsg::Ping { n: 1 });
        let took = t0.elapsed();
        holder.join().unwrap();
        assert!(checker.join().unwrap());
        assert!(took < Duration::from_millis(5), "界面线程等了 {took:?}");
    }

    /// 1-5：这一代转入结束、收进队列清空以后，读线程再来一条不收，合计不留残值。
    #[test]
    fn enqueue_after_end_is_refused() {
        let (host, g, _rx) = rig();
        assert!(g.enqueue(msg(), 100).is_some());
        // 照 mark_end 的做法：先标结束，再清空、减合计
        *lock(&g.end) = Some(Ending { reason: "测试".into() });
        {
            let mut ib = lock(&g.inbox);
            host.ctx.total_inbox.fetch_sub(ib.bytes, Ordering::Relaxed);
            *ib = Inbox::default();
        }
        // 读线程在结束之前查过 ending()，现在才放进来
        assert!(g.enqueue(msg(), 1000).is_none());
        assert_eq!(host.ctx.total_inbox.load(Ordering::Relaxed), 0, "合计留了残值");
        assert!(lock(&g.inbox).q.is_empty());
    }

    /// 3-2：放进去以后、读线程还没往下走，界面线程就把它取走了：合计不能被减成负的（回绕成很大的数）。
    #[test]
    fn total_never_wraps_when_popped_right_after_enqueue() {
        let (host, g, _rx) = rig();
        let seen: Rc<RefCell<Vec<usize>>> = Rc::default();
        let (h2, s2) = (host.clone(), seen.clone());
        AFTER_ENQUEUE.with(|f| {
            *f.borrow_mut() = Some(Box::new(move || {
                assert!(h2.pop_msg().is_some());
                s2.borrow_mut().push(h2.ctx.total_inbox.load(Ordering::Relaxed));
            }))
        });
        for _ in 0..3 {
            let (_, total) = g.enqueue(msg(), 500).unwrap();
            assert_eq!(total, 500);
        }
        AFTER_ENQUEUE.with(|f| f.borrow_mut().take());
        assert_eq!(*seen.borrow(), [0, 0, 0], "取走以后合计回绕了");
        assert_eq!(host.ctx.total_inbox.load(Ordering::Relaxed), 0);
    }

    /// 1-8：一直不回 pong，还没回的 ping 记录有上限；判没响应用的最早时刻不变；回了以后照常清掉。
    #[test]
    fn outstanding_pings_are_capped() {
        let mut p = Ping::default();
        let t0 = Instant::now();
        for i in 0..10_000u64 {
            p.seq += 1;
            p.sent(p.seq, t0 + Duration::from_secs(i));
        }
        assert!(p.outstanding.len() <= PING_KEEP, "记了 {} 条", p.outstanding.len());
        assert_eq!(p.outstanding.front().unwrap().1, t0, "最早一个没回的时刻变了");
        // 回了最近之前的一个：剩下最新那一条，时刻是它自己的
        assert!(p.acked(9_999));
        assert_eq!(p.outstanding.len(), 1);
        assert_eq!(p.outstanding[0], (10_000, t0 + Duration::from_secs(9_999)));
        assert!(!p.acked(9_999), "重复的 pong 不算");
        assert!(!p.acked(10_001), "没发过的号不算");
        assert!(p.acked(10_000));
        assert!(p.outstanding.is_empty());
    }
}
