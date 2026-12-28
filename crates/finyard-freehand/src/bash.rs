//! 唯一的工具：跑一条 bash 命令。
//!
//! - 每条命令自己一个进程组，优先级降 10（`nice`），宿主的环境变量不带过去；
//! - 超时、叫停、会话收掉：整组先 `SIGTERM`，再先冻后杀，收干净才算完。命令自己退了、留在组里的后台进程也收掉，
//!   要留着跑就用 `detach`；
//! - 本程序被强杀了，守着它的小 shell 读到头，杀掉那一组；
//! - 输出在内存里只留头尾，全文写进会话目录的 `out/`，也有上限。已知的密钥先盖掉再存、再给模型看。
use crate::Alone;
use crate::files;
use crate::redact::Secrets;
use crate::stop::{Stop, lock};
use crate::wire::Tool;
use finyard_core::reap::{self, Ident, Look};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const NAME: &str = "bash";
const TIMEOUT: u64 = 120;
const TIMEOUT_MAX: u64 = 24 * 3600;
const NICE: i32 = 10;
/// 输出不超过这么多，整个给模型；超过就只给头、尾两截。
const INLINE: usize = 24 * 1024;
const HEAD: usize = 8 * 1024;
const TAIL: usize = 16 * 1024;
/// 一条命令的全文最多存这么多，一个会话最多留这么多份。
const LOG_MAX: u64 = 32 * 1024 * 1024;
const LOGS: usize = 40;
/// `SIGTERM` 以后等多久再强杀；强杀时最多找多久后代。
const TERM: Duration = Duration::from_millis(300);
const REAP: Duration = Duration::from_millis(700);
/// 命令退了、输出那头还有人拿着，再等这么久。
const LINGER: Duration = Duration::from_millis(200);
/// 记住最近跑过的多少条。更早的要是还有脱离出去的后代，插件退的时候由主程序收。
const RAN: usize = 1024;

/// 模型要跑的一条命令。
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub command: String,
    /// 后台的没写就不限
    pub timeout: Option<Duration>,
    pub detach: bool,
}

pub fn tool() -> Tool {
    Tool {
        name: NAME.into(),
        about: format!(
            "Run a command with /bin/bash in the working directory. Each call is a fresh, non-interactive shell; stdout and stderr come back together, \
             the middle of very long output is left out and saved to a file. timeout_s stops the command after that many seconds (default {TIMEOUT}). \
             With detach the command keeps running in the background: the call returns at once with its pid and log file, and a note tells when it ends."
        ),
        schema: json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command to run"},
                "timeout_s": {"type": "number", "description": "Seconds before the command is stopped"},
                "detach": {"type": "boolean", "description": "Run in the background"},
            },
            "required": ["command"],
        }),
    }
}

impl Run {
    pub fn parse(v: &Value) -> Result<Run, String> {
        let command = v["command"].as_str().filter(|c| !c.trim().is_empty()).ok_or("missing command")?;
        if command.contains('\0') {
            return Err("command contains a NUL byte".into());
        }
        let detach = match &v["detach"] {
            Value::Null => false,
            d => d.as_bool().ok_or("detach must be true or false")?,
        };
        let secs = match &v["timeout_s"] {
            Value::Null => (!detach).then_some(TIMEOUT as f64),
            t => Some(t.as_f64().filter(|t| *t > 0.0).ok_or("timeout_s must be a positive number")?),
        };
        Ok(Run {
            command: command.into(),
            timeout: secs.map(|s| Duration::from_secs_f64(s.clamp(0.1, TIMEOUT_MAX as f64))),
            detach,
        })
    }
}

/// 一条命令怎么样了。
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub text: String,
    pub ok: bool,
}

pub enum Ran {
    Done(Done),
    /// 在后台跑着：先告诉模型的话
    Going(String),
}

/// 后台的命令完了以后叫一声。
pub type Ended = Box<dyn FnOnce(&Done) + Send>;

const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const CLOSED: u8 = 2;

struct Job {
    n: u64,
    ident: Ident,
    uid: u64,
    /// 要它停：为什么
    why: AtomicU8,
    /// 组长还没回收。回收了，组号就可能是别人的了，不能再发信号
    held: Mutex<bool>,
    done: Mutex<Option<Done>>,
}

impl Job {
    fn stop(&self, why: u8) {
        let held = lock(&self.held);
        if *held && self.why.compare_exchange(RUNNING, why, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            reap::sigpg(self.ident.pid, libc::SIGTERM);
        }
    }
}

#[derive(Default)]
struct Jobs {
    live: Vec<Arc<Job>>,
    /// 跑过的（进程号，唯一编号）：会话收掉时再找一遍它们脱离出去的后代
    ran: VecDeque<(i32, u64)>,
    /// 完了的后台命令，还没告诉模型
    news: Vec<String>,
    last: u64,
}

pub struct Shell {
    cwd: PathBuf,
    env: Vec<(String, String)>,
    out: PathBuf,
    alone: Alone,
    secrets: Secrets,
    stop: Stop,
    jobs: Arc<Mutex<Jobs>>,
}

/// 不带给命令的环境变量：别的宿主、本程序、外层的代理留下的。
pub fn dropped_env(k: &str) -> bool {
    k.starts_with("ORCA_") || k.starts_with("FINYARD_") || k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_")
}

impl Shell {
    /// `env` 是去掉宿主的变量之后再设的；`hide` 是另外要去掉的（放着钥匙的那些）。
    pub fn new(cwd: &Path, env: &[(String, String)], hide: &[String], out: &Path, alone: Alone, secrets: Secrets, stop: Stop) -> Shell {
        let mut all: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        // 没有终端，也没有人按键：别开翻页器，别等着问密码
        for (k, v) in [("TERM", "dumb"), ("PAGER", "cat"), ("GIT_PAGER", "cat"), ("GIT_TERMINAL_PROMPT", "0")] {
            all.push((k.into(), v.into()));
        }
        all.extend(env.iter().cloned());
        all.retain(|(k, _)| !dropped_env(k) && !hide.contains(k));
        let last = logs(out).last().map_or(0, |(n, _)| *n);
        Shell {
            cwd: cwd.to_path_buf(),
            env: all,
            out: out.to_path_buf(),
            alone,
            secrets,
            stop,
            jobs: Arc::new(Mutex::new(Jobs { last, ..Jobs::default() })),
        }
    }

    /// 跑一条。前台的等它完；叫停了，等整组收干净再回来。
    pub fn run(&self, r: &Run, ended: Ended) -> Ran {
        let (job, log) = match self.start(r, ended) {
            Ok(x) => x,
            Err(e) => {
                return Ran::Done(Done {
                    text: format!("[could not start the command: {e}]"),
                    ok: false,
                });
            }
        };
        if r.detach {
            let pid = job.ident.pid;
            return Ran::Going(format!(
                "[job {} is running in the background, pid {pid}; output: {}; stop it with: kill -- -{pid}]",
                job.n,
                log.display()
            ));
        }
        let take = || lock(&job.done).take();
        let done = self.stop.wait(None, take).unwrap_or_else(|| {
            job.stop(CANCELLED);
            loop {
                if let Some(d) = take() {
                    return d;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ran::Done(done)
    }

    fn start(&self, r: &Run, ended: Ended) -> io::Result<(Arc<Job>, PathBuf)> {
        let mut c = Command::new("/bin/bash");
        c.args(["-c", &r.command])
            .current_dir(&self.cwd)
            .env_clear()
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null())
            .process_group(0);
        let mut got = None;
        (self.alone)(&mut || {
            got = Some((|| {
                let (out, w) = io::pipe()?;
                let (who, me) = io::pipe()?;
                c.stdout(w.try_clone()?).stderr(w);
                // SAFETY: fork 之后、exec 之前只做系统调用，不分配内存。
                unsafe {
                    c.pre_exec(move || {
                        tell(&me)?;
                        finyard_plugin::close_leaked_fds()?;
                        libc::nice(NICE);
                        Ok(())
                    });
                }
                let child = c.spawn();
                // 这边的写端也得关掉，不然读不到头
                c.stdout(Stdio::null()).stderr(Stdio::null());
                Ok::<_, io::Error>((child?, out, who))
            })());
        });
        let (mut child, pipe, who) = got.unwrap_or_else(|| Err(io::ErrorKind::Other.into()))?;
        let pid = child.id() as i32;
        let guard = told(who, pid).and_then(|w| Ok((w, Guard::new(pid, &self.alone)?)));
        let ((ident, uid), guard) = match guard {
            Ok(x) => x,
            Err(e) => {
                reap::sigpg(pid, libc::SIGKILL);
                let _ = child.wait();
                return Err(e);
            }
        };
        let job = {
            let mut j = lock(&self.jobs);
            j.last += 1;
            let job = Arc::new(Job {
                n: j.last,
                ident,
                uid,
                why: AtomicU8::new(RUNNING),
                held: Mutex::new(true),
                done: Mutex::new(None),
            });
            j.live.push(job.clone());
            job
        };
        let log = self.out.join(format!("job-{}.log", job.n));
        let w = Watch {
            job: job.clone(),
            child,
            guard: Some(guard),
            pipe,
            sink: Sink::new(log.clone(), r.detach),
            secrets: self.secrets.clone(),
            run: r.clone(),
            born: Instant::now(),
        };
        prune(&self.out, &lock(&self.jobs).live);
        let (jobs, stop, detach, path) = (self.jobs.clone(), self.stop.clone(), r.detach, log.clone());
        let spawned = std::thread::Builder::new().name("freehand-job".into()).stack_size(256 * 1024).spawn(move || {
            let (n, who) = (w.job.n, (w.job.ident.pid, w.job.uid));
            let job = w.job.clone();
            let (done, end) = w.go();
            if detach {
                lock(&jobs).news.push(format!("job {n} ended: {end}; output: {}", path.display()));
                // 说过了才算没了：等它们停完的那一头，之后说的话排在后面
                ended(&done);
            }
            {
                let mut j = lock(&jobs);
                j.live.retain(|x| x.n != n);
                if j.ran.len() >= RAN {
                    j.ran.pop_front();
                }
                j.ran.push_back(who);
            }
            *lock(&job.done) = Some(done);
            stop.wake();
        });
        if let Err(e) = spawned {
            // 闭包连着里面的进程一起丢了：Watch 丢掉时会收
            lock(&self.jobs).live.retain(|x| x.n != job.n);
            return Err(e);
        }
        Ok((job, log))
    }

    /// 完了的后台命令，一件一句。取走就没了。
    pub fn news(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.jobs).news)
    }

    pub fn watcher(&self) -> Watcher {
        Watcher(self.jobs.clone())
    }

    /// 人打断了：在后台跑着的也停下，等收干净，最多等到 `end`。
    pub fn cancel(&self, end: Instant) {
        self.halt(CANCELLED, end);
    }

    fn halt(&self, why: u8, end: Instant) {
        let live = lock(&self.jobs).live.clone();
        for j in &live {
            j.stop(why);
        }
        while !lock(&self.jobs).live.is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 会话收掉：全停下，等收干净，最多等到 `end`。返回跑过的那些，好请主程序再找一遍它们脱离出去的后代。
    pub fn close(&self, end: Instant) -> Vec<(i32, u64)> {
        self.halt(CLOSED, end);
        let ran: Vec<(i32, u64)> = lock(&self.jobs).ran.drain(..).collect();
        strays(&ran, end);
        ran
    }
}

impl Drop for Shell {
    /// 没走 [`Shell::close`] 就丢了（那个线程崩了）：在跑的也叫停，看着它们的线程自己收。
    fn drop(&mut self) {
        for j in &lock(&self.jobs).live {
            j.stop(CLOSED);
        }
    }
}

/// 只看后台还有没有在跑的，不拿着整个 [`Shell`]。
#[derive(Clone)]
pub struct Watcher(Arc<Mutex<Jobs>>);

impl Watcher {
    /// 这个时刻（Unix 微秒）以后起的，还有没有在跑。
    pub fn since(&self, unix_us: u64) -> bool {
        lock(&self.0).live.iter().any(|j| j.ident.start_us >= unix_us)
    }
}

/// 自己另开一组脱离出去的孩子（父亲的唯一编号过继以后还查得到）：收掉它们和它们的后代。
fn strays(ran: &[(i32, u64)], end: Instant) {
    let ours = |uid: u64| uid != 0 && ran.iter().any(|r| r.1 == uid);
    let found: Vec<(i32, u64)> = reap::all_pids(Some(end))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| reap::uniq(p).ok().filter(|u| ours(u.1)).map(|u| (p, u.0)))
        .collect();
    if !found.is_empty() {
        reap::reap_ids(&found, end);
    }
}

fn logs(dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut v: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.strip_prefix("job-")?.strip_suffix(".log")?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    v.sort();
    v
}

/// 只留最近的几份全文，在跑的不动。
/// 命令在换成 bash 之前自己报身份：启动时间、唯一编号，换了以后都不变。
/// 不能等它起来了再从这边查：`echo` 这样的可能已经退了，退了就查不到。
fn tell(me: &io::PipeWriter) -> io::Result<()> {
    // SAFETY: 只读自己的进程号。
    let pid = unsafe { libc::getpid() };
    let Look::Found(i) = reap::look(pid) else {
        return Err(io::ErrorKind::NotFound.into());
    };
    let who = [i.start_us, reap::uniq(pid).map_or(0, |u| u.0)];
    // SAFETY: 缓冲就是这 16 个字节。写得进去：管子是空的。
    let n = unsafe { libc::write(me.as_raw_fd(), who.as_ptr().cast(), size_of_val(&who)) };
    if n == size_of_val(&who) as isize {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 读 [`tell`] 写的。起成了就一定写过了，不会等。
fn told(mut who: PipeReader, pid: i32) -> io::Result<(Ident, u64)> {
    let mut b = [[0u8; 8]; 2];
    who.read_exact(b.as_flattened_mut())?;
    let [start_us, uid] = b.map(u64::from_ne_bytes);
    let ident = Ident {
        pid,
        start_us,
        pgid: pid,
        ppid: std::process::id() as i32,
    };
    Ok((ident, uid))
}

fn prune(dir: &Path, live: &[Arc<Job>]) {
    let v = logs(dir);
    for (n, p) in v.iter().take(v.len().saturating_sub(LOGS - 1)) {
        if !live.iter().any(|j| j.n == *n) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 本程序被强杀时替它收：拿着一根管子的读端，读到头就杀掉那一组。
struct Guard(Child);

impl Guard {
    fn new(pgid: i32, alone: &Alone) -> io::Result<Guard> {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "read _; kill -KILL -\"$1\"", "finyard-freehand-guard", &pgid.to_string()])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 自己一组：收插件那一组时它要活着
            .process_group(0);
        // SAFETY: 只做系统调用，不分配内存。
        unsafe { c.pre_exec(finyard_plugin::close_leaked_fds) };
        let mut got = None;
        alone(&mut || got = Some(c.spawn()));
        got.unwrap_or_else(|| Err(io::ErrorKind::Other.into())).map(Guard)
    }
}

impl Drop for Guard {
    /// 直接杀，不能让它读到头。要在回收组长以前。
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 看着一条命令，直到整组都没了。
struct Watch {
    job: Arc<Job>,
    child: Child,
    guard: Option<Guard>,
    pipe: PipeReader,
    sink: Sink,
    secrets: Secrets,
    run: Run,
    born: Instant,
}

enum How {
    Exited,
    TimedOut,
    Stopped(u8),
}

impl Watch {
    /// 返回给模型的话，和一句怎么结束的。
    fn go(mut self) -> (Done, String) {
        let pid = self.job.ident.pid;
        let mut raw = vec![];
        let mut open = true;
        let mut left_at: Option<Instant> = None;
        let how = loop {
            let why = self.job.why.load(Ordering::SeqCst);
            if why != RUNNING {
                break How::Stopped(why);
            }
            if self.run.timeout.is_some_and(|t| self.born.elapsed() >= t) {
                break How::TimedOut;
            }
            if left_at.is_none() && reap::exited_by(pid, Instant::now()) {
                left_at = Some(Instant::now());
            }
            if let Some(t) = left_at {
                // 后台的：组里还有活的就还没完
                let busy = if self.run.detach { self.others() } else { open && t.elapsed() < LINGER };
                if !busy {
                    break How::Exited;
                }
            }
            let nap = if self.run.detach { 200 } else { 50 };
            if open {
                if readable(&self.pipe, nap) {
                    open = self.pull(&mut raw);
                }
            } else if left_at.is_some() {
                std::thread::sleep(Duration::from_millis(nap as u64));
            } else {
                reap::exited_by(pid, Instant::now() + Duration::from_millis(nap as u64));
            }
        };
        let timed_out = matches!(how, How::TimedOut);
        let extra = matches!(how, How::Exited) && self.others();
        if !matches!(how, How::Exited) || extra {
            self.kill();
        }
        // 管子里剩下的收完。还有人拿着写端（脱离出去的），不等它
        let end = Instant::now() + LINGER;
        while open && Instant::now() < end && readable(&self.pipe, 20) {
            open = self.pull(&mut raw);
        }
        self.sink.add(&self.secrets.drain(&mut raw, true));
        let status = self.reap();
        let end = match how {
            How::TimedOut => format!("timed out after {}", secs(self.run.timeout.unwrap_or_default())),
            How::Stopped(CANCELLED) => "cancelled by the user".into(),
            How::Stopped(_) => "stopped because the session closed".into(),
            How::Exited => match status {
                Some(s) => match (s.code(), s.signal()) {
                    (Some(c), _) => format!("exit code {c}"),
                    (_, Some(s)) => format!("killed by signal {s}"),
                    _ => "exit code unknown".into(),
                },
                None => "exit code unknown".into(),
            },
        };
        let mut text = self.sink.text();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[{end}, {}]", secs(self.born.elapsed())));
        if timed_out {
            text.push_str("\n[the whole process group was stopped; set timeout_s higher or use detach for longer work]");
        }
        if extra && !self.run.detach {
            text.push_str("\n[background processes it left were stopped; use detach to keep one running]");
        }
        let ok = matches!(how, How::Exited) && status.is_some_and(|s| s.success());
        (Done { text, ok }, end)
    }

    fn pull(&mut self, raw: &mut Vec<u8>) -> bool {
        let mut b = [0u8; 16 * 1024];
        match self.pipe.read(&mut b) {
            Ok(0) => false,
            Ok(n) => {
                raw.extend_from_slice(&b[..n]);
                self.sink.add(&self.secrets.drain(raw, false));
                true
            }
            Err(e) => e.kind() == io::ErrorKind::Interrupted,
        }
    }

    /// 组里除了组长还有没有活的（僵尸不算）。
    fn others(&self) -> bool {
        let pid = self.job.ident.pid;
        reap::pgrp_members(pid, None).is_ok_and(|v| v.into_iter().any(|p| p != pid && reap::uniq(p).is_ok()))
    }

    fn kill(&self) {
        let pid = self.job.ident.pid;
        // 退了没回收的组长还占着组号，组还是它的
        reap::sigpg(pid, libc::SIGTERM);
        let end = Instant::now() + TERM;
        while Instant::now() < end {
            if reap::exited_by(pid, Instant::now()) && !self.others() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        reap::reap_all(&[self.job.ident], Instant::now() + REAP);
    }

    /// 守护先撤，再回收组长。
    fn reap(&mut self) -> Option<ExitStatus> {
        let mut held = lock(&self.job.held);
        self.guard = None;
        *held = false;
        self.child.wait().ok()
    }
}

impl Drop for Watch {
    /// 线程没起来就丢了：进程不能留着。
    fn drop(&mut self) {
        if self.guard.is_some() {
            self.kill();
            self.reap();
        }
    }
}

fn readable(p: &PipeReader, ms: i32) -> bool {
    let mut f = libc::pollfd {
        fd: p.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: 一个有效的 pollfd。
    unsafe { libc::poll(&mut f, 1, ms) > 0 }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 { format!("{s:.1}s") } else { format!("{s:.0}s") }
}

/// 输出去哪：内存里留头尾，全文进文件。
struct Sink {
    /// 前 [`INLINE`] 个字节
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
    path: PathBuf,
    file: Option<File>,
    written: u64,
    /// 从一开始就写文件（后台的，模型要边跑边看）
    always: bool,
}

impl Sink {
    fn new(path: PathBuf, always: bool) -> Sink {
        let mut s = Sink {
            head: vec![],
            tail: VecDeque::new(),
            total: 0,
            path,
            file: None,
            written: 0,
            always,
        };
        if always {
            s.open();
        }
        s
    }

    fn open(&mut self) {
        let dir = self.path.parent().map_or(Ok(()), files::private_dir);
        self.file = dir.and_then(|()| files::open_private(&self.path)).ok();
        let _ = self.file.as_ref().map(|f| f.set_len(0));
    }

    fn add(&mut self, b: &[u8]) {
        if b.is_empty() {
            return;
        }
        if !self.always && self.file.is_none() && self.written == 0 && self.total as usize + b.len() > INLINE {
            self.open();
            let head = std::mem::take(&mut self.head);
            self.write(&head);
            self.head = head;
        }
        self.write(b);
        self.total += b.len() as u64;
        let room = INLINE.saturating_sub(self.head.len()).min(b.len());
        self.head.extend_from_slice(&b[..room]);
        self.tail.extend(&b[b.len().saturating_sub(TAIL)..]);
        let over = self.tail.len().saturating_sub(TAIL);
        self.tail.drain(..over);
    }

    fn write(&mut self, b: &[u8]) {
        let Some(f) = &mut self.file else { return };
        let room = LOG_MAX.saturating_sub(self.written).min(b.len() as u64) as usize;
        // 盘满了就不存了，头尾还在
        if f.write_all(&b[..room]).is_err() {
            self.file = None;
            return;
        }
        self.written += room as u64;
        if room < b.len() {
            let _ = f.write_all(b"\n[the log stops here: it reached its size limit]\n");
            self.file = None;
        }
    }

    fn text(&self) -> String {
        let clean = |b: &[u8]| String::from_utf8_lossy(b).replace('\0', "");
        if self.total as usize <= INLINE {
            return clean(&self.head);
        }
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        let cut = self.total - (HEAD + TAIL) as u64;
        let whole = if self.written > 0 {
            format!("; full output: {}", self.path.display())
        } else {
            String::new()
        };
        format!("{}\n[... {cut} bytes left out{whole} ...]\n{}", clean(&self.head[..HEAD]), clean(&tail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        dir: PathBuf,
        stop: Stop,
        sh: Shell,
    }

    impl Drop for T {
        fn drop(&mut self) {
            self.sh.close(Instant::now() + Duration::from_secs(5));
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn t(name: &str) -> T {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fyf-sh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        files::private_dir(&dir).unwrap();
        let (stop, secrets) = (Stop::default(), Secrets::default());
        secrets.add("sk-very-secret");
        let env = [
            ("FINYARD_X".to_string(), "1".to_string()),
            ("MY_KEY".into(), "sk-very-secret".into()),
            ("ORCA_Y".into(), "1".into()),
            ("OK".into(), "yes".into()),
        ];
        let sh = Shell::new(&dir, &env, &["MY_KEY".into()], &dir.join("out"), crate::test_alone(), secrets, stop.clone());
        T { dir, stop, sh }
    }

    fn run(t: &T, v: Value) -> Done {
        match t.sh.run(&Run::parse(&v).unwrap(), Box::new(|_| {})) {
            Ran::Done(d) => d,
            Ran::Going(s) => panic!("{s}"),
        }
    }

    fn gone(pid: i32) -> bool {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if reap::uniq(pid).is_err() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn wait_file(p: &Path) -> String {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            match std::fs::read_to_string(p) {
                Ok(s) if s.ends_with('\n') => return s.trim().to_string(),
                _ if Instant::now() > end => panic!("没等到 {}", p.display()),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    #[test]
    fn arguments() {
        let r = Run::parse(&json!({"command": "ls"})).unwrap();
        assert_eq!((r.timeout, r.detach), (Some(Duration::from_secs(120)), false));
        assert_eq!(Run::parse(&json!({"command": "ls", "detach": true})).unwrap().timeout, None);
        assert_eq!(
            Run::parse(&json!({"command": "ls", "timeout_s": 1e9})).unwrap().timeout,
            Some(Duration::from_secs(86_400))
        );
        for bad in [
            json!({}),
            json!({"command": " "}),
            json!({"command": "a", "timeout_s": -1}),
            json!({"command": "a", "detach": "yes"}),
            json!({"command": "a\0"}),
        ] {
            assert!(Run::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn output_status_place_priority_and_environment() {
        let t = t("basic");
        let d = run(
            &t,
            json!({"command": "echo out; echo err >&2; pwd; ps -o nice= -p $$; ps -o pgid= -p $$; echo pid $$; exit 3"}),
        );
        assert!(!d.ok);
        let l: Vec<&str> = d.text.lines().collect();
        assert_eq!(l[..3], ["out", "err", t.dir.to_str().unwrap()], "{}", d.text);
        // 比自己低 10：跑测试的 shell 可能已经降过。最低到 19（Linux）、20（macOS）
        // SAFETY: 只读自己的优先级。
        let mine = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let nice: i32 = l[3].trim().parse().unwrap();
        assert!(nice == mine + NICE || nice >= 19, "自己 {mine}，命令 {nice}");
        assert_eq!(l[4].trim(), l[5].strip_prefix("pid ").unwrap(), "自己是组长");
        assert!(l[6].starts_with("[exit code 3, "), "{}", d.text);
        // 只看名字：检查失败时不能把本机环境里的值打出来
        let d = run(&t, json!({"command": "env | sed 's/=.*//'"}));
        let names: Vec<&str> = d.text.lines().collect();
        assert!(d.ok && names.contains(&"OK") && names.contains(&"PATH"));
        let bad: Vec<&&str> = names.iter().filter(|n| dropped_env(n) || **n == "MY_KEY").collect();
        assert!(bad.is_empty(), "{bad:?}");
        let d = run(&t, json!({"command": "echo key=sk-very-secret"}));
        assert!(d.text.starts_with("key=[redacted]\n"), "{}", d.text);
        let d = run(&t, json!({"command": "cat"}));
        assert!(d.ok, "标准输入是空的，不会一直等：{}", d.text);
    }

    /// 机器忙的时候，`echo` 这样的命令在这边回过神来之前就退了：不能说成没起来，脱离出去的后代也还认得是谁起的。
    #[test]
    fn a_command_faster_than_us_still_ran() {
        let mut t = t("fast");
        t.sh.alone = Arc::new(|f| {
            f();
            std::thread::sleep(Duration::from_millis(200));
        });
        let d = run(&t, json!({"command": "echo hi"}));
        assert!(d.ok && d.text.starts_with("hi\n[exit code 0"), "{}", d.text);
        let ran = t.sh.close(Instant::now() + Duration::from_secs(5));
        assert!(ran.len() == 1 && ran[0].1 != 0, "没有它的唯一编号：{ran:?}");
    }

    /// 守着命令的小进程不拿着别处漏给它的描述符：不然另一头一直等不到「关了」。
    #[test]
    fn the_guard_holds_nothing_else() {
        use std::os::fd::{FromRawFd, OwnedFd};
        let mut p = [0; 2];
        // SAFETY: 两个号的缓冲；拿到的两个描述符各自只包一次。故意不带「执行时关闭」。
        let (mut r, w) = unsafe {
            assert_eq!(libc::pipe(p.as_mut_ptr()), 0);
            (PipeReader::from(OwnedFd::from_raw_fd(p[0])), OwnedFd::from_raw_fd(p[1]))
        };
        // 没有这么大的组号；而且它是直接被杀的，走不到发信号那一步
        let g = Guard::new(i32::MAX, &crate::test_alone()).unwrap();
        drop(w);
        assert!(readable(&r, 5000), "守护还拿着写端");
        assert_eq!(r.read(&mut [0]).unwrap(), 0);
        drop(g);
    }

    #[test]
    fn long_output_keeps_both_ends() {
        let t = t("long");
        let d = run(&t, json!({"command": "echo first; head -c 3000000 /dev/zero | tr '\\0' x; echo; echo last"}));
        assert!(d.ok && d.text.len() < INLINE + 1024, "{}", d.text.len());
        assert!(d.text.starts_with("first\n") && d.text.contains("\nlast\n[exit code 0") && d.text.contains("bytes left out"));
        let p = t.dir.join("out/job-1.log");
        assert!(d.text.contains(p.to_str().unwrap()));
        let m = std::fs::metadata(&p).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!((m.len(), m.permissions().mode() & 0o777), (3_000_012, 0o600));
        // 短的不留文件
        run(&t, json!({"command": "echo hi"}));
        assert!(!t.dir.join("out/job-2.log").exists());
    }

    /// 到点了，整组都没了，包括不理 `SIGTERM` 的和它起的。
    #[test]
    fn timeout_takes_the_whole_group() {
        let t = t("timeout");
        let d = run(
            &t,
            json!({"command": "trap '' TERM; (trap '' TERM; sleep 100) & echo $! > a; echo $$ > b; echo before; while :; do sleep 100; done", "timeout_s": 0.5}),
        );
        assert!(!d.ok && d.text.starts_with("before\n[timed out after 0.5s, "), "{}", d.text);
        for f in ["a", "b"] {
            assert!(gone(wait_file(&t.dir.join(f)).parse().unwrap()), "{f}");
        }
    }

    #[test]
    fn stop_ends_the_command_now() {
        let t = t("stop");
        let (stop, f) = (t.stop.clone(), t.dir.join("a"));
        let h = std::thread::spawn(move || {
            let pid = wait_file(&f);
            stop.set();
            (pid, Instant::now())
        });
        let d = run(&t, json!({"command": "sleep 100 & echo $! > a; wait"}));
        let (pid, at) = h.join().unwrap();
        assert!(d.text.contains("cancelled") && at.elapsed() < Duration::from_secs(3), "{}", d.text);
        assert!(gone(pid.parse().unwrap()));
    }

    /// 前台命令留下的后台进程不留着，也不拖住这一次调用。
    #[test]
    fn leftovers_are_stopped_and_said() {
        let t = t("left");
        let at = Instant::now();
        let d = run(&t, json!({"command": "sleep 100 & echo $! > a; echo ok"}));
        assert!(d.ok && at.elapsed() < Duration::from_secs(5) && d.text.contains("use detach"), "{}", d.text);
        assert!(gone(wait_file(&t.dir.join("a")).parse().unwrap()));
    }

    #[test]
    fn detached_runs_on_and_reports() {
        let t = t("detach");
        let (tx, rx) = std::sync::mpsc::channel();
        let at = reap::look(std::process::id() as i32);
        let Look::Found(me) = at else { panic!() };
        let r = Run::parse(&json!({"command": "echo $$ > a; echo hello; while [ ! -e go ]; do sleep 0.05; done; echo bye", "detach": true})).unwrap();
        let Ran::Going(s) = t.sh.run(&r, Box::new(move |d| tx.send(d.clone()).unwrap())) else {
            panic!()
        };
        let pid = wait_file(&t.dir.join("a"));
        assert!(s.contains(&format!("pid {pid}")), "{s}");
        let w = t.sh.watcher();
        assert!(w.since(me.start_us) && !w.since(u64::MAX) && t.sh.news().is_empty());
        // 边跑边看得到
        assert_eq!(wait_file(&t.dir.join("out/job-1.log")), "hello");
        std::fs::write(t.dir.join("go"), "").unwrap();
        let d = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(d.ok && d.text.starts_with("hello\nbye\n[exit code 0"), "{}", d.text);
        let news = t.sh.news();
        assert!(news.len() == 1 && news[0].starts_with("job 1 ended: exit code 0; output: "), "{news:?}");
        t.sh.cancel(Instant::now() + Duration::from_secs(5));
        assert!(!w.since(me.start_us) && t.sh.news().is_empty());
    }

    /// 人打断：后台的整组也没了，说得清是人停的。
    #[test]
    fn cancel_stops_background_jobs() {
        let t = t("cancel");
        let (tx, rx) = std::sync::mpsc::channel();
        let r = Run::parse(&json!({"command": "trap '' TERM; sleep 100 & echo $! > a; echo $$ > b; wait; sleep 100", "detach": true})).unwrap();
        assert!(matches!(t.sh.run(&r, Box::new(move |d| tx.send(d.clone()).unwrap())), Ran::Going(_)));
        let pids: Vec<i32> = ["a", "b"].iter().map(|f| wait_file(&t.dir.join(f)).parse().unwrap()).collect();
        t.sh.cancel(Instant::now() + Duration::from_secs(5));
        assert!(rx.try_recv().unwrap().text.contains("cancelled by the user"), "回来以前就报了");
        assert!(pids.into_iter().all(gone));
        assert!(t.sh.news()[0].contains("cancelled by the user"));
    }

    /// 会话收掉：后台的、另开一组脱离出去的，一个不留。
    #[test]
    fn close_leaves_nothing() {
        let t = t("close");
        let r = Run::parse(&json!({"command": "echo $$ > a; sleep 100", "detach": true})).unwrap();
        assert!(matches!(t.sh.run(&r, Box::new(|_| {})), Ran::Going(_)));
        // 另开一组、父亲先退了的
        let d = run(
            &t,
            json!({"command": "/usr/bin/perl -e 'use POSIX; if (!fork) { setpgid(0,0); open F, \">b\"; print F \"$$\\n\"; close F; close STDOUT; close STDERR; sleep 100 }'"}),
        );
        assert!(d.ok, "{}", d.text);
        let pids: Vec<i32> = ["a", "b"].iter().map(|f| wait_file(&t.dir.join(f)).parse().unwrap()).collect();
        assert!(pids.iter().all(|p| reap::uniq(*p).is_ok()));
        let ran = t.sh.close(Instant::now() + Duration::from_secs(5));
        assert_eq!(ran.len(), 2);
        // perl 是 bash 直接换成的，孩子的父亲就是组长；中间隔了几层的由主程序按它跟住的来收
        assert!(pids.into_iter().all(gone));
    }
}
