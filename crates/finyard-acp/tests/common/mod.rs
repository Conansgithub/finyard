//! 用 `fake-acp`（或者一段脚本）当外部代理测引擎：起 `Agent`，收订阅事件、插件日志、报给核心的事实，查进程。
#![allow(dead_code)]
use finyard_acp::backend::{Backend, SourceKind, builtin_fallback};
use finyard_acp::driver::Waits;
use finyard_acp::link::Call;
use finyard_acp::{Agent, Config, Err, Link, Timing, acp, registry};
use finyard_core::reap::{self, Look};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

pub type Events = Arc<(Mutex<Vec<(u64, String, Value)>>, Condvar)>;

/// 编好的 `fake-acp`。单独测这个 crate 时 cargo 不会顺手编它，找不到就在这里编一次。
pub fn fake() -> PathBuf {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if finyard_fake_acp::find_bin().is_none() {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut c = std::process::Command::new(cargo);
            c.args(["build", "--offline", "-j", "4", "-p", "finyard-fake-acp"]);
            if !cfg!(debug_assertions) {
                c.arg("--release");
            }
            assert!(c.status().expect("起不了 cargo").success(), "编不了 fake-acp");
        }
    });
    finyard_fake_acp::find_bin().expect("找不到 fake-acp")
}

pub fn quick() -> Timing {
    Timing {
        init_wait: Duration::from_secs(10),
        interrupt_wait: Duration::from_secs(5),
        waits: Waits {
            stdin: Duration::from_millis(800),
            term: Duration::from_millis(800),
            bye: Duration::from_millis(500),
            write: Duration::from_secs(5),
        },
        index_delay: Duration::from_millis(50),
        ..Timing::default()
    }
}

pub struct H {
    pub agent: Agent,
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub ev: Events,
    pub logs: Arc<Mutex<Vec<String>>>,
    pub facts: Arc<Mutex<Vec<(String, Value)>>>,
    /// 请主程序收过后代的代理：（进程号，唯一编号）
    pub reaped: Arc<Mutex<Vec<(i32, u64)>>>,
    /// 接着（模拟的）核心的协调通道，见 [`H::linked`]
    pub link: Option<Link>,
    /// 收尾时不删数据目录（重起插件那几项用）
    pub keep: bool,
    done: bool,
}

pub fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().canonicalize().unwrap().join(format!("fya-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("work")).unwrap();
    d
}

/// 构造一个供离线引擎测试使用的模拟外部 ACP 后端（不依赖任何内置写死代理）。
pub fn fake_backend(name: &str, bin: PathBuf, args: Vec<String>) -> Backend {
    Backend {
        name: name.into(),
        title: name.into(),
        bins: vec![],
        bin: Some(bin.clone()),
        args,
        env_bins: vec![],
        missing: format!("找不到 {name}"),
        login: format!("{name} 没登录"),
        open: acp::open,
        inside: false,
        source: SourceKind::Custom,
        installed: true,
        enabled: true,
        bin_path: Some(bin),
        via: Some("custom".into()),
        extra: Default::default(),
    }
}

impl H {
    /// 显式配置模拟后端 `fake-acp`（并设为默认）与末尾兜底 `freehand`；会话记在 `<目录>/state`，续得上。
    pub fn new(name: &str, t: Timing, extra: &[&str]) -> H {
        Self::open(tmp(name), t, extra)
    }

    /// 在已有的数据目录上起（重起插件）。
    pub fn open(dir: PathBuf, t: Timing, extra: &[&str]) -> H {
        let mut args: Vec<String> = vec![
            "--fake-state".into(),
            dir.join("state").display().to_string(),
            "--fake-log".into(),
            dir.join("fake.log").display().to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        Self::with(dir, t, fake(), args)
    }

    /// 拿一段 `/bin/sh` 脚本当代理。
    pub fn script(name: &str, t: Timing, script: &str) -> H {
        let dir = tmp(name);
        let p = dir.join("agent.sh");
        std::fs::write(&p, script).unwrap();
        Self::with(dir, t, "/bin/sh".into(), vec![p.display().to_string()])
    }

    pub fn with(dir: PathBuf, t: Timing, bin: PathBuf, args: Vec<String>) -> H {
        let backends = vec![fake_backend("fake-acp", bin, args), builtin_fallback()];
        Self::build_cfg(dir, t, backends, Some("fake-acp".into()), false, None, None, None, None)
    }

    pub fn build(dir: PathBuf, timing: Timing, backends: Vec<Backend>, login_shell: Option<PathBuf>) -> H {
        Self::build_cfg(dir, timing, backends, None, false, None, None, login_shell, None)
    }

    /// 三源目录模式（`catalog_mode = true`，默认 `default_backend = None`），用于 W1 目录与热重载集成测试。
    pub fn catalog(
        dir: PathBuf,
        timing: Timing,
        login_shell: Option<PathBuf>,
        fetcher: Option<Arc<dyn registry::RegistryFetcher>>,
        on_backends: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    ) -> H {
        Self::build_cfg(dir, timing, vec![], None, true, on_backends, fetcher, login_shell, None)
    }

    /// 和 [`H::new`] 一样，另外照插件的接法接上协调通道，核心由 `call` 扮。
    pub fn linked(name: &str, call: Call) -> H {
        let dir = tmp(name);
        let args = ["--fake-state", "state", "--fake-log", "fake.log"];
        let args: Vec<String> = args
            .iter()
            .map(|a| {
                if a.starts_with('-') {
                    a.to_string()
                } else {
                    dir.join(a).display().to_string()
                }
            })
            .collect();
        let backends = vec![fake_backend("fake-acp", fake(), args), builtin_fallback()];
        Self::build_cfg(dir, quick(), backends, Some("fake-acp".into()), false, None, None, None, Some(call))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_cfg(
        dir: PathBuf,
        timing: Timing,
        backends: Vec<Backend>,
        default_backend: Option<String>,
        catalog_mode: bool,
        on_backends: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
        fetcher: Option<Arc<dyn registry::RegistryFetcher>>,
        login_shell: Option<PathBuf>,
        call: Option<Call>,
    ) -> H {
        let cwd = dir.join("work");
        let (logs, facts, ev) = (
            Arc::<Mutex<Vec<String>>>::default(),
            Arc::<Mutex<Vec<(String, Value)>>>::default(),
            Events::default(),
        );
        let (l2, f2, e2) = (logs.clone(), facts.clone(), ev.clone());
        let reaped = Arc::<Mutex<Vec<(i32, u64)>>>::default();
        let r2 = reaped.clone();
        let log: finyard_acp::Log = Arc::new(move |s: &str| {
            eprintln!("[插件] {} {s}", finyard_core::procinfo::mono_ms() as u64);
            l2.lock().unwrap().push(s.to_string());
        });
        let me: Arc<OnceLock<Agent>> = Arc::default();
        let link = call.map(|c| Link::start(c, me.clone(), log.clone()).unwrap());
        let link2 = link.clone();
        let cfg = Config {
            data_dir: dir.join("data"),
            backends,
            default_backend,
            catalog_mode,
            agents_file: None,
            apply_env_overrides: false,
            on_backends,
            fetcher,
            login_shell,
            bridges: vec![dir.join("finyard-mcp")],
            timing,
            log,
            facts: Arc::new(move |m, v| {
                f2.lock().unwrap().push((m.to_string(), v.clone()));
                if let Some(l) = &link2 {
                    l.fact(m, v);
                }
            }),
            reap: Some(Arc::new(move |pid, uid| r2.lock().unwrap().push((pid, uid)))),
        };
        let sink = Arc::new(move |sub: u64, name: &str, data: Value| {
            e2.0.lock().unwrap().push((sub, name.to_string(), data));
            e2.1.notify_all();
        });
        let agent = Agent::start(cfg, sink).unwrap();
        let _ = me.set(agent.clone());
        H {
            agent,
            link,
            dir,
            cwd,
            ev,
            logs,
            facts,
            reaped,
            keep: false,
            done: false,
        }
    }

    /// 放一个协调工具桥（只要在、能执行；`fake-acp` 不真起它）。
    pub fn bridge(&self) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.dir.join("finyard-mcp");
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn call(&self, m: &str, a: Value) -> Result<Value, Err> {
        self.agent.call_wait(m, a)
    }

    pub fn ok(&self, m: &str, a: Value) -> Value {
        self.call(m, a.clone()).unwrap_or_else(|e| panic!("{m} {a} 回错：{e:?}"))
    }

    pub fn code(&self, m: &str, a: Value) -> String {
        match self.call(m, a.clone()) {
            Ok(v) => panic!("{m} {a} 该回错，回了 {v}"),
            Err(e) => e.code,
        }
    }

    pub fn start(&self, text: &str) -> String {
        self.start_with(text, json!({}))
    }

    /// 带上 v1.1 的可选字段。
    pub fn start_with(&self, text: &str, extra: Value) -> String {
        let mut a = json!({"cwd": self.cwd, "text": text});
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.ok("start", a)["conv"].as_str().unwrap().to_string()
    }

    pub fn send(&self, conv: &str, text: &str) -> Value {
        self.ok("send", json!({"conv": conv, "text": text}))
    }

    /// 全部条目（一页页拿）。
    pub fn items(&self, conv: &str) -> Vec<Value> {
        let mut all: Vec<Value> = vec![];
        let mut before = Value::Null;
        loop {
            let r = self.ok("history", json!({"conv": conv, "before": before, "max": 200}));
            let mut page = r["items"].as_array().unwrap().clone();
            before = page.first().map_or(Value::Null, |i| i["n"].clone());
            page.append(&mut all);
            all = page;
            if r["more"] != true {
                return all;
            }
        }
    }

    pub fn summary(&self, conv: &str) -> Value {
        let l = self.ok("list", json!({"max": 200}));
        l["list"].as_array().unwrap().iter().find(|s| s["conv"] == conv).cloned().unwrap()
    }

    pub fn wait<T>(&self, ms: u64, what: &str, f: impl Fn() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(v) = f() {
                return v;
            }
            if Instant::now() >= end {
                let convs = self.ok("list", json!({}));
                let items: Vec<Value> = convs["list"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|s| self.items(s["conv"].as_str().unwrap()))
                    .collect();
                panic!("{ms} ms 没等到{what}。\n会话：{convs:#}\n条目：{items:#?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 等到有一个条目合 `f`。
    pub fn wait_item(&self, conv: &str, f: impl Fn(&Value) -> bool) -> Value {
        self.wait(8000, "条目", || self.items(conv).into_iter().find(|i| f(i)))
    }

    pub fn wait_note(&self, conv: &str, what: &str) -> String {
        let n = self.wait_item(conv, |i| i["kind"] == "note" && i["what"] == what);
        n["text"].as_str().unwrap().to_string()
    }

    /// 等第 `k` 个 turn_end，返回那时的全部条目。
    pub fn wait_turns(&self, conv: &str, k: usize) -> Vec<Value> {
        self.wait(10_000, &format!("第 {k} 轮结束"), || {
            let items = self.items(conv);
            (items.iter().filter(|i| i["kind"] == "turn_end").count() >= k).then_some(items)
        })
    }

    /// 等一张还没答的权限卡。
    pub fn wait_card(&self, conv: &str) -> Value {
        self.wait_item(conv, |i| i["kind"] == "permit" && i["state"] == "waiting")
    }

    pub fn wait_state(&self, conv: &str, state5: &str) -> Value {
        self.wait(10_000, &format!("状态 {state5}"), || {
            Some(self.summary(conv)).filter(|s| s["state_5"] == state5)
        })
    }

    pub fn log_lines(&self, pat: &str) -> Vec<String> {
        self.logs.lock().unwrap().iter().filter(|l| l.contains(pat)).cloned().collect()
    }

    pub fn wait_log(&self, pat: &str) -> String {
        self.wait(8000, &format!("日志「{pat}」"), || self.log_lines(pat).pop())
    }

    pub fn fact(&self, method: &str) -> Vec<Value> {
        let f = self.facts.lock().unwrap();
        f.iter().filter(|f| f.0 == method).map(|f| f.1.clone()).collect()
    }

    /// 现在活着的外部代理的进程号：命令行里带着这一项的目录。
    pub fn agents(&self) -> Vec<i32> {
        pids_with(&self.dir.display().to_string())
    }

    pub fn bg_pids(&self) -> Vec<i32> {
        std::fs::read_to_string(self.cwd.join("bg.pid"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    pub fn sub(&self, id: u64, m: &str, a: Value) -> Result<Value, Err> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.agent.sub(id, m, a, Box::new(move |r| drop(tx.send(r))));
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    pub fn events(&self, sub: u64) -> Vec<(String, Value)> {
        let ev = self.ev.0.lock().unwrap();
        ev.iter().filter(|e| e.0 == sub).map(|e| (e.1.clone(), e.2.clone())).collect()
    }

    /// 停掉插件，返回数据目录（留着，接着用它重起）。
    pub fn stop_keeping(mut self) -> PathBuf {
        self.keep = true;
        self.done = true;
        assert!(self.agent.shutdown(Duration::from_secs(10)), "10 秒没停完");
        self.dir.clone()
    }
}

impl Drop for H {
    fn drop(&mut self) {
        if !self.done {
            let all = self.agent.shutdown(Duration::from_secs(10));
            if !std::thread::panicking() {
                assert!(all, "10 秒没停完");
                assert_eq!(self.agents(), [0; 0], "停完了还有代理进程");
                let left: Vec<i32> = self.bg_pids().into_iter().filter(|p| alive(*p)).collect();
                assert_eq!(left, [0; 0], "停完了还有代理起的后台进程");
            }
        }
        for p in self.bg_pids() {
            if alive(p) {
                reap::sig(p, libc::SIGKILL);
            }
        }
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// 命令行里有这段字的进程（不算僵尸，不算查的这个 ps）。
pub fn pids_with(pat: &str) -> Vec<i32> {
    let out = std::process::Command::new("/bin/ps").args(["-axwwo", "pid=,stat=,command="]).output().unwrap();
    let me = std::process::id() as i32;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(pat))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid: i32 = w.next()?.parse().ok()?;
            (!w.next()?.contains('Z') && pid != me).then_some(pid)
        })
        .collect()
}

/// 进程还在（不算已经退了等回收的）。
pub fn alive(pid: i32) -> bool {
    matches!(reap::look(pid), Look::Found(_)) && !reap::exited_by(pid, Instant::now())
}

pub fn wait_gone(pids: &[i32], ms: u64) {
    let t = Instant::now();
    while pids.iter().any(|&p| alive(p)) {
        assert!(t.elapsed() < Duration::from_millis(ms), "{ms} ms 后还在：{pids:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn texts(items: &[Value]) -> Vec<&str> {
    items.iter().filter(|i| i["kind"] == "text").filter_map(|i| i["text"].as_str()).collect()
}

pub fn last<'a>(items: &'a [Value], kind: &str) -> &'a Value {
    items.iter().rev().find(|i| i["kind"] == kind).unwrap_or_else(|| panic!("没有 {kind}"))
}

/// 这个目录下（一层层往里）有没有哪个文件含有这段字。
pub fn dir_has(dir: &Path, pat: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(dir_has(&p, pat));
        } else if std::fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(pat)) {
            out.push(p);
        }
    }
    out
}

/// 给 `freehand` 的假 API Key：除了它自己的钥匙文件，哪里都不该看到。
pub const KEY: &str = "sk-test-very-secret-key";

/// 写好 `freehand` 的设置：三种接口各一个模型，都指到假服务器 `url`，另有一个走 https 的（连得上、握不成手）；
/// 钥匙只放在私有目录的文件里；`sh hold.sh` 不用问就能跑。
pub fn freehand(data: &Path, url: &str) {
    use std::os::unix::fs::PermissionsExt;
    let home = data.join("freehand");
    std::fs::create_dir_all(&home).unwrap();
    let v1 = format!("{url}/v1");
    let one = |id: &str, protocol: &str, base: &str| json!({"id": id, "protocol": protocol, "api_base": base, "auth": "api_key", "api_key_env": "TEST_FREEHAND_KEY", "context_window": 100_000});
    let models = [
        one("m-chat", "chat", &v1),
        one("m-responses", "responses", &v1),
        one("m-anthropic", "anthropic", url),
        one("m-tls", "chat", &v1.replace("http://", "https://")),
    ];
    let cfg = json!({"model": "m-chat", "models": models, "allow": ["sh hold.sh"]});
    std::fs::write(home.join("config.json"), cfg.to_string()).unwrap();
    let keys = home.join("api_keys.json");
    std::fs::write(&keys, json!({ "TEST_FREEHAND_KEY": KEY }).to_string()).unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o600)).unwrap();
}
