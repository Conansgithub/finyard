//! 起一个真的界面插件，测试自己当主程序和各个提供方，一条一条按协议回。不开窗口、不起外部代理。
//! 对话插件（`multi.rs`）和工作区总览插件（`crates/finyard-workspaces/tests/`）都用它。
#![allow(dead_code)]
pub mod chat;
pub mod decl;
pub use finyard_plugin::decl as nodes;
use finyard_plugin::proto;
use finyard_plugin::serde_json::{self, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// 对一个 `call`、`sub` 的回话，和（订阅）接了以后马上要发的事件。
pub type Reply = (Result<Value, (String, String)>, Vec<(String, Value)>);
/// 自动回调用：给一条 `call`、`sub`，回 `Some` 就替测试回掉；`None` 留给测试自己处理。
pub type Auto = Box<dyn FnMut(&Value) -> Option<Reply>>;

pub struct Rig {
    pub child: Child,
    w: Option<ChildStdin>,
    rx: Receiver<Value>,
    /// 收到的全部消息（按先后）
    pub log: Vec<Value>,
    /// 还没回的调用、订阅申请
    pub calls: Vec<Value>,
    /// 视图 → 属性。消息流的行照主程序的做法拼起来
    pub views: BTreeMap<u64, BTreeMap<String, Value>>,
    /// 照主程序的上限核对（C4），超了的
    pub rejected: Vec<String>,
    /// 接了的订阅：（插件编的号，提供方，方法，参数）
    pub subs: Vec<(u64, String, String, Value)>,
    pub auto: Option<Auto>,
    pings: u64,
}

/// 消息流的行，插件发来的原样。
pub const FEED: &str = "feed";

/// 把一条 `ui`、`list` 记进这个视图的属性里，消息流的行照主程序的做法拼。超了主程序的上限（C4）、名字不在树里就不收，返回是哪个；
/// 主程序有一处要降级画的，也当不收。树、行都换算成原来那几个属性、那几种行（`decl::props`、`chat`）。
pub fn apply(v: &mut BTreeMap<String, Value>, m: &Value) -> Option<String> {
    let l = proto::Limits::DEFAULT;
    if m["t"] == "ui" {
        if proto::json_len(&m["root"]) as u64 > l.value_bytes {
            return Some(format!("ui：{} 字节", proto::json_len(&m["root"])));
        }
        match decl::props(&m["root"]) {
            Ok(mut p) => {
                // 消息流还在树里，行就还在
                if p.contains_key("bottom-seq") {
                    for k in [FEED, "lines"] {
                        p.insert(k.into(), v.remove(k).unwrap_or(json!([])));
                    }
                }
                *v = p;
            }
            Err(e) => return Some(format!("ui：{e}")),
        }
        return None;
    }
    let name = m["name"].as_str().unwrap();
    if name != "lines" || !v.contains_key(FEED) {
        return Some(format!("{name}：树里没有这段消息流"));
    }
    let (mut raw, mut lines) = (v[FEED].as_array().unwrap().clone(), v["lines"].as_array().unwrap().clone());
    let read = |x: &Value| {
        let (n, bad) = nodes::feed_row(x, "lines/0", &mut Default::default());
        if bad.is_empty() {
            Ok(chat::line(&n))
        } else {
            Err(format!("{name}：{bad:?}"))
        }
    };
    let new = |a: &Value| a.as_array().unwrap().iter().map(read).collect::<Result<Vec<_>, _>>();
    let done = if let Some(r) = m.get("reset") {
        raw = r.as_array().unwrap().clone();
        new(r).map(|x| lines = x)
    } else if let Some(a) = m.get("append") {
        raw.extend(a.as_array().unwrap().iter().cloned());
        new(a).map(|x| lines.extend(x))
    } else {
        let i = m["row"].as_u64().unwrap() as usize;
        raw[i] = m["value"].clone();
        read(&raw[i]).map(|x| lines[i] = x)
    };
    if let Err(e) = done {
        return Some(e);
    }
    let (rows, raw) = (raw.iter().map(nodes::count).sum::<usize>(), json!(raw));
    if rows as u64 > l.list_rows || proto::json_len(&raw) as u64 > l.value_bytes {
        return Some(format!("{name}：{rows} 行、{} 字节", proto::json_len(&raw)));
    }
    v.insert(FEED.into(), raw);
    v.insert("lines".into(), json!(lines));
    None
}

impl Rig {
    /// `data` 给了就是 `FINYARD_DATA_DIR`。
    pub fn start(bin: &str, plugin_id: &str, data: Option<&Path>) -> Rig {
        let mut cmd = Command::new(bin);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).env_remove("FINYARD_DATA_DIR");
        cmd.stderr(if std::env::var_os("RIG_STDERR").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
        if let Some(d) = data {
            std::fs::create_dir_all(d).unwrap();
            cmd.env("FINYARD_DATA_DIR", d);
        }
        let mut child = cmd.spawn().expect("起插件");
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&l)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let w = child.stdin.take();
        let mut r = Rig {
            child,
            w,
            rx,
            log: vec![],
            calls: vec![],
            views: BTreeMap::new(),
            rejected: vec![],
            subs: vec![],
            auto: None,
            pings: 0,
        };
        r.send(json!({"t": "hello", "protocol": 1, "host": "test", "plugin_id": plugin_id, "limits": {}, "theme": {}}));
        r.until("握手", 10_000, |r| r.log.iter().any(|m| m["t"] == "hello"));
        r
    }

    pub fn send(&mut self, v: Value) {
        let mut l = v.to_string();
        l.push('\n');
        self.w.as_mut().unwrap().write_all(l.as_bytes()).unwrap();
    }

    fn take(&mut self, m: Value) {
        match m["t"].as_str().unwrap_or("") {
            "list" | "ui" => {
                let v = self.views.entry(m["view"].as_u64().unwrap()).or_default();
                self.rejected.extend(apply(v, &m));
            }
            "call" | "sub" => {
                let auto = self.auto.as_mut().and_then(|f| f(&m));
                match auto {
                    Some((Ok(v), events)) => {
                        self.ok(&m, v);
                        for (name, data) in events {
                            self.event(m["id"].as_u64().unwrap(), &name, data);
                        }
                    }
                    Some((Err((code, text)), _)) => self.err(&m, &code, &text),
                    None => self.calls.push(m.clone()),
                }
            }
            "unsub" => {
                let id = m["sub"].as_u64();
                self.subs.retain(|s| Some(s.0) != id);
            }
            _ => {}
        }
        self.log.push(m);
    }

    /// 收消息，直到 `f` 说行了。到点就失败。
    pub fn until(&mut self, what: &str, ms: u64, mut f: impl FnMut(&Rig) -> bool) {
        let end = Instant::now() + Duration::from_millis(ms);
        while !f(self) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{ms} 毫秒内没等到：{what}。没回的调用：{:?}", self.calls);
            match self.rx.recv_timeout(left.min(Duration::from_millis(50))) {
                Ok(m) => self.take(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("插件退出了，没等到：{what}"),
            }
        }
    }

    /// 等插件把之前发给它的都处理完（`ping` 按顺序处理），再收 `ms` 毫秒。
    pub fn drain(&mut self, ms: u64) {
        self.pings += 1;
        let n = self.pings;
        self.send(json!({"t": "ping", "n": n}));
        self.until("pong", 30_000, |r| r.log.last().is_some_and(|m| m["t"] == "pong" && m["n"] == n));
        let end = Instant::now() + Duration::from_millis(ms);
        while let Ok(m) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            self.take(m);
        }
    }

    fn hit(c: &Value, to: &str, method: &str) -> bool {
        // 调插件看 `to`，调主程序的能力看 `cap`
        c["method"] == method && c["to"].as_str().or(c["cap"].as_str()) == Some(to)
    }

    /// 等插件向 `to`（提供方的 id，或者主程序的能力名）发出一个 `method`，拿走它。
    pub fn call(&mut self, to: &str, method: &str) -> Value {
        self.until(&format!("调 {to} 的 {method}"), 8000, |r| r.calls.iter().any(|c| Self::hit(c, to, method)));
        let i = self.calls.iter().position(|c| Self::hit(c, to, method)).unwrap();
        self.calls.remove(i)
    }

    /// 这段时间里没向 `to` 发 `method`。
    pub fn no_call(&mut self, to: &str, method: &str, ms: u64) {
        self.drain(ms);
        assert!(
            !self.calls.iter().any(|c| Self::hit(c, to, method)),
            "不该调 {to} 的 {method}：{:?}",
            self.calls
        );
    }

    pub fn ok(&mut self, call: &Value, v: Value) {
        if call["t"] == "sub" {
            let s = |k: &str| call[k].as_str().unwrap().to_string();
            self.subs.push((call["id"].as_u64().unwrap(), s("to"), s("method"), call["args"].clone()));
        }
        self.send(json!({"t": "reply", "id": call["id"], "ok": v}));
    }

    pub fn err(&mut self, call: &Value, code: &str, text: &str) {
        self.send(json!({"t": "reply", "id": call["id"], "err": {"code": code, "text": text}}));
    }

    pub fn event(&mut self, sub: u64, name: &str, data: Value) {
        self.send(json!({"t": "event", "sub": sub, "name": name, "data": data}));
    }

    /// 提供方 `to` 往它的会话列表订阅里发一个事件。
    pub fn emit(&mut self, to: &str, name: &str, data: Value) {
        let sub = self.subs.iter().rev().find(|s| s.1 == to && s.2 == "sessions").expect("还没订会话列表").0;
        self.event(sub, name, data);
    }

    pub fn peer(&mut self, id: &str, name: &str, state: &str) {
        if !matches!(state, "up" | "stuck") {
            // 照核心：提供方没了，先断它的订阅
            let gone: Vec<u64> = self.subs.iter().filter(|s| s.1 == id).map(|s| s.0).collect();
            for sub in gone {
                self.send(json!({"t": "unsub", "sub": sub, "reason": "down"}));
            }
            self.subs.retain(|s| s.1 != id);
        }
        self.send(json!({"t": "peer", "id": id, "name": name, "caps": ["agent"], "state": state}));
    }

    pub fn open(&mut self, view: u64) {
        self.send(json!({"t": "view_open", "view": view, "w": 600, "h": 600}));
        self.until("view_ready", 5000, |r| r.log.iter().any(|m| m["t"] == "view_ready" && m["view"] == view));
    }

    pub fn close(&mut self, view: u64) {
        self.send(json!({"t": "view_close", "view": view}));
        self.drain(0);
    }

    pub fn cb(&mut self, view: u64, name: &str, args: Value) {
        self.send(json!({"t": "cb", "view": view, "name": name, "args": args}));
    }

    pub fn prop(&self, view: u64, name: &str) -> Value {
        self.views.get(&view).and_then(|v| v.get(name)).cloned().unwrap_or(Value::Null)
    }

    pub fn str(&self, view: u64, name: &str) -> String {
        self.prop(view, name).as_str().unwrap_or("").to_string()
    }

    pub fn notes(&self) -> Vec<String> {
        self.log
            .iter()
            .filter(|m| m["t"] == "notify")
            .map(|m| m["text"].as_str().unwrap_or("").to_string())
            .collect()
    }

    /// 等插件弹出一个确认框（还没答的最早那个），照 `answer` 答。返回框的内容。
    pub fn confirm(&mut self, answer: Option<u32>) -> Value {
        let asked = |r: &Rig| r.log.iter().find(|m| m["t"] == "confirm" && m["done"].is_null()).cloned();
        self.until("确认框", 8000, |r| asked(r).is_some());
        let c = asked(self).unwrap();
        for m in self.log.iter_mut().filter(|m| m["t"] == "confirm" && m["req"] == c["req"]) {
            m["done"] = json!(true);
        }
        self.send(json!({"t": "confirm_result", "req": c["req"], "answer": answer}));
        c
    }

    /// 等插件请主程序弹文件夹选择框，替人选 `path`（`None` 是点了取消）。
    pub fn pick(&mut self, path: Option<&str>) {
        let asked = |r: &Rig| r.log.iter().find(|m| m["t"] == "pick" && m["done"].is_null()).map(|m| m["req"].clone());
        self.until("文件夹选择框", 5000, |r| asked(r).is_some());
        let req = asked(self).unwrap();
        for m in self.log.iter_mut().filter(|m| m["t"] == "pick" && m["req"] == req) {
            m["done"] = json!(true);
        }
        self.send(json!({"t": "pick_result", "req": req, "path": path, "reason": if path.is_none() { json!("cancel") } else { json!(null) }}));
    }

    pub fn confirms(&self) -> usize {
        self.log.iter().filter(|m| m["t"] == "confirm").count()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.rejected.is_empty(), "主程序会拒收，或者降级画：{:?}", self.rejected);
        }
        drop(self.w.take());
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // 自己起的子进程，按进程号杀
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 一个用完就删的临时目录（解开符号链接以后的）。
pub struct Tmp(pub PathBuf);

impl Tmp {
    pub fn new(name: &str) -> Tmp {
        let d = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fy-mod2-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    pub fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_string_lossy().into_owned()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 跑一次 `git`，不看用户的配置。返回标准输出。
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("要有 git");
    assert!(out.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 在 `<tmp>/<name>` 建一个有一次提交（`a.txt`）的仓库，返回路径。
pub fn repo(tmp: &Tmp, name: &str) -> PathBuf {
    let root = tmp.0.join(name);
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    git(&root, &["add", "a.txt"]);
    git(&root, &["commit", "-q", "-m", "first"]);
    root
}

/// 主程序的 `host.worktree`：照核心的实现真的跑 `git`。
pub fn worktree(call: &Value) -> Result<Value, (String, String)> {
    finyard_core::worktree::call(call["method"].as_str().unwrap(), &call["args"]).map_err(|e| (e.code.to_string(), e.text))
}
