//! 经核心测这个插件：起第 1 步的测试用主程序 testhost 和看门进程，把 Claude Code 插件和 testkit 的使用方 `agentcons`
//! 放进用户插件目录、启用，使用方经核心调 `agent`。跑法见 `scripts/claude-checks.sh`
//! （先编 finyard-core 的 testhost、finyard-watcher 和 finyard-plugins 的 testkit）。
//!
//! 每一项一个标记 `fyc-p2p-<项>-<检查程序的进程号>`：数据根目录、插件、假 claude 的命令行里都带着它，
//! 收尾按它查全系统进程列表，一个都不许留。原始输出写到 `evidence/step2-05/p2p-<项>.txt`。
#![allow(dead_code)]
use finyard_core::procinfo::mono_ms;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const CLAUDE: &str = "finyard.claude";

/// 真 claude 测试默认模型（可通过 `FINYARD_REAL_CLAUDE_MODEL` 覆盖），每次限 0.2 美元。
pub fn real_model() -> String {
    std::env::var("FINYARD_REAL_CLAUDE_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "claude-haiku-4-5".into())
}

pub fn real_args() -> Vec<String> {
    let model = real_model();
    let settings = json!({
        "env": {
            "ANTHROPIC_SMALL_FAST_MODEL": model,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL": model,
        }
    })
    .to_string();
    vec![
        "--model".into(),
        model,
        "--settings".into(),
        settings,
        "--max-budget-usd".into(),
        "0.2".into(),
    ]
}

fn bin_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_finyard-claude")).parent().unwrap().to_path_buf()
}

/// 硬链接，不行再拷。
fn link(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to).unwrap();
    }
}

pub struct Ps {
    pub pid: i32,
    pub cmd: String,
}

/// 全系统进程列表里命令行带这个标记的。
pub fn ps_tagged(tag: &str) -> Vec<Ps> {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,stat=,command="]).output().expect("ps 起不来");
    assert!(out.status.success(), "ps 失败，没法验证有没有残留");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(tag) && !l.contains("/bin/ps"))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let stat = w.next()?;
            // 僵尸是退了还没被回收，不算留下
            (!stat.contains('Z')).then(|| Ps {
                pid,
                cmd: w.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

pub struct Kit {
    pub name: String,
    pub tag: String,
    pub home: PathBuf,
    pub work: PathBuf,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: Arc<(Mutex<Vec<String>>, Condvar)>,
    notes: Vec<String>,
    seq: u64,
    done: bool,
}

impl Kit {
    pub fn home_of(name: &str) -> PathBuf {
        std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fyc-p2p-{name}-{}", std::process::id()))
    }

    /// 起测试用主程序，启用 Claude Code 插件和这几个使用方，等它们都在跑。
    /// `fake`：给假 claude 的参数；`None` 是真 claude（带预算上限与测试模型参数）。`env` 里的 `{home}` 换成数据根目录。
    pub fn new(name: &str, consumers: &[&str], env: &[(&str, &str)], fake: Option<&[&str]>) -> Kit {
        let home = Self::home_of(name);
        let tag = home.file_name().unwrap().to_string_lossy().to_string();
        let _ = std::fs::remove_dir_all(&home);
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bin = bin_dir();
        for (f, to) in [("examples/testhost", "dist/testhost"), ("finyard-watcher", "dist/finyard-watcher")] {
            assert!(
                bin.join(f).exists(),
                "没有 {f}：先 cargo build -p finyard-core --bins --examples（scripts/claude-checks.sh 会做）"
            );
            link(&bin.join(f), &home.join(to));
        }
        assert!(
            bin.join("testkit").exists(),
            "没有 testkit：先 cargo build -p finyard-plugins --bins（scripts/claude-checks.sh 会做）"
        );
        // 和发行时一样当内置插件（`stage.sh` 摆的 plugins/claude）：内置的默认启用
        let pdir = home.join("builtin/claude");
        std::fs::create_dir_all(pdir.join("bin")).unwrap();
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/claude/plugin.toml");
        std::fs::copy(manifest, pdir.join("plugin.toml")).unwrap();
        link(Path::new(env!("CARGO_BIN_EXE_finyard-claude")), &pdir.join("bin/finyard-claude"));
        for c in consumers {
            let d = home.join("plugins").join(c);
            link(&bin.join("testkit"), &d.join("testkit"));
            let toml = format!(
                "id = \"{c}\"\nname = \"测试 {c}\"\nversion = \"0.1\"\nprotocol = 1\nuses = [\"agent\"]\n[process]\nexec = \"testkit\"\nargs = [\"agentcons\", \"{tag}\"]\n"
            );
            std::fs::write(d.join("plugin.toml"), toml).unwrap();
        }
        let mut cmd = Command::new(home.join("dist/testhost"));
        cmd.arg(home.join("dist/finyard-watcher"))
            .arg("--builtin")
            .arg(home.join("builtin"))
            .env("FINYARD_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        match fake {
            Some(extra) => {
                let mut a = vec!["--fake-log".to_string(), home.join("fake.log").display().to_string()];
                a.extend(extra.iter().map(|s| s.to_string()));
                cmd.env("FINYARD_CLAUDE_BIN", env!("CARGO_BIN_EXE_fake-claude"))
                    .env("FINYARD_CLAUDE_ARGS", json!(a).to_string());
            }
            None => {
                cmd.env_remove("FINYARD_CLAUDE_BIN").env("FINYARD_CLAUDE_ARGS", json!(real_args()).to_string());
            }
        }
        for (k, v) in env {
            cmd.env(k, v.replace("{home}", &home.display().to_string()));
        }
        let mut child = cmd.spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let lines: Arc<(Mutex<Vec<String>>, Condvar)> = Arc::default();
        let l2 = lines.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                l2.0.lock().unwrap_or_else(|e| e.into_inner()).push(l);
                l2.1.notify_all();
            }
        });
        let stdin = child.stdin.take();
        let mut k = Kit {
            name: name.into(),
            tag,
            home,
            work,
            child: Some(child),
            stdin,
            lines,
            notes: vec![],
            seq: 0,
            done: false,
        };
        k.note(&format!("标记 {}", k.tag));
        k.wait_line("WATCHER_SPAWNED 0", 0, 5000);
        let mut ids = vec![CLAUDE];
        ids.extend(consumers);
        for id in consumers {
            k.wait_state(id, "discovered", 0, 5000);
            k.cmd(&format!("enable {id}"));
        }
        for id in &ids {
            k.wait_state(id, "running", 0, 10_000);
        }
        k
    }

    pub fn note(&mut self, s: &str) {
        let l = format!("{:.1} NOTE {s}", mono_ms());
        eprintln!("[{}] {l}", self.name);
        self.notes.push(l);
    }

    pub fn cmd(&mut self, s: &str) {
        self.note(&format!("命令 {}", &s[..s.floor_char_boundary(300)]));
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{s}").unwrap();
        w.flush().unwrap();
    }

    pub fn all(&self) -> Vec<String> {
        self.lines.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn len(&self) -> usize {
        self.lines.0.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 从第 `from` 行起等第一个包含 `pat` 的行。
    pub fn wait_line(&self, pat: &str, from: usize, ms: u64) -> String {
        let end = Instant::now() + Duration::from_millis(ms);
        let (m, cv) = &*self.lines;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(l) = g.iter().skip(from).find(|l| l.contains(pat)) {
                return l.clone();
            }
            let now = Instant::now();
            if now >= end {
                drop(g);
                panic!("[{}] {ms} ms 内没等到「{pat}」", self.name);
            }
            g = cv.wait_timeout(g, end - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// 等这个插件到这个状态（`PLUGIN <键> <id> <状态>` 行）。
    pub fn wait_state(&self, id: &str, st: &str, from: usize, ms: u64) -> String {
        let pat = format!(" {id} {st} ");
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(l) = self.all().iter().skip(from).find(|l| l.contains(" PLUGIN ") && l.contains(&pat)) {
                return l.clone();
            }
            assert!(Instant::now() < end, "[{}] {ms} ms 内 {id} 没到「{st}」", self.name);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 第 `from` 行起，使用方 `c` 写回的：（主程序打出这一行的时刻，值）。
    pub fn got(&self, c: &str, from: usize) -> Vec<(f64, Value)> {
        let pat = format!(" MSG {c} ");
        self.all()
            .iter()
            .skip(from)
            .filter(|l| l.contains(&pat))
            .filter_map(|l| {
                let v: Value = serde_json::from_str(&l[l.find('{')?..]).ok()?;
                let t: f64 = l.split(' ').next()?.parse().ok()?;
                (v["name"] == "got").then(|| (t, v["value"].clone()))
            })
            .collect()
    }

    pub fn wait_got(&self, c: &str, from: usize, ms: u64, f: impl Fn(&Value) -> bool) -> (f64, Value) {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(x) = self.got(c, from).into_iter().find(|x| f(&x.1)) {
                return x;
            }
            assert!(Instant::now() < end, "[{}] {ms} ms 内 {c} 没收到要的", self.name);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 使用方 `c` 经核心调 `agent` 的一个方法，等回包：`{t:"reply", ok}` 或 `{t:"reply", code}`。
    pub fn call(&mut self, c: &str, method: &str, args: Value) -> Value {
        self.seq += 1;
        let tag = self.seq;
        let from = self.len();
        self.cmd(&format!("cb {c} call {}", json!([method, args, tag])));
        self.wait_got(c, from, 70_000, |v| v["t"] == "reply" && v["tag"] == tag).1
    }

    pub fn ok(&mut self, c: &str, method: &str, args: Value) -> Value {
        let r = self.call(c, method, args.clone());
        assert!(r.get("code").is_none(), "{method} {args} 回错：{r}");
        r["ok"].clone()
    }

    /// 订阅，返回使用方这边的号。
    pub fn sub(&mut self, c: &str, method: &str, args: Value) -> u64 {
        self.seq += 1;
        let tag = self.seq;
        let from = self.len();
        self.cmd(&format!("cb {c} sub {}", json!([method, args, tag])));
        let r = self.wait_got(c, from, 15_000, |v| v["t"] == "subbed" && v["tag"] == tag).1;
        r["sub"].as_u64().unwrap_or_else(|| panic!("订阅 {method} {args} 不成：{r}"))
    }

    /// 第 `from` 行起，使用方 `c` 这个订阅收到的事件：（时刻，名字，内容，lat）。
    pub fn events(&self, c: &str, sub: u64, from: usize) -> Vec<(f64, String, Value, Value)> {
        self.got(c, from)
            .into_iter()
            .filter(|x| x.1["t"] == "event" && x.1["sub"] == sub)
            .map(|(t, v)| (t, v["name"].as_str().unwrap_or("").to_string(), v["data"].clone(), v["lat"].clone()))
            .collect()
    }

    /// 插件根进程号：`SPAWNED <id> <代> <pid>` 里最新的一个。
    pub fn pid_of(&self, id: &str) -> i32 {
        let l = self.all().into_iter().rev().find(|l| l.contains(&format!(" SPAWNED {id} "))).expect("还没起");
        l.rsplit(' ').next().unwrap().parse().unwrap()
    }

    /// kill -9 一个插件。进程号是这个测试用主程序刚报的 `SPAWNED`，并核对命令行带着这一项的标记。
    pub fn kill(&mut self, id: &str) -> i32 {
        let pid = self.pid_of(id);
        assert!(ps_tagged(&self.tag).iter().any(|p| p.pid == pid), "{id} 的进程 {pid} 不是这一项起的");
        self.note(&format!("kill -9 {id}（进程号 {pid}）"));
        // SAFETY: 只是发信号，进程号核对过。
        unsafe { libc::kill(pid, libc::SIGKILL) };
        pid
    }

    /// 插件日志（`logs/plugins/` 下名字里带 claude 的）。
    pub fn plugin_log(&self) -> String {
        let mut s = String::new();
        if let Ok(rd) = std::fs::read_dir(self.home.join("logs/plugins")) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().contains("claude") {
                    s += &std::fs::read_to_string(e.path()).unwrap_or_default();
                }
            }
        }
        s
    }

    pub fn wait_plugin_log(&self, pat: &str, k: usize, ms: u64) -> Vec<String> {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let v: Vec<String> = self.plugin_log().lines().filter(|l| l.contains(pat)).map(str::to_string).collect();
            if v.len() >= k {
                return v;
            }
            assert!(Instant::now() < end, "[{}] {ms} ms 插件日志里没等到 {k} 行「{pat}」", self.name);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 第 k 个（从 1 数）起来的 claude 的进程号（插件日志「claude 起来了」那一行）。
    pub fn claude_pid(&self, k: usize) -> i32 {
        let l = self.wait_plugin_log("claude 起来了", k, 10_000).remove(k - 1);
        l.split("进程号 ").nth(1).unwrap().split('，').next().unwrap().parse().unwrap()
    }

    pub fn fake_log(&self) -> String {
        std::fs::read_to_string(self.home.join("fake.log")).unwrap_or_default()
    }

    /// 打 `STATS`，返回测试用主程序空循环两轮之间最长多少毫秒（底噪，C10 的量法）。
    pub fn loopgap(&mut self) -> i64 {
        let from = self.len();
        self.cmd("stats");
        let l = self.wait_line("STATS", from, 3000);
        l.split("loopgap=").nth(1).and_then(|r| r.split_whitespace().next()).unwrap().parse().unwrap()
    }

    /// 正常收尾：退出测试用主程序，带标记的进程一个都不许留。
    pub fn finish(mut self) {
        let left = self.cleanup();
        assert_eq!(left, 0, "[{}] 收尾时有残留，见证据文件", self.name);
    }

    fn cleanup(&mut self) -> usize {
        self.done = true;
        if self.child.is_some() && self.stdin.is_some() {
            let from = self.len();
            self.cmd("quit");
            let end = Instant::now() + Duration::from_secs(15);
            while Instant::now() < end && !self.all().iter().skip(from).any(|l| l.contains("SHUTDOWN_DONE")) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if let Some(mut c) = self.child.take() {
            drop(self.stdin.take());
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) && c.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        let t = Instant::now();
        let mut left = ps_tagged(&self.tag);
        while !left.is_empty() && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(50));
            left = ps_tagged(&self.tag);
        }
        if left.is_empty() {
            self.note("收尾：没有残留");
        } else {
            for p in &left {
                // 核对身份：命令行里带着这一项的标记
                if p.cmd.contains(&self.tag) {
                    // SAFETY: 只是发信号。
                    unsafe { libc::kill(p.pid, libc::SIGKILL) };
                }
            }
            let msg = format!(
                "收尾：残留 {} 个，已杀掉：{:?}",
                left.len(),
                left.iter().map(|p| format!("{} {}", p.pid, p.cmd)).collect::<Vec<_>>()
            );
            self.note(&msg);
        }
        let mut text = self.all();
        text.extend(self.notes.clone());
        let t = |l: &str| l.split(' ').next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        text.sort_by(|a, b| t(a).total_cmp(&t(b)));
        let mut body: String = text
            .iter()
            .map(|l| {
                if l.len() > 4000 {
                    format!("{}…（{} 字节）", &l[..l.floor_char_boundary(4000)], l.len())
                } else {
                    l.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        for (name, s) in [
            ("logs/host.log", std::fs::read_to_string(self.home.join("logs/host.log")).unwrap_or_default()),
            ("插件日志", self.plugin_log()),
        ] {
            let shown = if s.len() > 40_000 {
                format!("（{} 字节，只留开头）\n{}", s.len(), &s[..s.floor_char_boundary(20_000)])
            } else {
                s
            };
            body += &format!("\n\n==== {name}\n{shown}");
        }
        let ev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evidence/step2-05");
        let _ = std::fs::create_dir_all(&ev);
        let _ = std::fs::write(ev.join(format!("p2p-{}.txt", self.name)), body + "\n");
        let _ = std::fs::remove_dir_all(&self.home);
        left.len()
    }
}

impl Drop for Kit {
    fn drop(&mut self) {
        if !self.done {
            self.cleanup();
        }
    }
}

/// 进程还在（僵尸不算）。
pub fn alive(pid: i32) -> bool {
    let out = Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let st = String::from_utf8_lossy(&out.stdout);
    !st.trim().is_empty() && !st.contains('Z')
}

/// 条目去掉 `rev`（换了一代 rev 重新数）。
pub fn strip_rev(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .map(|i| {
            let mut i = i.clone();
            i.as_object_mut().unwrap().remove("rev");
            i
        })
        .collect()
}
