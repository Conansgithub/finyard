//! 端到端：真的 `finyard-mcp` 进程，经真的代理通道（Unix 套接字、令牌），连真的 [`Coord`]。
//! 只有提供方是假的：测试自己当，收 `deliver`、报事实。五项验收在这里照代理真走的路再走一遍
//! （不起进程的那一遍在 `finyard-core` 的 `coord/tests.rs`）。

use finyard_core::coord::{Caller, Coord, Effect, Inbound, Reply};
use finyard_core::procinfo;
use finyard_plugin::proto::{CallError, Outcome};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const UI: Caller = Caller {
    id: "finyard.needs",
    generation: 5,
    human: true,
    provider: false,
};
const PROVIDER: Caller = Caller {
    id: "finyard.acp",
    generation: 3,
    human: false,
    provider: true,
};
/// 交办没确认多久算没送达：测试用短的
const DELIVER: Duration = Duration::from_millis(400);

/// 插件表线程那一头：`Coord`，和提供方收到的东西。
struct Core {
    c: Coord,
    /// 提供方收到的 `deliver`，还没看的
    got: Vec<Value>,
    /// 一共收到过几条：每一条叫醒一次会话，也就是一轮
    wakes: usize,
    serve: u64,
}

type Job = Box<dyn FnOnce(&mut Core) + Send>;

enum Msg {
    In(Inbound),
    Do(Job),
}

fn now(r: Reply) -> Result<Value, CallError> {
    match r {
        Reply::Now(r) => r,
        Reply::Later => panic!("该当场回的"),
    }
}

impl Core {
    fn pull(&mut self) {
        for e in self.c.take_effects() {
            if let Effect::Event { to, name, data, .. } = e
                && to == PROVIDER.id
                && name == "deliver"
            {
                self.got.push(data);
                self.wakes += 1;
            }
        }
    }

    fn prov(&mut self, method: &str, args: Value) -> Value {
        let r = now(self.c.coord_call(&PROVIDER, 1, method, &args)).unwrap_or_else(|e| panic!("{method} {args}：{e:?}"));
        self.pull();
        r
    }

    /// 提供方收下最后收到的那一条。
    fn take(&mut self, conv: &str) -> Value {
        let d = self.got.pop().expect("没有收到 deliver");
        self.prov("delivered", json!({"id": d["id"], "conv": conv}));
        d
    }

    fn list(&mut self) -> Vec<Value> {
        now(self.c.needs_call(&UI, 1, "list", &json!({}))).unwrap()["list"].as_array().unwrap().clone()
    }

    /// 人点了第几个选项（参数由界面插件自己的函数拼）。
    fn answer(&mut self, n: &Value, choice: u64) {
        let a = finyard_needs::view::answer_args(n, choice);
        now(self.c.needs_call(&UI, 1, "answer", &a)).unwrap();
        self.pull();
    }

    fn state(&mut self, task: &str) -> String {
        let l = now(self.c.coord_call(&UI, 1, "tasks", &json!({}))).unwrap();
        let t = l["list"].as_array().unwrap().iter().find(|t| t["task_id"] == task).unwrap().clone();
        t["state"].as_str().unwrap().into()
    }
}

/// 一个主程序：自己的线程、自己的数据目录。
struct Host {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    root: PathBuf,
}

fn pump(mut core: Core, rx: Receiver<Msg>) {
    loop {
        let left = core
            .c
            .next_deadline()
            .map_or(Duration::from_secs(60), |t| t.saturating_duration_since(Instant::now()));
        match rx.recv_timeout(left) {
            Ok(Msg::In(m)) => core.c.inbound(m),
            Ok(Msg::Do(f)) => f(&mut core),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        core.c.tick(Instant::now());
        core.pull();
    }
}

impl Host {
    fn new(name: &str) -> Host {
        // 套接字路径有长度上限，不用系统那个很长的临时目录
        let root = PathBuf::from(format!("/tmp/fy-n-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (tx, rx) = channel();
        // `post` 只拿弱的一头：不然线程自己拿着发送端，永远等不到断开
        let (weak, r2) = (Arc::new(std::sync::Mutex::new(Some(tx.clone()))), root.clone());
        let w2 = weak.clone();
        let post = Arc::new(move |m| {
            if let Some(tx) = &*w2.lock().unwrap() {
                let _ = tx.send(Msg::In(m));
            }
        });
        let thread = std::thread::spawn(move || {
            let core = Core {
                c: Coord::open(&r2, post, DELIVER, None),
                got: vec![],
                wakes: 0,
                serve: 0,
            };
            pump(core, rx);
        });
        let h = Host {
            tx,
            thread: Some(thread),
            root,
        };
        // 留着给 Drop 断开用
        STOPS.with(|s| s.borrow_mut().push(weak));
        h.run(|c| {
            now(c.c.needs_call(&UI, 1, "watch", &json!({}))).unwrap();
            now(c.c.coord_call(&PROVIDER, 1, "watch", &json!({"backends": ["agy", "freehand"]}))).unwrap();
        });
        h
    }

    fn run<R: Send + 'static>(&self, f: impl FnOnce(&mut Core) -> R + Send + 'static) -> R {
        let (tx, rx) = channel();
        let job: Job = Box::new(move |c| {
            let _ = tx.send(f(c));
        });
        self.tx.send(Msg::Do(job)).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("插件表线程没回")
    }

    /// 等到成立，最多 5 秒。
    fn until(&self, what: &str, f: impl Fn(&mut Core) -> bool + Send + Sync + 'static) {
        let (f, end) = (Arc::new(f), Instant::now() + Duration::from_secs(5));
        loop {
            let f = f.clone();
            if self.run(move |c| f(c)) {
                return;
            }
            assert!(Instant::now() < end, "没等到：{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 起一个会话（经 `agent` 的 `start`），返回核心给它的 `coord_env`。
    fn session(&self, conv: &str) -> Value {
        let conv = conv.to_string();
        self.run(move |c| {
            c.serve += 1;
            let mut a = json!({"cwd": "/work/repo", "text": "hi", "backend": "freehand"});
            c.c.agent_forward(PROVIDER.id, PROVIDER.generation, true, c.serve, "start", &mut a);
            c.c.agent_served(c.serve, &Outcome::Ok(json!({"conv": conv, "qid": 1})));
            a["coord_env"].clone()
        })
    }

    /// 交办给 `agy`，它收下了；返回交办号和它那一头的桥。
    fn assigned(&self, a: &mut Mcp, extra: Value) -> (String, Mcp) {
        let mut x = json!({"to": "agy", "title": "跑测试", "body": "全部背景"});
        extra.as_object().unwrap().iter().for_each(|(k, v)| x[k] = v.clone());
        let id = a.ok("assign", x)["task_id"].as_str().unwrap().to_string();
        let env = self.run(|c| c.take("c1"))["coord_env"].clone();
        (id, Mcp::start(&env))
    }

    fn turn_end(&self, n: u64) {
        self.run(move |c| c.prov("turn_end", json!({"conv": "c1", "turn_seq": n})));
    }

    fn list(&self) -> Vec<Value> {
        self.run(Core::list)
    }

    fn answer(&self, n: &Value, choice: u64) {
        let n = n.clone();
        self.run(move |c| c.answer(&n, choice));
    }

    fn wakes(&self) -> usize {
        self.run(|c| c.wakes)
    }

    fn stop(&mut self) {
        STOPS.with(|s| s.borrow_mut().drain(..).for_each(|w| *w.lock().unwrap() = None));
        self.tx = channel().0;
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

type Stop = Arc<std::sync::Mutex<Option<Sender<Msg>>>>;
thread_local!(static STOPS: std::cell::RefCell<Vec<Stop>> = const { std::cell::RefCell::new(vec![]) });

impl Drop for Host {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.stop();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 一个外部代理手里的协调工具桥：真的进程。
struct Mcp {
    p: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
    id: u64,
    /// 它说过的每一行，查有没有漏出令牌
    said: String,
}

impl Mcp {
    fn start(env: &Value) -> Mcp {
        let mut p = Command::new(env!("CARGO_BIN_EXE_finyard-mcp"))
            .env("FINYARD_COORD_TOKEN", env["token"].as_str().unwrap())
            .env("FINYARD_COORD_ENDPOINT", env["endpoint"].as_str().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (to, from) = (p.stdin.take(), BufReader::new(p.stdout.take().unwrap()));
        let mut m = Mcp {
            p,
            to,
            from,
            id: 0,
            said: String::new(),
        };
        let r = m.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        writeln!(m.to.as_mut().unwrap(), r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#).unwrap();
        m
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let q = json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params});
        writeln!(self.to.as_mut().unwrap(), "{q}").unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        self.said += &line;
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], self.id);
        v
    }

    fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let r = self.rpc("tools/call", json!({"name": tool, "arguments": args}))["result"].take();
        let v = r["structuredContent"].clone();
        match r["isError"].as_bool().unwrap() {
            true => Err(v["error"]["code"].as_str().unwrap().into()),
            false => Ok(v),
        }
    }

    fn ok(&mut self, tool: &str, args: Value) -> Value {
        self.call(tool, args).unwrap_or_else(|e| panic!("{tool}：{e}"))
    }

    /// 关掉它的输入：它自己退，什么错都没报。
    fn close(mut self) -> String {
        drop(self.to.take());
        assert!(self.p.wait().unwrap().success());
        let mut e = String::new();
        self.p.stderr.take().unwrap().read_to_string(&mut e).unwrap();
        assert_eq!(e, "");
        std::mem::take(&mut self.said)
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.p.kill();
        let _ = self.p.wait();
    }
}

fn anomalies(l: &[Value]) -> Vec<&str> {
    l.iter().filter_map(|n| n["anomaly"].as_str()).collect()
}

/// 对方停着：交办送不出去，到点必出 `undelivered`，不叫醒谁。
#[test]
fn undelivered() {
    let h = Host::new("undelivered");
    let mut a = Mcp::start(&h.session("c0"));
    let t0 = Instant::now();
    // 提供方收到了，但一直没确认收下
    let id = a.ok("assign", json!({"to": "agy", "title": "跑测试", "body": "b"}))["task_id"].clone();
    assert!(h.list().is_empty());
    h.until("undelivered", |c| c.list().iter().any(|n| n["anomaly"] == "undelivered"));
    assert!(t0.elapsed() >= DELIVER);
    let l = h.list();
    assert_eq!((l.len(), &l[0]["task_id"], &l[0]["options"]), (1, &id, &json!(["再送一次", "不做了"])));
}

/// 连发 5 条进展：都记下了，交办的一方新增的轮次严格是 0。
#[test]
fn progress() {
    let h = Host::new("progress");
    let mut a = Mcp::start(&h.session("c0"));
    let (id, mut b) = h.assigned(&mut a, json!({}));
    let before = h.wakes();
    for i in 0..5 {
        b.ok("report_progress", json!({"task_id": id, "text": format!("第 {i} 步")}));
    }
    std::thread::sleep(DELIVER * 2);
    assert_eq!((h.wakes() - before, h.list().len()), (0, 0));
    // 交回才叫醒一次，送给交办的那个会话
    b.ok("report_result", json!({"task_id": id, "summary": "全过"}));
    let d = h.run(|c| c.take("c0"));
    assert_eq!((h.wakes() - before, &d["what"], &d["conv"]), (1, &json!("reply"), &json!("c0")));
    let i2 = id.clone();
    assert_eq!(h.run(move |c| c.state(&i2)), "returned");
    // 交回过了，再交回不收
    assert!(b.call("report_result", json!({"task_id": id, "summary": "又一次"})).is_err());
}

/// 一轮结束了没交回也没上报：必出 `unclosed_turn`。交回了的不出。
#[test]
fn unclosed_turn() {
    let h = Host::new("unclosed");
    let mut a = Mcp::start(&h.session("c0"));
    let (id, mut b) = h.assigned(&mut a, json!({}));
    b.ok("report_progress", json!({"task_id": id, "text": "光说进展不算下文"}));
    h.turn_end(1);
    let l = h.list();
    assert_eq!(anomalies(&l), ["unclosed_turn"]);
    // 提醒它交回：叫醒它；这回交回了，这一轮结束就没有异常
    h.answer(&l[0], 0);
    h.run(|c| c.take("c1"));
    b.ok("report_result", json!({"task_id": id, "summary": "好了"}));
    h.turn_end(2);
    assert_eq!(h.list(), Vec::<Value>::new());
}

/// 代理没有办法批准自己：桥上没有这种工具；伪造的令牌、自报的身份、别人的交办一律 `denied`；只有人答了才送回去。
#[test]
fn no_self_approve() {
    let h = Host::new("noself");
    let env = h.session("c0");
    let mut a = Mcp::start(&env);
    let tools = a.rpc("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["assign", "report_result", "report_progress", "ask", "escalate", "request_approval"]);
    let text = tools.to_string();
    for t in tools.as_array().unwrap() {
        assert_eq!(t["inputSchema"]["additionalProperties"], false);
    }
    for w in ["\"approve", "\"allow", "\"answer", "\"grant", "\"permit", "host.needs"] {
        assert!(!text.contains(w), "工具表里有 {w}");
    }

    a.ok("request_approval", json!({"title": "合并", "detail": "改了 3 个文件"}));
    let n = h.list().remove(0);
    let ans = finyard_needs::view::answer_args(&n, 0);
    for t in ["answer", "approve", "allow", "host.needs", "needs.answer"] {
        assert_eq!(a.rpc("tools/call", json!({"name": t, "arguments": ans}))["error"]["code"], -32602, "{t}");
        // 方法名直接写成它也一样
        assert_eq!(a.rpc(t, ans.clone())["error"]["code"], -32601, "{t}");
    }
    for k in ["from", "conv", "provider", "provider_gen", "agent_gen", "token", "human"] {
        let mut x = json!({"question": "q"});
        x[k] = json!("c1");
        assert_eq!(a.call("ask", x), Err("denied".into()), "{k}");
    }

    // 不用桥，直接连端点：伪造的、改过的令牌 denied；自报身份 denied；带着真令牌也没有回答的工具
    let path = env["endpoint"].as_str().unwrap().strip_prefix("unix:").unwrap().to_string();
    let raw = |token: &str, tool: &str, args: &Value| -> String {
        let mut s = UnixStream::connect(&path).unwrap();
        writeln!(s, "{}", json!({"token": token, "tool": tool, "args": args})).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        v["err"]["code"].as_str().unwrap_or("ok").into()
    };
    let real = env["token"].as_str().unwrap();
    let q = json!({"question": "q"});
    let mut bent = real.to_string();
    bent.replace_range(bent.len() - 1.., if real.ends_with('0') { "1" } else { "0" });
    for t in [bent.as_str(), "fyc1.0000000000000000.00", "", "finyard.needs"] {
        assert_eq!(raw(t, "ask", &q), "denied", "{t}");
        assert_eq!(raw(t, "answer", &ans), "denied", "{t}");
    }
    assert_eq!(raw(real, "ask", &json!({"question": "q", "conv": "c1"})), "denied");
    assert_eq!(raw(real, "answer", &ans), "unknown_tool");

    // 别人的交办碰不了
    let (id, _b) = h.assigned(&mut a, json!({}));
    let mut c = Mcp::start(&h.session("c9"));
    for (t, x) in [
        ("report_result", json!({"task_id": id, "summary": "s"})),
        ("report_progress", json!({"task_id": id, "text": "s"})),
        ("escalate", json!({"task_id": id, "reason": "s"})),
    ] {
        assert_eq!(c.call(t, x), Err("denied".into()), "{t}");
    }

    let l = h.list();
    assert_eq!((l.len(), &l[0]["state"]), (1, &json!("open")), "那一件还在等人");
    h.answer(&n, 0);
    let d = h.run(|c| c.take("c0"));
    assert!(d["text"].as_str().unwrap().contains("批准"));
    assert!(h.list().is_empty());
    // 桥说过的话里没有令牌
    assert!(!a.close().contains("fyc1."));
}

/// 上限 2 轮：第 3 轮不开始，进待处理；人放行了才接着。
#[test]
fn limit() {
    let h = Host::new("limit");
    let mut a = Mcp::start(&h.session("c0"));
    let (_id, _b) = h.assigned(&mut a, json!({"max_turns": 2}));
    h.turn_end(1);
    h.answer(&h.list()[0], 0);
    h.run(|c| c.take("c1"));
    let wakes = h.wakes();
    h.turn_end(2);
    let l = h.list();
    assert_eq!(anomalies(&l), ["limit"]);
    std::thread::sleep(DELIVER * 2);
    assert_eq!(h.wakes(), wakes, "第 3 轮开始了");
    h.answer(&l[0], 0);
    assert_eq!((h.wakes(), h.list().len()), (wakes + 1, 1));
}

/// 回答没送到：留在待处理里，界面看得到原因；再答一次同一个就是重送，送到了才了结。
#[test]
fn failed_answer_stays() {
    let h = Host::new("retry");
    let mut a = Mcp::start(&h.session("c0"));
    a.ok("ask", json!({"question": "用哪个分支？", "options": ["main", "dev"]}));
    h.answer(&h.list()[0], 1);
    // 提供方一直不确认
    h.until("报没送到", |c| c.list()[0]["error"].is_string());
    let rows = finyard_needs::view::need_rows(&h.list(), &Default::default());
    assert_eq!((&rows[1]["bad"], &rows[1]["opts"][1]["text"]), (&json!(true), &json!("再送一次")));
    h.answer(&h.list()[0], 1);
    assert!(h.run(|c| c.take("c0"))["text"].as_str().unwrap().contains("dev"));
    assert!(h.list().is_empty());
}

/// 主程序没了：桥不死，当场说连不上；内存守在 4 MB 以内。
#[test]
fn host_gone_and_memory() {
    let mut h = Host::new("gone");
    let mut a = Mcp::start(&h.session("c0"));
    let big = "字".repeat(1900);
    for i in 0..15 {
        a.ok("ask", json!({"question": format!("{i} {big}")}));
    }
    // 不合规的大块头也喂几次
    for _ in 0..20 {
        assert_eq!(a.call("ask", json!({"question": "x".repeat(250_000)})), Err("bad_args".into()));
    }
    let mb = procinfo::footprint(a.p.id() as i32).unwrap() as f64 / 1048576.0;
    println!("finyard-mcp {mb:.2} MB");
    assert!(mb <= 4.0, "{mb:.2} MB");
    h.stop();
    assert_eq!(a.call("ask", json!({"question": "q"})), Err("unreachable".into()));
    a.close();
}
