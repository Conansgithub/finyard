//! 用假 claude 测这一块：起 `Agent`，收订阅事件和插件日志，查进程。
#![allow(dead_code)]
use finyard_claude::{Agent, Config, Err, Log, Timing};
use finyard_core::reap::{self, Look};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub type Events = Arc<(Mutex<Vec<(u64, String, Value)>>, Condvar)>;

pub struct H {
    pub agent: Agent,
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub flog: PathBuf,
    pub ev: Events,
    pub logs: Arc<Mutex<Vec<String>>>,
    pub extra: Vec<String>,
    pub done: bool,
    /// 收尾时不删数据目录（重起插件那项用）
    pub keep: bool,
}

pub fn fake() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-claude"))
}

pub fn quick() -> Timing {
    Timing {
        idle_stop: Duration::from_secs(3600),
        unload: Duration::from_secs(3600),
        init_wait: Duration::from_secs(5),
        interrupt_wait: Duration::from_secs(5),
        stdin_wait: Duration::from_millis(300),
        term_wait: Duration::from_millis(1000),
        delta_every: Duration::from_millis(33),
        index_delay: Duration::from_millis(200),
        path_wait: Duration::from_secs(5),
        load_delay: Duration::ZERO,
        stale_call: Duration::from_secs(8),
    }
}

impl H {
    pub fn new(name: &str, t: Timing, extra: &[&str]) -> H {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        Self::open(dir, t, extra)
    }

    /// 在已有的数据目录上起（重起插件）。
    pub fn open(dir: PathBuf, t: Timing, extra: &[&str]) -> H {
        let flog = dir.join("fake.log");
        let mut ex: Vec<String> = vec!["--fake-log".into(), flog.display().to_string()];
        ex.extend(extra.iter().map(|s| s.to_string()));
        Self::with(dir, t, ex, Some(fake()), false)
    }

    /// 真的 claude：模型通过 `FINYARD_REAL_CLAUDE_MODEL` 指定（默认 `claude-haiku-4-5`），每次限 0.2 美元。
    /// 和 claude 之间的每一行记进 `<目录>/trace.log`。启动前核对模型与预算参数。
    pub fn real(dir: PathBuf) -> H {
        Self::real_t(dir, Duration::from_secs(600))
    }

    pub fn real_model() -> String {
        std::env::var("FINYARD_REAL_CLAUDE_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "claude-haiku-4-5".into())
    }

    pub fn real_alt_model() -> String {
        std::env::var("FINYARD_REAL_CLAUDE_ALT_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "claude-sonnet-4-5".into())
    }

    pub fn real_t(dir: PathBuf, idle_stop: Duration) -> H {
        let model = Self::real_model();
        let alt = Self::real_alt_model();
        let settings = serde_json::json!({
            "env": {
                "ANTHROPIC_SMALL_FAST_MODEL": model,
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": model,
            },
            "modelPicker": {
                "options": [{ "model": alt, "label": "Alt Test Model" }]
            }
        })
        .to_string();
        let ex: Vec<String> = vec![
            "--model".into(),
            model,
            "--settings".into(),
            settings,
            "--max-budget-usd".into(),
            "0.2".into(),
        ];
        let t = Timing {
            idle_stop,
            ..Default::default()
        };
        Self::with(dir, t, ex, None, true)
    }

    fn with(dir: PathBuf, t: Timing, ex: Vec<String>, bin: Option<PathBuf>, real: bool) -> H {
        let shell = if real { std::env::var_os("SHELL").map(PathBuf::from) } else { None };
        Self::build(dir, t, ex, bin, shell, real)
    }

    /// 假 claude，自己给可执行文件和登录 shell。
    pub fn custom(name: &str, t: Timing, bin: PathBuf, shell: Option<PathBuf>, extra: &[&str]) -> H {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let mut ex: Vec<String> = vec!["--fake-log".into(), dir.join("fake.log").display().to_string()];
        ex.extend(extra.iter().map(|s| s.to_string()));
        Self::build(dir, t, ex, Some(bin), shell, false)
    }

    pub fn build(dir: PathBuf, t: Timing, ex: Vec<String>, bin: Option<PathBuf>, shell: Option<PathBuf>, real: bool) -> H {
        let cwd = dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let flog = dir.join("fake.log");
        let logs: Arc<Mutex<Vec<String>>> = Arc::default();
        let l2 = logs.clone();
        let ev: Events = Arc::default();
        let e2 = ev.clone();
        let cfg = Config {
            data_dir: dir.join("data"),
            claude_bin: bin,
            extra_args: ex.clone(),
            login_shell: shell,
            timing: t,
            log: Arc::new(move |s: &str| {
                eprintln!("[plugin] {} {s}", finyard_core::procinfo::mono_ms() as u64);
                if real && s.starts_with("启动 claude：") {
                    let model = Self::real_model();
                    let ok = s.contains(&format!(r#""--model","{model}""#))
                        && s.contains(&format!(r#"\"ANTHROPIC_SMALL_FAST_MODEL\":\"{model}\""#))
                        && s.contains(&format!(r#"\"ANTHROPIC_DEFAULT_HAIKU_MODEL\":\"{model}\""#))
                        && s.contains(r#""--max-budget-usd","0.2""#);
                    assert!(ok, "启动那一行不对，不起：{s}");
                }
                l2.lock().unwrap().push(s.to_string());
            }),
            trace: real.then(|| {
                let p = dir.join("trace.log");
                let f: Log = Arc::new(move |l: &str| {
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
                        let _ = writeln!(f, "{} {l}", finyard_core::procinfo::mono_ms() as u64);
                    }
                });
                f
            }),
        };
        let agent = Agent::start(
            cfg,
            Arc::new(move |sub, name, data| {
                e2.0.lock().unwrap().push((sub, name.to_string(), data));
                e2.1.notify_all();
            }),
        )
        .unwrap();
        H {
            agent,
            dir,
            cwd,
            flog,
            ev,
            logs,
            extra: ex,
            done: false,
            keep: false,
        }
    }

    pub fn call(&self, m: &str, a: Value) -> Result<Value, Err> {
        self.agent.call_wait(m, a)
    }

    pub fn ok(&self, m: &str, a: Value) -> Value {
        self.call(m, a.clone()).unwrap_or_else(|e| panic!("{m} {a} 回错：{e:?}"))
    }

    pub fn start(&self, text: &str) -> String {
        let r = self.ok("start", json!({"cwd": self.cwd, "text": text}));
        r["conv"].as_str().unwrap().to_string()
    }

    pub fn send(&self, conv: &str, text: &str) -> Value {
        self.ok("send", json!({"conv": conv, "text": text}))
    }

    /// 全部条目（一页页拿）。
    pub fn items(&self, conv: &str) -> Vec<Value> {
        let mut all = vec![];
        let mut before = Value::Null;
        loop {
            let r = self.ok("history", json!({"conv": conv, "before": before, "max": 200}));
            let mut page = r["items"].as_array().unwrap().clone();
            let first = page.first().map(|i| i["n"].clone());
            page.extend(all);
            all = page;
            if r["more"] != true {
                return all;
            }
            before = first.unwrap();
        }
    }

    pub fn kinds(&self, conv: &str) -> Vec<String> {
        self.items(conv).iter().map(|i| i["kind"].as_str().unwrap().to_string()).collect()
    }

    /// 等到有一个条目合 `f`，返回它。
    pub fn wait_item(&self, conv: &str, ms: u64, f: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let items = self.items(conv);
            if let Some(i) = items.iter().find(|i| f(i)) {
                return i.clone();
            }
            assert!(
                Instant::now() < end,
                "{ms} ms 没等到条目。现在的：{}",
                serde_json::to_string_pretty(&items).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 等到第 `k` 个 turn_end。
    pub fn wait_turns(&self, conv: &str, k: usize, ms: u64) -> Vec<Value> {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let items = self.items(conv);
            if items.iter().filter(|i| i["kind"] == "turn_end").count() >= k {
                return items;
            }
            assert!(
                Instant::now() < end,
                "{ms} ms 没等到第 {k} 个 turn_end。现在的：{}",
                serde_json::to_string_pretty(&items).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn summary(&self, conv: &str) -> Value {
        let l = self.ok("list", json!({"max": 200}));
        l["list"].as_array().unwrap().iter().find(|s| s["conv"] == conv).cloned().unwrap()
    }

    pub fn wait_state(&self, conv: &str, state: &str, ms: u64) -> Value {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let s = self.summary(conv);
            if s["state"] == state {
                return s;
            }
            assert!(Instant::now() < end, "{ms} ms 没等到 {state}：{s}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn log_lines(&self, pat: &str) -> Vec<String> {
        self.logs.lock().unwrap().iter().filter(|l| l.contains(pat)).cloned().collect()
    }

    pub fn wait_log(&self, pat: &str, ms: u64) -> String {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(l) = self.log_lines(pat).pop() {
                return l;
            }
            assert!(Instant::now() < end, "{ms} ms 没等到日志「{pat}」");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Q9：每次启动那一行，可执行文件是假的，参数对。
    pub fn check_spawn_line(&self) {
        let l = self.wait_log("启动 claude：", 3000);
        assert!(l.starts_with(&format!("启动 claude：{} ", fake().display())), "{l}");
        assert!(
            l.contains("\"--permission-prompt-tool\",\"stdio\"") && l.contains("\"--setting-sources\",\"user,project,local\""),
            "{l}"
        );
        assert!(l.contains(&self.flog.display().to_string()), "{l}");
    }

    /// 第 k 个（从 1 数）起来的 claude 的进程号。
    pub fn claude_pid(&self, k: usize) -> i32 {
        let l = self.log_lines("claude 起来了：");
        let l = l.get(k - 1).unwrap_or_else(|| panic!("没有第 {k} 个 claude：{l:?}"));
        l.split("进程号 ").nth(1).unwrap().split('，').next().unwrap().parse().unwrap()
    }

    pub fn fake_log(&self) -> String {
        std::fs::read_to_string(&self.flog).unwrap_or_default()
    }

    /// 假 claude 收到的 user 话（按先后）。
    pub fn sent_texts(&self) -> Vec<String> {
        self.fake_log()
            .lines()
            .filter_map(|l| l.strip_prefix("< "))
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["type"] == "user")
            .map(|v| v["message"]["content"].as_str().unwrap_or("").to_string())
            .collect()
    }

    pub fn bg_pids(&self) -> Vec<i32> {
        std::fs::read_to_string(self.cwd.join("bg.pid"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    pub fn wait_bg(&self, k: usize, ms: u64) -> Vec<i32> {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            let v = self.bg_pids();
            if v.len() >= k {
                return v;
            }
            assert!(Instant::now() < end, "{ms} ms 没等到后台命令");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn sub(&self, id: u64, m: &str, a: Value) -> Result<Value, Err> {
        self.agent.sub_wait(id, m, a)
    }

    pub fn events(&self, sub: u64) -> Vec<(String, Value)> {
        self.ev
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.0 == sub)
            .map(|e| (e.1.clone(), e.2.clone()))
            .collect()
    }

    /// 订阅的回包先到，补的事件随后才发：等到至少 `n` 条。
    pub fn wait_events(&self, sub: u64, n: usize) -> Vec<(String, Value)> {
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let v = self.events(sub);
            if v.len() >= n {
                return v;
            }
            assert!(Instant::now() < end, "订阅 {sub} 3 秒没等到 {n} 条事件");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn shutdown(&mut self) -> bool {
        self.done = true;
        self.agent.shutdown(Duration::from_secs(10))
    }
}

impl Drop for H {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.agent.shutdown(Duration::from_secs(10));
        }
        // 自己起的后台命令：核对过身份（起来时间晚于测试开始）才杀
        for p in self.bg_pids() {
            if alive(p) {
                eprintln!("!! 收尾时后台命令 {p} 还在，杀掉");
                reap::sig(p, libc::SIGKILL);
            }
        }
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// 进程还在（不算已经退了等回收的）。
pub fn alive(pid: i32) -> bool {
    match reap::look(pid) {
        Look::Found(_) => {
            // 僵尸也算没了：查一下状态
            let out = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let st = String::from_utf8_lossy(&out.stdout);
            !st.trim().is_empty() && !st.contains('Z')
        }
        _ => false,
    }
}

/// 等这些进程都没了，最多 `ms`。返回用了多少毫秒。
pub fn wait_gone(pids: &[i32], ms: u64) -> u64 {
    let t = Instant::now();
    while pids.iter().any(|&p| alive(p)) {
        assert!(
            t.elapsed() < Duration::from_millis(ms),
            "{ms} ms 后还在：{:?}",
            pids.iter().filter(|&&p| alive(p)).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    t.elapsed().as_millis() as u64
}

pub fn path_of(p: &Path) -> String {
    p.display().to_string()
}
