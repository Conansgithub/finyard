//! 接核心的协调通道（`host.coord`；两边怎么说话见核心 `coord` 模块开头那两张表）：
//! 报上来以后 `watch`，把引擎的事实报上去，收核心交来的 `deliver`，回它送到了没有。
//!
//! 一个线程一件一件做，先后就是引擎报的、核心发的先后：开卡在撤卡前面，`delivered` 在那一轮结束前面。
//!
//! 一张权限卡有两个号：引擎编的 `req`（对话里的条目、`agent` 的 `answer` 用它）和核心编的 `req_id`。对照只在这里。
use crate::driver::{Err, Log};
use crate::engine::{Agent, Order};
use finyard_core::coord::CAP_COORD;
use finyard_core::worktree::CAP as CAP_WORKTREE;
use finyard_plugin::Error;
use finyard_plugin::proto::CallError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// 调核心的一项能力，等到回：（能力，方法，参数，最多等多久）。
pub type Call = Arc<dyn Fn(&str, &str, Value, Duration) -> Result<Value, Error> + Send + Sync>;

const WAIT: Duration = Duration::from_secs(10);
/// `host.worktree` 要跑 `git`，核心最多给它 50 秒。
const GIT_WAIT: Duration = Duration::from_secs(60);
/// 核心一时办不了的，隔多久再报：从这么短起，每次加倍，到这么长为止。
const RETRY: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(10));
/// 一件事报了这么久还没报成就算了，不让后面的一直等。
const GIVE_UP: Duration = Duration::from_secs(120);
/// 记住最近办过的多少份：核心没收到确认会用同一个 `id` 再交一次。
const DONE_KEEP: usize = 1000;
/// 没等到回包也能再报一次的：重复了核心认得出来。别的（开卡、一轮结束）再报会多记一次，当已经收下了。
const AGAIN: &[&str] = &["watch", "need_close", "session_end", "delivered", "undelivered", "working"];

enum In {
    Up(Vec<String>),
    /// 引擎报的事实：方法、参数、什么时候的
    Fact(&'static str, Value, Instant),
    /// 核心的 `deliver`
    Deliver(Value),
    /// 同上，已经找好目录了
    Placed(Value, Result<String, Err>),
}

/// 交给这个线程的口子。能复制，都不等。
#[derive(Clone)]
pub struct Link(Sender<In>);

impl Link {
    /// `agent` 起好了才放进去：在那之前不会有 `deliver`。
    pub fn start(call: Call, agent: Arc<OnceLock<Agent>>, log: Log) -> std::io::Result<Link> {
        let (tx, rx) = mpsc::channel();
        let w = Worker {
            call,
            agent,
            log,
            tx: tx.clone(),
            off: vec![],
            cards: BTreeMap::new(),
            done: VecDeque::new(),
            watch: None,
        };
        std::thread::Builder::new().name("finyard-acp-link".into()).spawn(move || w.run(rx))?;
        Ok(Link(tx))
    }

    /// 握手了：告诉核心能起哪些代理，之后它才往这里交东西。
    pub fn up(&self, backends: Vec<String>) {
        let _ = self.0.send(In::Up(backends));
    }

    pub fn fact(&self, method: &'static str, args: Value) {
        let _ = self.0.send(In::Fact(method, args, Instant::now()));
    }

    pub fn deliver(&self, data: Value) {
        let _ = self.0.send(In::Deliver(data));
    }
}

struct Worker {
    call: Call,
    agent: Arc<OnceLock<Agent>>,
    log: Log,
    tx: Sender<In>,
    /// 核心不收的方法：之后不再报
    off: Vec<&'static str>,
    /// （会话，`req`）→ `req_id`
    cards: BTreeMap<(String, String), String>,
    /// 办过的：`id`、报上去的 `delivered`
    done: VecDeque<(String, Value)>,
    /// 还没 `watch` 成的：能起的代理、什么时候再试、再下次隔多久
    watch: Option<(Vec<String>, Instant, Duration)>,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

/// 这一版核心就是不给：再报也一样。
fn never(code: &str) -> bool {
    matches!(code, "denied" | "unknown_cap" | "unknown_method")
}

/// 一时办不了：还没准备好、事件流一时写不进去、没等到回包。
fn later(code: &str) -> bool {
    matches!(code, "not_ready" | "io" | "timeout")
}

impl Worker {
    fn run(mut self, rx: Receiver<In>) {
        loop {
            let got = match &self.watch {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some((_, at, _)) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match got {
                Ok(In::Up(backends)) => {
                    self.watch = Some((backends, Instant::now(), RETRY.0));
                    self.watch();
                }
                Ok(In::Fact(method, args, at)) => self.fact(method, args, at),
                Ok(In::Deliver(d)) => self.deliver(d),
                Ok(In::Placed(d, cwd)) => self.placed(d, cwd),
                Err(RecvTimeoutError::Timeout) => self.watch(),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    // ───────────── 报上去

    /// 报一次。管道断了的回 `closed`。
    fn once(&self, method: &str, args: Value) -> Result<Value, CallError> {
        (self.call)(CAP_COORD, method, args, WAIT).map_err(|e| match e {
            Error::Remote(e) => e,
            Error::Timeout => err("timeout", "核心没回话"),
            Error::Closed => err("closed", "和核心的管道断了"),
            e => err("failed", e.to_string()),
        })
    }

    /// `watch` 不成就过一会儿再来，一直试到成：没有它，核心交来的一样都收不到。
    fn watch(&mut self) {
        let Some((backends, _, gap)) = self.watch.take() else { return };
        match self.once("watch", json!({ "backends": backends })) {
            Ok(_) => (self.log)("接上核心的协调通道了"),
            Err(e) if never(&e.code) => (self.log)(&format!("核心不给协调通道（{}），交办和待处理用不了，别的照常", e.code)),
            Err(e) if e.code == "closed" => {}
            Err(e) => {
                (self.log)(&format!("协调通道没接上（{}），{} 毫秒以后再试", e.code, gap.as_millis()));
                self.watch = Some((backends, Instant::now() + gap, (gap * 2).min(RETRY.1)));
            }
        }
    }

    /// 报一件，一时办不了的隔一会儿再报。核心说没有这一种的，之后不报了。日志里只写方法和错误码，不写内容。
    fn report(&mut self, method: &'static str, args: Value, since: Instant) -> Result<Value, CallError> {
        if self.off.contains(&method) {
            return Err(err("off", "核心不收这一种"));
        }
        let mut gap = RETRY.0;
        loop {
            let e = match self.once(method, args.clone()) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            if never(&e.code) {
                (self.log)(&format!("核心不收 {method}（{}），之后不报了", e.code));
                self.off.push(method);
                return Err(e);
            }
            let again = later(&e.code) && (e.code != "timeout" || AGAIN.contains(&method));
            if !again || since.elapsed() + gap >= GIVE_UP {
                if e.code != "closed" {
                    (self.log)(&format!("{method} 没报成：{}", e.code));
                }
                return Err(e);
            }
            std::thread::sleep(gap);
            gap = (gap * 2).min(RETRY.1);
        }
    }

    fn fact(&mut self, method: &'static str, mut args: Value, at: Instant) {
        let key = |a: &Value| (s(a, "conv").to_string(), s(a, "req").to_string());
        match method {
            // 权限卡：核心回的号记下来。异常没有 `req`，不用记
            "need_open" if !args["req"].is_null() => {
                let key = key(&args);
                args.as_object_mut().map(|a| a.remove("req"));
                if let Ok(v) = self.report(method, args, at) {
                    self.cards.insert(key, s(&v, "req_id").into());
                }
            }
            // 没登记上的、已经从待处理那边答掉的，不用撤
            "need_close" => {
                if let Some(id) = self.cards.remove(&key(&args)) {
                    let _ = self.report(method, json!({"req_id": id, "reason": args["reason"]}), at);
                }
            }
            _ => drop(self.report(method, args, at)),
        }
    }

    // ───────────── 收下来

    fn deliver(&mut self, d: Value) {
        let id = s(&d, "id").to_string();
        (self.log)(&format!("核心交来 {id}（{}）", s(&d, "what")));
        // 办过的不再办一遍，再确认一次就行
        if let Some((_, args)) = self.done.iter().find(|(k, _)| *k == id) {
            let args = args.clone();
            let _ = self.report("delivered", args, Instant::now());
            return;
        }
        match s(&d, "what") {
            "permit" => self.permit(&id, &d),
            "task" if d["conv"].is_null() && d["cwd"].is_null() => self.find_place(d),
            "task" | "reply" | "answer" => self.mail(&id, d),
            _ => self.undelivered(&id, &err("unsupported", "这个版本的外部代理插件不认识这一种")),
        }
    }

    fn agent(&self, o: Order) -> Result<Value, CallError> {
        let a = self.agent.get().ok_or_else(|| err("down", "外部代理插件还没起好"))?;
        a.order(o).map_err(|e| err(&e.code, e.text))
    }

    fn undelivered(&mut self, id: &str, e: &CallError) {
        let _ = self.report("undelivered", json!({"id": id, "code": e.code, "text": e.text}), Instant::now());
    }

    fn remember(&mut self, id: &str, args: Value) {
        self.done.push_back((id.into(), args));
        if self.done.len() > DONE_KEEP {
            self.done.pop_front();
        }
    }

    /// 人在待处理里答了一张权限卡。代次、轮次和现在的对不上，引擎回 `stale`，不交给代理。
    fn permit(&mut self, id: &str, d: &Value) {
        let (conv, req_id) = (s(d, "conv"), s(d, "req_id"));
        // 撤掉了的查不到号：照样交给引擎，由它按代次说是过期还是没了
        let req = self.cards.iter().find(|((c, _), i)| c == conv && *i == req_id).map(|((_, r), _)| r.clone());
        let mut a = json!({"conv": conv, "req": req.clone().unwrap_or_default(), "choice": d["choice"], "note": d["note"]});
        for k in ["agent_gen", "turn_seq"] {
            if !d[k].is_null() {
                a[k] = d[k].clone();
            }
        }
        match self.agent(Order::Permit(a)) {
            Ok(_) => {
                if let Some(r) = req {
                    self.cards.remove(&(conv.to_string(), r));
                }
                // 已经交给代理了：先记住再回，没回成的话核心再交来也不会答第二遍
                let args = json!({"id": id, "conv": conv});
                self.remember(id, args.clone());
                let _ = self.report("delivered", args, Instant::now());
            }
            Err(e) => self.undelivered(id, &e),
        }
    }

    /// 交办只说了工作区、没说目录：问 `host.worktree`。它要跑 `git`，可能很慢，另开线程等，别的照常办。
    fn find_place(&mut self, d: Value) {
        let (call, tx, back) = (self.call.clone(), self.tx.clone(), d.clone());
        let find = move || {
            let cwd = place(&call, &d);
            let _ = tx.send(In::Placed(d, cwd));
        };
        if let Err(e) = std::thread::Builder::new().name("finyard-acp-place".into()).spawn(find) {
            self.undelivered(s(&back, "id"), &err("failed", format!("起不了线程：{e}")));
        }
    }

    fn placed(&mut self, mut d: Value, cwd: Result<String, Err>) {
        let id = s(&d, "id").to_string();
        match cwd {
            Ok(cwd) => {
                d["cwd"] = cwd.into();
                self.mail(&id, d);
            }
            Err(e) => self.undelivered(&id, &err(&e.code, e.text)),
        }
    }

    /// 一句话送进会话（没有会话就新开一个）。先排好、压着，核心记下送到了才说给代理：
    /// 新会话的令牌从那时起才算数；核心说不做了的，代理一个字都没看到。
    fn mail(&mut self, id: &str, d: Value) {
        let v = match self.agent(Order::Mail(d)) {
            Ok(v) => v,
            Err(e) => return self.undelivered(id, &e),
        };
        let conv = s(&v, "conv").to_string();
        let args = json!({"id": id, "conv": conv, "queued": v["queued"], "turn_seq": v["turn_seq"]});
        let r = match self.report("delivered", args.clone(), Instant::now()) {
            Ok(_) => {
                self.remember(id, args);
                self.agent(Order::Go { conv, id: id.into() })
            }
            Err(e) => {
                let why = e.text.unwrap_or(e.code);
                self.agent(Order::Drop { conv, id: id.into(), why })
            }
        };
        if let Err(e) = r {
            (self.log)(&format!("{id}：{}", e.text.unwrap_or(e.code)));
        }
    }
}

/// 一个工作区在哪个目录。
fn place(call: &Call, d: &Value) -> Result<String, Err> {
    let fail = |text: String| crate::driver::err("no_cwd", text);
    let (Some(wt), Some(from)) = (d["worktree"].as_str(), d["from_cwd"].as_str()) else {
        return Err(fail("不知道在哪个文件夹做：交办时写上 worktree".into()));
    };
    let l = call(CAP_WORKTREE, "list", json!({ "repo_root": from }), GIT_WAIT).map_err(|e| match e {
        Error::Remote(e) => fail(format!("查不到工作区 {wt} 在哪：{}", e.text.unwrap_or(e.code))),
        e => fail(format!("查不到工作区 {wt} 在哪：{e}")),
    })?;
    let hit = l["list"].as_array().into_iter().flatten().find(|w| w["wt_id"] == wt);
    let path = hit.and_then(|w| w["path"].as_str());
    path.map(str::to_string).ok_or_else(|| fail(format!("这个仓库里没有工作区 {wt}")))
}
