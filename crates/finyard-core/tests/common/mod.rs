//! 核心集成测试共用辅助函数：启动测试宿主、等待输出行、按标记检查全系统进程列表与收尾清理。
#![allow(dead_code)]
use finyard_core::procinfo::mono_ms;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub fn bin_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_finyard-watcher")).parent().unwrap().to_path_buf()
}

pub fn testkit() -> PathBuf {
    let p = bin_dir().join("testkit");
    assert!(
        p.exists(),
        "没有 {}：先 cargo build -p finyard-plugins（scripts/lifecycle.sh 会做）",
        p.display()
    );
    p
}

pub fn evidence_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evidence/step1");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 硬链接，不行再拷。硬链接是同一个文件，系统已经执行过它，第一次执行的检查不会每次都来。
pub fn link(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to).unwrap();
    }
}

pub struct Ps {
    pub pid: i32,
    pub ppid: i32,
    pub stat: String,
    pub cmd: String,
}

/// 全系统进程列表里带这个标记的。`ps` 起不来或退出码不是 0：Err。
pub fn ps_tagged(tag: &str) -> Result<Vec<Ps>, String> {
    let out = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,pgid=,stat=,command="])
        .output()
        .map_err(|e| format!("ps 起不来：{e}"))?;
    if !out.status.success() {
        return Err(format!("ps 退出 {:?}", out.status.code()));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(tag) && !l.contains("/bin/ps"))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let ppid = w.next()?.parse().ok()?;
            let _pgid = w.next()?;
            let stat = w.next()?.to_string();
            Some(Ps {
                pid,
                ppid,
                stat,
                cmd: w.collect::<Vec<_>>().join(" "),
            })
        })
        .collect())
}

pub struct Run {
    pub prefix: String,
    pub env: Vec<(String, String)>,
    pub builtin: bool,
    pub started: bool,
    pub name: String,
    pub home: PathBuf,
    pub child: Option<Child>,
    pub stdin: Option<ChildStdin>,
    pub lines: Arc<(Mutex<Vec<String>>, Condvar)>,
    pub notes: Vec<String>,
    pub host_pid: i32,
    pub done: bool,
}

impl Run {
    pub fn new(name: &str, env: &[(&str, &str)]) -> Run {
        Self::with_bins(name, env, None)
    }

    /// `fresh`：把主程序、`finyard-watcher`、`testkit` 拷成系统没执行过的新文件（「第一次执行」那项）。
    pub fn with_bins(name: &str, env: &[(&str, &str)], fresh: Option<usize>) -> Run {
        Self::make("lifecycle", name, env, fresh, false)
    }

    /// 构造测试宿主：输出文件名以 `prefix` 开头；`builtin` 为真时附带 `--builtin <根>/builtin`（需预先放置）。
    pub fn make(prefix: &str, name: &str, env: &[(&str, &str)], fresh: Option<usize>, builtin: bool) -> Run {
        let tag = format!("fyt-{name}-{}-{}", std::process::id(), fresh.unwrap_or(0));
        let home = std::env::temp_dir().canonicalize().unwrap().join(&tag);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("dist")).unwrap();
        let put = |from: &Path, to: &Path| {
            if fresh.is_some() {
                std::fs::copy(from, to).unwrap();
            } else {
                link(from, to)
            }
        };
        put(&bin_dir().join("examples/testhost"), &home.join("dist/testhost"));
        put(&bin_dir().join("finyard-watcher"), &home.join("dist/finyard-watcher"));
        put(&testkit(), &home.join("dist/testkit"));
        let mut r = Run {
            prefix: prefix.into(),
            name: name.into(),
            home,
            child: None,
            stdin: None,
            lines: Arc::default(),
            notes: vec![],
            host_pid: 0,
            done: false,
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            builtin,
            started: false,
        };
        r.note(&format!("标记 {tag}，环境 {env:?}"));
        if !builtin {
            r.launch();
        }
        r
    }

    /// 起测试用主程序（同一个 `FINYARD_HOME`）。之前的输出行留着；返回这一次从第几行起。
    pub fn launch(&mut self) -> usize {
        self.started = true;
        let from = self.all().len();
        let mut cmd = Command::new(self.home.join("dist/testhost"));
        cmd.arg(self.home.join("dist/finyard-watcher"));
        if self.builtin {
            cmd.arg("--builtin").arg(self.home.join("builtin"));
        }
        cmd.env("FINYARD_HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        self.host_pid = child.id() as i32;
        let out = child.stdout.take().unwrap();
        let l2 = self.lines.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                l2.0.lock().unwrap_or_else(|e| e.into_inner()).push(l);
                l2.1.notify_all();
            }
        });
        self.stdin = child.stdin.take();
        self.child = Some(child);
        self.note(&format!("起测试用主程序，进程号 {}", self.host_pid));
        self.wait_from("WATCHER_SPAWNED 0", from, 5000);
        from
    }

    /// 正常退出测试用主程序（`quit`），等它自己退，最多 `ms`。
    pub fn quit(&mut self, ms: u64) {
        let from = self.all().len();
        self.cmd("quit");
        self.wait_from("SHUTDOWN_DONE", from, ms);
        let mut c = self.child.take().unwrap();
        drop(self.stdin.take());
        let t = Instant::now();
        while c.try_wait().ok().flatten().is_none() {
            assert!(t.elapsed() < Duration::from_millis(ms), "[{}] 测试用主程序 {ms} ms 没退", self.name);
            std::thread::sleep(Duration::from_millis(20));
        }
        self.note("测试用主程序退了");
    }

    /// 从第 `from` 行起等第一个包含 `pat` 的行。
    pub fn wait_from(&self, pat: &str, from: usize, ms: u64) -> String {
        let end = Instant::now() + Duration::from_millis(ms);
        let (m, cv) = &*self.lines;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(l) = g.iter().skip(from).find(|l| l.contains(pat)) {
                return l.clone();
            }
            let now = Instant::now();
            if now >= end {
                let got = g[from.min(g.len())..].join("\n");
                drop(g);
                panic!("[{}] {ms} ms 内没等到「{pat}」（从第 {from} 行起）。收到的：\n{got}", self.name);
            }
            g = cv.wait_timeout(g, end - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn tag(&self) -> String {
        self.home.file_name().unwrap().to_string_lossy().into()
    }

    pub fn note(&mut self, s: &str) {
        let l = format!("{:.1} NOTE {s}", mono_ms());
        eprintln!("[{}] {l}", self.name);
        self.notes.push(l);
    }

    /// 插件文件夹里放一份 testkit（硬链接），返回它的路径。
    pub fn plugin(&self, id: &str) -> PathBuf {
        let p = self.home.join("plugins").join(id).join("testkit");
        if !p.exists() {
            link(&self.home.join("dist/testkit"), &p);
        }
        p
    }

    pub fn start(&mut self, id: &str, role: &str, extra: &str) {
        let exe = self.plugin(id);
        let tag = self.tag();
        self.cmd(&format!("start {id} {} {role} {tag} {extra}", exe.display()));
    }

    /// 同 [`Run::start`]，但照清单写了 `detached = "keep"` 起：不跟后代。
    pub fn start_keep(&mut self, id: &str, role: &str, extra: &str) {
        let exe = self.plugin(id);
        let tag = self.tag();
        self.cmd(&format!("startkeep {id} {} {role} {tag} {extra}", exe.display()));
    }

    pub fn cmd(&mut self, s: &str) {
        self.note(&format!("命令 {s}"));
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{s}").unwrap();
        w.flush().unwrap();
    }

    pub fn all(&self) -> Vec<String> {
        self.lines.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 等到有一行包含 `pat`（从头算），返回它。总时限到了就失败。
    pub fn wait(&self, pat: &str, ms: u64) -> String {
        self.wait_n(pat, 1, ms)
    }

    /// 等到第 n 个包含 `pat` 的行。
    pub fn wait_n(&self, pat: &str, n: usize, ms: u64) -> String {
        let end = Instant::now() + Duration::from_millis(ms);
        let (m, cv) = &*self.lines;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(l) = g.iter().filter(|l| l.contains(pat)).nth(n - 1) {
                return l.clone();
            }
            let now = Instant::now();
            if now >= end {
                let got = g.join("\n");
                drop(g); // 不带着锁失败，收尾还要读
                panic!("[{}] {ms} ms 内没等到第 {n} 个「{pat}」。收到的：\n{got}", self.name);
            }
            g = cv.wait_timeout(g, end - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn count(&self, pat: &str) -> usize {
        self.all().iter().filter(|l| l.contains(pat)).count()
    }

    pub fn ps(&self) -> Vec<Ps> {
        ps_tagged(&self.tag()).unwrap_or_else(|e| panic!("查进程列表失败，没法验证：{e}"))
    }

    pub fn stats(&mut self) -> (i64, i64, i64, i64) {
        let n = self.count("STATS");
        self.cmd("stats");
        let l = self.wait_n("STATS", n + 1, 3000);
        let v = |k: &str| {
            l.split(&format!("{k}="))
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|v| v.parse().ok())
                .unwrap()
        };
        (v("threads"), v("fds"), v("stuck"), v("loopgap"))
    }

    /// 插件根进程号：`SPAWNED <id> <代> <pid>` 里最新的一个。
    pub fn pid_of(&self, id: &str) -> i32 {
        let l = self.all().into_iter().rev().find(|l| l.contains(&format!("SPAWNED {id} "))).expect("还没起");
        l.rsplit(' ').next().unwrap().parse().unwrap()
    }

    pub fn watcher_pid(&self, wgen: u64) -> i32 {
        let l = self.wait(&format!("WATCHER_SPAWNED {wgen} "), 10_000);
        l.rsplit(' ').next().unwrap().parse().unwrap()
    }

    /// 等测试用主程序自己退出，最多 `ms` 毫秒。返回结束它的信号（正常退出是 `None`，到点也是 `None`）。
    pub fn wait_host_exit(&mut self, ms: u64) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        let c = self.child.as_mut()?;
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            if let Ok(Some(st)) = c.try_wait() {
                return st.signal();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn kill_host(&mut self) {
        self.note("kill -9 测试用主程序");
        // 直接子进程，还没回收：进程号不会被别人占
        unsafe { libc::kill(self.host_pid, libc::SIGKILL) };
    }

    /// 等全部带标记的进程消失。`from` 是触发的那一刻（单调钟毫秒），`ms` 从它算起，是绝对截止
    /// 调这个函数晚了，晚的那段也算在里面。返回用了几毫秒；到截止还有就返回 Err（剩下的）。
    /// 一次查询查完的时刻才算「这一刻没有了」：查完已经过了截止，查到空的也不算过。
    pub fn wait_gone(&self, from: f64, ms: u64, keep: impl Fn(&Ps) -> bool) -> Result<f64, Vec<String>> {
        loop {
            let left: Vec<Ps> = self.ps().into_iter().filter(|p| p.pid != self.host_pid && !keep(p)).collect();
            let t = mono_ms() - from;
            if left.is_empty() && t <= ms as f64 {
                return Ok(t);
            }
            if t >= ms as f64 {
                let mut v: Vec<String> = left.iter().map(|p| format!("{} {} {} {}", p.pid, p.ppid, p.stat, p.cmd)).collect();
                v.push(format!("从触发起 {t:.1} ms，截止 {ms} ms"));
                return Err(v);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.home.join(rel)).unwrap_or_default()
    }

    /// 收尾：带标记的进程一个都不许留。留下的核对身份后杀掉，记下来，这一项算不过。
    pub fn finish(mut self) {
        self.done = true;
        let left = self.cleanup();
        assert_eq!(left, 0, "[{}] 收尾时有残留，见证据文件", self.name);
    }

    /// 对照项：留下的是预料之中的（D6），由收尾杀掉。
    pub fn finish_expect_residue(mut self) {
        self.done = true;
        self.cleanup();
    }

    /// 返回收尾时找到的残留个数。
    pub fn cleanup(&mut self) -> usize {
        if let Some(mut c) = self.child.take() {
            drop(self.stdin.take()); // 测试用主程序读到结尾就正常退出
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) && c.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        // 主程序退了以后，看门进程收尾、读到结尾的插件自己退，都要一点时间
        let t = Instant::now();
        let mut left = ps_tagged(&self.tag());
        while left.as_ref().is_ok_and(|v| !v.is_empty()) && t.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(50));
            left = ps_tagged(&self.tag());
        }
        match &left {
            Ok(v) if v.is_empty() => self.note("收尾：没有残留"),
            Ok(v) => {
                for p in v {
                    // 核对身份：命令行里带着这一项的标记
                    if p.cmd.contains(&self.tag()) {
                        unsafe { libc::kill(p.pid, libc::SIGKILL) };
                    }
                }
                let msg = format!(
                    "收尾：残留 {} 个，已杀掉：{:?}",
                    v.len(),
                    v.iter().map(|p| format!("{} {}", p.pid, p.cmd)).collect::<Vec<_>>()
                );
                self.note(&msg);
                std::thread::sleep(Duration::from_millis(200));
                let again = ps_tagged(&self.tag()).map(|v| v.len());
                self.note(&format!("收尾后再查：{again:?}"));
            }
            Err(e) => self.note(&format!("收尾：查进程列表失败 {e}")),
        }
        let mut text = self.all();
        text.extend(self.notes.clone());
        text.sort_by(|a, b| {
            let t = |l: &str| l.split(' ').next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            t(a).total_cmp(&t(b))
        });
        let mut body = text.join("\n");
        for log in ["logs/watcher.log", "logs/host.log"] {
            let s = self.file(log);
            if !s.is_empty() {
                body += &format!("\n\n==== {log}\n{s}");
            }
        }
        if let Ok(rd) = std::fs::read_dir(self.home.join("logs/plugins")) {
            let mut names: Vec<_> = rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            names.sort();
            for n in names {
                let s = self.file(&format!("logs/plugins/{n}"));
                let shown: String = if s.len() > 20_000 {
                    format!("（{} 字节，只留开头）\n{}", s.len(), &s[..s.floor_char_boundary(4000)])
                } else {
                    s
                };
                body += &format!("\n\n==== logs/plugins/{n}\n{shown}");
            }
        }
        let _ = std::fs::write(evidence_dir().join(format!("{}-{}.txt", self.prefix, self.name)), body + "\n");
        let _ = std::fs::remove_dir_all(&self.home);
        match left {
            Ok(v) => v.len(),
            Err(_) => usize::MAX,
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if !self.done {
            self.cleanup();
        }
    }
}

pub fn t_of(l: &str) -> f64 {
    l.split(' ').next().unwrap().parse().unwrap()
}

pub fn at_field(l: &str) -> f64 {
    l.split("at=").nth(1).and_then(|r| r.split_whitespace().next()).unwrap().parse().unwrap()
}

pub fn ms_field(l: &str) -> f64 {
    l.split("ms=").nth(1).and_then(|r| r.split_whitespace().next()).unwrap().parse().unwrap()
}

pub fn sig(pid: i32, s: i32) {
    unsafe { libc::kill(pid, s) };
}
