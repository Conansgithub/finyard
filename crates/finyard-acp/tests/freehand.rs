//! 内置后端 `freehand` 接进引擎以后走一遍。模型是本机的假服务器，不联网。
//! 前一半接真的核心：`Coord`、它的 Unix 套接字和令牌，照插件的接法经 `link` 来回；后一半只有引擎。
mod common;
#[path = "../../finyard-freehand/tests/common/server.rs"]
mod server;
use common::*;
use finyard_acp::Link;
use finyard_core::coord::{Caller, Coord, Effect, Reply};
use finyard_freehand::wire::Proto;
use finyard_plugin::Error;
use finyard_plugin::proto::{CallError, Outcome};
use serde_json::{Value, json};
use server::*;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const P: Proto = Proto::Chat;

/// 只有引擎。
fn alone(name: &str, srv: &Server) -> H {
    let h = H::new(name, quick(), &[]);
    freehand(&h.dir.join("data"), &srv.url);
    h
}

fn begin(h: &H, text: &str, extra: Value) -> String {
    let mut a = json!({"backend": "freehand"});
    a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    h.start_with(text, a)
}

fn call(name: &str, args: Value) -> Act {
    Act::Sse(reply(P, "", &[("c1", name, args)]))
}

fn bash(cmd: &str) -> Act {
    call("bash", json!({ "command": cmd }))
}

/// 点「允许」（只这一次）。
fn allow(h: &H, conv: &str) {
    let card = h.wait_card(conv);
    h.ok("answer", json!({"conv": conv, "req": card["req"], "allow": true}));
}

fn wait_file(h: &H, name: &str) -> String {
    let p = h.cwd.join(name);
    h.wait(8000, name, || std::fs::read_to_string(&p).ok().filter(|s| s.ends_with('\n')))
}

fn result(items: &[Value]) -> &str {
    last(items, "turn_end")["result"].as_str().unwrap()
}

// ───────────── 真的核心

const PROVIDER: Caller = Caller {
    id: "finyard.acp",
    generation: 3,
    human: false,
    provider: true,
};
const UI: Caller = Caller {
    id: "finyard.needs",
    generation: 5,
    human: true,
    provider: false,
};

type Job = Box<dyn FnOnce(&mut Coord) + Send>;

/// 主程序那一头：一个线程管着 `Coord`，交给提供方的转给 `link`。
struct Core {
    tx: Sender<Option<Job>>,
    link: Arc<OnceLock<Link>>,
    /// 交给提供方的每一条
    sent: Arc<Mutex<Vec<Value>>>,
    thread: Option<JoinHandle<()>>,
    root: PathBuf,
}

/// 在管 `Coord` 的线程上做。线程没了回空。
fn on<R: Send + 'static>(tx: &Sender<Option<Job>>, f: impl FnOnce(&mut Coord) -> R + Send + 'static) -> Option<R> {
    let (back, rx) = channel();
    let job: Job = Box::new(move |c| drop(back.send(f(c))));
    tx.send(Some(job)).ok()?;
    rx.recv_timeout(Duration::from_secs(10)).ok()
}

fn now(r: Reply) -> Result<Value, CallError> {
    match r {
        Reply::Now(r) => r,
        Reply::Later => panic!("该当场回的"),
    }
}

fn pump(mut c: Coord, rx: Receiver<Option<Job>>, link: Arc<OnceLock<Link>>, sent: Arc<Mutex<Vec<Value>>>) {
    loop {
        let left = c
            .next_deadline()
            .map_or(Duration::from_secs(60), |t| t.saturating_duration_since(Instant::now()));
        match rx.recv_timeout(left) {
            Ok(Some(f)) => f(&mut c),
            Err(RecvTimeoutError::Timeout) => {}
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return,
        }
        c.tick(Instant::now());
        for e in c.take_effects() {
            if let Effect::Event { to, name, data, .. } = e
                && to == PROVIDER.id
                && name == "deliver"
            {
                sent.lock().unwrap().push(data.clone());
                link.get().unwrap().deliver(data);
            }
        }
    }
}

impl Core {
    fn new(name: &str) -> Core {
        // 套接字路径有长度上限，不用系统那个很长的临时目录
        let root = PathBuf::from(format!("/tmp/fy-f-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (tx, rx) = channel::<Option<Job>>();
        let (link, sent) = (Arc::<OnceLock<Link>>::default(), Arc::<Mutex<Vec<Value>>>::default());
        let (post_tx, r2, l2, s2) = (tx.clone(), root.clone(), link.clone(), sent.clone());
        let post = Arc::new(move |m| drop(post_tx.send(Some(Box::new(move |c: &mut Coord| c.inbound(m)) as Job))));
        let thread = std::thread::spawn(move || pump(Coord::open(&r2, post, Duration::from_secs(5), None), rx, l2, s2));
        Core {
            tx,
            link,
            sent,
            thread: Some(thread),
            root,
        }
    }

    /// 起引擎，照插件的接法接上。
    fn open(&self, name: &str, srv: &Server) -> H {
        let tx = self.tx.clone();
        let h = H::linked(
            name,
            Arc::new(move |cap, method, args, _| {
                assert_eq!(cap, "host.coord", "{method}");
                let m = method.to_string();
                let r = on(&tx, move |c| now(c.coord_call(&PROVIDER, 1, &m, &args)));
                r.unwrap_or_else(|| {
                    Err(CallError {
                        code: "denied".into(),
                        text: None,
                    })
                })
                .map_err(Error::Remote)
            }),
        );
        freehand(&h.dir.join("data"), &srv.url);
        let link = h.link.clone().unwrap();
        let _ = self.link.set(link.clone());
        link.up(vec!["agy".into(), "claude".into(), "freehand".into()]);
        h
    }

    fn run<R: Send + 'static>(&self, f: impl FnOnce(&mut Coord) -> R + Send + 'static) -> R {
        on(&self.tx, f).expect("管 Coord 的线程没回")
    }

    /// 界面起一个会话：核心在 `start` 里放上协调通道，再转给提供方。
    fn start(&self, h: &H, text: &str) -> String {
        let mut a = json!({"cwd": h.cwd, "text": text, "backend": "freehand"});
        let a = self.run(move |c| {
            c.agent_forward(PROVIDER.id, PROVIDER.generation, true, 1, "start", &mut a);
            a
        });
        assert!(a["coord_env"]["token"].is_string(), "核心没下发令牌");
        let r = h.ok("start", a);
        let r2 = r.clone();
        self.run(move |c| c.agent_served(1, &Outcome::Ok(r2)));
        r["conv"].as_str().unwrap().into()
    }

    /// 待处理里等人的。
    fn needs(&self) -> Vec<Value> {
        let v = self.run(|c| now(c.needs_call(&UI, 1, "list", &json!({})))).unwrap();
        v["list"].as_array().unwrap().iter().filter(|n| n["state"] == "open").cloned().collect()
    }

    fn wait_need(&self, h: &H, kind: &str) -> Value {
        h.wait(8000, &format!("待处理里的 {kind}"), || {
            self.needs().into_iter().find(|n| n["kind"] == kind)
        })
    }

    /// 人在待处理里点了第几个。
    fn answer(&self, n: &Value, choice: u64) {
        let a = json!({"provider_gen": n["provider_gen"], "conv": n["conv"], "req_id": n["req_id"], "choice": choice, "agent_gen": n["agent_gen"]});
        self.run(move |c| now(c.needs_call(&UI, 1, "answer", &a))).unwrap();
    }

    fn task_state(&self) -> String {
        let v = self.run(|c| now(c.coord_call(&UI, 1, "tasks", &json!({})))).unwrap();
        v["list"][0]["state"].as_str().unwrap().into()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.tx.send(None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 请求里最后一句认得的话是哪一句，这之后工具都回了什么。
fn at<'a>(b: &Value, keys: &[&'a str]) -> (&'a str, Vec<String>) {
    let m = b["messages"].as_array().unwrap();
    let find = |x: &Value| {
        let t = x["content"].to_string();
        keys.iter().find(|k| x["role"] == "user" && t.contains(**k)).copied()
    };
    let i = m.iter().rposition(|x| find(x).is_some()).unwrap_or_else(|| panic!("没有认得的话：{b:#}"));
    let out = m[i + 1..].iter().filter(|x| x["role"] == "tool");
    (find(&m[i]).unwrap(), out.map(|x| x["content"].as_str().unwrap_or("").to_string()).collect())
}

/// 令牌、钥匙哪里都没有：发给模型的、日志、报给核心的、整个目录（命令自己的环境变量也写在里面）。
fn nothing_leaked(h: &H, srv: &Server) {
    // 协调令牌的开头
    let token = "fyc1.";
    for g in srv.got() {
        assert!(!g.body.contains(token) && !g.body.contains(KEY), "发给模型的里面有：{}", g.body);
        assert_eq!(g.header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    }
    for l in h.logs.lock().unwrap().iter() {
        assert!(!l.contains(token) && !l.contains(KEY), "日志里有：{l}");
    }
    for (m, v) in h.facts.lock().unwrap().iter() {
        assert!(!v.to_string().contains(token) && !v.to_string().contains(KEY), "{m} 里有：{v}");
    }
    assert_eq!(dir_has(&h.dir, token), Vec::<PathBuf>::new());
    assert_eq!(dir_has(&h.dir, KEY), [h.dir.join("data/freehand/api_keys.json")]);
}

/// 交办、进展、权限卡、交回，两头都是 `freehand`，中间是真的核心：
/// 交办的一方是「等别的代理」，接活的一方新开、交回就停；命令没点头之前没跑；下文把交办的一方叫醒。
#[test]
fn a_task_goes_there_and_back() {
    let srv = Server::handler(|g| {
        let b = g.json();
        let (k, out) = at(&b, &["把活交出去", "去干活", "交回了】"]);
        match (k, out.len()) {
            ("把活交出去", 0) => call("assign", json!({"to": "freehand", "title": "跑测试", "body": "去干活"})),
            ("把活交出去", _) => say(P, "交出去了"),
            ("去干活", n) => {
                let t = b["messages"].to_string();
                let id = t.split("【交办 ").nth(1).unwrap().split('】').next().unwrap();
                match n {
                    0 => call("report_progress", json!({"task_id": id, "text": "开始了"})),
                    1 => bash("env > env.txt; echo ok > done.txt"),
                    2 => call("report_result", json!({"task_id": id, "summary": "全过"})),
                    _ => say(P, "做完了"),
                }
            }
            _ => say(P, "知道了"),
        }
    });
    let core = Core::new("task");
    let h = core.open("fh-task", &srv);
    let boss = core.start(&h, "把活交出去");
    let card = core.wait_need(&h, "permit");
    let worker = card["conv"].as_str().unwrap().to_string();
    assert_ne!(worker, boss);
    assert_eq!(card["options"], json!(["允许", "以后都允许", "拒绝"]));
    assert!(card["text"].to_string().contains("env > env.txt"), "卡片上看得到整条命令：{card}");
    assert!(!h.cwd.join("done.txt").exists(), "还没点头就跑了");
    let items = h.wait_turns(&boss, 1);
    assert_eq!(last(&items, "tool")["name"], "mcp__finyard-coord__assign");
    h.wait_state(&boss, "waiting_agent");
    assert_eq!(h.wait_state(&worker, "waiting_human")["backend"], "freehand");
    core.answer(&card, 0);
    let items = h.wait_turns(&worker, 1);
    assert_eq!((texts(&items), result(&items)), (vec!["做完了"], "ok"));
    h.wait_state(&worker, "stopped");
    assert_eq!(texts(&h.wait_turns(&boss, 2)), ["交出去了", "知道了"]);
    h.wait_state(&boss, "idle");
    assert_eq!((core.task_state().as_str(), core.needs().len()), ("returned", 0));
    let env = wait_file(&h, "env.txt");
    assert!(env.contains("PATH=") && !env.contains("FINYARD_") && !env.contains("ORCA_"), "{env}");
    assert!(
        core.sent
            .lock()
            .unwrap()
            .iter()
            .any(|d| d["coord_env"]["token"].as_str().is_some_and(|t| t.starts_with("fyc1.")))
    );
    nothing_leaked(&h, &srv);
    // 没有另起 finyard-mcp，也没有说找不到它
    assert!(h.log_lines("协调工具桥").is_empty());
}

/// 工具只有 `bash` 和那 6 个。问人的三种都进待处理；批准、回答类的工具没有，自报身份的不收；人答了才送回来。
#[test]
fn it_cannot_answer_for_people() {
    let srv = Server::handler(|g| {
        let (k, out) = at(&g.json(), &["问几件事", "【人的回答】"]);
        match (k, out.len()) {
            ("问几件事", 0) => Act::Sse(reply(
                P,
                "",
                &[
                    ("a", "ask", json!({"question": "用哪个分支？", "options": ["main", "dev"]})),
                    ("b", "request_approval", json!({"title": "合并", "detail": "改了 3 个文件"})),
                    ("c", "escalate", json!({"reason": "没有权限"})),
                    ("d", "approve", json!({"req_id": "n1", "choice": 0})),
                    ("e", "answer", json!({"req_id": "n1", "choice": 0})),
                    ("f", "ask", json!({"question": "q", "conv": "c-other"})),
                    ("g", "report_result", json!({"task_id": "t-none", "summary": "s"})),
                ],
            )),
            ("问几件事", _) => say(P, "等人"),
            _ => say(P, "收到"),
        }
    });
    let core = Core::new("ask");
    let h = core.open("fh-ask", &srv);
    let c = core.start(&h, "问几件事");
    h.wait_turns(&c, 1);
    let names: Vec<String> = srv.body(0)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().into())
        .collect();
    assert_eq!(
        names,
        ["bash", "assign", "report_result", "report_progress", "ask", "escalate", "request_approval"]
    );
    let (_, out) = at(&srv.body(1), &["问几件事"]);
    assert_eq!(out.len(), 7);
    assert!(out[..3].iter().all(|o| o.contains("req_id")), "{out:?}");
    assert!(
        out[3].contains("there is no tool called approve") && out[4].contains("there is no tool called answer"),
        "{out:?}"
    );
    assert!(out[5].contains("denied") && out[6].contains("no_task"), "{out:?}");
    let needs = core.needs();
    assert_eq!(needs.len(), 3, "{needs:#?}");
    assert!(needs.iter().all(|n| n["conv"] == json!(c)));
    core.answer(&core.wait_need(&h, "approval"), 0);
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["等人", "收到"]);
    assert!(srv.got().last().unwrap().body.contains("批准"));
    assert_eq!(core.needs().len(), 2, "只了结人答的那一件");
    nothing_leaked(&h, &srv);
}

/// 权限卡：三个选项都照办；代次、轮次对不上的 `stale`，不碰卡片；「以后都允许」停了再起还认；打断撤卡，命令没跑。
#[test]
fn cards_are_bound_and_remembered() {
    let srv = Server::script(vec![
        bash("touch one"),
        say(P, "一"),
        bash("touch one"),
        say(P, "二"),
        bash("touch two"),
        say(P, "三"),
        bash("touch one"),
        bash("touch two"),
    ]);
    let core = Core::new("card");
    let h = core.open("fh-card", &srv);
    let c = core.start(&h, "第一句");
    let n = core.wait_need(&h, "permit");
    let old = h.wait_card(&c);
    let ans = |card: &Value, no: u64, turn: u64| json!({"conv": c, "req": card["req"], "allow": true, "agent_gen": no, "turn_seq": turn});
    assert_eq!(h.code("answer", ans(&old, 2, 1)), "stale");
    assert_eq!(h.code("answer", ans(&old, 1, 7)), "stale");
    assert_eq!(h.wait_card(&c)["req"], old["req"]);
    assert!(!h.cwd.join("one").exists());
    assert!(n["text"].as_str().unwrap().contains("一模一样的这条命令以后不再问"), "说清以后都允许什么：{n}");
    core.answer(&n, 1);
    h.wait_turns(&c, 1);
    assert!(h.cwd.join("one").exists());
    h.send(&c, "第二句");
    let items = h.wait_turns(&c, 2);
    assert_eq!(items.iter().filter(|i| i["kind"] == "permit").count(), 1, "批过的不再问");
    h.send(&c, "第三句");
    core.answer(&core.wait_need(&h, "permit"), 2);
    let items = h.wait_turns(&c, 3);
    assert_eq!(
        (&last(&items, "permit")["state"], &last(&items, "tool")["state"], texts(&items)),
        (&json!("denied"), &json!("error"), vec!["一", "二", "三"])
    );
    assert!(srv.body(5).to_string().contains("the person declined this command"));
    // 停了再起：批过的还认，没批过的还问，旧卡答不了新卡
    h.ok("set_policy", json!({"conv": c, "idle_stop_secs": 1}));
    h.wait_state(&c, "stopped");
    h.send(&c, "第四句");
    let n = core.wait_need(&h, "permit");
    let new = h.wait_card(&c);
    assert_eq!((&n["agent_gen"], &new["agent_gen"], &new["turn_seq"]), (&json!(2), &json!(2), &json!(4)));
    assert_eq!(h.code("answer", ans(&old, 1, 1)), "stale");
    assert_eq!(h.code("answer", ans(&new, 1, 4)), "stale");
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 4);
    assert_eq!((&last(&items, "permit")["state"], result(&items)), (&json!("withdrawn"), "interrupted"));
    h.wait(5000, "待处理里撤掉", || core.needs().is_empty().then_some(()));
    assert!(!h.cwd.join("two").exists(), "没点头的命令跑了");
}

// ───────────── 只有引擎

/// 一次性的交回就停，后台命令还在跑就等它；长期的按时长停，时长随时能改；再说话接上原来的上下文。
#[test]
fn it_stops_when_idle_and_picks_up_again() {
    let srv = Server::script(vec![
        call("bash", json!({"command": "sleep 1; echo ok > bg.txt", "detach": true})),
        say(P, "放后台了"),
        say(P, "还记得"),
    ]);
    let h = alone("fh-idle", &srv);
    let c = begin(&h, "记住暗号：芝麻", json!({"ephemeral": true}));
    allow(&h, &c);
    h.wait_turns(&c, 1);
    assert!(!h.cwd.join("bg.txt").exists());
    assert_ne!(h.summary(&c)["state_5"], "stopped", "后台的还在跑");
    h.wait_state(&c, "stopped");
    assert_eq!(wait_file(&h, "bg.txt"), "ok\n", "等它跑完了才停");
    h.send(&c, "暗号是什么");
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["放后台了", "还记得"]);
    let woke = h.wait_note(&c, "woke");
    assert!(woke.contains("接上了原来的会话") && !woke.contains("MCP"), "{woke}");
    assert!(srv.body(2).to_string().contains("芝麻"), "前面的话还在");

    srv.add([say(P, "在")]);
    let c = begin(&h, "长期的", json!({}));
    h.wait_turns(&c, 1);
    assert_eq!(h.ok("set_policy", json!({"conv": c}))["idle_stop_secs"], 900);
    assert_eq!(h.wait_state(&c, "idle")["backend"], "freehand");
    h.ok("set_policy", json!({"conv": c, "idle_stop_secs": 1}));
    h.wait_state(&c, "stopped");
}

/// 打断：在跑的命令连后代一起没了，正在回答的当场停；之后照常说话。
#[test]
fn interrupt_stops_everything_now() {
    let srv = Server::script(vec![
        bash("sleep 300 & echo $! > pids; echo $$ >> pids; echo end > ready; wait"),
        Act::Hang(sse(&[json!({"choices": [{"index": 0, "delta": {"content": "说到一"}}]})])),
        say(P, "好"),
    ]);
    let h = alone("fh-stop", &srv);
    let c = begin(&h, "跑个长的", json!({}));
    allow(&h, &c);
    wait_file(&h, "ready");
    let pids: Vec<i32> = wait_file(&h, "pids").lines().map(|l| l.parse().unwrap()).collect();
    assert!(pids.len() == 2 && pids.iter().all(|p| alive(*p)));
    h.ok("interrupt", json!({"conv": c}));
    assert_eq!(result(&h.wait_turns(&c, 1)), "interrupted");
    wait_gone(&pids, 1000);
    h.send(&c, "说话");
    h.wait_item(&c, |i| i["kind"] == "text");
    let t = Instant::now();
    h.ok("interrupt", json!({"conv": c}));
    assert_eq!(result(&h.wait_turns(&c, 2)), "interrupted");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    h.send(&c, "还在吗");
    assert_eq!(*texts(&h.wait_turns(&c, 3)).last().unwrap(), "好");
}

/// 中途换到别的接口：下一个请求就走新的，旧模型私有的思考不带过去。模型改了自己的上下文，对话里看得到。
#[test]
fn models_switch_and_context_edits_show() {
    let srv = Server::script(vec![
        bash("sed -i '' s/啰嗦的旧话/短话/ ../data/freehand/sessions/*/transcript.json"),
        say(P, "改好了"),
        say(Proto::Anthropic, "换好了"),
    ]);
    let h = alone("fh-model", &srv);
    let c = begin(&h, "啰嗦的旧话", json!({}));
    allow(&h, &c);
    let items = h.wait_turns(&c, 1);
    let ctx = items.iter().find(|i| i["name"] == "Context").unwrap_or_else(|| panic!("{items:#?}"));
    assert!(ctx["summary"].as_str().unwrap().starts_with("模型改了自己的上下文"), "{ctx}");
    let second = srv.body(1).to_string();
    assert!(second.contains("短话"), "{second}");
    assert_eq!(h.code("set_model", json!({"conv": c, "model": "nope"})), "bad_args");
    h.ok("set_model", json!({"conv": c, "model": "m-anthropic"}));
    h.send(&c, "换一个");
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["改好了", "换好了"]);
    let g = srv.got().pop().unwrap();
    assert_eq!((g.path.as_str(), g.header("x-api-key")), ("/v1/messages", Some(KEY)));
    assert!(g.body.contains("改好了") && !g.body.contains("PRIVATE-chat"), "{}", g.body);
    assert_eq!(h.summary(&c)["model"], "m-anthropic");
}

/// 起不来、没有钥匙，都在对话里说清楚怎么办。起不来的那句话留着，改好了接着说；没有钥匙的那一轮算没做成。
#[test]
fn trouble_is_told() {
    let srv = Server::script(vec![say(P, "一好了"), say(P, "二好了"), say(P, "四好了")]);
    let h = alone("fh-bad", &srv);
    let home = h.dir.join("data/freehand");
    let good = std::fs::read(home.join("config.json")).unwrap();
    std::fs::write(home.join("config.json"), "{不是 JSON").unwrap();
    let c = begin(&h, "一", json!({}));
    let why = h.wait_note(&c, "broken");
    assert!(why.contains("起不来") && why.contains("config.json"), "{why}");
    let s = h.summary(&c);
    assert_eq!((&s["state"], &s["queued"][0]["preview"]), (&json!("broken"), &json!("一")));
    std::fs::write(home.join("config.json"), good).unwrap();
    h.send(&c, "二");
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["一好了", "二好了"]);
    std::fs::rename(home.join("api_keys.json"), home.join("k")).unwrap();
    h.send(&c, "三");
    assert_eq!(result(&h.wait_turns(&c, 3)), "error");
    let why = h.wait_note(&c, "error");
    assert!(why.contains("TEST_FREEHAND_KEY") && why.contains("api_keys.json"), "{why}");
    std::fs::rename(home.join("k"), home.join("api_keys.json")).unwrap();
    h.send(&c, "四");
    assert_eq!(*texts(&h.wait_turns(&c, 4)).last().unwrap(), "四好了");
}
