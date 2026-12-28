//! 看门管家（D1、D5）：起看门进程、登记、删登记、看门进程死了重起并重新登记。
//!
//! 一个线程，用 `poll` 同时等三样：别人交来的请求、看门进程的回话、往看门进程的管道写得进去。
//! 写是不阻塞的（REVIEW-3 第 1 条）：看门进程不读、管道满了，没写出去的留在缓冲里，
//! 线程照样处理期限和取消，每个登记照样到点得到结论。
use crate::reap::{self, Ident};
use std::collections::{BTreeMap, VecDeque};
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 登记确认最多等 250 毫秒，从登记发出和看门进程报到里较晚的那个算起（D1）。
pub const REG_TIMEOUT: Duration = Duration::from_millis(250);
/// 看门进程从起到报到最多等 5 秒（D1）。
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 共用一个截止的清理（D5）。
pub const REAP_BUDGET: Duration = Duration::from_millis(500);
const MAX_DEATHS: usize = 3;
const DEATH_WINDOW: Duration = Duration::from_secs(60);

pub type RegReply = Result<(), String>;

pub(crate) enum KMsg {
    /// 登记一个闸门进程；结论（确认、错误、超时、看门进程起不来）一定送回 `reply`。
    Reg(Ident, Sender<RegReply>),
    /// 删登记，或撤销还没结论的登记。根进程还没回收时发。
    /// 看门进程回话说删了（或者它已经死了、手里什么都没有）以后，往第二样里送一个 `()`（D5「先删登记、后回收」）。
    Done(Ident, Sender<()>),
    /// 脱离的后代：登记（进程号，唯一编号）。不等确认，确认了记进 `dconfirmed`。
    DReg(i32, u64),
    /// 删脱离的后代的登记（确认它已经没了才发）。
    DDone(i32, u64),
    Shutdown,
}

/// 看门管家报出来的事。
#[derive(Debug, Clone)]
pub enum WatcherEvent {
    Spawned {
        wgen: u64,
        pid: i32,
    },
    /// 报到。`ms`：从起到报到。
    Ready {
        wgen: u64,
        pid: i32,
        ms: f64,
    },
    Down {
        wgen: u64,
        why: String,
    },
    /// 死后重起、已确认的登记全部重新确认完。`ms`：从发现死了到重新登记完。
    Up {
        wgen: u64,
        regs: usize,
        ms: f64,
    },
    /// 60 秒内死了 3 次，不再起。已经在跑的插件照常跑，但主程序被强杀时收不掉。
    GaveUp {
        unwatched: usize,
    },
    /// 新看门进程没接管这些登记。主程序收到以后对它们一起做先冻后杀（共用一个截止），
    /// 拿着各代的回收锁做（R2-2）：清理期间根进程不会被回收、进程号不会被转手。
    Unwatched(Vec<Ident>),
    Exited,
}

/// 当前这一个看门进程的进程号：起了、还没被管家回收的那个（R2-1）。
/// 管家回收它、别人杀它都拿这把锁，所以锁里看到的进程号一定还是它，杀它不会杀错。
type Slot = Arc<Mutex<Option<i32>>>;

fn slot_lock(s: &Slot) -> MutexGuard<'_, Option<i32>> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// 看门进程确认接管了的脱离的后代：（进程号，唯一编号）。
type DConfirmed = Arc<Mutex<std::collections::BTreeSet<(i32, u64)>>>;

#[derive(Clone)]
pub(crate) struct KeeperHandle {
    tx: Sender<KMsg>,
    wake: Arc<PipeWriter>,
    slot: Slot,
    dconfirmed: DConfirmed,
}

impl KeeperHandle {
    /// 看门进程确认接管了这个脱离的后代没有。
    pub(crate) fn dconfirmed(&self, pid: i32, uid: u64) -> bool {
        self.dconfirmed.lock().unwrap_or_else(|e| e.into_inner()).contains(&(pid, uid))
    }

    pub(crate) fn send(&self, m: KMsg) {
        if self.tx.send(m).is_ok() {
            let _ = (&*self.wake).write(&[1]);
        }
    }

    /// 看门管家到点没回「删了」（R2-1：它自己卡住了，或者线程已经没了）：直接杀掉当前的看门进程，
    /// 等它退出（不回收，管家醒来自己回收），最多等 `limit`。
    /// 返回 true：看门进程已经不在了，或者本来就没有，它手里不会再有任何登记，根进程可以回收。
    /// 拿锁也算进 `limit`：管家拿着锁卡住时到点拿不到，也返回 false。
    pub(crate) fn kill_watcher(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let s = loop {
            match self.slot.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
                Err(std::sync::TryLockError::WouldBlock) => {
                    crate::log::log(&format!("看门管家没回删登记：{} 秒内拿不到看门进程号的锁（管家拿着锁卡住了）", limit.as_secs()));
                    return false;
                }
            }
        };
        let Some(pid) = *s else { return true };
        // 拿着锁：管家回收不了它，进程号还是它的
        reap::sig(pid, libc::SIGKILL);
        let ok = reap::exited_by(pid, end);
        crate::log::log(&format!(
            "看门管家没回删登记：杀了看门进程 {pid}，{}",
            if ok { "已退出" } else { "到点还没退出" }
        ));
        ok
    }
}

pub(crate) fn start(exe: PathBuf, log: PathBuf, sink: impl Fn(WatcherEvent) + Send + Sync + 'static) -> std::io::Result<KeeperHandle> {
    let (wake_r, wake_w) = std::io::pipe()?;
    set_nonblock(wake_w.as_fd())?;
    set_nonblock(wake_r.as_fd())?;
    let (tx, rx) = mpsc::channel();
    let slot = Slot::default();
    let dconfirmed = DConfirmed::default();
    let mut k = Keeper {
        slot: slot.clone(),
        dregs: BTreeMap::new(),
        dconfirmed: dconfirmed.clone(),
        exe,
        log,
        sink: Arc::new(sink),
        wgen: 0,
        w: None,
        regs: BTreeMap::new(),
        waiting: BTreeMap::new(),
        acks: vec![],
        deaths: VecDeque::new(),
        down_since: None,
        gave_up: false,
        fill: std::env::var("FINYARD_TEST_WATCHER_FILL").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
    };
    k.spawn();
    std::thread::Builder::new().name("finyard-keeper".into()).spawn(move || k.run(rx, wake_r))?;
    Ok(KeeperHandle {
        tx,
        wake: Arc::new(wake_w),
        slot,
        dconfirmed,
    })
}

pub(crate) fn set_nonblock(fd: std::os::fd::BorrowedFd) -> std::io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: 只是改文件状态标志。
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

enum Wait {
    New(Sender<RegReply>),
    Rereg,
}

struct Waiting {
    id: Ident,
    kind: Wait,
    /// None：还没写给看门进程（它还没报到）
    deadline: Option<Instant>,
}

struct Watcher {
    child: Child,
    input: OwnedFd,
    output: OwnedFd,
    rbuf: Vec<u8>,
    obuf: Vec<u8>,
    /// 写缓冲从什么时候起一直没清空
    stuck_since: Option<Instant>,
    spawned: Instant,
    ready: bool,
    /// 写给它的 `done` 有几行、它回了几行（它每一行 `done` 都按顺序回一行）
    dones_sent: u64,
    dones_got: u64,
}

struct Keeper {
    slot: Slot,
    /// 脱离的后代的登记：（进程号，唯一编号）。看门进程重起时和插件的登记一起重发（D5）
    dregs: BTreeMap<(i32, u64), ()>,
    dconfirmed: DConfirmed,
    exe: PathBuf,
    log: PathBuf,
    sink: Arc<dyn Fn(WatcherEvent) + Send + Sync>,
    wgen: u64,
    w: Option<Watcher>,
    /// 当前看门进程已确认接管的
    regs: BTreeMap<i32, Ident>,
    waiting: BTreeMap<i32, Waiting>,
    /// 等看门进程回「删了」的：第几行 `done`、回给谁、到点
    acks: Vec<(u64, Sender<()>, Instant)>,
    deaths: VecDeque<Instant>,
    down_since: Option<Instant>,
    gave_up: bool,
    /// 测试入口：报到后先往管道里写这么多字节的空行，用来填满管道
    fill: usize,
}

enum Io {
    Wake,
    Out,
    In,
}

impl Keeper {
    fn spawn(&mut self) {
        let r = Command::new(&self.exe)
            .arg("--watch")
            .arg(&self.log)
            .env("FINYARD_WATCHER_GEN", self.wgen.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0) // 自己一个进程组：终端的 Ctrl-C 打不到它
            .spawn();
        let mut child = match r {
            Ok(c) => c,
            Err(e) => {
                crate::log::log(&format!("看门进程起不来：{e}"));
                self.died(&format!("起不来：{e}"));
                return;
            }
        };
        let input: OwnedFd = child.stdin.take().expect("piped").into();
        let output: OwnedFd = child.stdout.take().expect("piped").into();
        if set_nonblock(input.as_fd()).and(set_nonblock(output.as_fd())).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            self.died("设不了不阻塞");
            return;
        }
        *slot_lock(&self.slot) = Some(child.id() as i32);
        (self.sink)(WatcherEvent::Spawned {
            wgen: self.wgen,
            pid: child.id() as i32,
        });
        self.w = Some(Watcher {
            child,
            input,
            output,
            rbuf: Vec::new(),
            obuf: Vec::new(),
            stuck_since: None,
            spawned: Instant::now(),
            ready: false,
            dones_sent: 0,
            dones_got: 0,
        });
    }

    fn run(mut self, rx: Receiver<KMsg>, wake: PipeReader) {
        let mut shutdown = false;
        loop {
            let now = Instant::now();
            if self.w.as_ref().is_some_and(|w| !w.ready && now >= w.spawned + READY_TIMEOUT) {
                self.died("到点没报到");
                continue;
            }
            // 活着但不读：主程序死的时候它也不会知道，「有人看着」是假的。和不报到一样算死一次
            if self.w.as_ref().is_some_and(|w| w.stuck_since.is_some_and(|t| now >= t + READY_TIMEOUT)) {
                self.died("5 秒不读");
                continue;
            }
            // 读着、却一直不回「删了」：和不读一样，有人看着是假的。杀掉以后它手里什么都没有，等着的都能回收
            if self.acks.iter().any(|a| now >= a.2) {
                self.died("删登记 5 秒没回话");
                continue;
            }
            self.expire(now);
            if shutdown && self.waiting.is_empty() && self.acks.is_empty() {
                return self.exit();
            }
            let mut fds = vec![pfd(wake.as_raw_fd(), libc::POLLIN)];
            let mut which = vec![Io::Wake];
            if let Some(w) = &self.w {
                fds.push(pfd(w.output.as_raw_fd(), libc::POLLIN));
                which.push(Io::Out);
                if w.ready && !w.obuf.is_empty() {
                    fds.push(pfd(w.input.as_raw_fd(), libc::POLLOUT));
                    which.push(Io::In);
                }
            }
            let timeout = self.next_deadline().map_or(-1, |d| ms_until(d, now));
            // SAFETY: fds 是有效的 pollfd 数组。
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if n <= 0 {
                continue;
            }
            for (f, io) in fds.iter().zip(which) {
                if f.revents == 0 {
                    continue;
                }
                match io {
                    Io::Wake => {
                        let mut b = [0u8; 64];
                        while (&wake).read(&mut b).is_ok_and(|n| n > 0) {}
                        while let Ok(m) = rx.try_recv() {
                            match m {
                                KMsg::Reg(id, reply) => self.reg(id, reply),
                                KMsg::Done(id, ack) => {
                                    if let Some(d) = test_done_pause() {
                                        std::thread::sleep(d);
                                    }
                                    self.done(id, ack)
                                }
                                KMsg::DReg(pid, uid) => {
                                    self.dregs.insert((pid, uid), ());
                                    self.write(&format!("dreg {pid} {uid}\n"));
                                }
                                KMsg::DDone(pid, uid) => {
                                    if self.dregs.remove(&(pid, uid)).is_some() {
                                        self.dconfirmed.lock().unwrap_or_else(|e| e.into_inner()).remove(&(pid, uid));
                                        self.write(&format!("ddone {pid} {uid}\n"));
                                    }
                                }
                                KMsg::Shutdown => shutdown = true,
                            }
                        }
                    }
                    Io::Out => self.read_watcher(),
                    Io::In => self.flush(),
                }
            }
        }
    }

    fn exit(mut self) {
        // 登记都已删掉：关掉它的输入，它读到结尾直接退出。最多等 1 秒，不然杀掉（还没回收，不会杀错）。
        if let Some(Watcher { child, input, .. }) = self.w.take() {
            drop(input);
            // 只看不回收：回收要拿着进程号的锁做（R2-1）
            reap::exited_by(child.id() as i32, Instant::now() + Duration::from_secs(1));
            self.reap_watcher(child);
        }
        (self.sink)(WatcherEvent::Exited);
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.waiting
            .values()
            .filter_map(|w| w.deadline)
            .chain(self.w.as_ref().filter(|w| !w.ready).map(|w| w.spawned + READY_TIMEOUT))
            .chain(self.w.as_ref().and_then(|w| w.stuck_since).map(|t| t + READY_TIMEOUT))
            .chain(self.acks.iter().map(|a| a.2))
            .min()
    }

    fn reg(&mut self, id: Ident, reply: Sender<RegReply>) {
        if self.gave_up {
            let _ = reply.send(Err("看门进程起不来".into()));
            return;
        }
        self.waiting.insert(
            id.pid,
            Waiting {
                id,
                kind: Wait::New(reply),
                deadline: None,
            },
        );
        self.send_waiting();
    }

    /// 删登记或撤销（D1 第 4 步）：删掉等确认的记录，之后到的确认找不到它，不放行。
    fn done(&mut self, id: Ident, ack: Sender<()>) {
        if let Some(Waiting { kind: Wait::New(reply), .. }) = self.waiting.remove(&id.pid) {
            let _ = reply.send(Err("已撤销".into()));
        }
        self.regs.remove(&id.pid);
        match self.queue_done(&id) {
            // 先记下等回话，再写：写失败当场算死，`died` 会回掉它
            Some(n) => {
                self.acks.push((n, ack, Instant::now() + READY_TIMEOUT));
                self.flush();
            }
            // 没报到的、没有的看门进程手里没有登记（登记只发给报到了的），当场就算删了
            None => {
                let _ = ack.send(());
            }
        }
        self.maybe_up();
    }

    /// 一行 `done` 放进写缓冲，返回它是第几行。看门进程没报到：不写，返回 None。
    fn queue_done(&mut self, id: &Ident) -> Option<u64> {
        let w = self.w.as_mut().filter(|w| w.ready)?;
        w.obuf.extend_from_slice(format!("done {} {}\n", id.pid, id.start_us).as_bytes());
        w.dones_sent += 1;
        Some(w.dones_sent)
    }

    /// 只写给已报到的看门进程；还没报到的那个之后会收到重发的登记。
    fn write(&mut self, line: &str) {
        if let Some(w) = self.w.as_mut().filter(|w| w.ready) {
            w.obuf.extend_from_slice(line.as_bytes());
        }
        self.flush();
    }

    fn flush(&mut self) {
        let Some(w) = self.w.as_mut() else { return };
        while !w.obuf.is_empty() {
            // SAFETY: 写缓冲里有效的字节。描述符是不阻塞的。
            let n = unsafe { libc::write(w.input.as_raw_fd(), w.obuf.as_ptr().cast(), w.obuf.len()) };
            if n > 0 {
                w.obuf.drain(..n as usize);
                continue;
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EAGAIN) => {
                    w.stuck_since.get_or_insert_with(Instant::now);
                    return;
                }
                Some(libc::EINTR) => continue,
                _ => return self.died(&format!("写失败：{e}")),
            }
        }
        w.stuck_since = None;
    }

    /// 报到之后，把还没发出的登记发出去，各自从这一刻起算 250 毫秒。
    fn send_waiting(&mut self) {
        if !self.w.as_ref().is_some_and(|w| w.ready) {
            return;
        }
        let now = Instant::now();
        let mut lines = String::new();
        for w in self.waiting.values_mut().filter(|w| w.deadline.is_none()) {
            lines += &format!("reg {} {}\n", w.id.pid, w.id.start_us);
            w.deadline = Some(now + REG_TIMEOUT);
        }
        self.write(&lines);
    }

    /// 刚报到的看门进程：脱离的后代的登记全部重发（死了的那个手里的跟着没了）。
    fn send_dregs(&mut self) {
        self.dconfirmed.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let lines: String = self.dregs.keys().map(|(p, u)| format!("dreg {p} {u}\n")).collect();
        if !lines.is_empty() {
            self.write(&lines);
        }
    }

    fn expire(&mut self, now: Instant) {
        let late: Vec<i32> = self
            .waiting
            .iter()
            .filter(|(_, w)| w.deadline.is_some_and(|d| now >= d))
            .map(|(&p, _)| p)
            .collect();
        let mut failed = vec![];
        let wgen = self.wgen;
        for pid in late {
            // 中途写失败、看门进程算死了一次：剩下的已经交给重起的那条路（截止清掉了，
            // 或者放弃时已经回了结论），这里不再动
            if self.wgen != wgen {
                break;
            }
            let Some(w) = self.waiting.remove(&pid) else { continue };
            self.queue_done(&w.id);
            self.flush();
            match w.kind {
                Wait::New(reply) => {
                    let _ = reply.send(Err("超时".into()));
                }
                Wait::Rereg => failed.push(w.id),
            }
        }
        self.rereg_failed(failed);
        self.maybe_up();
    }

    /// 新看门进程没接管（D5）：不能只记日志。交给主程序：同一批失败的根共用一次先冻后杀（REVIEW-3 第 2 条）。
    /// 这里只有身份，没有回收锁；自己清理的话，清理开始前根进程可能已经被回收、进程号被转手（R2-2）。
    fn rereg_failed(&mut self, ids: Vec<Ident>) {
        if !ids.is_empty() {
            (self.sink)(WatcherEvent::Unwatched(ids));
        }
    }

    fn read_watcher(&mut self) {
        let mut eof = false;
        let wgen = self.wgen;
        if let Some(d) = test_read_delay() {
            std::thread::sleep(d);
        }
        if let Some(w) = self.w.as_mut() {
            let mut b = [0u8; 4096];
            loop {
                // SAFETY: 读进有效的缓冲。描述符是不阻塞的。
                let n = unsafe { libc::read(w.output.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
                if n > 0 {
                    w.rbuf.extend_from_slice(&b[..n as usize]);
                    continue;
                }
                if n == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN) {
                    eof = true;
                }
                break;
            }
        }
        let lines: Vec<String> = match self.w.as_mut() {
            Some(w) => {
                let end = w.rbuf.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
                let done: Vec<u8> = w.rbuf.drain(..end).collect();
                String::from_utf8_lossy(&done).lines().map(str::to_string).collect()
            }
            None => vec![],
        };
        let mut failed = vec![];
        for line in lines {
            // 处理报到时往它那儿写失败，已经算死了一次、换了新的
            // 剩下的行和这次的结尾都是旧的那个的，不再算到新的头上
            if self.wgen != wgen {
                break;
            }
            self.answer(&line, &mut failed);
        }
        self.rereg_failed(failed);
        self.maybe_up();
        if eof && self.wgen == wgen {
            self.died("读到结尾");
        }
    }

    /// 只会是当前这一代看门进程的回话：旧一代的管道随它一起丢掉了。
    fn answer(&mut self, line: &str, failed: &mut Vec<Ident>) {
        if line == "ready" {
            let Some(w) = self.w.as_mut() else { return };
            if w.ready {
                return; // 重复的报到不重置已发登记的截止
            }
            w.ready = true;
            let (pid, ms) = (w.child.id() as i32, w.spawned.elapsed().as_secs_f64() * 1e3);
            if self.fill > 0 {
                let pad = "\n".repeat(self.fill);
                w.obuf.extend_from_slice(pad.as_bytes());
            }
            (self.sink)(WatcherEvent::Ready { wgen: self.wgen, pid, ms });
            self.send_waiting();
            self.send_dregs();
            return;
        }
        let w: Vec<&str> = line.split_whitespace().collect();
        // 脱离的后代：ok d <进程号> <编号>、err d …、done d …
        if w.get(1) == Some(&"d") {
            let id = w.get(2).and_then(|p| p.parse::<i32>().ok()).zip(w.get(3).and_then(|u| u.parse::<u64>().ok()));
            match (w[0], id) {
                ("ok", Some(k)) if self.dregs.contains_key(&k) => {
                    self.dconfirmed.lock().unwrap_or_else(|e| e.into_inner()).insert(k);
                }
                ("err", Some(k)) => crate::log::log(&format!("看门进程没接管脱离的后代 {} {}：{line}", k.0, k.1)),
                _ => {}
            }
            return;
        }
        if w.first() == Some(&"done") {
            // 它按顺序回每一行 done：回到第几行，第几行以前写的就都删了
            let Some(cur) = self.w.as_mut() else { return };
            cur.dones_got += 1;
            let got = cur.dones_got;
            for (_, ack, _) in self.acks.extract_if(.., |a| a.0 <= got) {
                let _ = ack.send(());
            }
            return;
        }
        let Some(pid) = w.get(1).and_then(|p| p.parse::<i32>().ok()) else { return };
        let ok = w[0] == "ok";
        // 按（进程号，启动时间）配对：号码换了人以后到的旧回话不算
        let start = w.get(2).and_then(|s| s.parse::<u64>().ok());
        if self.waiting.get(&pid).is_some_and(|e| start.is_some_and(|s| s != e.id.start_us)) {
            return;
        }
        let Some(entry) = self.waiting.remove(&pid) else { return }; // 撤销过的：不放行
        if ok {
            self.regs.insert(pid, entry.id);
        }
        match entry.kind {
            Wait::New(reply) => {
                let _ = reply.send(if ok { Ok(()) } else { Err(format!("看门进程回了错误：{line}")) });
            }
            Wait::Rereg if !ok => failed.push(entry.id),
            Wait::Rereg => {}
        }
    }

    fn maybe_up(&mut self) {
        let ready = self.w.as_ref().is_some_and(|w| w.ready);
        if ready
            && !self.waiting.values().any(|w| matches!(w.kind, Wait::Rereg))
            && let Some(t) = self.down_since.take()
        {
            (self.sink)(WatcherEvent::Up {
                wgen: self.wgen,
                regs: self.regs.len(),
                ms: t.elapsed().as_secs_f64() * 1e3,
            });
        }
    }

    /// 杀掉、回收一个看门进程。还没回收：进程号不会被别人占，杀它不会杀错。没报到的那个可能还活着。
    /// 拿着进程号的锁回收（R2-1）：别的线程不会在回收以后照旧号去杀。
    fn reap_watcher(&self, mut child: Child) {
        let mut s = slot_lock(&self.slot);
        if let Some(d) = test_reap_hold() {
            std::thread::sleep(d);
        }
        let _ = child.kill();
        let _ = child.wait();
        *s = None;
    }

    /// 看门进程死了一次：读到结尾、写失败、到点没报到、起不来。
    fn died(&mut self, why: &str) {
        if let Some(old) = self.w.take() {
            self.reap_watcher(old.child);
        }
        // 它已经回收了，手里什么登记都没有：等「删了」的都可以回收根进程了
        for (_, ack, _) in self.acks.drain(..) {
            let _ = ack.send(());
        }
        let now = Instant::now();
        crate::log::log(&format!("看门进程第 {} 代死了：{why}", self.wgen));
        (self.sink)(WatcherEvent::Down {
            wgen: self.wgen,
            why: why.into(),
        });
        self.wgen += 1;
        self.down_since.get_or_insert(now);
        for (pid, id) in std::mem::take(&mut self.regs) {
            self.waiting.insert(
                pid,
                Waiting {
                    id,
                    kind: Wait::Rereg,
                    deadline: None,
                },
            );
        }
        for w in self.waiting.values_mut() {
            w.deadline = None;
        }
        self.deaths.push_back(now);
        while self.deaths.front().is_some_and(|&t| now - t > DEATH_WINDOW) {
            self.deaths.pop_front();
        }
        if self.deaths.len() >= MAX_DEATHS {
            self.gave_up = true;
            let mut unwatched = 0;
            for (pid, w) in std::mem::take(&mut self.waiting) {
                match w.kind {
                    Wait::New(reply) => {
                        let _ = reply.send(Err("看门进程起不来".into()));
                    }
                    Wait::Rereg => {
                        self.regs.insert(pid, w.id);
                        unwatched += 1;
                    }
                }
            }
            crate::log::log(&format!(
                "看门进程 60 秒内死了 {} 次，不再起；{unwatched} 个插件主程序被强杀时收不掉",
                self.deaths.len()
            ));
            (self.sink)(WatcherEvent::GaveUp { unwatched });
            return;
        }
        self.spawn();
    }
}

/// 测试入口（R2-1 的先后）：处理第一个删登记的请求之前先停这么久，让主程序那边等「删了」到点。只停这一次。
fn test_done_pause() -> Option<Duration> {
    static D: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    static USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let d = *D.get_or_init(|| {
        std::env::var("FINYARD_TEST_KEEPER_DONE_PAUSE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_millis)
    });
    d.filter(|_| !USED.swap(true, std::sync::atomic::Ordering::SeqCst))
}

/// 测试入口：管家第一次回收看门进程时，拿着进程号的锁停这么久。只停这一次。
fn test_reap_hold() -> Option<Duration> {
    static D: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    static USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let d = *D.get_or_init(|| {
        std::env::var("FINYARD_TEST_KEEPER_REAP_HOLD_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_millis)
    });
    d.filter(|_| !USED.swap(true, std::sync::atomic::Ordering::SeqCst))
}

/// 测试入口：读看门进程的回话之前先停这么久，让「报到」和「读到结尾」一次读到。
fn test_read_delay() -> Option<Duration> {
    static D: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *D.get_or_init(|| {
        std::env::var("FINYARD_TEST_KEEPER_READ_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_millis)
    })
}

fn pfd(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd { fd, events, revents: 0 }
}

/// 到 `d` 还有几毫秒，向上取整，给 poll 用。
pub(crate) fn ms_until(d: Instant, now: Instant) -> i32 {
    let us = d.saturating_duration_since(now).as_micros();
    us.div_ceil(1000).min(i32::MAX as u128) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个看门管家，当前看门进程是一个 `sleep`（死的时候被杀掉、回收），往它那儿写一律 `EPIPE`（读的一头已经关了）。
    fn keeper_with_broken_watcher(deaths: usize) -> Keeper {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let (r, w) = std::io::pipe().unwrap();
        drop(r);
        let (out_r, _out_w) = std::io::pipe().unwrap();
        set_nonblock(w.as_fd()).unwrap();
        let now = Instant::now();
        Keeper {
            slot: Slot::default(),
            dregs: BTreeMap::new(),
            dconfirmed: DConfirmed::default(),
            exe: "/nonexistent".into(),
            log: std::env::temp_dir().join("fy-keeper-unit.log"),
            sink: Arc::new(|_| {}),
            wgen: 2,
            w: Some(Watcher {
                child,
                input: w.into(),
                output: out_r.into(),
                rbuf: vec![],
                obuf: vec![],
                stuck_since: None,
                spawned: now,
                ready: true,
                dones_sent: 0,
                dones_got: 0,
            }),
            regs: BTreeMap::new(),
            waiting: BTreeMap::new(),
            acks: vec![],
            deaths: (0..deaths).map(|_| now).collect(),
            down_since: None,
            gave_up: false,
            fill: 0,
        }
    }

    /// 1-2：60 秒内已经死了两次，两条登记同时到点；处理第一条时写失败、看门进程算第三次死、表被清空。
    /// 不能 panic；两条都得到结论；不再起看门进程。
    /// 这个先后在真进程上造不出来：要看门进程正好死在管家醒来处理到点、还没读到它结尾的那几微秒里。
    #[test]
    fn expire_when_watcher_dies_midway() {
        let mut k = keeper_with_broken_watcher(2);
        let past = Instant::now() - Duration::from_millis(1);
        let mut rx = vec![];
        for pid in [101, 102] {
            let (tx, r) = mpsc::channel();
            rx.push(r);
            k.waiting.insert(
                pid,
                Waiting {
                    id: Ident {
                        pid,
                        start_us: 1,
                        pgid: pid,
                        ppid: 1,
                    },
                    kind: Wait::New(tx),
                    deadline: Some(past),
                },
            );
        }
        k.expire(Instant::now());
        assert!(k.gave_up && k.w.is_none() && k.waiting.is_empty());
        for r in rx {
            assert!(r.try_recv().unwrap().is_err());
        }
    }

    /// 1-1：等「删了」的，看门进程死了也要回（死了的手里没有登记）；没报到的当场回。
    #[test]
    fn done_acks_when_watcher_dies_or_not_ready() {
        let mut k = keeper_with_broken_watcher(0);
        k.exe = "/usr/bin/true".into();
        let id = Ident {
            pid: 7,
            start_us: 1,
            pgid: 7,
            ppid: 1,
        };
        let (tx, rx) = mpsc::channel();
        // 写的时候 EPIPE：算死一次，再起一个（/usr/bin/true，还没报到）
        k.done(id, tx);
        assert!(rx.try_recv().is_ok(), "看门进程死了，等着的没回");
        assert_eq!(k.wgen, 3);
        let (tx, rx) = mpsc::channel();
        k.done(id, tx);
        assert!(rx.try_recv().is_ok(), "没报到的看门进程手里没有登记，应当场回");
        assert!(k.acks.is_empty());
        if let Some(mut w) = k.w.take() {
            let _ = w.child.kill();
            let _ = w.child.wait();
        }
    }
}
