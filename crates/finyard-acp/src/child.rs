//! 看管一个外部代理的进程：读它的输出、写它的输入、停掉它、收光它的后代。不认识 ACP，只管一行一行的字。
//!
//! 每个进程五个线程：读标准输出、读标准错误、写标准输入、等它退出、看管。停机的每一步都在看管线程上一件一件做，
//! 引擎不等；一个代理卡住，别的照常。
//!
//! 停法：记下后代 → 关标准输入，等它自己退 → `SIGTERM` 它自己 → 先冻后杀一棵树。它退了以后、回收以前，
//! 记下的后代和它那一组里还活着的再先冻后杀一遍。每个代理自己一组，父进程先退了的后代也在组里；`setsid` 出去的不在，
//! 要在它退出**之前**记：退了以后孩子就过继给系统，按父子关系找不到了。
//!
//! 插件自己被强杀时没人走这几步：每个代理另有一个小守护（[`Guard`]）替插件收它那一组。
use crate::driver::{Halt, Log, Waits};
use crate::proc;
use finyard_core::procinfo;
use finyard_core::reap::{self, Ident, Look};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 写给一个代理的：排队最多这么多条、这么多字节，满了算它不读输入。
const WRITE_MSGS: usize = 64;
const WRITE_BYTES: usize = 4 << 20;
/// 读代理的一行最长这么多，超了丢掉，不先读进内存。
const LINE_MAX: usize = 32 << 20;
/// 标准错误一行最长这么多（核心的日志也按这个截）。
const ERR_LINE_MAX: usize = 8 << 10;
/// 有动静以后隔这么久记一次后代。
const SNAP_EVERY: Duration = Duration::from_millis(200);
/// 先冻后杀最多扫这么久。
const REAP: Duration = Duration::from_secs(1);
/// 插件收到 `bye` 时，`Waits::bye` 以后再给先冻后杀、读完最后的输出这么久，都从叫停那一刻算。
const BYE_REAP: Duration = Duration::from_millis(600);
const BYE_EOF: Duration = Duration::from_millis(300);

enum Ctl {
    /// 进程退了（还没回收）
    Exited,
    /// 标准输出读到头了
    Eof,
    /// 它不读输入，或者写不进去：给人看的原因
    Deaf(&'static str),
    /// 停多急，什么时候叫的
    Stop(Halt, Instant),
    Snap,
}

/// 往代理标准输入写、叫它停的口子。
#[derive(Clone)]
pub struct Pipe(Arc<PipeIn>);

struct PipeIn {
    lines: Mutex<Option<SyncSender<String>>>,
    bytes: AtomicUsize,
    ctl: Sender<Ctl>,
}

/// [`Pipe`] 的另一头，交给 [`spawn`]。
pub struct Inbox {
    lines: Receiver<String>,
    ctl: Receiver<Ctl>,
}

pub fn pipe() -> (Pipe, Inbox) {
    let (tx, lines) = mpsc::sync_channel(WRITE_MSGS);
    let (ctl_tx, ctl) = mpsc::channel();
    let p = PipeIn {
        lines: Mutex::new(Some(tx)),
        bytes: AtomicUsize::new(0),
        ctl: ctl_tx,
    };
    (Pipe(Arc::new(p)), Inbox { lines, ctl })
}

impl Pipe {
    /// 排一行（不带换行）。满了、写线程没了都不放：叫看管线程停掉它，回 `Err`。
    pub fn push(&self, mut line: String) -> Result<(), String> {
        line.push('\n');
        let n = line.len();
        let g = self.0.lines.lock().unwrap();
        let Some(tx) = g.as_ref() else {
            return Err("代理在停，写不进去".into());
        };
        let full = self.0.bytes.fetch_add(n, Ordering::SeqCst) + n > WRITE_BYTES;
        let why = match if full { Err(TrySendError::Full(line)) } else { tx.try_send(line) } {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(_)) => "代理不读输入，结束了",
            Err(TrySendError::Disconnected(_)) => "写不进代理的输入，结束了",
        };
        self.0.bytes.fetch_sub(n, Ordering::SeqCst);
        let _ = self.0.ctl.send(Ctl::Deaf(why));
        Err(why.into())
    }

    pub fn stop(&self, how: Halt) {
        let _ = self.0.ctl.send(Ctl::Stop(how, Instant::now()));
    }

    /// 代理有动静（工具开始、做完，一轮结束）：过一会儿记一次后代。它自己崩了也收得到它起的东西。
    pub fn snap(&self) {
        let _ = self.0.ctl.send(Ctl::Snap);
    }

    /// 不再收新的；写线程写完排着的就关标准输入。
    fn close(&self) {
        self.0.lines.lock().unwrap().take();
    }
}

/// 进程那边的事，各在自己的线程上调。
pub struct Hooks {
    /// 标准输出的一行（读线程，会等就等于背压）
    pub line: Box<dyn FnMut(&str) + Send>,
    /// 标准错误的一行
    pub err: Box<dyn FnMut(&str) + Send>,
    /// 看管线程自己决定停它：为什么
    pub dying: Box<dyn Fn(&str) + Send>,
    /// 全收完了：退出状态。在它之前 `line` 已经调完
    pub gone: Box<dyn FnOnce(String) + Send>,
}

/// 插件自己被强杀时，替它收代理那一组：核心那时只收插件自己那一组，代理不在里面。
/// 一个小 `sh`：标准输入那头只有插件拿着，读到头就是插件没了。丢掉就是不用守了。
struct Guard(Child);

impl Guard {
    /// `pgid` 是还没回收的代理的组号。
    fn new(pgid: i32) -> io::Result<Guard> {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "read _; kill -KILL -\"$1\"", "finyard-acp-guard", &pgid.to_string()])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 自己一组：核心收插件那一组时它要活着
            .process_group(0);
        proc::alone(|| cmd.spawn()).map(Guard)
    }
}

impl Drop for Guard {
    /// 直接杀，不能让它读到头。要在回收代理以前：回收了，组号可能就是别人的了。
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 起进程和看管它的线程。失败时什么都不留下。
pub fn spawn(mut cmd: Command, pipe: Pipe, inbox: Inbox, who: String, waits: Waits, hooks: Hooks, log: Log) -> Result<Ident, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 自己一组：它丢下的、父进程已经退了的后代也还在组里，收得到；`reap_all` 按组收也要求根是组长
        .process_group(0);
    procinfo::yield_cpu(&mut cmd);
    let mut child = proc::alone(|| cmd.spawn()).map_err(|e| format!("起不了 {}：{e}", cmd.get_program().display()))?;
    let pid = child.id() as i32;
    let ident = match reap::look(pid) {
        Look::Found(i) => i,
        other => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("刚起就查不到它的身份（{other:?}）"));
        }
    };
    let (stdin, stdout, stderr) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let Inbox { lines, ctl } = inbox;
    let Hooks {
        mut line,
        mut err,
        dying,
        gone,
    } = hooks;
    // 起到一半不成（线程起不来）：收掉整棵树、回收，再回失败
    let mut hold = Some(child);
    let r = (|| -> io::Result<()> {
        let guard = Guard::new(pid)?;
        let (cancel, wake) = proc::alone(UnixStream::pair)?;
        let wake2 = wake.try_clone()?;
        let (p, log2, who2) = (pipe.0.clone(), log.clone(), who.clone());
        thread("agent-write", move || write_loop(stdin, lines, &p, waits.write, &who2, &log2))?;
        let (p, log2, who2) = (pipe.0.ctl.clone(), log.clone(), who.clone());
        let out = thread("agent-read", move || {
            read_loop(stdout, wake, LINE_MAX, |l| match l {
                Ok(l) => line(l),
                Err(n) => log2(&format!("{who2}：一行 {n} 字节，超过 {} MiB，丢掉", LINE_MAX >> 20)),
            });
            let _ = p.send(Ctl::Eof);
        })?;
        let errs = thread("agent-err", move || {
            read_loop(stderr, wake2, ERR_LINE_MAX, |l| match l {
                Ok(l) => err(l),
                Err(n) => err(&format!("（一行 {n} 字节，太长，没记）")),
            })
        })?;
        let tx = pipe.0.ctl.clone();
        thread("agent-wait", move || {
            // 等它退出，不回收：回收留给看管线程，收完后代再做，进程号不会被别人占
            reap::wait_exit_no_reap(pid);
            let _ = tx.send(Ctl::Exited);
        })?;
        let (tx, rx) = mpsc::sync_channel::<Child>(1);
        let (log2, pipe2) = (log.clone(), pipe.clone());
        thread("agent-keep", move || {
            let Ok(child) = rx.recv() else { return };
            let mut k = Keeper {
                child,
                ident,
                ctl,
                pipe: pipe2,
                who,
                waits,
                log: log2,
                guard: Some(guard),
                saved: vec![],
                exited: false,
                eof: false,
                bye_at: None,
            };
            k.watch(&dying);
            gone(k.finish(cancel, [out, errs]));
        })?;
        // 五个线程都有了才把进程交出去
        let _ = tx.send(hold.take().unwrap());
        Ok(())
    })();
    match (r, hold) {
        (Ok(()), _) => Ok(ident),
        (Err(e), Some(mut child)) => {
            pipe.close();
            log(&format!(
                "起到一半不成，收掉一棵树：{}",
                proc::reap_trees(&[ident], Instant::now() + REAP).line()
            ));
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("起不了线程：{e}"))
        }
        (Err(e), None) => Err(format!("起不了线程：{e}")),
    }
}

fn thread(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(f)
}

/// 看管线程的全部状态。
struct Keeper {
    child: Child,
    ident: Ident,
    ctl: Receiver<Ctl>,
    pipe: Pipe,
    who: String,
    waits: Waits,
    log: Log,
    guard: Option<Guard>,
    /// 记下的后代
    saved: Vec<Ident>,
    exited: bool,
    eof: bool,
    /// 插件收到 `bye`、叫停这个代理的时刻
    bye_at: Option<Instant>,
}

impl Keeper {
    fn log(&self, s: &str) {
        (self.log)(&format!("{}：{s}", self.who));
    }

    /// 现在起最多 `d`。插件在退的，也不晚过叫停那一刻以后的 `bye`：前面花掉的不另给。
    fn until(&self, d: Duration, bye: Duration) -> Instant {
        let end = Instant::now() + d;
        self.bye_at.map_or(end, |at| end.min(at + bye))
    }

    /// 叫停的一条：记下 `bye` 是什么时候来的。
    fn stop_at(&mut self, how: Halt, at: Instant) -> Halt {
        if how == Halt::Bye {
            self.bye_at.get_or_insert(at);
        }
        how
    }

    /// 记一次后代：新的加上，已经没了的去掉。
    fn snap(&mut self) {
        let (now, partial) = proc::descendants(&self.ident);
        self.saved.retain(proc::same);
        for id in now {
            if !self.saved.iter().any(|s| s.pid == id.pid && s.start_us == id.start_us) {
                self.saved.push(id);
            }
        }
        if partial {
            self.log("记后代时没找全");
        }
    }

    /// 平时：等它退、等人叫停。返回时进程已经退了（或者强杀也没退，那种记了日志）。
    fn watch(&mut self, dying: &dyn Fn(&str)) {
        let mut snap_at: Option<Instant> = None;
        let how = loop {
            let m = match snap_at {
                Some(t) => self.ctl.recv_timeout(t.saturating_duration_since(Instant::now())),
                None => self.ctl.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match m {
                Ok(Ctl::Exited) => {
                    self.exited = true;
                    return;
                }
                Ok(Ctl::Snap) => {
                    snap_at.get_or_insert_with(|| Instant::now() + SNAP_EVERY);
                }
                Err(RecvTimeoutError::Timeout) => {
                    snap_at = None;
                    self.snap();
                }
                Ok(Ctl::Eof) => {
                    self.eof = true;
                    // 多半是它正在退，等一下；只关了输出、人还在的，停掉它
                    if let Some(how) = self.wait_exit(Instant::now() + Duration::from_secs(1), Halt::Gentle) {
                        break how;
                    }
                    if self.exited {
                        return;
                    }
                    dying("代理关了自己的输出，结束了");
                    break Halt::Gentle;
                }
                Ok(Ctl::Deaf(why)) => {
                    self.log(why);
                    dying(why);
                    break Halt::Now;
                }
                Ok(Ctl::Stop(how, at)) => break self.stop_at(how, at),
                Err(RecvTimeoutError::Disconnected) => break Halt::Now,
            }
        };
        self.halt(how);
    }

    fn halt(&mut self, mut how: Halt) {
        self.snap();
        self.pipe.close();
        if how == Halt::Gentle {
            match self.wait_exit(Instant::now() + self.waits.stdin, how) {
                Some(h) => how = h,
                None if self.exited => return,
                None => self.log("关了标准输入还没退"),
            }
            self.snap();
        }
        let r = reap::sig_checked(&self.ident, libc::SIGTERM);
        self.log(&format!("发 SIGTERM（进程号 {}）：{r:?}，记着后代 {} 个", self.ident.pid, self.saved.len()));
        let w = self.waits;
        if self.wait_exit(self.until(w.term, w.bye), how.max(Halt::Now)).is_some() {
            self.wait_exit(self.until(w.term, w.bye), Halt::Bye);
        }
        if self.exited {
            return;
        }
        let rep = proc::reap_trees(&[self.ident], self.until(REAP, w.bye + BYE_REAP));
        self.log(&format!("SIGTERM 以后没退，收掉一棵树：{}", rep.line()));
        self.wait_exit(self.until(Duration::from_secs(2), w.bye + BYE_REAP), Halt::Bye);
    }

    /// 等它退，最多到 `end`。中途来了比 `now` 更急的停法，马上返回它。
    fn wait_exit(&mut self, end: Instant, now: Halt) -> Option<Halt> {
        while !self.exited {
            match self.ctl.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Ctl::Exited) => self.exited = true,
                Ok(Ctl::Eof) => self.eof = true,
                Ok(Ctl::Stop(h, at)) if self.stop_at(h, at) > now => return Some(h),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        None
    }

    /// 收尾：收光后代，等输出读完，回收。返回退出状态。
    fn finish(mut self, cancel: UnixStream, readers: [JoinHandle<()>; 2]) -> String {
        self.pipe.close();
        // 它还没回收，进程号、组号都还占着，不会是别人的：再记一次，把留在它那一组里的也找出来，连整组一起收
        self.snap();
        if !self.saved.is_empty() {
            let left = self.saved.len();
            self.saved.push(self.ident);
            let rep = proc::reap_trees(&self.saved, self.until(REAP, self.waits.bye + BYE_REAP));
            self.log(&format!("它退了，还有 {left} 个后代在，收掉：{}", rep.line()));
        }
        // 最后几行（这一轮的结果）可能还没读完：等读到头，最多半秒。没记下的后代拿着输出不放，也不一直等
        let t0 = Instant::now();
        while !self.eof {
            let left = Duration::from_millis(500).saturating_sub(t0.elapsed());
            let end = self.until(left, self.waits.bye + BYE_EOF);
            match self.ctl.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Ctl::Eof) => self.eof = true,
                Ok(Ctl::Stop(h, at)) => drop(self.stop_at(h, at)),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        drop(cancel);
        self.guard = None;
        for r in readers {
            let _ = r.join();
        }
        let st = if self.exited {
            self.child.wait().map_or_else(|e| format!("回收出错：{e}"), |s| s.to_string())
        } else {
            "强杀了也没退".into()
        };
        self.log(&format!("进程 {} 退了：{st}", self.ident.pid));
        st
    }
}

/// 等一个描述符能读或能写，或者 `wake` 那头关了。返回 `false`：到点了、那头关了、没法等。
fn wait_fd(fd: RawFd, events: libc::c_short, wake: Option<RawFd>, d: Option<Duration>) -> bool {
    wait_fd_with(fd, events, wake, d, |p, ms| {
        // SAFETY: 两个有效的 pollfd。
        match unsafe { libc::poll(p.as_mut_ptr(), 2, ms) } {
            r if r < 0 => Err(io::Error::last_os_error()),
            r => Ok(r),
        }
    })
}

type Fds = [libc::pollfd; 2];

fn wait_fd_with(fd: RawFd, events: libc::c_short, wake: Option<RawFd>, d: Option<Duration>, mut poll: impl FnMut(&mut Fds, i32) -> io::Result<i32>) -> bool {
    let end = d.map(|d| Instant::now() + d);
    loop {
        let one = |fd, events| libc::pollfd { fd, events, revents: 0 };
        // 负的描述符 poll 不看
        let mut p = [one(fd, events), one(wake.unwrap_or(-1), libc::POLLIN)];
        let ms = end.map_or(-1, |e| {
            e.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128 - 1) as i32 + 1
        });
        let r = match poll(&mut p, ms) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // 别的错再试也一样，会一直空转
            Err(_) => return false,
        };
        if p[1].revents != 0 && r > 0 {
            return false;
        }
        if r > 0 {
            return true;
        }
        if r == 0 && end.is_some_and(|e| Instant::now() >= e) {
            return false;
        }
    }
}

/// 能叫停的读：平时一直等，不定时醒；`wake` 那头关了当读到头。
struct Cancellable<R> {
    r: R,
    wake: UnixStream,
}

impl<R: Read + AsRawFd> Read for Cancellable<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !wait_fd(self.r.as_raw_fd(), libc::POLLIN, Some(self.wake.as_raw_fd()), None) {
            return Ok(0);
        }
        self.r.read(buf)
    }
}

/// 一行一行读到头。`Err(字节数)` 是超了 `max` 丢掉的一行。空行不交。
fn read_loop<R: Read + AsRawFd>(r: R, wake: UnixStream, max: usize, mut f: impl FnMut(Result<&str, usize>)) {
    let mut r = BufReader::with_capacity(16 * 1024, Cancellable { r, wake });
    let mut buf = vec![];
    loop {
        buf.clear();
        match read_line(&mut r, &mut buf, max) {
            Ok(None) | Err(_) => return,
            Ok(Some(0)) => {
                let l = String::from_utf8_lossy(&buf);
                let l = l.trim();
                if !l.is_empty() {
                    f(Ok(l));
                }
            }
            Ok(Some(n)) => f(Err(n)),
        }
        // 偶尔一行很大：用完就还，不一直占着
        if buf.capacity() > 256 * 1024 {
            buf = vec![];
        }
    }
}

/// 读一行放进 `buf`。`Ok(None)` 读到头；`Ok(Some(0))` 读到一行；
/// `Ok(Some(字节数))` 这一行超了 `max`，读到换行为止丢掉了。
fn read_line(r: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> io::Result<Option<usize>> {
    let mut dropped = 0usize;
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            // 读到头：最后半行照常交出去（超长的照样丢）
            return Ok((dropped > 0 || !buf.is_empty()).then_some(dropped));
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

/// 写线程：一行一行写。管道不阻塞，写不动时最多等 `wait`：代理不读输入，这个线程也不会一直卡着没人知道。
fn write_loop(mut w: ChildStdin, lines: Receiver<String>, p: &PipeIn, wait: Duration, who: &str, log: &Log) {
    let fd = w.as_raw_fd();
    // SAFETY: 只改自己这一头的标志。子进程那一头是另一个打开的文件，不受影响。
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    for line in lines {
        let mut rest = line.as_bytes();
        while !rest.is_empty() {
            match w.write(rest) {
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !wait_fd(fd, libc::POLLOUT, None, Some(wait)) {
                        log(&format!("{who}：{} 秒写不进去（还剩 {} 字节）", wait.as_secs_f32(), rest.len()));
                        let _ = p.ctl.send(Ctl::Deaf("代理不读输入，结束了"));
                        return;
                    }
                }
                Err(e) => {
                    log(&format!("{who}：写它的输入失败：{e}"));
                    let _ = p.ctl.send(Ctl::Deaf("写不进代理的输入，结束了"));
                    return;
                }
            }
        }
        p.bytes.fetch_sub(line.len(), Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        pipe: Pipe,
        ident: Ident,
        lines: Receiver<String>,
        dying: Receiver<String>,
        gone: Receiver<String>,
    }

    fn run(script: &str, waits: Waits) -> Run {
        let (pipe, inbox) = pipe();
        let ((l, lines), (d, dying), (g, gone)) = (mpsc::channel(), mpsc::channel(), mpsc::channel());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let hooks = Hooks {
            line: Box::new(move |s| drop(l.send(s.to_string()))),
            err: Box::new(|_| {}),
            dying: Box::new(move |s| drop(d.send(s.to_string()))),
            gone: Box::new(move |s| drop(g.send(s))),
        };
        let ident = spawn(cmd, pipe.clone(), inbox, "测试".into(), waits, hooks, Arc::new(|s: &str| eprintln!("{s}"))).unwrap();
        Run {
            pipe,
            ident,
            lines,
            dying,
            gone,
        }
    }

    fn waits() -> Waits {
        Waits {
            stdin: Duration::from_millis(500),
            term: Duration::from_millis(500),
            bye: Duration::from_millis(200),
            write: Duration::from_millis(300),
        }
    }

    const LONG: Duration = Duration::from_secs(10);

    fn gone_pid(line: &str) {
        let pid: i32 = line.trim().parse().unwrap();
        let t = Instant::now();
        while matches!(reap::look(pid), Look::Found(_)) && !reap::exited_by(pid, Instant::now()) {
            assert!(t.elapsed() < Duration::from_secs(3), "后代 {pid} 还在");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 关标准输入它自己就退；退之前的最后一行收得到；它丢下的 `setsid` 后代也收掉。
    #[test]
    fn gentle_stop_collects_detached_children() {
        let r = run(
            "/usr/bin/perl -e 'use POSIX; setsid(); $|=1; print \"$$\\n\"; close STDOUT; close STDERR; sleep 60' & read x; echo last",
            waits(),
        );
        let bg = r.lines.recv_timeout(LONG).unwrap();
        r.pipe.stop(Halt::Gentle);
        assert_eq!(r.gone.recv_timeout(LONG).unwrap(), "exit status: 0");
        assert_eq!(r.lines.try_iter().last().as_deref(), Some("last"));
        gone_pid(&bg);
        assert!(r.dying.try_recv().is_err(), "是人叫停的");
        assert!(r.pipe.push("x".into()).is_err());
    }

    /// 不理关输入、不理 `SIGTERM`：先冻后杀。停到一半来了更急的，不把前面的时限等完。
    #[test]
    fn stubborn_one_is_killed_and_bye_speeds_up() {
        let slow = Waits {
            stdin: Duration::from_secs(30),
            term: Duration::from_secs(30),
            ..waits()
        };
        let r = run("trap '' TERM; echo up; while :; do /bin/sleep 1; done", slow);
        r.lines.recv_timeout(LONG).unwrap();
        r.pipe.stop(Halt::Gentle);
        assert!(r.gone.recv_timeout(Duration::from_millis(300)).is_err());
        let t = Instant::now();
        r.pipe.stop(Halt::Bye);
        assert_eq!(r.gone.recv_timeout(LONG).unwrap(), "signal: 9 (SIGKILL)");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert!(!proc::same(&r.ident));
    }

    /// 不读输入：一行大过管道，写不动，到点停掉它。
    #[test]
    fn stalled_write_is_noticed() {
        let r = run("echo up; exec /bin/sleep 60", waits());
        r.lines.recv_timeout(LONG).unwrap();
        r.pipe.push("x".repeat(300 * 1024)).unwrap();
        assert_eq!(r.dying.recv_timeout(LONG).unwrap(), "代理不读输入，结束了");
        assert_eq!(r.gone.recv_timeout(LONG).unwrap(), "signal: 15 (SIGTERM)");
    }

    /// 父进程先退了的后代，按父子找不到，也没来得及记：在代理那一组里，照样收。自己崩了、叫停的都是。
    #[test]
    fn orphans_in_the_group_are_collected() {
        for (end, status) in [("exit 3", "exit status: 3"), ("exit 0", "exit status: 0")] {
            let r = run(&format!("(/bin/sleep 60 >/dev/null 2>&1 & echo $!); read x; {end}"), waits());
            let bg = r.lines.recv_timeout(LONG).unwrap();
            let Look::Found(id) = reap::look(bg.parse().unwrap()) else {
                panic!("后台的不在")
            };
            assert_eq!((id.pgid, r.ident.pgid), (r.ident.pid, r.ident.pid), "代理自己一组");
            assert_ne!(id.ppid, r.ident.pid, "父进程已经退了");
            if status.ends_with('3') {
                r.pipe.push("go".into()).unwrap();
            } else {
                r.pipe.stop(Halt::Gentle);
            }
            assert_eq!(r.gone.recv_timeout(LONG).unwrap(), status);
            gone_pid(&bg);
        }
    }

    /// 停到一半来了 `bye`，它不理 `SIGTERM`、`setsid` 出去的又拿着输出不放：照插件的时限，离核心强杀还有余量。
    #[test]
    fn bye_has_one_budget() {
        let w = Waits {
            stdin: Duration::from_millis(50),
            ..crate::Timing::default().waits
        };
        let r = run(
            "trap '' TERM; (/usr/bin/perl -e 'use POSIX; setsid(); $|=1; print \"$$\\n\"; sleep 60' &); while :; do /bin/sleep 1; done",
            w,
        );
        let bg: i32 = r.lines.recv_timeout(LONG).unwrap().parse().unwrap();
        r.pipe.stop(Halt::Gentle);
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        r.pipe.stop(Halt::Bye);
        assert_eq!(r.gone.recv_timeout(LONG).unwrap(), "signal: 9 (SIGKILL)");
        let ms = t.elapsed().as_millis();
        reap::sig(bg, libc::SIGKILL);
        eprintln!("bye 以后 {ms} ms 收完");
        assert!((700..1250).contains(&ms), "{ms} ms");
    }

    /// 等描述符时出了错：被信号打断的接着等，别的当成等不到，不空转。
    #[test]
    fn poll_errors_do_not_spin() {
        let mut n = 0;
        let ok = wait_fd_with(0, libc::POLLIN, None, None, |_, _| {
            n += 1;
            Err(io::Error::from_raw_os_error(if n < 3 { libc::EINTR } else { libc::EINVAL }))
        });
        assert_eq!((ok, n), (false, 3));
    }

    /// 自己崩了：有动静时记过的后代照样收。关了输出但人还在：停掉它。
    #[test]
    fn crash_and_closed_output() {
        let r = run(
            "/usr/bin/perl -e 'use POSIX; setsid(); $|=1; print \"$$\\n\"; close STDOUT; close STDERR; sleep 60' & read x; exit 3",
            waits(),
        );
        let bg = r.lines.recv_timeout(LONG).unwrap();
        r.pipe.snap();
        std::thread::sleep(SNAP_EVERY * 3);
        r.pipe.push("go".into()).unwrap();
        assert_eq!(r.gone.recv_timeout(LONG).unwrap(), "exit status: 3");
        gone_pid(&bg);
        let r = run("exec >&-; read x; exec /bin/sleep 60", waits());
        assert_eq!(r.dying.recv_timeout(LONG).unwrap(), "代理关了自己的输出，结束了");
        r.gone.recv_timeout(LONG).unwrap();
    }

    #[test]
    fn read_line_drops_long_lines() {
        let data = format!("ab\n{}\ncd\nef", "x".repeat(100));
        let mut r = BufReader::with_capacity(8, data.as_bytes());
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
