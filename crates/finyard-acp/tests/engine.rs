//! 引擎接 `fake-acp` 的离线检查：一轮对话、权限、打断、排队、代次、空闲回收、唤醒续接、协调通道、各种坏法。
//! 每一项结束时 `H` 都会停掉插件，并核对没留下代理进程和它们起的后台进程。
mod common;
use common::*;
use finyard_core::procinfo::nice;
use finyard_plugin::agent::{Capabilities, InfoExt, SummaryExt, wt_id_ok};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const SECRET: &str = "ske0.1562846093717825.MOUWTDTCJNLEOFLO";

fn coord() -> Value {
    json!({"token": SECRET, "endpoint": "unix:/tmp/x"})
}

// ───────────── 一轮对话

/// 起会话、流式出字、条目、摘要；`info` 按 v1.1 声明；同一个进程接着说第二轮。
#[test]
fn turn_streams_and_reports() {
    let h = H::new("turn", quick(), &[]);
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let c = h.start("fake:text 95");
    h.sub(2, "conv", json!({"conv": c, "since": 0})).unwrap();
    let items = h.wait_turns(&c, 1);
    let kinds: Vec<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["user", "text", "turn_end"]);
    assert_eq!(texts(&items), ["字".repeat(95)]);
    assert_eq!((&items[1]["open"], &items[2]["result"]), (&json!(false), &json!("ok")));
    for (i, it) in items.iter().enumerate() {
        assert_eq!(it["n"], i as u64 + 1);
        assert!(it["rev"].as_u64().unwrap() > 0 && it["at_ms"].as_u64().unwrap() > 0);
    }
    // 订阅里看到的字：条目第一次出现时的，加上之后的 delta，正好是全文
    let ev = h.events(2);
    let first = ev
        .iter()
        .filter(|e| e.0 == "items")
        .flat_map(|e| e.1["items"].as_array().unwrap().clone())
        .find(|i| i["n"] == 2)
        .unwrap();
    let mut said = first["text"].as_str().unwrap().to_string();
    let mut rev = first["rev"].as_u64().unwrap();
    for d in ev.iter().filter(|e| e.0 == "delta").map(|e| &e.1) {
        if d["rev"].as_u64().unwrap() > rev {
            rev = d["rev"].as_u64().unwrap();
            said.push_str(d["text"].as_str().unwrap());
        }
    }
    assert!("字".repeat(95).starts_with(&said) && !said.is_empty(), "{said}");
    let s = h.wait_state(&c, "idle");
    assert_eq!((&s["state"], &s["turns"], &s["title"]), (&json!("idle"), &json!(1), &json!("fake:text 95")));
    let x = SummaryExt::from_summary(&s);
    assert_eq!(
        (x.provider.as_deref(), x.backend.as_deref()),
        (Some("acp"), Some("fake-acp")),
        "显式设置的默认代理"
    );
    let info = h.events(1).into_iter().rfind(|e| e.0 == "info").unwrap().1;
    let x = InfoExt::from_info(&info);
    assert_eq!(
        (x.provider.as_deref(), x.backends, x.default_backend.as_deref()),
        (Some("acp"), vec!["fake-acp".into(), "freehand".into()], Some("fake-acp"))
    );
    let want = Capabilities {
        resume: true,
        set_model: true,
        budget_usd: false,
        choices: false,
        mcp_inject: true,
        idle_stop_cfg: true,
    };
    assert_eq!(x.capabilities, want);
    assert!(info["version"].as_str().unwrap().starts_with("fake-acp 0."), "{info}");
    h.send(&c, "第二句");
    let items = h.wait_turns(&c, 2);
    assert_eq!(texts(&items)[1], "echo: 第二句");
    assert_eq!(h.log_lines("启动 ").len(), 1, "还是同一个进程");
    assert_eq!(h.fact("turn_end").len(), 2);
    assert_eq!(h.fact("turn_end")[1], json!({"conv": c, "agent_gen": 1, "turn_seq": 2, "result": "ok"}));
}

/// 可选字段：选代理、工作区；参数不对的说得出是哪一项；没有的会话回 `no_conv`。思考不出条目。
#[test]
fn start_options_and_bad_args() {
    let dir = tmp("args");
    let args: Vec<String> = vec![
        "--fake-state".into(),
        dir.join("state").display().to_string(),
        "--fake-log".into(),
        dir.join("fake.log").display().to_string(),
    ];
    let backends = vec![
        fake_backend("fake-acp", fake(), args.clone()),
        fake_backend("worker", fake(), args),
        finyard_acp::backend::builtin_fallback(),
    ];
    let h = H::build(dir, quick(), backends, None);
    let c = h.start_with("fake:think", json!({"backend": "worker", "worktree": "wt-00112233aabbccdd"}));
    let items = h.wait_turns(&c, 1);
    assert_eq!(texts(&items), ["想好了"]);
    let s = h.summary(&c);
    assert_eq!((&s["backend"], &s["worktree"]), (&json!("worker"), &json!("wt-00112233aabbccdd")));
    assert!(wt_id_ok(s["worktree"].as_str().unwrap()));
    for bad in [
        json!({"text": "hi"}),
        json!({"cwd": h.cwd}),
        json!({"cwd": "relative", "text": "hi"}),
        json!({"cwd": "/nonexistent-finyard", "text": "hi"}),
        json!({"cwd": h.cwd, "text": "hi", "backend": "codex"}),
        json!({"cwd": h.cwd, "text": "hi", "worktree": "/some/path"}),
        json!({"cwd": h.cwd, "text": "hi", "idle_stop_secs": 0}),
    ] {
        assert_eq!(h.code("start", bad.clone()), "bad_args", "{bad}");
    }
    assert_eq!(h.ok("list", json!({}))["list"].as_array().unwrap().len(), 1, "没成的不留会话");
    for m in ["send", "interrupt", "answer", "history", "set_policy"] {
        assert_eq!(h.code(m, json!({"conv": "c-none", "text": "hi"})), "no_conv", "{m}");
    }
    assert_eq!(h.code("no_such", json!({})), "bad_args");
    assert_eq!(h.code("send", json!({"conv": c, "text": "长".repeat(50_000)})), "too_long");
    assert_eq!(h.code("set_model", json!({"conv": c, "model": "x"})), "unsupported", "fake-acp 不能换模型");
    h.ok("rename", json!({"conv": c, "title": "新名字"}));
    assert_eq!(h.summary(&c)["title"], "新名字");
}

/// 拒答、说到一半到上限：不能当做完了，说得出原因。不认识的请求回 -32601，这一轮照常完。
#[test]
fn stop_reasons_and_unknown_requests() {
    let h = H::new("reasons", quick(), &[]);
    let c = h.start("fake:refuse");
    let items = h.wait_turns(&c, 1);
    assert_eq!(last(&items, "turn_end")["result"], "error");
    assert_eq!(last(&items, "note")["text"], "代理拒绝了这个请求");
    h.send(&c, "fake:maxtokens");
    let items = h.wait_turns(&c, 2);
    assert_eq!((texts(&items)[0], &last(&items, "turn_end")["result"]), ("说到一半", &json!("error")));
    assert!(last(&items, "note")["text"].as_str().unwrap().contains("没说完"));
    h.send(&c, "fake:unknown");
    let items = h.wait_turns(&c, 3);
    assert_eq!(
        (*texts(&items).last().unwrap(), &last(&items, "turn_end")["result"]),
        ("unknown: -32601", &json!("ok"))
    );
}

// ───────────── 权限

/// 允许、拒绝、打断时撤掉。等人的时候是 `waiting_human`，不倒计时。
#[test]
fn permission_allow_deny_withdraw() {
    let h = H::new("permit", quick(), &[]);
    let c = h.start("fake:permit");
    let card = h.wait_card(&c);
    assert_eq!((&card["tool"], &card["summary"]), (&json!("Bash"), &json!("跑 echo hi")));
    assert_eq!((&card["agent_gen"], &card["turn_seq"]), (&json!(1), &json!(1)));
    let s = h.summary(&c);
    assert_eq!((&s["state"], &s["state_5"]), (&json!("waiting"), &json!("waiting_human")));
    assert!(s.get("idle_deadline_ms").is_none());
    let req = card["req"].as_str().unwrap();
    assert_eq!(h.code("answer", json!({"conv": c, "req": req})), "bad_args", "没给 allow，卡片留着");
    h.ok("answer", json!({"conv": c, "req": req, "allow": true, "agent_gen": 1, "turn_seq": 1}));
    let items = h.wait_turns(&c, 1);
    assert_eq!(
        (&last(&items, "permit")["state"], &last(&items, "tool")["state"]),
        (&json!("allowed"), &json!("done"))
    );
    assert_eq!((last(&items, "tool")["output"].as_str(), texts(&items)[0]), (Some("hi"), "allowed"));
    assert_eq!(h.code("answer", json!({"conv": c, "req": req, "allow": true})), "gone", "答过了");
    // v1 的使用方不带代次，照样能答
    h.send(&c, "fake:permit");
    let card = h.wait_card(&c);
    assert_eq!(card["turn_seq"], 2);
    h.ok("answer", json!({"conv": c, "req": card["req"], "allow": false}));
    let items = h.wait_turns(&c, 2);
    assert_eq!(
        (&last(&items, "permit")["state"], &last(&items, "tool")["state"]),
        (&json!("denied"), &json!("error"))
    );
    assert_eq!(*texts(&items).last().unwrap(), "rejected");
    h.send(&c, "fake:permit");
    h.wait_card(&c);
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 3);
    assert_eq!(
        (&last(&items, "permit")["state"], &last(&items, "turn_end")["result"]),
        (&json!("withdrawn"), &json!("interrupted"))
    );
    // 报给核心的：三张卡各开一次、撤一次，号对得上
    let (open, close) = (h.fact("need_open"), h.fact("need_close"));
    assert_eq!((open.len(), close.len()), (3, 3));
    for (o, k) in open.iter().zip(&close) {
        assert_eq!((&o["kind"], &o["agent_gen"], &o["req"]), (&json!("permit"), &json!(1), &k["req"]));
    }
}

/// 代理换过一个以后，拿旧卡来答：`stale`，新卡不受影响。轮次对不上也一样。
#[test]
fn old_card_is_stale_after_respawn() {
    let h = H::new("stale", quick(), &[]);
    let c = h.start("fake:permit");
    let old = h.wait_card(&c);
    let pid = h.agents()[0];
    // 代理被杀：卡片撤掉
    finyard_core::reap::sig(pid, libc::SIGKILL);
    let items = h.wait_turns(&c, 1);
    assert_eq!(
        (&last(&items, "permit")["state"], &last(&items, "turn_end")["result"]),
        (&json!("withdrawn"), &json!("error"))
    );
    assert!(last(&items, "note")["text"].as_str().unwrap().contains("自己退出了"));
    let ans = |req: &Value, no: u64, turn: u64| json!({"conv": c, "req": req, "allow": true, "agent_gen": no, "turn_seq": turn});
    h.wait_state(&c, "stopped");
    h.send(&c, "fake:permit");
    let new = h.wait_card(&c);
    assert_eq!((&new["agent_gen"], &new["turn_seq"]), (&json!(2), &json!(2)));
    assert_ne!(old["req"], new["req"]);
    assert_eq!(h.code("answer", ans(&old["req"], 1, 1)), "stale");
    assert_eq!(h.code("answer", json!({"conv": c, "req": old["req"], "allow": true})), "gone", "没带代次的旧卡");
    assert_eq!(h.code("answer", ans(&new["req"], 1, 2)), "stale");
    assert_eq!(h.code("answer", ans(&new["req"], 2, 1)), "stale");
    assert_eq!(
        h.code("answer", json!({"conv": c, "req": new["req"], "allow": true, "agent_gen": "2"})),
        "bad_args"
    );
    assert_eq!(h.wait_card(&c)["req"], new["req"], "错的回答都没碰这张卡");
    h.ok("answer", ans(&new["req"], 2, 2));
    assert_eq!(*texts(&h.wait_turns(&c, 2)).last().unwrap(), "allowed");
}

// ───────────── 打断、排队

/// 打断：跑着的工具断掉，这一轮算打断；同一个进程接着用。不理打断的：到点结束进程，再说话接上原来的会话。
#[test]
fn interrupt_soft_and_hard() {
    let mut t = quick();
    t.interrupt_wait = Duration::from_millis(400);
    let h = H::new("interrupt", t, &[]);
    let c = h.start("fake:hang");
    h.wait_item(&c, |i| i["kind"] == "tool");
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 1);
    assert_eq!(
        (&last(&items, "tool")["state"], &last(&items, "turn_end")["result"]),
        (&json!("interrupted"), &json!("interrupted"))
    );
    h.send(&c, "fake:deaf");
    h.wait_item(&c, |i| i["text"] == "聋了");
    assert_eq!(h.log_lines("启动 ").len(), 1);
    h.ok("interrupt", json!({"conv": c}));
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 2);
    assert!(last(&items, "note")["text"].as_str().unwrap().contains("打断没停下"));
    assert_eq!(last(&items, "turn_end")["result"], "interrupted");
    h.send(&c, "还在吗");
    let items = h.wait_turns(&c, 3);
    assert_eq!(*texts(&items).last().unwrap(), "echo: 还在吗");
    assert!(h.wait_note(&c, "woke").contains("接上了原来的会话"));
}

/// 忙的时候排队：最多 5 条，按先后发；没发的能撤，发了的撤不了。
#[test]
fn queue_order_and_unqueue() {
    let h = H::new("queue", quick(), &[]);
    let c = h.start("fake:hang");
    h.wait_item(&c, |i| i["kind"] == "tool");
    let q: Vec<Value> = (1..=5).map(|i| h.send(&c, &format!("第{i}句"))).collect();
    assert!(q.iter().all(|r| r["queued"] == true));
    assert_eq!(h.code("send", json!({"conv": c, "text": "多了"})), "too_many");
    h.ok("unqueue", json!({"conv": c, "qid": q[1]["qid"]}));
    assert_eq!(h.code("unqueue", json!({"conv": c, "qid": q[1]["qid"]})), "gone");
    assert_eq!(h.summary(&c)["queued"].as_array().unwrap().len(), 4);
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 5);
    assert_eq!(texts(&items), ["echo: 第1句", "echo: 第3句", "echo: 第4句", "echo: 第5句"]);
}

/// 真的代理进程、它 `setsid` 出去的后台命令，排 CPU 都让着起它们的这边（nice 值更大）；这边自己不变，日志里看得到。
#[test]
fn agent_yields_cpu() {
    let me = nice(0).unwrap();
    let h = H::new("nice", quick(), &[]);
    let c = h.start_with("fake:bgleak 300", json!({"idle_stop_secs": 3600}));
    h.wait_turns(&c, 1);
    let (agent, bg) = (h.agents(), h.bg_pids());
    assert_eq!((agent.len(), bg.len()), (1, 1));
    let got = [nice(agent[0]).unwrap(), nice(bg[0]).unwrap()];
    assert!(got[0] > me && got[1] == got[0], "这边 {me}，代理和它的后台命令 {got:?}");
    assert_eq!(nice(0), Some(me));
    let l = h.log_lines("起来了：进程号 ").remove(0);
    assert!(l.ends_with(&format!("进程号 {}，nice {}", agent[0], got[0])), "{l}");
}

// ───────────── 空闲回收

/// 一次性交办：一轮交回马上停，不等空闲时间，后台丢下的 `setsid` 进程一起收；底账还在，再说话能唤醒，完了又停。
#[test]
fn ephemeral_stops_right_after_the_turn() {
    let h = H::new("ephemeral", quick(), &[]);
    let c = h.start_with("fake:bgleak 300", json!({"ephemeral": true, "idle_stop_secs": 3600}));
    h.wait_turns(&c, 1);
    let t = Instant::now();
    let s = h.wait_state(&c, "stopped");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(s.get("idle_deadline_ms").is_none());
    assert_eq!(h.agents(), [0; 0]);
    let bg = h.bg_pids();
    assert_eq!(bg.len(), 1);
    wait_gone(&bg, 1000);
    assert_eq!(h.fact("session_end"), [json!({"conv": c, "stopped": true})]);
    assert_eq!(texts(&h.items(&c)).len(), 1, "底账还在");
    h.send(&c, "再来一句");
    let items = h.wait_turns(&c, 2);
    assert_eq!(*texts(&items).last().unwrap(), "echo: 再来一句");
    assert!(h.wait_note(&c, "woke").starts_with("交办做完时停过"));
    h.wait_state(&c, "stopped");
    assert_eq!(h.agents(), [0; 0]);
}

/// 一次性交办也不丢排着的话、不丢等人答的卡片。
#[test]
fn ephemeral_waits_for_cards_and_queue() {
    let h = H::new("ephemeral2", quick(), &[]);
    let c = h.start_with("fake:permit", json!({"ephemeral": true}));
    let card = h.wait_card(&c);
    h.send(&c, "排着的");
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(h.summary(&c)["state_5"], "waiting_human");
    h.ok("answer", json!({"conv": c, "req": card["req"], "allow": true}));
    let items = h.wait_turns(&c, 2);
    assert_eq!(texts(&items), ["allowed", "echo: 排着的"]);
    assert_eq!(h.log_lines("启动 ").len(), 1, "两轮中间没停过");
    h.wait_state(&c, "stopped");
}

/// 长期会话：闲够了才停，带倒计时；`setsid` 出去的后代一个不剩；再说话唤醒，接上原来的会话，说得清是唤醒的。
#[test]
fn idle_stop_reaps_everything_and_wakes() {
    let h = H::new("idle", quick(), &[]);
    let c = h.start_with("fake:bgleak 300", json!({"idle_stop_secs": 2}));
    h.wait_turns(&c, 1);
    let t = Instant::now();
    let s = h.wait_state(&c, "idle");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let left = s["idle_deadline_ms"].as_u64().unwrap() as i64 - now as i64;
    assert!((500..=2000).contains(&left), "还有 {left} ms");
    let (pids, bg) = (h.agents(), h.bg_pids());
    assert_eq!((pids.len(), bg.len()), (1, 1));
    assert!(alive(bg[0]));
    let s = h.wait_state(&c, "stopped");
    assert!(t.elapsed() >= Duration::from_millis(1500), "没闲够就停了：{:?}", t.elapsed());
    assert!(s.get("idle_deadline_ms").is_none());
    wait_gone(&[pids[0], bg[0]], 500);
    let n = h.items(&c).len();
    let r = h.send(&c, "醒醒");
    assert_eq!(r["queued"], false);
    let items = h.wait_turns(&c, 2);
    let new: Vec<&str> = items[n..].iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(new, ["note", "user", "text", "turn_end"], "先说唤醒了，重放的旧话不再记一遍");
    let woke = h.wait_note(&c, "woke");
    assert!(woke.starts_with("从空闲休眠唤醒：接上了原来的会话") && woke.contains("MCP"), "{woke}");
}

/// 忙着、等人答、有后台任务的都不停；闲着的那个照停。
#[test]
fn never_stops_a_session_in_use() {
    let h = H::new("inuse", quick(), &[]);
    let short = json!({"idle_stop_secs": 1});
    let busy = h.start_with("fake:sleep 3500", short.clone());
    let card = h.start_with("fake:permit", short.clone());
    let idle = h.start_with("你好", short);
    h.wait_card(&card);
    h.wait_state(&idle, "stopped");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(h.summary(&busy)["state_5"], "working");
    assert_eq!(h.summary(&card)["state_5"], "waiting_human");
    assert_eq!(h.agents().len(), 2);
    assert_eq!(texts(&h.wait_turns(&busy, 1)), ["slept"]);
    h.wait_state(&busy, "stopped");
}

/// `set_policy`：不带会话改默认，之后新起的才用，重启插件还在；带会话只改那一个，马上生效；只问不改；越界的不收。
#[test]
fn set_policy_hot() {
    let h = H::new("policy", quick(), &[]);
    let p = |i: u64, u: u64| json!({"idle_stop_secs": i, "unload_secs": u});
    assert_eq!(h.ok("set_policy", json!({})), p(900, 300), "默认 15 分钟、5 分钟");
    let a = h.start("你好");
    h.wait_turns(&a, 1);
    for secs in [300, 1800, 3600] {
        assert_eq!(h.ok("set_policy", json!({"idle_stop_secs": secs})), p(secs, 300));
    }
    let b = h.start("你好");
    assert_eq!(h.ok("set_policy", json!({"conv": a})), p(900, 300), "已有的会话不跟着默认变");
    assert_eq!(h.ok("set_policy", json!({"conv": b})), p(3600, 300));
    for bad in [
        json!({"idle_stop_secs": 0}),
        json!({"idle_stop_secs": 86_401}),
        json!({"conv": a, "unload_secs": 0}),
    ] {
        assert_eq!(h.code("set_policy", bad), "bad_args");
    }
    let before = h.wait_state(&a, "idle")["idle_deadline_ms"].as_u64().unwrap();
    assert_eq!(h.ok("set_policy", json!({"conv": a, "idle_stop_secs": 1, "unload_secs": 1})), p(1, 1));
    let s = h.summary(&a);
    if s["state_5"] == "idle" {
        assert_eq!(s["idle_deadline_ms"].as_u64().unwrap(), before - 899_000, "倒计时从闲下来那一刻重算");
    }
    h.wait_state(&a, "stopped");
    assert_eq!(h.summary(&b)["state_5"], "idle", "别的会话不动");
    // 过了卸载时间，条目从内存放掉了：再要还是全的
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(texts(&h.items(&a)), ["echo: 你好"]);
    let h = H::open(h.stop_keeping(), quick(), &[]);
    assert_eq!(h.ok("set_policy", json!({})), p(3600, 300));
    assert_eq!(h.ok("set_policy", json!({"conv": a})), p(1, 1));
}

// ───────────── 续接

/// 插件重启：会话、摘要都在，没跑完的那一轮收了尾；再说话接上原来的会话。索引没了从底账重建。
#[test]
fn survives_plugin_restart() {
    let h = H::new("restart", quick(), &[]);
    let c = h.start("第一句");
    h.wait_turns(&c, 1);
    h.send(&c, "fake:permit");
    h.wait_card(&c);
    let dir = h.stop_keeping();
    std::fs::remove_file(dir.join("data/convs.json")).unwrap();
    let h = H::open(dir, quick(), &[]);
    let s = h.summary(&c);
    assert_eq!(
        (&s["state_5"], &s["title"], &s["backend"]),
        (&json!("stopped"), &json!("第一句"), &json!("fake-acp"))
    );
    assert_eq!(last(&h.items(&c), "permit")["state"], "withdrawn");
    let n = h.items(&c).len();
    h.send(&c, "第二句");
    let items = h.wait_turns(&c, 3);
    assert!(texts(&items[n..]).contains(&"echo: 第二句"));
    assert!(h.wait_note(&c, "woke").contains("接上了原来的会话"));
}

/// 接不上原来的会话（代理不支持、说没有这个会话）：开新的，明说不记得前面的话，不悄悄丢。
#[test]
fn lost_context_is_said_out_loud() {
    let h = H::new("lost", quick(), &["--fake-load", "unsupported"]);
    let c = h.start_with("你好", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    h.wait_state(&c, "stopped");
    h.send(&c, "继续");
    h.wait_turns(&c, 2);
    let n = h.wait_note(&c, "context_lost");
    assert!(n.contains("不支持续接") && n.contains("不记得前面说过的话"), "{n}");
    // 会话在代理那边没了
    let h2 = H::new("lost2", quick(), &[]);
    let c = h2.start_with("你好", json!({"idle_stop_secs": 1}));
    h2.wait_turns(&c, 1);
    h2.wait_state(&c, "stopped");
    std::fs::remove_dir_all(h2.dir.join("state")).unwrap();
    h2.send(&c, "继续");
    assert_eq!(texts(&h2.wait_turns(&c, 2)).last(), Some(&"echo: 继续"));
    assert!(h2.wait_note(&c, "context_lost").contains("没有这个会话"));
}

// ───────────── 协调通道

/// `coord_env`：经 `mcpServers` 挂给代理；令牌不进日志、底账、索引、事件、报给核心的事实；断了会说，下一句话之前重新挂上。
#[test]
fn coord_env_is_mounted_and_never_leaks() {
    let h = H::new("coord", quick(), &[]);
    h.bridge();
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let c = h.start_with("fake:mcp", json!({"coord_env": coord()}));
    h.sub(2, "conv", json!({"conv": c, "since": 0})).unwrap();
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["mcp: finyard-coord"]);
    for (i, k) in ["FINYARD_COORD_TOKEN", "FINYARD_COORD_ENDPOINT"].iter().enumerate() {
        h.send(&c, &format!("fake:mcpenv {k}"));
        assert_eq!(texts(&h.wait_turns(&c, i + 2)).last(), Some(&"env: 有"), "{k}");
    }
    // 代理自己把令牌说出来，也抹掉
    h.send(&c, SECRET);
    let items = h.wait_turns(&c, 4);
    assert_eq!(texts(&items).last(), Some(&"echo: <redacted>"));
    h.send(&c, "fake:mcpdrop");
    let items = h.wait_turns(&c, 5);
    assert_eq!(last(&items, "tool")["state"], "error");
    let n = h.wait_note(&c, "mcp");
    assert!(n.starts_with("协调工具断开了") && n.contains("下一句话之前会重新挂上"), "{n}");
    h.send(&c, "fake:mcp");
    assert_eq!(texts(&h.wait_turns(&c, 6)).last(), Some(&"mcp: finyard-coord"));
    assert!(h.wait_note(&c, "woke").contains("协调工具重新挂上了"));
    assert_eq!(h.log_lines("启动 ").len(), 2);
    // 除了我们自己发的那句话（条目 user）和假代理的日志、会话记录，哪里都没有
    let user = |v: &Value| v["kind"] == "user" && v["text"] == SECRET;
    assert!(h.items(&c).iter().all(|i| user(i) || !i.to_string().contains(SECRET)));
    assert!(!h.logs.lock().unwrap().iter().any(|l| l.contains(SECRET)), "日志里有令牌");
    assert!(!h.facts.lock().unwrap().iter().any(|f| f.1.to_string().contains(SECRET)));
    for (_, d) in h.events(1).iter().chain(&h.events(2)) {
        let items = d["items"].as_array().cloned().unwrap_or_default();
        assert!(items.iter().any(user) || !d.to_string().contains(SECRET), "{d}");
    }
    let ledger = std::fs::read_to_string(h.dir.join(format!("data/convs/{c}.jsonl"))).unwrap();
    assert_eq!(ledger.lines().filter(|l| l.contains(SECRET)).count(), 1, "只有我们说的那一句");
    assert_eq!(dir_has(&h.dir.join("data"), SECRET).len(), 1);
}

/// 会话起来以后才拿到协调通道、通道换了：先重新挂上再说话。回了错的那一次给的不用。
/// 桥不在：说一声，别的照常。套在别处、大小写不一样的不认。
#[test]
fn coord_env_changes_and_missing_bridge() {
    let h = H::new("coord2", quick(), &[]);
    let c = h.start_with("fake:mcp", json!({"Coord_Env": coord(), "extra": {"coord_env": coord()}}));
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["mcp: "]);
    h.ok("send", json!({"conv": c, "text": "fake:mcp", "coord_env": coord()}));
    assert_eq!(texts(&h.wait_turns(&c, 2)).last(), Some(&"mcp: "));
    assert!(h.wait_note(&c, "mcp").contains("找不到协调工具桥"));
    h.send(&c, "你好");
    h.wait_turns(&c, 3);
    assert_eq!(h.log_lines("启动 ").len(), 2, "桥不在也只重起一次");
    h.bridge();
    let long = "长".repeat(50_000);
    let other = json!({"token": "fyc1.b.OTHER", "endpoint": "unix:/tmp/y"});
    assert_eq!(h.code("send", json!({"conv": c, "text": long, "coord_env": other})), "too_long");
    h.send(&c, "你好");
    h.wait_turns(&c, 4);
    assert_eq!(h.log_lines("启动 ").len(), 2, "没成的那一次给的不用");
    h.ok("send", json!({"conv": c, "text": "fake:mcp", "coord_env": other}));
    assert_eq!(texts(&h.wait_turns(&c, 5)).last(), Some(&"mcp: finyard-coord"));
    assert_eq!(h.code("send", json!({"conv": c, "text": "x", "coord_env": {"token": 1}})), "bad_args");
}

// ───────────── 坏掉的代理

/// 起不来的几种：找不到、握手就退、一直不回、回的不是 JSON。都说得出原因，那句话留着，再说一句会重试。
#[test]
fn broken_starts_keep_the_message() {
    let mut t = quick();
    t.init_wait = Duration::from_millis(700);
    let h = H::with(tmp("nobin"), t, "/nonexistent-finyard/agy".into(), vec![]);
    let c = h.start("你好");
    let s = h.summary(&c);
    assert_eq!(
        (&s["state"], &s["state_5"], &s["queued"][0]["preview"]),
        (&json!("broken"), &json!("stopped"), &json!("你好"))
    );
    // 前面有排着的：接着排，先试前面那句。没有排着的：回错，话还在调用方手里
    assert_eq!(h.send(&c, "再试")["queued"], true);
    let q = h.summary(&c)["queued"].as_array().unwrap().clone();
    assert_eq!(q.iter().map(|q| q["preview"].as_str().unwrap()).collect::<Vec<_>>(), ["你好", "再试"]);
    for q in &q {
        h.ok("unqueue", json!({"conv": c, "qid": q["qid"]}));
    }
    assert_eq!(h.code("send", json!({"conv": c, "text": "三试"})), "broken");
    assert_eq!(h.summary(&c)["queued"], json!([]));
    for (mode, state, says) in [("exit", "broken", "自己退出了"), ("none", "off", "没起来"), ("bad", "off", "没起来")] {
        let h = H::new(&format!("init-{mode}"), t, &["--fake-init", mode]);
        let c = h.start("你好");
        let n = h.wait_note(&c, "exited");
        assert!(n.contains(says), "{mode}：{n}");
        let s = h.wait(5000, "停下", || Some(h.summary(&c)).filter(|s| s["state"] == state));
        assert_eq!(s["queued"].as_array().unwrap().len(), 1, "{mode}");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.log_lines("启动 ").len(), 1, "{mode}：没人说话不自己重试");
    }
}

/// 跑到一半崩了：这一轮算出错，它起的东西也收掉；排着的话接着发，接上原来的会话。空闲时自己退出：说一声。
#[test]
fn crash_and_self_exit() {
    let h = H::new("crash", quick(), &[]);
    let c = h.start("fake:bgleak 300");
    h.wait_turns(&c, 1);
    std::thread::sleep(Duration::from_millis(500));
    h.send(&c, "fake:crash");
    h.send(&c, "接着说");
    let items = h.wait_turns(&c, 3);
    let results: Vec<&str> = items.iter().filter_map(|i| i["result"].as_str()).collect();
    assert_eq!(results, ["ok", "error", "ok"]);
    assert_eq!(last(&items, "tool")["state"], "interrupted");
    assert_eq!(*texts(&items).last().unwrap(), "echo: 接着说");
    wait_gone(&h.bg_pids(), 1000);
    h.send(&c, "fake:exit 0");
    h.wait_turns(&c, 4);
    h.wait_state(&c, "stopped");
    assert!(last(&h.items(&c), "note")["text"].as_str().unwrap().contains("exit status: 0"));
}

/// 不读输入：写给它的排满了，停掉它，别的会话照常。不理 `SIGTERM` 的：先冻后杀。
#[test]
fn deaf_and_stubborn_agents() {
    let mut t = quick();
    t.interrupt_wait = Duration::from_secs(60);
    let h = H::new("deaf", t, &[]);
    let a = h.start("fake:deaf");
    h.wait_item(&a, |i| i["text"] == "聋了");
    let pid = h.agents()[0];
    let b = h.start("fake:text 2000");
    // 每次打断写一行；管道（最多 64 KiB）加队列（64 条）很快排满
    for _ in 0..3000 {
        h.agent.call("interrupt", json!({"conv": a}), Box::new(|_| {}));
    }
    assert_eq!(h.wait_note(&a, "exited"), "代理不读输入，结束了");
    assert_eq!(last(&h.wait_turns(&a, 1), "turn_end")["result"], "error");
    wait_gone(&[pid], 1000);
    assert_eq!(texts(&h.wait_turns(&b, 1)).concat().chars().count(), 2000, "另一个会话的字都到了");
    let c = h.start_with("fake:termignore", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    h.send(&c, "fake:deaf");
    h.wait_item(&c, |i| i["text"] == "聋了");
    let pid = *h.agents().last().unwrap();
    // 收尾时停插件：它不理 SIGTERM，也要在两秒里收完
    let t = Instant::now();
    assert!(h.agent.shutdown(Duration::from_secs(5)));
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(!alive(pid));
}

/// 等登录 shell 的 `PATH`：先记着，问到了再起；宿主的环境变量不传给代理。
#[test]
fn waits_for_login_path_and_cleans_env() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("path");
    let write = |name: &str, body: &str| {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    // 登录 shell 给的 PATH 里才有 pi-acp；它把自己的环境记下来，再换成 fake-acp
    let shell = write(
        "shell",
        &format!("#!/bin/sh\n/bin/sleep 0.5\nPATH={}/bin:/usr/bin:/bin\neval \"$4\"\n", dir.display()),
    );
    let env = dir.join("env.txt");
    write("bin/pi-acp", &format!("#!/bin/sh\nenv > {}\nexec {} \"$@\"\n", env.display(), fake().display()));
    // SAFETY: 这一项里别的线程不读这两个变量。
    unsafe {
        std::env::set_var("ORCA_FYA_TEST", "1");
        std::env::set_var("CLAUDE_CODE_FYA_TEST", "1");
    }
    let mut b = fake_backend("pi-acp", std::path::PathBuf::new(), vec![]);
    b.bin = None;
    b.bins = vec!["pi-acp".into()];
    let h = H::build(dir, quick(), vec![b, finyard_acp::backend::builtin_fallback()], Some(shell));
    let c = h.start_with("你好", json!({"backend": "pi-acp"}));
    assert_eq!(h.summary(&c)["state_5"], "working", "在等 PATH");
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["echo: 你好"]);
    let got = std::fs::read_to_string(&env).unwrap();
    assert!(got.contains(&format!("PATH={}/bin:", h.dir.display())), "{got}");
    for k in ["ORCA_", "FINYARD_", "CLAUDECODE", "CLAUDE_CODE_"] {
        assert!(!got.lines().any(|l| l.starts_with(k)), "{k} 传给代理了");
    }
}
