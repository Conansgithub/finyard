//! 带测试命令起一个 finyard（`FINYARD_CONTROL=1`、`FINYARD_TRACE=1`），一条一条发命令、收回答。
//! 一次会话有一个总截止，到点算失败；会话丢掉时杀掉进程。
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn mono_ms() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts 是有效的输出位置。
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

/// 量的期间有测试窗口被整个挡住过（主程序打了 `OCCLUDED <毫秒> true`）。这一项作废（F1：量的条件不成立）。
/// 故意让它被挡住的会话（`shotcovered` 的第一个窗口）不算。
pub static OCCLUDED: AtomicBool = AtomicBool::new(false);

/// 收到过的 `THREAD_STUCK` 行数（F2「连开 1 小时」要它是 0）。在读输出的线程里数，不会被命令的回答吞掉。
pub static THREAD_STUCK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    ticks: Arc<Mutex<Vec<f64>>>,
    /// `SET` 行（整数的设属性，任务 12）：单独收着，不混进命令的回答
    sets: Arc<Mutex<Vec<String>>>,
    deadline: Instant,
    quiet: bool,
    /// 被挡住也不作废（这一会话本来就要被挡住）
    may_cover: Arc<AtomicBool>,
    /// `FINYARD_PROBE_HIDE=1` 时已经藏过一次窗口（演示「看不见算作废」）
    hid: bool,
}

impl Session {
    pub fn start(exe: &Path, home: &Path, args: &[&str], limit: Duration) -> Result<Session, String> {
        let mut child = Command::new(exe)
            .args(args)
            .env("FINYARD_HOME", home)
            .env("FINYARD_TEST_SCREEN", crate::cg::screen_name())
            .env("FINYARD_CONTROL", "1")
            .env("FINYARD_TRACE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("起不来：{e}"))?;
        println!("起了 finyard，pid {}", child.id());
        let stdout = child.stdout.take().ok_or("没有标准输出")?;
        let (tx, rx) = std::sync::mpsc::channel();
        let ticks = Arc::new(Mutex::new(vec![]));
        let t = ticks.clone();
        let sets = Arc::new(Mutex::new(vec![]));
        let s2 = sets.clone();
        let may_cover = Arc::new(AtomicBool::new(false));
        let mc = may_cover.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(ms) = line.strip_prefix("TICK ").and_then(|v| v.trim().parse::<f64>().ok()) {
                    t.lock().unwrap_or_else(|e| e.into_inner()).push(ms);
                } else if line.starts_with("THREAD_STUCK ") {
                    println!("< {line}");
                    THREAD_STUCK.fetch_add(1, Ordering::SeqCst);
                } else if line.starts_with("OCCLUDED ") {
                    println!("< {line}");
                    if line.ends_with(" true") && !mc.load(Ordering::SeqCst) {
                        OCCLUDED.store(true, Ordering::SeqCst);
                    }
                } else if line.starts_with("SET ") {
                    s2.lock().unwrap_or_else(|e| e.into_inner()).push(line);
                } else if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Session {
            stdin: child.stdin.take(),
            child,
            lines: rx,
            ticks,
            sets,
            deadline: Instant::now() + limit,
            quiet: false,
            may_cover,
            hid: false,
        })
    }

    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    pub fn is_quiet(&self) -> bool {
        self.quiet
    }

    /// 不逐条打印命令和回答（循环几百次时用）。
    pub fn quiet(&mut self, q: bool) {
        self.quiet = q;
    }

    fn next_line(&mut self) -> Result<String, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(left) {
            Ok(l) => Ok(l),
            Err(RecvTimeoutError::Timeout) => Err("到了这次会话的总时限".into()),
            Err(RecvTimeoutError::Disconnected) => Err("finyard 的标准输出关了（进程没了？）".into()),
        }
    }

    /// 这一会话本来就要被挡住：被挡住不作废。`false` 收回（`presented` 只在自己藏窗口的那一段用）。
    pub fn may_be_covered(&self, on: bool) {
        self.may_cover.store(on, Ordering::SeqCst);
    }

    /// 等到界面线程开始走（第一个 TICK）。
    /// `FINYARD_PROBE_HIDE=1`：接着把窗口藏起来 0.8 秒再显示，主程序会打 `OCCLUDED … true`，这一项就该作废。
    /// 只给「看不见算作废」的检查（`covervoid`）用，正常跑不设。
    /// 原来是另起一个 finyard 测试窗口盖住它，可是 macOS 上被同样大小的 finyard 窗口盖住时下面那个不报 OCCLUDED（任务 16 后一半实测），
    /// 证明不了；协调者定改成藏窗口。被别的程序的窗口盖住会不会报，留给手测。
    pub fn ready(&mut self) -> Result<(), String> {
        while self.ticks.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            if Instant::now() > self.deadline {
                return Err("等第一个 TICK 到了总时限".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if std::env::var("FINYARD_PROBE_HIDE").is_ok_and(|v| v == "1") && !self.hid {
            self.hid = true;
            println!("FINYARD_PROBE_HIDE=1：把测试窗口藏 0.8 秒");
            self.cmd("window hide")?;
            std::thread::sleep(Duration::from_millis(800));
            self.cmd("window show")?;
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(())
    }

    /// 发一条命令，收到 `OK`/`ERR` 为止，返回中间的回答行。`ERR` 算失败。
    pub fn cmd(&mut self, c: &str) -> Result<Vec<String>, String> {
        if !self.quiet {
            println!("> {c}");
        }
        let stdin = self.stdin.as_mut().ok_or("标准输入已关")?;
        writeln!(stdin, "{c}").and_then(|_| stdin.flush()).map_err(|e| format!("写命令失败：{e}"))?;
        let mut out = vec![];
        loop {
            let l = self.next_line()?;
            if !self.quiet {
                println!("< {l}");
            }
            if l == format!("OK {c}") {
                return Ok(out);
            }
            if l.starts_with(&format!("ERR {c}")) {
                return Err(format!("命令失败：{l}"));
            }
            out.push(l);
        }
    }

    /// 等一行以 `prefix` 开头的输出，最多等 `wait`。等到返回这一行，没等到返回 `None`。别的行丢掉。
    pub fn wait_for(&mut self, prefix: &str, wait: Duration) -> Result<Option<String>, String> {
        let until = (Instant::now() + wait).min(self.deadline);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) if l.starts_with(prefix) => {
                    println!("< {l}");
                    return Ok(Some(l));
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) if Instant::now() < self.deadline => return Ok(None),
                Err(RecvTimeoutError::Timeout) => return Err("到了这次会话的总时限".into()),
                Err(RecvTimeoutError::Disconnected) => return Err("finyard 的标准输出关了（进程没了？）".into()),
            }
        }
    }

    /// 某个插件某个整数属性应用过的值，按先后：(视图, 值)。
    pub fn set_values(&self, id: &str, name: &str) -> Vec<(u64, i64)> {
        self.sets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|l| {
                let w: Vec<&str> = l.strip_prefix("SET ")?.split_whitespace().collect();
                // SET <毫秒> <插件> view=<v> <名字>=<值>
                if w.get(1) != Some(&id) {
                    return None;
                }
                let view = w.get(2)?.strip_prefix("view=")?.parse().ok()?;
                let (k, v) = w.get(3)?.split_once('=')?;
                (k == name).then_some((view, v.parse().ok()?))
            })
            .collect()
    }

    pub fn tick_mark(&self) -> usize {
        self.ticks.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 从 `mark` 起相邻 TICK 的最大间隔，再算上最后一个 TICK 到现在。
    pub fn tick_max_gap(&self, mark: usize) -> Result<f64, String> {
        let t = self.ticks.lock().unwrap_or_else(|e| e.into_inner());
        let s = &t[mark.saturating_sub(1)..];
        if s.is_empty() {
            return Err("这期间没有 TICK，没法算".into());
        }
        let gaps = s.windows(2).map(|w| w[1] - w[0]);
        let tail = mono_ms() - s[s.len() - 1];
        Ok(gaps.fold(tail, f64::max))
    }

    /// 发 `quit`，等进程自己退出，退出码必须是 0。进程可能来不及回 `OK` 就退了，所以不等回答。
    pub fn quit(&mut self) -> Result<(), String> {
        println!("> quit");
        let stdin = self.stdin.as_mut().ok_or("标准输入已关")?;
        writeln!(stdin, "quit").and_then(|_| stdin.flush()).map_err(|e| format!("写命令失败：{e}"))?;
        self.wait_exit()
    }

    /// 发一条会让主程序死掉的命令（`panic`），不等回答；然后等它退出，最多 `wait`。返回退出状态，没退出返回 `None`。
    pub fn send_and_wait_death(&mut self, c: &str, wait: Duration) -> Result<Option<std::process::ExitStatus>, String> {
        println!("> {c}");
        let stdin = self.stdin.as_mut().ok_or("标准输入已关")?;
        writeln!(stdin, "{c}").and_then(|_| stdin.flush()).map_err(|e| format!("写命令失败：{e}"))?;
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if let Some(s) = self.child.try_wait().map_err(|e| e.to_string())? {
                return Ok(Some(s));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(None)
    }

    fn wait_exit(&mut self) -> Result<(), String> {
        drop(self.stdin.take());
        loop {
            if let Some(s) = self.child.try_wait().map_err(|e| e.to_string())? {
                println!("finyard 退出：{s}");
                return if s.success() {
                    Ok(())
                } else {
                    Err(format!("finyard 退出码不是 0：{s}"))
                };
            }
            if Instant::now() > self.deadline {
                return Err("等 finyard 退出到了总时限".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
