//! 协调的行为检查：不起进程，`Coord` 加一个当提供方的小架子（[`Rig`]），走的是插件表调的同一批入口。
//! 五项验收：`undelivered`、`progress`、`unclosed_turn`、`no_self_approve`、`limit`；外加重启恢复、回答没送到留着重试。

use super::*;
use std::path::PathBuf;
use std::sync::Mutex;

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
const LONG: Duration = Duration::from_secs(60);

fn now(r: Reply) -> Result<Value, CallError> {
    match r {
        Reply::Now(r) => r,
        Reply::Later => panic!("该当场回的"),
    }
}

fn code(r: Reply) -> String {
    now(r).unwrap_err().code
}

fn tmp(name: &str) -> PathBuf {
    let d = Path::new("/tmp").join(format!("fy-c-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 一个 `Coord` 和它的提供方、界面。提供方只记下收到的 `deliver`，每一条算叫醒一次。
struct Rig {
    c: Coord,
    root: PathBuf,
    posts: Arc<Mutex<Vec<Inbound>>>,
    /// 提供方收到的 `deliver`，还没看的
    got: Vec<Value>,
    /// 提供方一共收到过几条 `deliver`
    wakes: usize,
    serve: u64,
}

impl Rig {
    fn new(name: &str) -> Rig {
        Rig::at(tmp(name), None)
    }

    fn at(root: PathBuf, hook: Option<Hook>) -> Rig {
        let posts: Arc<Mutex<Vec<Inbound>>> = Arc::default();
        let p2 = posts.clone();
        let c = Coord::open(&root, Arc::new(move |m| p2.lock().unwrap().push(m)), LONG, hook);
        assert!(c.store.is_some() && c.endpoint.is_some());
        let mut r = Rig {
            c,
            root,
            posts,
            got: vec![],
            wakes: 0,
            serve: 0,
        };
        now(r.c.needs_call(&UI, 1, "watch", &json!({}))).unwrap();
        r
    }

    /// 主程序重启：同一个目录重新打开。提供方还没上来。
    fn restart(self) -> Rig {
        let root = self.root.clone();
        drop(self.c);
        Rig::at(root, None)
    }

    /// 提供方上来：报能起 `agy`、`freehand`。
    fn up(&mut self) {
        self.up_gen(&PROVIDER);
    }

    fn up_gen(&mut self, c: &Caller) {
        now(self.c.coord_call(c, 1, "watch", &json!({"backends": ["agy", "freehand"]}))).unwrap();
        self.pull();
    }

    fn pull(&mut self) {
        for e in self.c.take_effects() {
            if let Effect::Event { to, name, data, .. } = e
                && to == PROVIDER.id
            {
                assert_eq!(name, "deliver", "提供方只该收到 deliver");
                self.got.push(data);
                self.wakes += 1;
            }
        }
    }

    /// 经 `agent` 的 `start` 起一个会话，拿到它的令牌。
    fn session(&mut self, conv: &str) -> String {
        self.serve += 1;
        let mut a = json!({"cwd": "/work/repo", "text": "hi", "backend": "freehand"});
        self.c.agent_forward(PROVIDER.id, PROVIDER.generation, true, self.serve, "start", &mut a);
        self.c.agent_served(self.serve, &Outcome::Ok(json!({"conv": conv, "qid": 1})));
        a["coord_env"]["token"].as_str().unwrap().to_string()
    }

    fn tool(&mut self, token: &str, tool: &str, args: Value) -> Result<Value, CallError> {
        let r = self.c.agent_call(token, tool, &args);
        self.pull();
        r
    }

    fn assign(&mut self, token: &str, extra: Value) -> String {
        let mut a = json!({"to": "agy", "title": "跑测试", "body": "全部背景"});
        extra.as_object().unwrap().iter().for_each(|(k, v)| a[k] = v.clone());
        self.tool(token, "assign", a).unwrap()["task_id"].as_str().unwrap().into()
    }

    fn prov(&mut self, method: &str, args: Value) -> Result<Value, CallError> {
        let r = now(self.c.coord_call(&PROVIDER, 1, method, &args));
        self.pull();
        r
    }

    /// 提供方收下最后收到的那一条，返回它。
    fn take(&mut self, conv: &str) -> Value {
        let d = self.got.pop().expect("没有收到 deliver");
        self.prov("delivered", json!({"id": d["id"], "conv": conv})).unwrap();
        d
    }

    fn turn_end(&mut self, conv: &str, n: u64) {
        self.prov("turn_end", json!({"conv": conv, "turn_seq": n})).unwrap();
    }

    fn list(&mut self) -> Vec<Value> {
        now(self.c.needs_call(&UI, 1, "list", &json!({}))).unwrap()["list"].as_array().unwrap().clone()
    }

    /// 待处理里的异常种类。
    fn anomalies(&mut self) -> Vec<String> {
        self.list().iter().filter_map(|n| n["anomaly"].as_str().map(str::to_string)).collect()
    }

    fn answer(&mut self, n: &Value, choice: u32) -> Result<Value, CallError> {
        let mut a = json!({"provider_gen": n["provider_gen"], "conv": n["conv"], "req_id": n["req_id"], "choice": choice});
        if !n["agent_gen"].is_null() {
            a["agent_gen"] = n["agent_gen"].clone();
        }
        let r = now(self.c.needs_call(&UI, 1, "answer", &a));
        self.pull();
        r
    }

    /// 翻一页记录：等翻的线程交回来，从 `Effect::Reply` 里拿。
    fn records(&mut self, q: Value) -> Vec<Value> {
        self.pull();
        assert!(matches!(self.c.coord_call(&UI, 77, "records", &q), Reply::Later));
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let m = self.posts.lock().unwrap().pop();
            if let Some(m) = m {
                self.c.inbound(m);
            }
            for e in self.c.take_effects() {
                if let Effect::Reply { to, id: 77, result, .. } = e
                    && to == UI.id
                {
                    return result.unwrap()["list"].as_array().unwrap().clone();
                }
            }
            assert!(Instant::now() < end, "记录没翻出来");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn late(&mut self) {
        let t = self.c.past_deliver();
        self.c.tick(t);
        self.pull();
    }

    fn task(&self, id: &str) -> task::TaskState {
        self.c.state.tasks[id].state
    }

    /// 事件流里的全部事件，旧的在前。
    fn events(&self) -> Vec<Event> {
        let mut v = vec![];
        Store::open(&self.root, |e| v.push(e.clone())).unwrap();
        v
    }

    fn done(self) {
        let root = self.root.clone();
        drop(self);
        std::fs::remove_dir_all(root).unwrap();
    }
}

use task::TaskState::{Delivered, Failed, Returned, Sent, Working};

// ───────────────────────────── 五项验收

/// 对方停着：交办发出去没人收，60 秒一到必出 `undelivered`，不悄悄丢。没到点不出，只出一件。
#[test]
fn undelivered() {
    let mut r = Rig::new("undelivered");
    r.up();
    let a = r.session("c0");
    // 提供方停了，不再上来
    r.c.gen_end(PROVIDER.id, PROVIDER.generation);
    r.pull();
    let a2 = Caller { generation: 4, ..PROVIDER };
    assert_eq!(r.tool(&a, "ask", json!({"question": "q"})).unwrap_err().code, "denied", "旧一代的令牌作废了");
    // 人从界面交办
    let args = json!({"to": "agy", "title": "跑测试", "body": "b"});
    let id = now(r.c.coord_call(&UI, 1, "assign", &args)).unwrap()["task_id"].as_str().unwrap().to_string();
    r.pull();
    assert!(r.list().is_empty() && r.wakes == 0);
    let due = r.c.next_deadline().expect("要有到点醒的时刻");
    assert!(due <= Instant::now() + LONG && due > Instant::now() + LONG - Duration::from_secs(5));
    r.c.tick(due - Duration::from_secs(1));
    assert!(r.anomalies().is_empty(), "没到点");
    r.late();
    r.late();
    let l = r.list();
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(
        (&l[0]["anomaly"], &l[0]["task_id"], &l[0]["kind"]),
        (&json!("undelivered"), &json!(id), &json!("anomaly"))
    );
    assert_eq!((&l[0]["options"], &l[0]["agent"]), (&json!(["再送一次", "不做了"]), &json!("agy")));
    assert!(r.c.next_deadline().is_none(), "报过了，不再空转");
    // 再送一次：重新计时，又没人收，又报一件
    r.answer(&l[0], 0).unwrap();
    assert!(r.list().is_empty() && r.task(&id) == Sent);
    r.late();
    assert_eq!(r.anomalies(), ["undelivered"]);
    // 晚到也算：提供方上来了，收下，那件异常自己没了
    r.up_gen(&a2);
    let d = r.got.pop().unwrap();
    assert_eq!(
        (&d["what"], &d["conv"], &d["backend"], &d["ephemeral"]),
        (&json!("task"), &Value::Null, &json!("agy"), &json!(true))
    );
    now(r.c.coord_call(&a2, 1, "delivered", &json!({"id": d["id"], "conv": "c9"}))).unwrap();
    assert!(r.list().is_empty() && r.task(&id) == Working);
    r.done();
}

/// 连发 5 条进展：交办的一方一次都没被叫醒，待处理一件不多，记录里 5 条都在。
#[test]
fn progress() {
    let mut r = Rig::new("progress");
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({}));
    let d = r.take("c1");
    let b = d["coord_env"]["token"].as_str().unwrap().to_string();
    let before = r.wakes;
    for i in 0..5 {
        r.tool(&b, "report_progress", json!({"task_id": id, "text": format!("做到 {i}")})).unwrap();
    }
    r.late();
    assert_eq!(r.wakes - before, 0, "进展叫醒了人：{:?}", r.got);
    assert!(r.list().is_empty() && r.task(&id) == Working);
    assert_eq!(r.events().iter().filter(|e| e.kind == Kind::TaskProgress).count(), 5);
    // 对照：交回才叫醒，只一次
    r.tool(&b, "report_result", json!({"task_id": id, "summary": "过了", "evidence": ["abc"]}))
        .unwrap();
    assert_eq!(r.wakes - before, 1);
    let d = r.take("c0");
    assert_eq!((&d["what"], &d["conv"]), (&json!("reply"), &json!("c0")));
    assert!(d["text"].as_str().unwrap().contains("过了") && d["text"].as_str().unwrap().contains("abc"));
    r.late();
    assert_eq!(r.wakes - before, 1);
    r.done();
}

/// 接活的一方只回了一句 ok 就结束这一轮：必出 `unclosed_turn`。有理由停着的（问了人、又交办出去了、还排着队）不算。
#[test]
fn unclosed_turn() {
    let mut r = Rig::new("unclosed");
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({}));
    let d = r.take("c1");
    let b = d["coord_env"]["token"].as_str().unwrap().to_string();
    r.turn_end("c0", 1);
    assert!(r.list().is_empty(), "交办的一方自己的轮次不算");
    // 问了人、在等：不算
    r.tool(&b, "ask", json!({"question": "用哪个分支？", "options": ["main", "dev"]})).unwrap();
    r.turn_end("c1", 1);
    assert!(r.anomalies().is_empty());
    let q = r.list().remove(0);
    assert_eq!(
        (&q["task_id"], &q["task_title"]),
        (&json!(id), &json!("跑测试")),
        "没写交办号的，手上只有一件就是它"
    );
    r.answer(&q, 1).unwrap();
    let d = r.take("c1");
    assert!(d["text"].as_str().unwrap().contains("选了：dev"), "{d}");
    // 只回了 ok
    r.turn_end("c1", 2);
    r.turn_end("c1", 3);
    let l = r.list();
    assert_eq!((l.len(), &l[0]["anomaly"], &l[0]["task_id"]), (1, &json!("unclosed_turn"), &json!(id)));
    // 提醒它交回：叫醒它一次，送到了这一件才了结
    r.answer(&l[0], 0).unwrap();
    assert_eq!(r.list()[0]["state"], "answered");
    let d = r.take("c1");
    assert!(d["what"] == "answer" && d["text"].as_str().unwrap().contains("report_result"));
    assert!(r.list().is_empty());
    // 还是不交：不做了。交办的一方收到下文
    r.turn_end("c1", 4);
    let l = r.list();
    r.answer(&l[0], 1).unwrap();
    assert!(r.task(&id) == Failed && r.list().is_empty());
    assert!(r.take("c0")["text"].as_str().unwrap().contains("不做了"));
    assert_eq!(r.tool(&b, "report_result", json!({"task_id": id, "summary": "晚了"})).unwrap_err().code, "gone");
    // 还排着队的那一件：前一轮结束不算它的
    let id = r.assign(&a, json!({"to": "c1"}));
    let d = r.got.pop().unwrap();
    assert_eq!((&d["conv"], &d["backend"]), (&json!("c1"), &Value::Null));
    r.prov("delivered", json!({"id": d["id"], "queued": true})).unwrap();
    r.turn_end("c1", 5);
    assert!(r.list().is_empty() && r.task(&id) == Delivered);
    r.prov("working", json!({"id": d["id"], "turn_seq": 6})).unwrap();
    r.turn_end("c1", 6);
    assert_eq!(r.anomalies(), ["unclosed_turn"]);
    r.done();
}

/// 代理没法自己批准自己：工具表里没有；代理通道、插件通道上怎么调、怎么报身份都不行；拿别人的交办说事也不行。
#[test]
fn no_self_approve() {
    let mut r = Rig::new("noself");
    r.up();
    let (a, b) = (r.session("c0"), r.session("c1"));
    r.tool(&a, "request_approval", json!({"title": "合并", "detail": "改了 3 个文件"})).unwrap();
    let n = r.list().remove(0);
    assert_eq!((&n["kind"], &n["options"]), (&json!("approval"), &json!(["批准", "不批准"])));
    let ans = json!({"provider_gen": n["provider_gen"], "conv": n["conv"], "req_id": n["req_id"], "choice": 0});
    // 代理通道：没有这种工具，带着真令牌也一样
    for t in ["answer", "approve", "allow", "host.needs", "needs.answer", "need_close"] {
        assert_eq!(r.tool(&a, t, ans.clone()).unwrap_err().code, "unknown_tool", "{t}");
        assert_eq!(r.tool("fyc1.0000000000000000.00", t, ans.clone()).unwrap_err().code, "denied", "{t}");
    }
    // 自报身份的参数、伪造的和改过的令牌，一律 denied
    for k in ["conv", "from", "provider", "provider_gen", "agent_gen", "token", "human", "caller"] {
        let mut x = json!({"question": "q"});
        x[k] = json!("c1");
        assert_eq!(r.tool(&a, "ask", x).unwrap_err().code, "denied", "{k}");
    }
    let mut forged = a.clone();
    forged.replace_range(forged.len() - 1.., if a.ends_with('0') { "1" } else { "0" });
    for t in [forged.as_str(), "", "human", "finyard.needs"] {
        assert_eq!(r.tool(t, "ask", json!({"question": "q"})).unwrap_err().code, "denied", "{t}");
    }
    // 别人的交办：交回、汇报、上报、挂问题都不行
    let id = r.assign(&a, json!({}));
    r.take("c2");
    for (t, x) in [
        ("report_result", json!({"task_id": id, "summary": "s"})),
        ("report_progress", json!({"task_id": id, "text": "s"})),
        ("escalate", json!({"task_id": id, "reason": "s"})),
        ("ask", json!({"task_id": id, "question": "s"})),
    ] {
        assert_eq!(r.tool(&b, t, x).unwrap_err().code, "denied", "{t}");
    }
    // 人通道、插件通道：提供方进不去、也没有回答的方法；拿提供方的身份撤别的类也不行
    assert_eq!(code(r.c.needs_call(&PROVIDER, 1, "answer", &ans)), "denied");
    for m in ["answer", "approve", "allow", "need_answer"] {
        assert_eq!(code(r.c.coord_call(&PROVIDER, 1, m, &ans)), "unknown_method", "{m}");
        assert_eq!(code(r.c.coord_call(&UI, 1, m, &ans)), "unknown_method", "{m}");
    }
    assert_eq!(r.prov("need_close", json!({"req_id": n["req_id"]})).unwrap_err().code, "gone");
    assert_eq!(r.list()[0]["state"], "open", "那一件还在等人");
    // 人答了，才送回去
    r.answer(&n, 0).unwrap();
    assert!(r.take("c0")["text"].as_str().unwrap().contains("选了：批准"));
    let who: Vec<Actor> = r.events().into_iter().filter(|e| e.kind == Kind::NeedAnswered).map(|e| e.actor).collect();
    assert_eq!(who, [Actor::Human { plugin: UI.id.into() }]);
    r.done();
}

/// 上限 2 轮：第 3 轮不开始，进待处理。两种到法都算：两轮都没交回；第二轮在等人答，答了也先扣着。
#[test]
fn limit() {
    let mut r = Rig::new("limit");
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({"max_turns": 2}));
    r.take("c1");
    r.turn_end("c1", 1);
    let l = r.list();
    assert_eq!(l[0]["anomaly"], "unclosed_turn");
    r.answer(&l[0], 0).unwrap();
    r.take("c1");
    let wakes = r.wakes;
    r.turn_end("c1", 2);
    let l = r.list();
    assert_eq!(
        (l.len(), &l[0]["anomaly"], &l[0]["options"]),
        (1, &json!("limit"), &json!(["再给 2 轮", "不做了"]))
    );
    r.late();
    assert_eq!((r.wakes, r.anomalies().len()), (wakes, 1), "第 3 轮开始了");
    // 再给 2 轮：叫醒它接着做，又到 4 轮
    r.answer(&l[0], 0).unwrap();
    r.take("c1");
    assert!(r.wakes == wakes + 1 && r.list().is_empty());
    r.turn_end("c1", 3);
    let l = r.list();
    assert_eq!(l[0]["anomaly"], "unclosed_turn");
    r.answer(&l[0], 0).unwrap();
    let d = r.take("c1");
    // 第 4 轮里问了人再结束：先不报；人答了，回答扣着，报到上限
    let b = d["coord_env"]["token"].as_str().unwrap().to_string();
    r.tool(&b, "ask", json!({"question": "删不删？", "options": ["删", "不删"]})).unwrap();
    r.turn_end("c1", 4);
    let q = r.list().remove(0);
    let wakes = r.wakes;
    r.answer(&q, 1).unwrap();
    r.late();
    assert_eq!(r.wakes, wakes, "第 5 轮开始了");
    let l = r.list();
    assert_eq!((l.len(), &l[0]["state"], &l[1]["anomaly"]), (2, &json!("answered"), &json!("limit")));
    assert!(l[0]["error"].as_str().unwrap().contains("上限") && l[0]["sending"] == false);
    // 放行：扣着的那句回答送出去，不另外多叫一次
    r.answer(&l[1], 0).unwrap();
    assert_eq!(r.wakes, wakes + 1);
    assert!(r.take("c1")["text"].as_str().unwrap().contains("选了：不删"));
    assert!(r.list().is_empty() && r.task(&id) == Working);
    r.done();
}

// ───────────────────────────── 重启恢复、回答没送到

/// 主程序重启：从 JSONL 重建没了结的待处理和交办。没送到的接着送，做到一半的报给人，权限卡作废，问人的问题还能答。
#[test]
fn restart_recovers() {
    let mut r = Rig::new("restart");
    r.up();
    let a = r.session("c0");
    // 一件没人收的、一件做到一半的、一件在等人答的、一张权限卡、一件结果还没送到的
    let unsent = r.assign(&a, json!({"title": "没人收", "reply_by_secs": 3600}));
    r.got.clear();
    let half = r.assign(&a, json!({"title": "做到一半"}));
    r.take("c1");
    let asks = r.assign(&a, json!({"title": "在等人"}));
    let d = r.take("c2");
    r.tool(
        d["coord_env"]["token"].as_str().unwrap(),
        "ask",
        json!({"question": "选哪个", "options": ["甲", "乙"]}),
    )
    .unwrap();
    r.prov(
        "need_open",
        json!({"conv": "c1", "agent_gen": 1, "turn_seq": 1, "title": "要跑 cargo test", "options": ["允许", "拒绝"]}),
    )
    .unwrap();
    let back = r.assign(&a, json!({"title": "结果没送到"}));
    let d = r.take("c3");
    r.tool(
        d["coord_env"]["token"].as_str().unwrap(),
        "report_result",
        json!({"task_id": back, "summary": "好了"}),
    )
    .unwrap();
    let before: Vec<(String, task::TaskState)> = r.c.state.tasks.iter().map(|(k, t)| (k.clone(), t.state)).collect();
    let mut r = r.restart();
    assert_eq!(r.c.state.tasks.iter().map(|(k, t)| (k.clone(), t.state)).collect::<Vec<_>>(), before);
    assert_eq!(r.c.state.tasks[&unsent].sent.body, "全部背景");
    let l = r.list();
    let has = |k: &str, t: &str| l.iter().any(|n| (n["kind"] == k || n["anomaly"] == k) && n["task_id"] == t);
    assert_eq!(l.len(), 2, "{l:?}");
    assert!(has("question", &asks) && has("exited", &half), "{l:?}");
    // 令牌没存盘：旧的全作废
    assert_eq!(r.tool(&a, "ask", json!({"question": "q"})).unwrap_err().code, "denied");
    // 提供方上来：没人收的那件、没送到的结果自己接着送，`id` 和重启前一样
    r.up();
    let mut ids: Vec<&str> = r.got.iter().map(|d| d["id"].as_str().unwrap()).collect();
    ids.sort();
    let mut want = [format!("{back}:reply"), format!("{unsent}:task")];
    want.sort();
    assert_eq!(ids, want);
    // 人答重启前的问题：送进原来的会话
    let q = l.iter().find(|n| n["kind"] == "question").unwrap();
    r.answer(q, 1).unwrap();
    let d = r.take("c2");
    assert!(d["conv"] == "c2" && d["text"].as_str().unwrap().contains("选了：乙"));
    // 让做到一半的接着做
    let e = l.iter().find(|n| n["anomaly"] == "exited").unwrap();
    r.answer(e, 0).unwrap();
    assert_eq!(r.take("c1")["conv"], "c1");
    assert!(r.list().is_empty());
    // 再重启一次：号接着往上走，不重复
    let seq = r.c.state.seq;
    let mut r = r.restart();
    let args = json!({"to": "agy", "title": "新的", "body": "b"});
    let id = now(r.c.coord_call(&UI, 1, "assign", &args)).unwrap()["task_id"].as_str().unwrap().to_string();
    assert!(id[1..].parse::<u64>().unwrap() > seq);
    let seqs: Vec<u64> = r.events().iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "号断了：{seqs:?}");
    r.done();
}

/// 回答没送到：留在队列里，写明原因，同一个选项能重试，换选项不行；送到了才没。提供方重启以后自己接着送。
#[test]
fn failed_answer_stays_and_retries() {
    let mut r = Rig::new("retry");
    r.up();
    let a = r.session("c0");
    r.tool(&a, "ask", json!({"question": "选哪个", "options": ["甲", "乙"]})).unwrap();
    let q = r.list().remove(0);
    r.answer(&q, 0).unwrap();
    let d = r.got.pop().unwrap();
    let l = r.list();
    assert_eq!(
        (&l[0]["state"], &l[0]["choice"], &l[0]["sending"]),
        (&json!("answered"), &json!(0), &json!(true))
    );
    // 还在送的时候再点一次：不重复送
    r.answer(&q, 0).unwrap();
    assert!(r.got.is_empty());
    r.prov("undelivered", json!({"id": d["id"], "code": "busy", "text": "会话满了"})).unwrap();
    let l = r.list();
    assert_eq!((l.len(), &l[0]["error"], &l[0]["sending"]), (1, &json!("会话满了"), &json!(false)));
    assert_eq!(r.answer(&q, 1).unwrap_err().code, "answered");
    // 重试：又送一次，这次没人理，60 秒以后又能重试
    r.answer(&q, 0).unwrap();
    assert_eq!(r.got.pop().unwrap()["id"], d["id"]);
    r.late();
    assert!(r.list()[0]["error"].as_str().unwrap().contains("没确认"));
    // 提供方重启：自己接着送
    r.c.gen_end(PROVIDER.id, PROVIDER.generation);
    let p4 = Caller { generation: 4, ..PROVIDER };
    r.up_gen(&p4);
    let d2 = r.got.pop().unwrap();
    assert_eq!((&d2["id"], r.got.len()), (&d["id"], 0));
    // 旧一代来确认的不算
    assert_eq!(r.prov("delivered", json!({"id": d["id"]})).unwrap_err().code, "gone");
    now(r.c.coord_call(&p4, 1, "delivered", &json!({"id": d["id"]}))).unwrap();
    assert!(r.list().is_empty());
    assert_eq!(r.answer(&q, 0).unwrap_err().code, "gone");
    let n = r.events().iter().filter(|e| e.kind == Kind::NeedAnswered).count();
    assert_eq!(n, 1, "重试不多记一次回答");
    r.done();
}

/// 权限卡：回答带着登记时的 `agent_gen`、`turn_seq` 交给提供方；它说过期了就撤掉并且告诉界面；带错代次的当场回 `stale`。
#[test]
fn permit_binding() {
    let mut r = Rig::new("permit");
    r.up();
    let open = json!({"conv": "c1", "agent_gen": 7, "turn_seq": 2, "title": "要跑 cargo test", "options": ["允许", "拒绝"]});
    let mut bad = open.clone();
    bad.as_object_mut().unwrap().remove("agent_gen");
    assert_eq!(r.prov("need_open", bad).unwrap_err().code, "bad_args", "permit 必须带 agent_gen");
    for (k, v) in [
        ("kind", json!("question")),
        ("kind", json!("approval")),
        ("anomaly", json!("limit")),
        ("choice", json!(0)),
    ] {
        let mut bad = open.clone();
        bad[k] = v;
        assert_eq!(r.prov("need_open", bad).unwrap_err().code, "bad_args", "{k}");
    }
    let id = r.prov("need_open", open.clone()).unwrap()["req_id"].clone();
    let n = r.list().remove(0);
    assert_eq!(
        (&n["req_id"], &n["provider_gen"], &n["agent_gen"], &n["kind"]),
        (&id, &json!(3), &json!(7), &json!("permit"))
    );
    for (k, v) in [("agent_gen", json!(8)), ("provider_gen", json!(4)), ("conv", json!("c2"))] {
        let mut x = n.clone();
        x[k] = v;
        assert_eq!(r.answer(&x, 0).unwrap_err().code, "stale", "{k}");
    }
    let mut x = n.clone();
    x["agent_gen"] = Value::Null;
    assert_eq!(r.answer(&x, 0).unwrap_err().code, "stale", "没带子进程代次");
    r.answer(&n, 1).unwrap();
    let d = r.got.pop().unwrap();
    assert_eq!(
        d,
        json!({"id": format!("{}:answer", id.as_str().unwrap()), "what": "permit", "conv": "c1", "req_id": id, "choice": 1, "agent_gen": 7, "turn_seq": 2}),
        "权限卡不带令牌、不带一句话"
    );
    now(r
        .c
        .coord_call(&PROVIDER, 1, "undelivered", &json!({"id": d["id"], "code": "stale", "text": "代理换过进程了"})))
    .unwrap();
    let told = r.c.take_effects().into_iter().find_map(|e| match e {
        Effect::Event { to, data, .. } if to == UI.id => Some(data),
        _ => None,
    });
    assert_eq!(told.unwrap()["dropped"][0]["reason"], "代理换过进程了");
    assert!(r.list().is_empty());
    // 提供方自己撤；提供方那一代没了，卡也没了
    let id = r.prov("need_open", open.clone()).unwrap()["req_id"].clone();
    r.prov("need_close", json!({"req_id": id, "reason": "在对话里答了"})).unwrap();
    assert!(r.list().is_empty());
    r.prov("need_open", open).unwrap();
    r.c.gen_end(PROVIDER.id, PROVIDER.generation);
    assert!(r.list().is_empty());
    r.done();
}

// ───────────────────────────── 别的路

/// 约定的时间到了、上报、会话没了、提供方没了：每一条都有下文，都看得到。
#[test]
fn every_task_has_an_ending() {
    let mut r = Rig::new("endings");
    r.up();
    let a = r.session("c0");
    // 超时：再等等，重新计时
    let id = r.assign(&a, json!({"reply_by_secs": 100}));
    let b = r.take("c1")["coord_env"]["token"].as_str().unwrap().to_string();
    let t = Instant::now() + Duration::from_secs(101);
    r.c.tick(t);
    r.c.tick(t);
    let l = r.list();
    assert_eq!((l.len(), &l[0]["anomaly"]), (1, &json!("timeout")));
    r.answer(&l[0], 0).unwrap();
    assert!(r.list().is_empty() && r.c.next_deadline().unwrap() > Instant::now() + Duration::from_secs(90));
    // 上报：进待处理，那件算失败，交办的一方收到原因
    r.tool(&b, "escalate", json!({"task_id": id, "reason": "没有权限\n细节"})).unwrap();
    let l = r.list();
    assert_eq!((l.len(), &l[0]["anomaly"], r.task(&id)), (1, &json!("escalated"), Failed));
    assert!(l[0]["title"].as_str().unwrap().contains("没有权限"));
    assert!(r.take("c0")["text"].as_str().unwrap().contains("没有权限"));
    r.answer(&l[0], 0).unwrap();
    assert!(r.list().is_empty() && r.got.is_empty());
    // 会话没了：令牌作废，那件算失败
    let id = r.assign(&a, json!({}));
    let b = r.take("c2")["coord_env"]["token"].as_str().unwrap().to_string();
    r.tool(&b, "ask", json!({"question": "q"})).unwrap();
    r.prov("session_end", json!({"conv": "c2"})).unwrap();
    assert_eq!(r.tool(&b, "ask", json!({"question": "q"})).unwrap_err().code, "denied");
    let l = r.list();
    assert_eq!(
        (l.len(), &l[0]["anomaly"], &l[0]["options"], r.task(&id)),
        (1, &json!("exited"), &json!(["知道了"]), Failed)
    );
    r.take("c0");
    r.answer(&l[0], 0).unwrap();
    // 提供方没了：做到一半的报 exited，只报一件；让它接着做，送进原来的会话
    let id = r.assign(&a, json!({}));
    r.take("c3");
    r.c.gen_end(PROVIDER.id, PROVIDER.generation);
    let l = r.list();
    assert_eq!((l.len(), &l[0]["anomaly"], &l[0]["task_id"]), (1, &json!("exited"), &json!(id)));
    r.answer(&l[0], 0).unwrap();
    assert!(r.got.is_empty(), "提供方还没上来");
    r.up_gen(&Caller { generation: 4, ..PROVIDER });
    assert_eq!(r.got.pop().unwrap()["conv"], "c3");
    r.done();
}

/// 一次性会话一轮完了就停进程：问了人、没交回的不算会话没了，答了还能叫醒它；交回了的才收掉，令牌作废。
#[test]
fn a_stopped_one_shot_keeps_its_business() {
    let mut r = Rig::new("oneshot");
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({}));
    let b = r.take("c1")["coord_env"]["token"].as_str().unwrap().to_string();
    let stopped = json!({"conv": "c1", "stopped": true});
    // 问了人就结束这一轮
    r.tool(&b, "ask", json!({"question": "用哪个库？", "options": ["甲", "乙"]})).unwrap();
    r.turn_end("c1", 1);
    r.prov("session_end", stopped.clone()).unwrap();
    let l = r.list();
    assert_eq!((l.len(), &l[0]["kind"], r.task(&id)), (1, &json!("question"), Working));
    r.answer(&l[0], 1).unwrap();
    let d = r.take("c1");
    assert!(d["what"] == "answer" && d["text"].as_str().unwrap().contains('乙'), "{d}");
    // 又没交回就结束了：报 unclosed_turn，提醒得到它
    r.turn_end("c1", 2);
    r.prov("session_end", stopped.clone()).unwrap();
    assert_eq!((r.anomalies(), r.task(&id)), (vec!["unclosed_turn".to_string()], Working));
    let l = r.list();
    r.answer(&l[0], 0).unwrap();
    assert_eq!(r.take("c1")["conv"], "c1");
    // 交回了：这回停了就是没了
    r.tool(&b, "report_result", json!({"task_id": id, "summary": "好了"})).unwrap();
    r.turn_end("c1", 3);
    r.prov("session_end", stopped).unwrap();
    assert_eq!(r.tool(&b, "ask", json!({"question": "q"})).unwrap_err().code, "denied", "令牌作废了");
    assert_eq!((r.task(&id), r.list().len()), (Returned, 0));
    // 交办出去、下文还没送到的一次性会话也留着
    r.take("c0");
    let id = r.assign(&a, json!({}));
    let b = r.take("c2")["coord_env"]["token"].as_str().unwrap().to_string();
    let sub = r.assign(&b, json!({}));
    let c = r.take("c3")["coord_env"]["token"].as_str().unwrap().to_string();
    r.turn_end("c2", 1);
    r.tool(&c, "report_result", json!({"task_id": sub, "summary": "分活好了"})).unwrap();
    r.prov("session_end", json!({"conv": "c2", "stopped": true})).unwrap();
    assert_eq!((r.take("c2")["what"].clone(), r.task(&id)), (json!("reply"), Working));
    r.done();
}

/// `to` 怎么认：会话号、代理名、提供方；几家都有的要写全；没有的当场说有哪些；不能交给自己。
#[test]
fn who_is_to() {
    let mut r = Rig::new("to");
    let a = {
        r.up();
        r.session("c0")
    };
    let other = Caller {
        id: "finyard.other",
        generation: 9,
        ..PROVIDER
    };
    now(r.c.coord_call(&other, 1, "watch", &json!({"backends": ["freehand"]}))).unwrap();
    let find = |r: &Rig, to: &str| r.c.find_party_for_test(to);
    assert_eq!(find(&r, "agy").unwrap(), ("finyard.acp".into(), None, Some("agy".into())));
    assert_eq!(find(&r, "c0").unwrap(), ("finyard.acp".into(), Some("c0".into()), Some("freehand".into())));
    assert_eq!(find(&r, "other").unwrap(), ("finyard.other".into(), None, None));
    assert_eq!(find(&r, "finyard.other/freehand").unwrap().0, "finyard.other");
    let e = find(&r, "freehand").unwrap_err();
    assert!(e.code == "ambiguous" && e.text.unwrap().contains("finyard.acp/freehand"));
    let e = r.tool(&a, "assign", json!({"to": "nobody", "title": "t", "body": "b"})).unwrap_err();
    assert!(e.code == "not_found" && e.text.unwrap().contains("agy"));
    assert_eq!(
        r.tool(&a, "assign", json!({"to": "c0", "title": "t", "body": "b"})).unwrap_err().code,
        "bad_args"
    );
    let bad = json!({"to": "agy", "title": "t", "body": "b", "worktree": "/some/path"});
    assert_eq!(r.tool(&a, "assign", bad).unwrap_err().code, "bad_args");
    // 只有一家在跑的，就是它
    r.c.gen_end(other.id, other.generation);
    assert_eq!(find(&r, "freehand").unwrap().0, "finyard.acp");
    // 新开的会话和交办的一方同一个目录
    r.assign(&a, json!({}));
    assert_eq!(r.got.pop().unwrap()["cwd"], "/work/repo");
    r.done();
}

/// 上限：太多没了结的回 `busy`；写不下的回 `too_large`，什么都没记；令牌不进事件流。
#[test]
fn bounds_and_no_secrets() {
    let mut r = Rig::new("bounds");
    r.up();
    let a = r.session("c0");
    for _ in 0..20 {
        r.assign(&a, json!({}));
        r.tool(&a, "ask", json!({"question": "q"})).unwrap();
    }
    let more = json!({"to": "agy", "title": "t", "body": "b"});
    assert_eq!(r.tool(&a, "assign", more).unwrap_err().code, "busy");
    assert_eq!(r.tool(&a, "ask", json!({"question": "q"})).unwrap_err().code, "busy");
    let b = r.session("c1");
    let seq = r.c.state.seq;
    // 16000 个会被转义成 6 个字节的字：参数合规，事件写不下
    let big = json!({"to": "agy", "title": "t", "body": "\u{1}".repeat(16_000)});
    assert_eq!(r.tool(&b, "assign", big).unwrap_err().code, "too_large");
    assert_eq!(r.c.state.seq, seq);
    let id = r.assign(&b, json!({"body": format!("我的令牌是 {b}，拿去用")}));
    let sent = r.got.pop().unwrap();
    assert!(sent["id"].as_str().unwrap().starts_with(&id) && sent["text"].as_str().unwrap().contains("<redacted>"));
    let dir = r.root.join(event::DIR);
    for f in std::fs::read_dir(dir).unwrap().flatten() {
        assert!(!std::fs::read_to_string(f.path()).unwrap().contains(token::PREFIX), "事件流里有令牌");
    }
    r.done();
}

/// 待处理堆得很多：一次回包装不下就先给来得早的，说清还有几件，不会整张都拿不到。
#[test]
fn a_flood_of_needs_still_lists() {
    let mut r = Rig::new("flood");
    r.up();
    for c in 0..3 {
        let t = r.session(&format!("c{c}"));
        for i in 0..20 {
            r.tool(&t, "request_approval", json!({"title": format!("第 {c}-{i} 件"), "detail": "字".repeat(2000)}))
                .unwrap();
        }
    }
    let l = now(r.c.needs_call(&UI, 1, "list", &json!({}))).unwrap();
    let n = l["list"].as_array().unwrap().len();
    assert!(n > 20 && l["more"] == 60 - n, "{n} {}", l["more"]);
    assert!(finyard_plugin::proto::json_len(&l) <= finyard_plugin::proto::p2p::CONTENT_BYTES);
    assert_eq!(
        (&l["list"][0]["title"], l["list"][0]["text"].as_str().unwrap().chars().count()),
        (&json!("第 0-0 件"), 2000)
    );
    r.done();
}

/// 事件流写不进去：回 `io`，状态、待处理都没变；目录打不开也不崩。
#[test]
fn unwritable_store_changes_nothing() {
    let mut r = Rig::new("io");
    r.up();
    let a = r.session("c0");
    let day = std::fs::read_dir(r.root.join(event::DIR)).unwrap().flatten().next().unwrap().path();
    std::fs::rename(&day, day.with_extension("away")).unwrap();
    std::fs::create_dir(&day).unwrap();
    assert_eq!(r.tool(&a, "ask", json!({"question": "q"})).unwrap_err().code, "io");
    assert!(r.list().is_empty());
    std::fs::remove_dir(&day).unwrap();
    std::fs::rename(day.with_extension("away"), &day).unwrap();
    r.tool(&a, "ask", json!({"question": "q"})).unwrap();
    assert_eq!(r.list().len(), 1);
    r.done();
    let mut c = Coord::new(Path::new("/nonexistent-finyard"), Arc::new(|_| {}));
    assert!(c.endpoint.is_none() && c.next_deadline().is_none());
    assert_eq!(now(c.needs_call(&UI, 1, "list", &json!({}))).unwrap(), json!({"list": []}));
    assert_eq!(code(c.coord_call(&PROVIDER, 1, "turn_end", &json!({"conv": "c1"}))), "io");
}

/// 翻记录：另开线程翻，经 `Inbound::Done` 回；条件写错当场回。
#[test]
fn records_and_tasks() {
    let mut r = Rig::new("records");
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({}));
    let l = now(r.c.coord_call(&UI, 1, "tasks", &json!({}))).unwrap();
    assert_eq!((&l["list"][0]["task_id"], &l["list"][0]["agent"]), (&json!(id), &json!("agy")));
    assert!(l["list"][0].get("body").is_none());
    assert_eq!(code(r.c.coord_call(&UI, 1, "records", &json!({"sql": "x"}))), "bad_args");
    let kinds = |l: Vec<Value>| l.iter().map(|e| e["kind"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(kinds(r.records(json!({"task_id": id}))), ["task_sent"]);
    // 按代理名筛：不光是交办那一条，它干的每一件都筛得到；别的代理的不混进来
    let d = r.take("c1");
    let b = d["coord_env"]["token"].as_str().unwrap().to_string();
    r.tool(&b, "report_progress", json!({"task_id": id, "text": "一半了"})).unwrap();
    r.tool(&b, "request_approval", json!({"title": "删旧表", "detail": "删了就没了", "task_id": id}))
        .unwrap();
    r.tool(&a, "ask", json!({"question": "q"})).unwrap();
    let n = r.list().into_iter().find(|n| n["title"] == "删旧表").unwrap();
    r.answer(&n, 1).unwrap();
    let l = r.records(json!({"agent": "agy"}));
    assert_eq!(
        (&l[0]["payload"]["title"], &l[0]["payload"]["option"]),
        (&json!("删旧表"), &json!("不批准")),
        "批的是哪件事也记着"
    );
    let l = kinds(l);
    for k in ["need_answered", "need_opened", "task_progress", "task_delivered", "task_sent"] {
        assert_eq!(l.iter().filter(|x| *x == k).count(), 1, "{k} {l:?}");
    }
    let l = kinds(r.records(json!({"agent": "freehand"})));
    assert_eq!(l, ["need_opened", "task_sent", "session_opened"], "它交办出去的也算它的");
    r.done();
}

/// 外部记忆（默认关着）：设了钩子，送交办之前问一份摘要，放进给代理看的话里；带证据交回的投一份草稿。
#[test]
fn memory_hook() {
    use std::os::unix::fs::PermissionsExt;
    let root = tmp("memory");
    let exe = root.join("hook.sh");
    let script =
        "#!/bin/sh\ncd \"$(dirname \"$0\")\"\ncase \"$1\" in\n summary) cat > asked.json; echo '先跑 stage.sh' ;;\n propose) cat >> inbox.jsonl ;;\nesac\n";
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut r = Rig::at(root.clone(), Some(Hook::at(exe).unwrap()));
    r.up();
    let a = r.session("c0");
    let id = r.assign(&a, json!({}));
    assert!(r.got.is_empty(), "摘要还没来，先不送");
    let end = Instant::now() + Duration::from_secs(8);
    while r.got.is_empty() {
        assert!(Instant::now() < end, "摘要没来");
        let m = r.posts.lock().unwrap().pop();
        if let Some(m) = m {
            r.c.inbound(m);
            r.pull();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let d = r.take("c1");
    assert!(d["text"].as_str().unwrap().contains("先跑 stage.sh"));
    let asked: Value = serde_json::from_slice(&std::fs::read(root.join("asked.json")).unwrap()).unwrap();
    assert_eq!((&asked["task_id"], &asked["repo"]), (&json!(id), &json!("/work/repo")));
    let b = d["coord_env"]["token"].as_str().unwrap().to_string();
    r.tool(&b, "report_result", json!({"task_id": id, "summary": "要先摆好再测", "evidence": ["提交 abc"]}))
        .unwrap();
    let inbox = root.join("inbox.jsonl");
    while !std::fs::read_to_string(&inbox).is_ok_and(|s| s.ends_with('\n')) {
        assert!(Instant::now() < end, "草稿没投");
        std::thread::sleep(Duration::from_millis(5));
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&inbox).unwrap()).unwrap();
    assert_eq!((&v["evidence"][0], &v["source"]), (&json!("提交 abc"), &json!("agent:agy")));
    assert_eq!(r.task(&id), Returned);
    // 正文、证据都很长，还全是要转义的、三个字节的字：截短了投进去，不是整份被拒
    r.take("c0");
    let id = r.assign(&a, json!({}));
    let end = Instant::now() + Duration::from_secs(8);
    while r.got.is_empty() {
        assert!(Instant::now() < end, "摘要没来");
        let m = r.posts.lock().unwrap().pop();
        if let Some(m) = m {
            r.c.inbound(m);
            r.pull();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let b = r.take("c2")["coord_env"]["token"].as_str().unwrap().to_string();
    let long = json!({"task_id": id, "summary": "长\n".repeat(5000), "evidence": vec!["证".repeat(500); 20]});
    r.tool(&b, "report_result", long).unwrap();
    let lines = || std::fs::read_to_string(&inbox).unwrap();
    while !(lines().lines().count() == 2 && lines().ends_with('\n')) {
        assert!(Instant::now() < end, "长的草稿没投");
        std::thread::sleep(Duration::from_millis(5));
    }
    let all = lines();
    let last = all.lines().last().unwrap();
    assert!(last.len() < crate::memory::DRAFT_MAX, "{}", last.len());
    let v: Value = serde_json::from_str(last).unwrap();
    assert_eq!(v["evidence"].as_array().unwrap().len(), 20);
    assert!(v["text"].as_str().unwrap().ends_with('…') && v["evidence"][19].as_str().unwrap().ends_with('…'));
    r.done();
}

// ───────────────────────────── 令牌下发

/// 事件流、代理通道都打不开的 `Coord`：认人、令牌照常，走到写盘的回 `io`。
fn coord() -> Coord {
    Coord::new(Path::new("/nonexistent-finyard"), Arc::new(|_| {}))
}

/// `agent` 契约里的全部方法和订阅。
fn agent_methods() -> impl Iterator<Item = &'static str> {
    use finyard_plugin::agent::{SUBS, V1_1_METHODS, V1_2_METHODS, V1_METHODS};
    [V1_METHODS, V1_1_METHODS, V1_2_METHODS, SUBS].into_iter().flatten().copied()
}

/// 使用方写的 `coord_env` 不管写在哪个方法、哪个订阅里都被拿掉；代理通道没在听、提供方没声明要的，都不下发。
#[test]
fn consumer_supplied_coord_env_is_stripped() {
    let mut c = coord();
    let forged = json!({"cwd": "/tmp", "text": "hi", "coord_env": {"token": "fyc1.forged.forged", "endpoint": "unix:/evil"}});
    for (wants, endpoint) in [(false, None), (true, None), (false, Some("unix:/core"))] {
        c.endpoint = endpoint.map(str::to_string);
        for m in agent_methods() {
            let mut a = forged.clone();
            c.agent_forward("finyard.acp", 3, wants, 1, m, &mut a);
            assert_eq!(a, json!({"cwd": "/tmp", "text": "hi"}), "{m} {wants} {endpoint:?}");
        }
    }
    // 该下发的时候也一样：`start`、`send` 以外的（含以后新加的方法）只拿掉，不下发
    c.endpoint = Some("unix:/core".into());
    for m in agent_methods().filter(|m| !matches!(*m, "start" | "send")).chain(["later_added"]) {
        let mut a = json!({"conv": "c1", "coord_env": 1});
        c.agent_forward("finyard.acp", 3, true, 1, m, &mut a);
        assert_eq!(a, json!({"conv": "c1"}), "{m}");
    }
    assert!(c.tokens.is_empty() && c.binding.is_empty());
}

/// `start`、`send` 新签的令牌都等提供方回了 `ok` 才算数；同一个会话给回同一个；一代结束全作废。
#[test]
fn issues_binds_and_revokes() {
    let mut c = coord();
    c.endpoint = Some("unix:/core".into());
    let mut a = json!({"cwd": "/tmp", "text": "hi", "coord_env": {"token": "forged", "endpoint": "unix:/evil"}});
    c.agent_forward("finyard.acp", 3, true, 41, "start", &mut a);
    let tok = a["coord_env"]["token"].as_str().unwrap().to_string();
    assert_eq!(a["coord_env"]["endpoint"], "unix:/core");
    let ask = json!({"question": "用哪个分支？"});
    assert_eq!(c.agent_call(&tok, "ask", &ask).unwrap_err().code, "denied", "还没绑会话");
    c.agent_served(41, &Outcome::Ok(json!({"conv": "c1", "qid": 1})));
    let (who, tool) = c.agent_auth(&tok, "ask", &ask).unwrap();
    assert_eq!(
        (who.provider.as_str(), who.generation, who.conv.as_str(), tool.name),
        ("finyard.acp", 3, "c1", "ask")
    );
    // 认人只看令牌：参数里自报是别人不收
    assert_eq!(c.agent_call(&tok, "ask", &json!({"question": "q", "conv": "c2"})).unwrap_err().code, "denied");
    assert_eq!(
        c.agent_call(&tok, "answer", &json!({"req_id": "n1", "choice": 0})).unwrap_err().code,
        "unknown_tool"
    );
    assert_eq!(c.agent_call("fyc1.0000000000000000.00", "ask", &ask).unwrap_err().code, "denied");
    assert_eq!(c.agent_call(&tok, "ask", &ask).unwrap_err().code, "io");
    // send：同一个会话给回同一个令牌。这一次没成，不影响已经认过的
    let mut s = json!({"conv": "c1", "text": "接着做"});
    c.agent_forward("finyard.acp", 3, true, 42, "send", &mut s);
    assert_eq!(s["coord_env"]["token"], tok.as_str());
    c.agent_served(42, &Outcome::Err(err("busy", "x")));
    assert_eq!(c.agent_call(&tok, "ask", &ask).unwrap_err().code, "io");
    // start 没成：令牌作废
    let mut b = json!({"cwd": "/tmp", "text": "hi"});
    c.agent_forward("finyard.acp", 3, true, 43, "start", &mut b);
    let dead = b["coord_env"]["token"].as_str().unwrap().to_string();
    c.agent_served(43, &Outcome::Err(err("bad_args", "x")));
    assert_eq!(c.agent_call(&dead, "ask", &ask).unwrap_err().code, "denied");
    // 转发没成：也作废
    let mut d = json!({"cwd": "/tmp", "text": "hi"});
    c.agent_forward("finyard.acp", 3, true, 44, "start", &mut d);
    c.agent_unsent(44);
    assert_eq!(c.tokens.len(), 1);
    // 经别的线程交进来的也走同一个入口
    let (tx, rx) = std::sync::mpsc::channel();
    c.inbound(Inbound::Agent {
        token: tok.clone(),
        tool: "report_progress".into(),
        args: json!({"task_id": "t1", "text": "一半了"}),
        reply: Box::new(move |r| tx.send(r).unwrap()),
    });
    assert_eq!(rx.recv().unwrap().unwrap_err().code, "no_task");
    // 提供方报会话没了：令牌当场作废
    let mut e = json!({"conv": "c2", "text": "hi"});
    c.agent_forward("finyard.acp", 3, true, 45, "send", &mut e);
    c.agent_served(45, &Outcome::Ok(json!({"queued": false, "qid": 1})));
    let ended = e["coord_env"]["token"].as_str().unwrap().to_string();
    assert_eq!(c.agent_call(&ended, "ask", &ask).unwrap_err().code, "io");
    assert_eq!(code(c.coord_call(&UI, 1, "session_end", &json!({"conv": "c2"}))), "denied");
    assert_eq!(c.agent_call(&ended, "ask", &ask).unwrap_err().code, "io", "不是提供方报的不算");
    now(c.coord_call(&PROVIDER, 1, "session_end", &json!({"conv": "c2"}))).unwrap();
    assert_eq!(c.agent_call(&ended, "ask", &ask).unwrap_err().code, "denied");
    // 提供方这一代结束
    c.gen_end("finyard.acp", 3);
    assert_eq!(c.agent_call(&tok, "ask", &ask).unwrap_err().code, "denied");
    assert!(c.tokens.is_empty());
}

/// 使用方拿编的会话号反复 `send`（提供方回错、没转出去、没等到回包），名额一个都占不住，之后正经的照样拿得到。
#[test]
fn made_up_convs_cannot_use_up_tokens() {
    let mut c = coord();
    c.endpoint = Some("unix:/core".into());
    let send = |c: &mut Coord, serve: u64, conv: &str| {
        let mut a = json!({"conv": conv, "text": "hi"});
        c.agent_forward("finyard.acp", 3, true, serve, "send", &mut a);
        a["coord_env"]["token"].as_str().map(str::to_string)
    };
    let no_conv = Outcome::Err(err("no_conv", "没有这个对话"));
    for i in 0..3 * token::LIVE_MAX as u64 {
        let t = send(&mut c, i, &format!("made-up-{i}")).expect("名额被占满了");
        assert_eq!(c.agent_call(&t, "ask", &json!({"question": "q"})).unwrap_err().code, "denied");
        if i % 2 == 0 {
            c.agent_served(i, &no_conv);
        } else {
            c.agent_unsent(i);
        }
        assert!(c.tokens.is_empty() && c.binding.is_empty(), "第 {i} 次没收回来");
    }
    // 同一个会话两个 `send` 同时在路上，拿的是同一个：一个没成、另一个成了，令牌留着；都没成才作废
    for (first_ok, second_ok, alive) in [(false, true, 1), (true, false, 1), (false, false, 0)] {
        let mut c = coord();
        c.endpoint = Some("unix:/core".into());
        let (a, b) = (send(&mut c, 1, "c1").unwrap(), send(&mut c, 2, "c1").unwrap());
        assert_eq!(a, b);
        for (serve, ok) in [(1, first_ok), (2, second_ok)] {
            c.agent_served(serve, if ok { &Outcome::Ok(Value::Null) } else { &no_conv });
        }
        assert_eq!((c.tokens.len(), c.binding.len()), (alive, 0), "{first_ok} {second_ok}");
    }
    // 提供方这一代在回包以前就没了：两边都不留
    send(&mut c, 9, "c1").unwrap();
    c.gen_end("finyard.acp", 3);
    assert!(c.tokens.is_empty() && c.binding.is_empty());
}

#[test]
fn watchers_get_events_until_their_gen_ends() {
    let mut c = coord();
    now(c.needs_call(&UI, 1, "watch", &json!({}))).unwrap();
    now(c.coord_call(&PROVIDER, 1, "watch", &json!({}))).unwrap();
    c.notify(CAP_NEEDS, "changed", &json!({"rev": 1}));
    assert_eq!(
        c.take_effects(),
        [Effect::Event {
            to: "finyard.needs".into(),
            generation: 5,
            cap: CAP_NEEDS,
            name: "changed".into(),
            data: json!({"rev": 1}),
        }]
    );
    c.gen_end("finyard.needs", 5);
    c.notify(CAP_NEEDS, "changed", &json!({"rev": 2}));
    assert!(c.take_effects().is_empty() && c.next_deadline().is_none());
}
