//! 协调通道（`link`）接真的引擎和 `fake-acp`，核心由这里扮：先后、去重、过期的权限卡、没有的会话、一时没准备好。
//! 接真的核心走一遍的在 `finyard-workspaces/tests/coord.rs`。
mod common;
use common::*;
use finyard_plugin::Error;
use finyard_plugin::proto::CallError;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 扮核心：记下每次调用，照剧本回错，别的都回好。
#[derive(Clone, Default)]
struct Core {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// 还没用掉的错：（方法，错误码），一次用一个
    errs: Arc<Mutex<Vec<(String, String)>>>,
    /// 锁着时 `delivered` 不回
    gate: Arc<Mutex<()>>,
}

impl Core {
    fn open(&self, name: &str) -> H {
        let me = self.clone();
        let h = H::linked(name, Arc::new(move |cap, method, args, _| me.call(cap, method, args)));
        h.link.as_ref().unwrap().up(vec!["fake-acp".into(), "freehand".into()]);
        h
    }

    fn call(&self, cap: &str, method: &str, args: Value) -> Result<Value, Error> {
        let n = {
            let mut c = self.calls.lock().unwrap();
            c.push((method.into(), args.clone()));
            c.len()
        };
        if method == "delivered" {
            drop(self.gate.lock().unwrap());
        }
        let mut errs = self.errs.lock().unwrap();
        if let Some(i) = errs.iter().position(|e| e.0 == method) {
            let code = errs.remove(i).1;
            return Err(Error::Remote(CallError { code, text: None }));
        }
        Ok(match (cap, method) {
            ("host.worktree", "list") => json!({"list": [{"wt_id": "wt-00112233aabbccdd", "path": args["repo_root"]}]}),
            (_, "need_open") => json!({ "req_id": format!("n{n}") }),
            _ => json!({}),
        })
    }

    fn fail(&self, method: &str, codes: &[&str]) {
        self.errs.lock().unwrap().extend(codes.iter().map(|c| (method.to_string(), c.to_string())));
    }

    fn got(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|c| c.0 == method).map(|c| c.1.clone()).collect()
    }

    /// 方法的先后。
    fn order(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|c| c.0.clone()).collect()
    }

    /// 等到第 `n` 次这样调。
    fn wait(&self, h: &H, method: &str, n: usize) -> Value {
        h.wait(8000, &format!("第 {n} 次 {method}"), || self.got(method).get(n - 1).cloned())
    }
}

fn deliver(h: &H, d: Value) {
    h.link.as_ref().unwrap().deliver(d);
}

fn task(h: &H, id: &str, text: &str) -> Value {
    json!({"id": id, "what": "task", "task_id": "t1", "conv": null, "backend": "fake-acp", "cwd": h.cwd, "ephemeral": true, "text": text,
        "coord_env": {"token": "fyc1.aa.bb", "endpoint": "unix:/tmp/x"}})
}

/// 一时没准备好的隔一会儿再报，直到报成；说「不给」的才从此不报，也只停那一种。
#[test]
fn not_ready_is_not_forever() {
    let core = Core::default();
    core.fail("watch", &["not_ready", "io"]);
    core.fail("turn_end", &["not_ready"]);
    let h = core.open("link-ready");
    core.wait(&h, "watch", 3);
    let c = h.start("一");
    h.wait_turns(&c, 1);
    let first = core.wait(&h, "turn_end", 2);
    assert_eq!(first["turn_seq"], 1, "同一轮的再报一次");
    core.fail("turn_end", &["denied"]);
    h.send(&c, "二");
    h.wait_turns(&c, 2);
    assert_eq!(core.wait(&h, "turn_end", 3)["turn_seq"], 2);
    h.send(&c, "三");
    h.wait_turns(&c, 3);
    h.send(&c, "fake:permit");
    core.wait(&h, "need_open", 1);
    assert_eq!(core.got("turn_end").len(), 3, "说了不给的不再报");
    assert_eq!(core.got("watch").len(), 3, "接上以后不再问");
}

/// 交办新开一个会话：先报 `delivered` 再说给代理（令牌从那时起才算数）；同一份再来只再确认一次，不再做一遍。
#[test]
fn a_task_is_confirmed_before_it_is_said_and_done_once() {
    let core = Core::default();
    let h = core.open("link-task");
    let shut = core.gate.lock().unwrap();
    deliver(&h, task(&h, "t1:task", "【交办 t1】干活\nfake:sleep 200"));
    let d = core.wait(&h, "delivered", 1);
    let c = d["conv"].as_str().unwrap().to_string();
    assert_eq!(d, json!({"id": "t1:task", "conv": c, "queued": false, "turn_seq": 1}));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        (h.items(&c).len(), h.log_lines("启动 ").len()),
        (0, 0),
        "核心没记下之前，代理没起、什么都没看到"
    );
    let s = h.summary(&c);
    assert_eq!((&s["backend"], s["queued"].as_array().unwrap().len()), (&json!("fake-acp"), 1));
    drop(shut);
    h.wait_turns(&c, 1);
    assert_eq!(core.wait(&h, "session_end", 1), json!({"conv": c, "stopped": true}), "一次性的，交回就停");
    let order: Vec<String> = core.order().into_iter().filter(|m| m != "watch").collect();
    assert_eq!(order, ["delivered", "turn_end", "session_end"]);
    // 核心没收到确认，换了一代再交一次
    deliver(&h, task(&h, "t1:task", "【交办 t1】干活"));
    assert_eq!(core.wait(&h, "delivered", 2), d);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(h.ok("list", json!({}))["list"].as_array().unwrap().len(), 1);
    assert_eq!(h.items(&c).iter().filter(|i| i["kind"] == "user").count(), 1);
}

/// 核心说这件不做了（`gone`）：代理一个字都没看到，对话里写明。只说了工作区的，问 `host.worktree` 找目录。
#[test]
fn a_dead_task_is_not_started_and_worktrees_are_looked_up() {
    let core = Core::default();
    core.fail("delivered", &["gone"]);
    let h = core.open("link-gone");
    deliver(&h, task(&h, "t1:task", "干活"));
    let c = core.wait(&h, "delivered", 1)["conv"].as_str().unwrap().to_string();
    assert!(h.wait_note(&c, "error").contains("没做"));
    std::thread::sleep(Duration::from_millis(200));
    assert!(h.log_lines("启动 ").is_empty());
    assert_eq!(h.summary(&c)["queued"], json!([]));
    let mut d = task(&h, "t2:task", "在别处干活");
    (d["cwd"], d["worktree"], d["from_cwd"]) = (Value::Null, "wt-00112233aabbccdd".into(), json!(h.cwd));
    deliver(&h, d.clone());
    let c = core.wait(&h, "delivered", 2)["conv"].as_str().unwrap().to_string();
    assert_eq!(h.summary(&c)["cwd"], json!(h.cwd));
    assert_eq!(h.summary(&c)["worktree"], "wt-00112233aabbccdd");
    h.wait_turns(&c, 1);
    (d["id"], d["worktree"]) = ("t3:task".into(), "wt-ffffffffffffffff".into());
    deliver(&h, d);
    let u = core.wait(&h, "undelivered", 1);
    assert_eq!((&u["id"], &u["code"]), (&json!("t3:task"), &json!("no_cwd")));
}

/// 没有的会话回 `no_conv`，绝不确认；不认识的种类说得清。会话在忙：排队，轮到了报 `working`，人撤不掉它。
#[test]
fn unknown_conv_and_busy_conv() {
    let core = Core::default();
    let h = core.open("link-queue");
    deliver(&h, json!({"id": "t1:reply", "what": "reply", "conv": "c-none", "text": "下文"}));
    assert_eq!(core.wait(&h, "undelivered", 1)["code"], "no_conv");
    deliver(&h, json!({"id": "x:y", "what": "shutdown", "conv": "c-none"}));
    assert_eq!(core.wait(&h, "undelivered", 2)["code"], "unsupported");
    assert!(core.got("delivered").is_empty());
    let c = h.start("fake:sleep 600");
    h.wait_item(&c, |i| i["kind"] == "tool");
    deliver(&h, json!({"id": "t9:task", "what": "task", "task_id": "t9", "conv": c, "text": "排着的交办"}));
    assert_eq!(
        core.wait(&h, "delivered", 1),
        json!({"id": "t9:task", "conv": c, "queued": true, "turn_seq": null})
    );
    let qid = h.summary(&c)["queued"][0]["qid"].clone();
    assert_eq!(h.code("unqueue", json!({"conv": c, "qid": qid})), "unsupported");
    h.send(&c, "人说的");
    assert_eq!(core.wait(&h, "working", 1), json!({"id": "t9:task", "turn_seq": 2}));
    let items = h.wait_turns(&c, 3);
    assert_eq!(texts(&items), ["slept", "echo: 排着的交办", "echo: 人说的"], "先来的先说");
}

/// 权限卡：代理给 5 个选项，报上去收成 3 个；选「以后都允许」用头一个那种；代次不对回 `stale`，不碰卡片；
/// 从待处理答掉的不再报撤卡；撤掉以后再答的不确认。
#[test]
fn permits_are_narrowed_and_bound() {
    let core = Core::default();
    let h = core.open("link-permit");
    let c = h.start("fake:permitmany");
    let o = core.wait(&h, "need_open", 1);
    assert_eq!(o["options"], json!(["允许", "以后都允许", "拒绝"]));
    assert!(o.get("req").is_none(), "引擎编的号不报上去：{o}");
    assert_eq!((&o["agent_gen"], &o["turn_seq"], &o["conv"]), (&json!(1), &json!(1), &json!(c)));
    assert!(o["text"].as_str().unwrap().contains("echo 开头的命令以后都允许"), "说清以后都允许什么：{o}");
    let calls = core.order();
    let req = format!("n{}", calls.iter().position(|m| m == "need_open").unwrap() + 1);
    let ans = |id: &str, choice: u64, no: u64, turn: u64| json!({"id": id, "what": "permit", "conv": c, "req_id": req, "choice": choice, "agent_gen": no, "turn_seq": turn});
    deliver(&h, ans("a:answer", 0, 2, 1));
    assert_eq!(core.wait(&h, "undelivered", 1)["code"], "stale");
    deliver(&h, ans("b:answer", 0, 1, 7));
    assert_eq!(core.wait(&h, "undelivered", 2)["code"], "stale");
    deliver(&h, ans("c:answer", 3, 1, 1));
    assert_eq!(core.wait(&h, "undelivered", 3)["code"], "bad_args");
    assert_eq!(h.wait_card(&c)["state"], "waiting", "错的都没碰它");
    let mut d = ans("d:answer", 1, 1, 1);
    d["note"] = "只在这个目录".into();
    deliver(&h, d.clone());
    assert_eq!(core.wait(&h, "delivered", 1), json!({"id": "d:answer", "conv": c}));
    let items = h.wait_turns(&c, 2);
    assert_eq!(texts(&items)[0], "picked: cmd");
    assert!(texts(&items)[1].contains("另外说：只在这个目录"), "{:?}", texts(&items));
    // 同一份再来：只再确认，不答第二遍
    deliver(&h, d);
    core.wait(&h, "delivered", 2);
    assert_eq!((core.got("undelivered").len(), core.got("need_close").len()), (3, 0));
    h.send(&c, "fake:permit");
    core.wait(&h, "need_open", 2);
    h.ok("interrupt", json!({"conv": c}));
    let k = core.wait(&h, "need_close", 1);
    assert_eq!(
        (k["req_id"].as_str().unwrap().starts_with('n'), k["reason"].as_str()),
        (true, Some("打断了这一轮"))
    );
    let (id, turn) = (k["req_id"].clone(), 3);
    deliver(
        &h,
        json!({"id": "e:answer", "what": "permit", "conv": c, "req_id": id, "choice": 0, "agent_gen": 1, "turn_seq": turn}),
    );
    assert_eq!(core.wait(&h, "undelivered", 4)["code"], "gone");
}

/// 做着交办的代理自己崩了、起不来：先报 `exited`，再报这一轮结束。没在做交办的不报。
#[test]
fn a_crash_on_a_task_is_reported() {
    let core = Core::default();
    let h = core.open("link-crash");
    let c = h.start("fake:crash");
    h.wait_turns(&c, 1);
    core.wait(&h, "turn_end", 1);
    assert!(core.got("need_open").is_empty());
    deliver(&h, task(&h, "t1:task", "fake:crash"));
    let o = core.wait(&h, "need_open", 1);
    assert_eq!((&o["kind"], &o["anomaly"]), (&json!("anomaly"), &json!("exited")));
    assert_eq!(core.wait(&h, "turn_end", 2)["result"], "error");
    let order = core.order();
    let at = |m: &str| order.iter().rposition(|x| x == m).unwrap();
    assert!(at("delivered") < at("need_open") && at("need_open") < at("turn_end"), "{order:?}");
    // 代理退了以后，请主程序再收一遍后代：两个代理各一次，编号都记下了
    assert_eq!(h.reaped.lock().unwrap().len(), 2);
}
