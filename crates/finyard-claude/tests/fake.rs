//! 设计细节 S 节「」的检查（插件给插件的除外），全用假 claude。跑法
//!   nice -n 10 cargo test --offline -p finyard-claude --test fake
mod common;
use common::*;
use finyard_claude::items::SEG;
use finyard_core::procinfo::nice;
use serde_json::{Value, json};
use std::time::Duration;

fn texts(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "text")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

fn last_kind<'a>(items: &'a [Value], kind: &str) -> &'a Value {
    items.iter().rev().find(|i| i["kind"] == kind).unwrap_or_else(|| panic!("没有 {kind}"))
}

// ───────────── Q5 的表、一轮收尾

/// 启动、出字、一轮收尾、结账、摘要；启动那一行日志。
#[test]
fn basic_turn() {
    let h = H::new("basic", quick(), &[]);
    let c = h.start("你好 hello");
    h.check_spawn_line();
    let l = h.wait_log("启动 claude：", 100);
    assert!(l.contains("\"--session-id\""), "新对话用 --session-id：{l}");
    let items = h.wait_turns(&c, 1, 5000);
    let k: Vec<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(k, ["user", "text", "turn_end"]);
    assert_eq!(items[0]["text"], "你好 hello");
    assert_eq!(items[1]["text"], "echo: 你好 hello");
    assert_eq!(items[1]["open"], false);
    let te = &items[2];
    assert_eq!((te["result"].as_str(), te["local"].as_bool()), (Some("ok"), Some(false)));
    assert!((te["turn_usd"].as_f64().unwrap() - 0.001).abs() < 1e-9 && (te["total_usd"].as_f64().unwrap() - 0.001).abs() < 1e-9);
    let s = h.wait_state(&c, "idle", 2000);
    assert_eq!(
        (s["title"].as_str(), s["model"].as_str(), s["turns"].as_u64()),
        (Some("你好 hello"), Some("fake-default"), Some(1))
    );
    assert_eq!(s["last"], "echo: 你好 hello");
    assert_eq!(s["bars"].as_array().unwrap().len(), 20);
    // 每个条目都带 n、rev、kind、at_ms；n 从 1 连着
    for (i, it) in items.iter().enumerate() {
        assert_eq!(it["n"].as_u64(), Some(i as u64 + 1));
        assert!(it["rev"].as_u64().unwrap() >= 1 && it["at_ms"].as_u64().unwrap() > 0);
    }
    // 第二轮：同一个进程
    h.send(&c, "again");
    h.wait_turns(&c, 2, 5000);
    assert_eq!(h.log_lines("启动 claude：").len(), 1);
    let s = h.summary(&c);
    assert!((s["total_usd"].as_f64().unwrap() - 0.002).abs() < 1e-9);
}

/// 出字合并成 delta、修订号从小到大；订阅补的和接着来的拼起来就是全文。
#[test]
fn deltas_and_revs() {
    let h = H::new("deltas", quick(), &[]);
    let c = h.start("first");
    h.wait_turns(&c, 1, 5000);
    let r = h.ok("history", json!({"conv": c, "max": 200}));
    let rev0 = r["rev"].as_u64().unwrap();
    h.sub(7, "conv", json!({"conv": c, "since": rev0})).unwrap();
    h.send(&c, "fake:text 3000"); // 3000 个字，每 10 个一段增量：300 段
    h.wait_turns(&c, 2, 8000);
    std::thread::sleep(Duration::from_millis(100));
    let ev = h.events(7);
    let deltas = ev.iter().filter(|e| e.0 == "delta").count();
    assert!(deltas > 0 && deltas < 300, "增量合并了：{deltas} 条 delta");
    // rev 只往上走；使用方照 Q3 的规矩拼
    let mut last = rev0;
    let mut mine: std::collections::BTreeMap<u64, (u64, String)> = Default::default();
    for (name, d) in &ev {
        match name.as_str() {
            "items" => {
                for it in d["items"].as_array().unwrap() {
                    let rev = it["rev"].as_u64().unwrap();
                    assert!(rev > last, "rev 倒退了 {rev} <= {last}");
                    last = rev;
                    mine.insert(it["n"].as_u64().unwrap(), (rev, it["text"].as_str().unwrap_or("").to_string()));
                }
            }
            "delta" => {
                let rev = d["rev"].as_u64().unwrap();
                assert!(rev > last);
                last = rev;
                let e = mine.get_mut(&d["n"].as_u64().unwrap()).unwrap();
                assert!(rev > e.0);
                e.0 = rev;
                e.1.push_str(d["text"].as_str().unwrap());
            }
            _ => {}
        }
    }
    let got: String = mine.values().map(|v| v.1.clone()).collect();
    assert!(got.contains(&"字".repeat(3000)), "拼出来的不对，{} 字节", got.len());
    // history 给的 rev 和订阅收到的最大 rev 一样
    assert_eq!(h.ok("history", json!({"conv": c, "max": 1}))["rev"].as_u64(), Some(last));
}

/// 16 KiB 一段；全文校正；一条消息两个文字块。
#[test]
fn segments_and_full_text() {
    let h = H::new("segs", quick(), &[]);
    let c = h.start("fake:big 40000");
    let items = h.wait_turns(&c, 1, 8000);
    let t = texts(&items);
    assert_eq!(t.iter().map(|s| s.len()).collect::<Vec<_>>(), [SEG, SEG, 40000 - 2 * SEG]);
    assert!(items.iter().filter(|i| i["kind"] == "text").all(|i| i["open"] == false));
    h.send(&c, "fake:fix");
    let items = h.wait_turns(&c, 2, 5000);
    assert_eq!(texts(&items).last().unwrap(), "hello world", "全文校正");
    h.send(&c, "fake:twoblocks");
    let items = h.wait_turns(&c, 3, 5000);
    let t = texts(&items);
    assert_eq!(&t[t.len() - 2..], ["first", "second"]);
}

/// 工具开始、结束、图片、子 agent。
#[test]
fn tools_and_subagent() {
    let h = H::new("tools", quick(), &[]);
    let c = h.start("fake:image");
    let items = h.wait_turns(&c, 1, 5000);
    let t = last_kind(&items, "tool");
    assert_eq!((t["state"].as_str(), t["summary"].as_str()), (Some("done"), Some("读 a.png")));
    assert!(t["output"].as_str().unwrap().contains("[图片]"));
    h.send(&c, "fake:sub");
    let items = h.wait_turns(&c, 2, 5000);
    let tools: Vec<&Value> = items.iter().filter(|i| i["kind"] == "tool").collect();
    assert_eq!(tools.len(), 2, "子 agent 里的工具不单列");
    assert_eq!(tools[1]["summary"], "子 agent：看看代码（子 agent 用了 2 个工具）");
    assert_eq!(tools[1]["state"], "done");
    assert!(!texts(&items).iter().any(|t| t.contains("子 agent 的字")));
    h.send(&c, "fake:many 3");
    let items = h.wait_turns(&c, 3, 5000);
    let t = last_kind(&items, "tool");
    assert_eq!(t["output"].as_str().unwrap().len(), 2005);
}

/// 权限卡：允许回原样的 input，拒绝回「用户拒绝了」；摘要 waiting。
#[test]
fn permit_allow_deny() {
    let h = H::new("permit", quick(), &[]);
    let c = h.start("fake:permit");
    let p = h.wait_item(&c, 5000, |i| i["kind"] == "permit");
    assert_eq!(
        (p["state"].as_str(), p["tool"].as_str(), p["summary"].as_str()),
        (Some("waiting"), Some("Bash"), Some("跑 echo hi"))
    );
    h.wait_state(&c, "waiting", 2000);
    let req = p["req"].as_str().unwrap();
    h.ok("answer", json!({"conv": c, "req": req, "allow": true}));
    let items = h.wait_turns(&c, 1, 5000);
    assert_eq!(items.iter().find(|i| i["kind"] == "permit").unwrap()["state"], "allowed");
    assert!(
        texts(&items)
            .last()
            .unwrap()
            .contains(r#"permit:allow {"command":"echo hi","description":"say hi"}"#)
    );
    assert_eq!(h.call("answer", json!({"conv": c, "req": req, "allow": true})).unwrap_err().code, "gone");
    h.send(&c, "fake:permit");
    let p = h.wait_item(&c, 5000, |i| i["kind"] == "permit" && i["state"] == "waiting");
    h.ok("answer", json!({"conv": c, "req": p["req"], "allow": false}));
    let items = h.wait_turns(&c, 2, 5000);
    assert_eq!(last_kind(&items, "permit")["state"], "denied");
    assert_eq!(last_kind(&items, "tool")["state"], "error");
    assert!(h.fake_log().contains(r#""behavior":"deny","message":"用户拒绝了""#));
}

/// 选择题：几道题、按序号答、选项名很长且前 100 字一样也答得对、自己写、越界。
#[test]
fn choice_by_index() {
    let h = H::new("choice", quick(), &[]);
    let c = h.start("fake:ask 2 long");
    let ch = h.wait_item(&c, 5000, |i| i["kind"] == "choice");
    let qs = ch["questions"].as_array().unwrap();
    assert_eq!(qs.len(), 2);
    let l0 = qs[0]["options"][0]["label"].as_str().unwrap();
    let l1 = qs[0]["options"][1]["label"].as_str().unwrap();
    assert_eq!((l0.chars().count(), l0 == l1), (100, true), "给人看的截到 100 字，两个一样");
    assert_eq!(qs[1]["multi"], true);
    let req = ch["req"].as_str().unwrap();
    let bad = h.call("answer", json!({"conv": c, "req": req, "answers": [{"pick": [3]}]}));
    assert_eq!(bad.unwrap_err().code, "bad_args");
    h.ok("answer", json!({"conv": c, "req": req, "answers": [{"pick": [1]}, {"pick": [0, 2]}]}));
    let items = h.wait_turns(&c, 1, 5000);
    let ans = texts(&items).last().unwrap().clone();
    let long = "长".repeat(149);
    let want = json!({"第 0 题？": format!("{long}1"), "第 1 题？": format!("{long}0, {long}2")});
    assert_eq!(ans, format!("ANSWER={want}"));
    assert_eq!(last_kind(&items, "choice")["state"], "answered");
    // 自己写的
    h.send(&c, "fake:ask 1");
    let ch = h.wait_item(&c, 5000, |i| i["kind"] == "choice" && i["state"] == "waiting");
    h.ok("answer", json!({"conv": c, "req": ch["req"], "answers": [{"text": "成都，靠山"}]}));
    let items = h.wait_turns(&c, 2, 5000);
    assert_eq!(texts(&items).last().unwrap(), r#"ANSWER={"第 0 题？":"成都，靠山"}"#);
}

/// control_cancel_request：卡片撤掉。
#[test]
fn cancel_withdraws() {
    let h = H::new("cancel", quick(), &[]);
    let c = h.start("fake:cancel");
    let items = h.wait_turns(&c, 1, 5000);
    assert_eq!(last_kind(&items, "permit")["state"], "withdrawn");
}

/// 本地命令、/clear、/compact、被挡的、/model、/help（Q8）。
#[test]
fn slash_commands() {
    let h = H::new("slash", quick(), &[]);
    let c = h.start("hi");
    h.wait_turns(&c, 1, 5000);
    let s0 = h.ok("history", json!({"conv": c}))["items"].as_array().unwrap().len();
    h.send(&c, "/context");
    let items = h.wait_turns(&c, 2, 5000);
    let notes: Vec<&Value> = items[s0..].iter().filter(|i| i["kind"] == "note").collect();
    assert_eq!(notes.len(), 2, "25 KiB 的结果切成两条 note");
    assert!(notes.iter().all(|n| n["what"] == "command"));
    let te = last_kind(&items, "turn_end");
    assert_eq!((te["local"].as_bool(), te["turn_usd"].as_f64()), (Some(true), Some(0.0)));
    assert_eq!(h.summary(&c)["turns"], 1, "本地命令不算一轮");
    // /compact 花钱也照算
    h.send(&c, "/compact");
    let items = h.wait_turns(&c, 3, 5000);
    assert!(last_kind(&items, "note")["text"].as_str().unwrap().contains("29583 → 10104"));
    assert!((last_kind(&items, "turn_end")["turn_usd"].as_f64().unwrap() - 0.0005).abs() < 1e-9);
    // /clear：换会话号，花费基数从 0 起，一共花的不清零
    let total = h.summary(&c)["total_usd"].as_f64().unwrap();
    h.send(&c, "/clear");
    let items = h.wait_turns(&c, 4, 5000);
    assert!(items.iter().any(|i| i["kind"] == "note" && i["what"] == "cleared"));
    h.send(&c, "after clear");
    h.wait_turns(&c, 5, 5000);
    let s = h.summary(&c);
    assert!((s["total_usd"].as_f64().unwrap() - total - 0.001).abs() < 1e-9, "{s}");
    let led = std::fs::read_to_string(h.dir.join(format!("data/convs/{c}.jsonl"))).unwrap();
    assert!(led.contains("\"session\":\"cleared-"), "会话号换了");
    // 被挡的：/settings 是 /config 的别名
    let before = h.sent_texts().len();
    for t in ["/config", "/settings", "/checkup x", "/permissions"] {
        assert_eq!(h.send(&c, t)["queued"], false);
    }
    h.send(&c, "/help");
    h.send(&c, "/model");
    h.send(&c, "/model claude-haiku-test");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.sent_texts().len(), before, "一句都没发给 claude");
    let items = h.items(&c);
    let blocked = items.iter().filter(|i| i["what"] == "blocked").count();
    assert_eq!(blocked, 5, "4 条被挡 + /help");
    assert!(items.iter().any(|i| i["what"] == "blocked" && i["text"].as_str().unwrap().contains("/clear")));
    assert!(items.iter().any(|i| i["what"] == "model" && i["text"] == "点标题下的模型名换"));
    h.wait_item(&c, 3000, |i| i["what"] == "model" && i["text"] == "换成了 claude-haiku-test");
    assert!(h.fake_log().contains(r#""subtype":"set_model""#));
    h.send(&c, "m");
    h.wait_turns(&c, 6, 5000);
    assert_eq!(h.summary(&c)["model"], "claude-haiku-test");
}

/// result 的四种：error 带一条 note，budget，interrupted。
#[test]
fn result_kinds() {
    let h = H::new("results", quick(), &[]);
    let c = h.start("fake:error");
    let items = h.wait_turns(&c, 1, 5000);
    assert_eq!(last_kind(&items, "turn_end")["result"], "error");
    let n = last_kind(&items, "note");
    assert_eq!((n["what"].as_str(), n["text"].as_str()), (Some("error"), Some("boom")));
    h.send(&c, "fake:budget");
    let items = h.wait_turns(&c, 2, 5000);
    assert_eq!(last_kind(&items, "turn_end")["result"], "budget");
}

/// 会话名、bg、不认识的消息和 control_request。
#[test]
fn title_bg_unknown() {
    let h = H::new("misc", quick(), &[]);
    let c = h.start("fake:title 新名字");
    h.wait_turns(&c, 1, 5000);
    assert_eq!(h.summary(&c)["title"], "新名字");
    h.ok("rename", json!({"conv": c, "title": "我起的"}));
    h.send(&c, "fake:title 又一个");
    h.wait_turns(&c, 2, 5000);
    assert_eq!(h.summary(&c)["title"], "我起的", "手动改过名就不用 claude 的");
    h.send(&c, "fake:unknown");
    h.wait_turns(&c, 3, 5000);
    assert!(h.fake_log().contains(r#""request_id":"hook-1","subtype":"error""#) || h.fake_log().contains(r#""subtype":"error","request_id":"hook-1""#));
    assert_eq!(h.log_lines("不认识的 claude 消息").len(), 3, "{:?}", h.log_lines("不认识"));
    h.send(&c, "fake:bgdone 1");
    h.wait_turns(&c, 4, 5000);
    assert_eq!(h.summary(&c)["bg"], 1);
    let t = std::time::Instant::now();
    while h.summary(&c)["bg"] != 0 {
        assert!(t.elapsed() < Duration::from_secs(4), "后台命令跑完 bg 回到 0");
        std::thread::sleep(Duration::from_millis(50));
    }
    // 跑完后 claude 自己开一轮：插件占上「在忙」，这时发的话排队，等它那一轮的 result 再发
    h.wait_log("claude 自己开了一轮", 3000);
    assert_eq!(h.send(&c, "during auto")["queued"], true);
    let items = h.wait_turns(&c, 6, 5000);
    let t = texts(&items);
    assert_eq!(&t[t.len() - 2..], ["后台命令跑完了", "echo: during auto"]);
}

// ───────────── 排队和打断（Q7）

/// 在忙时排队、撤回、打断后排着的发出去。
#[test]
fn queue_unqueue_interrupt() {
    let h = H::new("queue", quick(), &[]);
    let c = h.start("fake:sleep 8000");
    h.wait_item(&c, 5000, |i| i["kind"] == "tool");
    h.wait_state(&c, "running", 2000);
    let a = h.send(&c, "second");
    let b = h.send(&c, "third");
    assert_eq!((a["queued"].as_bool(), b["queued"].as_bool()), (Some(true), Some(true)));
    let s = h.summary(&c);
    assert_eq!(s["queued"].as_array().unwrap().len(), 2);
    h.ok("unqueue", json!({"conv": c, "qid": b["qid"]}));
    assert_eq!(h.call("unqueue", json!({"conv": c, "qid": b["qid"]})).unwrap_err().code, "gone");
    for i in 0..4 {
        h.send(&c, &format!("q{i}"));
    }
    assert_eq!(h.call("send", json!({"conv": c, "text": "6th"})).unwrap_err().code, "too_many");
    for q in h.summary(&c)["queued"].as_array().unwrap().iter().skip(1) {
        h.ok("unqueue", json!({"conv": c, "qid": q["qid"]}));
    }
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 2, 5000);
    let ends: Vec<&Value> = items.iter().filter(|i| i["kind"] == "turn_end").collect();
    assert_eq!(ends[0]["result"], "interrupted");
    assert_eq!(texts(&items).last().unwrap(), "echo: second", "打断后排着的照样发");
    assert_eq!(h.sent_texts(), ["fake:sleep 8000", "second"]);
    // 不在忙时打断也回 {}
    assert_eq!(h.ok("interrupt", json!({"conv": c})), json!({}));
}

/// 启动中、写进管道还没回显时又发一句，都排队，不写给 claude。
#[test]
fn queue_while_starting_and_before_echo() {
    let h = H::new("qstart", quick(), &["--fake-init-delay-ms", "600", "--fake-replay-delay-ms", "600"]);
    let c = h.start("a");
    assert_eq!(h.send(&c, "b")["queued"], true, "启动中");
    h.wait_log("claude 起来了", 2000);
    // 等 a 写进管道（user 条目记下），回显还没来
    h.wait_item(&c, 3000, |i| i["kind"] == "user" && i["text"] == "a");
    assert_eq!(h.send(&c, "c")["queued"], true, "写进管道还没回显");
    let items = h.wait_turns(&c, 3, 10000);
    assert_eq!(texts(&items), ["echo: a", "echo: b", "echo: c"]);
    // 假 claude 收到 b 时，a 那一轮已经结束：一次只给一句
    let log = h.fake_log();
    let lines: Vec<&str> = log.lines().collect();
    let ib = lines.iter().position(|l| l.contains(r#""content":"b""#)).unwrap();
    let ia = lines.iter().position(|l| l.contains(r#""content":"a""#)).unwrap();
    assert!(ia < ib);
}

/// 还在启动、没写进管道时点打断：那一句记 user 再记 turn_end interrupted，不发给 claude。
#[test]
fn interrupt_while_starting() {
    let h = H::new("istart", quick(), &["--fake-init-delay-ms", "800"]);
    let c = h.start("never");
    h.wait_state(&c, "starting", 1000);
    h.ok("interrupt", json!({"conv": c}));
    let items = h.wait_turns(&c, 1, 2000);
    assert_eq!(h.kinds(&c), ["user", "turn_end"]);
    assert_eq!(items[1]["result"], "interrupted");
    h.wait_state(&c, "idle", 3000);
    assert!(h.sent_texts().is_empty());
    h.send(&c, "now");
    h.wait_turns(&c, 2, 5000);
    assert_eq!(h.sent_texts(), ["now"]);
}

// ───────────── 进程（Q6）

/// claude 的进程、它 `setsid` 出去的后台命令，排 CPU 都让着起它们的这边（nice 值更大）；这边自己不变，日志里看得到。
#[test]
fn claude_yields_cpu() {
    let me = nice(0).unwrap();
    let h = H::new("nice", quick(), &[]);
    let c = h.start("fake:bgleak 300");
    h.wait_turns(&c, 1, 5000);
    let (pid, bg) = (h.claude_pid(1), h.wait_bg(1, 2000)[0]);
    let got = [nice(pid).unwrap(), nice(bg).unwrap()];
    assert!(got[0] > me && got[1] == got[0], "这边 {me}，claude 和它的后台命令 {got:?}");
    assert_eq!(nice(0), Some(me));
    h.wait_log(&format!("进程号 {pid}，第 1 个，nice {}", got[0]), 1000);
}

/// 三种停法（空着停、bye、打断不停）都不留 claude 和后台命令；收不干净时补杀、收掉一棵树。
#[test]
fn stop_idle_no_leftovers() {
    let mut t = quick();
    t.idle_stop = Duration::from_millis(1500);
    let h = H::new("idle", t, &[]);
    // bgleak：claude 不记着它（tasks 是空的），空着停时插件按记下的后代补杀
    let c = h.start("fake:bgleak 300");
    h.wait_turns(&c, 1, 5000);
    let bg = h.wait_bg(1, 2000);
    let pid = h.claude_pid(1);
    assert!(alive(bg[0]) && alive(pid));
    h.wait_state(&c, "off", 6000);
    let ms = wait_gone(&[pid, bg[0]], 3000);
    eprintln!("空着停：摘要 off 后 {ms} ms 都没了");
    h.wait_log("补杀记下的后代 1 个", 1000);
    // 再发一句：续上
    h.send(&c, "back");
    h.wait_turns(&c, 2, 5000);
    let l = h.log_lines("启动 claude：");
    assert!(l[1].contains(&format!("\"--resume\",\"{}\"", led_session(&h, &c))), "{}", l[1]);
}

fn led_session(h: &H, c: &str) -> String {
    let led = std::fs::read_to_string(h.dir.join(format!("data/convs/{c}.jsonl"))).unwrap();
    led.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| v["meta"]["session"].as_str().map(str::to_string))
        .unwrap()
}

/// bye：A 在跑、A 后面排着一句、B 有后台命令。B 的排队不发，不起新的 claude，全都退了才返回。
#[test]
fn stop_bye_no_leftovers() {
    let mut h = H::new("bye", quick(), &[]);
    let b = h.start("fake:bg 300");
    h.wait_turns(&b, 1, 5000);
    let a = h.start("fake:sleep 20000");
    h.wait_item(&a, 5000, |i| i["kind"] == "tool");
    assert_eq!(h.send(&a, "queued-a")["queued"], true);
    let pids = [h.claude_pid(1), h.claude_pid(2), h.wait_bg(1, 1000)[0]];
    let t = std::time::Instant::now();
    assert!(h.shutdown(), "bye 等到了全部 claude 退出");
    let ms = t.elapsed().as_millis();
    wait_gone(&pids, 100);
    eprintln!("bye：{ms} ms 全退了");
    assert!(ms < 3000);
    assert_eq!(h.log_lines("启动 claude：").len(), 2, "没起新的");
    assert!(!h.sent_texts().contains(&"queued-a".to_string()));
    assert_eq!(h.call("send", json!({"conv": b, "text": "x"})).unwrap_err().code, "down");
}

/// 打断以后 5 秒（这里 0.5 秒）没 result：停进程，note，摘要 off；后台命令也没了。下一句续上。
#[test]
fn stop_interrupt_no_leftovers() {
    let mut t = quick();
    t.interrupt_wait = Duration::from_millis(500);
    let h = H::new("istop", t, &[]);
    let c = h.start("fake:bg 300");
    h.wait_turns(&c, 1, 5000);
    h.send(&c, "fake:hang");
    h.wait_item(&c, 5000, |i| i["kind"] == "tool" && i["state"] == "running" && i["summary"] == "跑 sleep ");
    let pids = [h.claude_pid(1), h.wait_bg(1, 1000)[0]];
    h.ok("interrupt", json!({"conv": c}));
    h.wait_state(&c, "off", 4000);
    wait_gone(&pids, 1000);
    let items = h.items(&c);
    assert!(items.iter().any(|i| i["what"] == "exited" && i["text"] == "打断没停下，结束了 Claude 进程"));
    assert_eq!(last_kind(&items, "turn_end")["result"], "interrupted");
    assert_eq!(last_kind(&items, "tool")["state"], "interrupted");
    h.send(&c, "again");
    h.wait_turns(&c, 3, 5000);
    assert!(h.log_lines("启动 claude：")[1].contains("--resume"));
}

/// SIGTERM 不理的 claude：3 秒（这里 1 秒）后收掉一棵树，后台命令一起没了。
#[test]
fn stop_tree_when_term_ignored() {
    let mut h = H::new("tree", quick(), &[]);
    let c = h.start("fake:termignore");
    h.wait_turns(&c, 1, 5000);
    h.send(&c, "fake:bgleak 300");
    h.wait_turns(&c, 2, 5000);
    let pids = [h.claude_pid(1), h.wait_bg(1, 1000)[0]];
    assert!(h.shutdown());
    wait_gone(&pids, 100);
    assert!(h.wait_log("收掉一棵树", 100).contains("杀掉 2"), "{:?}", h.log_lines("收掉"));
}

/// 崩了：note exited、这一轮收成 error、摘要 off；下一句用 --resume 续上。
#[test]
fn crash_then_resume() {
    let h = H::new("crash", quick(), &[]);
    let c = h.start("fake:crash");
    h.wait_state(&c, "off", 5000);
    let items = h.items(&c);
    let n = items.iter().find(|i| i["what"] == "exited").unwrap();
    assert!(n["text"].as_str().unwrap().contains("3"), "{n}");
    assert_eq!(last_kind(&items, "turn_end")["result"], "error");
    assert_eq!(last_kind(&items, "tool")["state"], "interrupted");
    assert!(items.iter().any(|i| i["what"] == "error" && i["text"] == "这一轮花了多少没拿到"));
    h.send(&c, "after");
    h.wait_turns(&c, 2, 5000);
    let l = h.log_lines("启动 claude：");
    assert!(l[1].contains("\"--resume\""), "{}", l[1]);
}

/// 关了标准输出但不退：插件等它真退了才改 off，这期间来的 send 排队，不起第二个；退完续上再发。
#[test]
fn eof_waits_for_exit() {
    let h = H::new("eof", quick(), &[]);
    let c = h.start("fake:closeout");
    h.wait_log("标准输出读到头", 3000);
    assert_eq!(h.send(&c, "later")["queued"], true);
    assert_eq!(h.log_lines("启动 claude：").len(), 1);
    let items = h.wait_turns(&c, 2, 5000);
    // 第一个 claude 退了（log 里有「退了」）以后才起第二个
    let logs = h.logs.lock().unwrap().clone();
    let exited = logs.iter().position(|l| l.contains("退了")).unwrap();
    let second = logs.iter().enumerate().filter(|(_, l)| l.starts_with("启动 claude：")).nth(1).unwrap().0;
    assert!(exited < second);
    assert!(items.iter().any(|i| i["what"] == "exited"));
    assert_eq!(texts(&items).last().unwrap(), "echo: later");
}

/// 新版本自检：过了记进 claude.json，下次不再查；不过：broken，改了插件才再试。
#[test]
fn selfcheck_pass() {
    let h = H::new("check-ok", quick(), &["--fake-version", "9.9.1"]);
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let cj: Value = serde_json::from_slice(&std::fs::read(h.dir.join("data/claude.json")).unwrap()).unwrap();
    assert!(cj["ok"].as_array().unwrap().contains(&json!("9.9.1")));
    assert_eq!(cj["models"][1]["value"], "claude-haiku-test");
    let n_int = h.fake_log().matches(r#""subtype":"interrupt""#).count();
    assert_eq!(n_int, 1, "自检发了一次 interrupt");
    let c2 = h.start("two");
    h.wait_turns(&c2, 1, 5000);
    assert_eq!(h.fake_log().matches(r#""subtype":"interrupt""#).count(), 1, "查过的版本不再查");
    // info 带版本和模型
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let ev = h.wait_events(1, 1);
    assert_eq!(ev[0].0, "info");
    assert_eq!(ev[0].1["version"], "9.9.1");
    assert_eq!(ev[0].1["models"][0], json!({"value": "default", "name": "Default", "description": "默认"}));
}

#[test]
fn selfcheck_fail() {
    for (name, extra) in [
        ("check-int", vec!["--fake-version", "9.9.2", "--fake-check", "fail"]),
        ("check-fields", vec!["--fake-version", "9.9.3", "--fake-init", "bad"]),
    ] {
        let h = H::new(name, quick(), &extra);
        let c = h.start("one");
        let s = h.wait_state(&c, "broken", 5000);
        assert!(s["reason"].as_str().unwrap().contains(&format!("claude 升级到 {} 后接不上", extra[1])), "{s}");
        h.wait_log("退了", 3000);
        let pid = h.claude_pid(1);
        wait_gone(&[pid], 1000);
        assert!(h.items(&c).iter().any(|i| i["what"] == "broken"));
        assert!(h.sent_texts().is_empty(), "没发你的话");
        assert_eq!(h.summary(&c)["queued"].as_array().unwrap().len(), 1, "这一句留着");
        // 再发：记着不过，不再自检（不发 interrupt），直接 broken
        let ints = h.fake_log().matches(r#""subtype":"interrupt""#).count();
        let _ = h.call("send", json!({"conv": c, "text": "two"}));
        h.wait_log("对话", 100);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(h.fake_log().matches(r#""subtype":"interrupt""#).count(), ints);
        assert_eq!(h.wait_state(&c, "broken", 5000)["state"], "broken");
    }
}

/// initialize 到点没回（这里 0.5 秒）：停掉，note exited，摘要 off（不是 broken），这一句留着；再发一句时先发它。
#[test]
fn init_timeout_off() {
    let mut t = quick();
    t.init_wait = Duration::from_millis(500);
    let h = H::new("init-none", t, &["--fake-init", "none"]);
    let c = h.start("one");
    h.wait_log("没回 initialize", 3000);
    let s = h.wait_state(&c, "off", 5000);
    assert_eq!(s["reason"], "");
    assert_eq!(s["queued"].as_array().unwrap().len(), 1, "这一句留着：{s}");
    wait_gone(&[h.claude_pid(1)], 2000);
    let n = h.items(&c).into_iter().find(|i| i["what"] == "exited").unwrap();
    assert_eq!(n["text"], "claude 0 秒没起来（机器很忙时会这样），再发一句会重试");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.log_lines("启动 claude：").len(), 1, "不自己重试");
    assert!(h.sent_texts().is_empty());
}

/// 找不到 claude：broken，reason 照 Q6。
#[test]
fn claude_not_found() {
    let h = H::new("nf", quick(), &[]);
    // 换成不存在的可执行文件
    drop(h);
    let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-nf2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let cfg = finyard_claude::Config {
        data_dir: dir.join("data"),
        claude_bin: None,
        extra_args: vec![],
        login_shell: None,
        timing: quick(),
        log: std::sync::Arc::new(|s: &str| eprintln!("[plugin] {s}")),
        trace: None,
        reap: None,
    };
    // PATH 里没有 claude：插件用自己的 PATH，测试进程的 PATH 里也许有真的 claude，所以这一项只查找不到时的样子
    if finyard_claude::proc::find_in_path("claude", &std::env::var("PATH").unwrap_or_default()).is_some() {
        eprintln!("PATH 里有 claude，跳过（不起真的）");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let a = finyard_claude::Agent::start(cfg, std::sync::Arc::new(|_, _, _| {})).unwrap();
    let r = a.call_wait("start", json!({"cwd": dir.join("work"), "text": "x"})).unwrap();
    let l = a.call_wait("list", json!({})).unwrap();
    assert_eq!(l["list"][0]["conv"], r["conv"]);
    assert!(l["list"][0]["reason"].as_str().unwrap().starts_with("找不到 claude"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────── 存储（Q1）

/// 插件崩了重起：全是 off、没收尾的都收了；底账留半行时接着追加不坏；索引没写也在列表里；今天的花费对得上。
#[test]
fn restart_after_crash() {
    let h = H::new("restart", quick(), &[]);
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    h.send(&c, "fake:permit");
    h.wait_item(&c, 5000, |i| i["kind"] == "permit");
    // 「崩了」：把这一刻的数据目录拷一份（这时摘要是 waiting，permit 在等，工具在跑）
    let snap = h.dir.with_extension("snap");
    let _ = std::fs::remove_dir_all(&snap);
    std::fs::create_dir_all(snap.join("work")).unwrap();
    std::fs::create_dir_all(snap.join("data/convs")).unwrap();
    let led = h.dir.join(format!("data/convs/{c}.jsonl"));
    std::fs::copy(&led, snap.join(format!("data/convs/{c}.jsonl"))).unwrap();
    // 另一个对话：start 回了成功、索引还没写就崩了（没有 convs.json）
    // 底账末尾留半行
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(snap.join(format!("data/convs/{c}.jsonl")))
        .unwrap();
    use std::io::Write;
    f.write_all(br#"{"item":{"n":99,"kind":"te"#).unwrap();
    drop(f);
    let work = h.cwd.clone();
    let cost = std::fs::read(work.join(".fake-cost.json")).unwrap();
    drop(h);
    // 对话记着的文件夹还要在；假 claude 的累计花费也留着（真 claude 续上后接着累计）
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join(".fake-cost.json"), cost).unwrap();
    let mut h2 = H::open(snap.clone(), quick(), &[]);
    h2.keep = true;
    let l = h2.ok("list", json!({}));
    assert_eq!(l["list"].as_array().unwrap().len(), 1);
    assert_eq!(l["list"][0]["state"], "off");
    let items = h2.items(&c);
    assert_eq!(last_kind(&items, "permit")["state"], "withdrawn");
    assert_eq!(last_kind(&items, "tool")["state"], "interrupted");
    let n = last_kind(&items, "note");
    assert_eq!(
        (n["what"].as_str(), n["text"].as_str()),
        (Some("resumed"), Some("上次 Claude Code 插件断了，这一轮没跑完。说『继续』能接着做"))
    );
    // 接着用：续上，追加不坏
    h2.send(&c, "go on");
    h2.wait_turns(&c, 2, 5000);
    assert!(h2.log_lines("启动 claude：")[0].contains("--resume"));
    let text = std::fs::read_to_string(snap.join(format!("data/convs/{c}.jsonl"))).unwrap();
    assert!(text.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()), "每一行都读得出");
    // 今天的花费：两轮 0.001
    h2.sub(3, "sessions", json!({"since": 0})).unwrap();
    let info = &h2.wait_events(3, 1)[0].1;
    assert!((info["today_usd"].as_f64().unwrap() - 0.002).abs() < 1e-9, "{info}");
    drop(h2);
    // 再起一次：索引在了（upto 对得上），用索引，不重建
    let h3 = H::open(snap.clone(), quick(), &[]);
    assert!(h3.wait_log("起来了", 1000).contains("1 个对话，重建了 0 个"));
    assert_eq!(h3.summary(&c)["turns"], 2);
    drop(h3);
    let _ = std::fs::remove_dir_all(&snap);
    let _ = std::fs::remove_dir_all(work.parent().unwrap());
}

/// history 按条数和字节截、往前翻页；订阅补太多回 too_far；list 按（updated_ms, conv）翻页。
#[test]
fn paging_and_too_far() {
    let h = H::new("paging", quick(), &[]);
    let c = h.start("fake:many 120");
    h.wait_turns(&c, 1, 10000);
    let r = h.ok("history", json!({"conv": c, "max": 200}));
    let page = r["items"].as_array().unwrap();
    let bytes: usize = page.iter().map(|i| serde_json::to_string(i).unwrap().len()).sum();
    assert!(page.len() < 122 && bytes <= 160 * 1024, "{} 个 {bytes} 字节", page.len());
    assert_eq!(r["more"], true);
    assert_eq!(h.items(&c).len(), 122, "user、120 个工具、turn_end");
    assert_eq!(h.sub(5, "conv", json!({"conv": c, "since": 0})).unwrap_err().code, "too_far");
    let rev = r["rev"].as_u64().unwrap();
    assert!(h.sub(5, "conv", json!({"conv": c, "since": rev - 3})).is_ok());
    // 补的是 rev 大于 since 的条目，每个只给最新的样子（一个条目改过几次只占最后那个 rev）
    let back = h.wait_events(5, 1)[0].1["items"].as_array().unwrap().clone();
    assert!(!back.is_empty() && back.len() <= 3 && back.iter().all(|i| i["rev"].as_u64().unwrap() > rev - 3));
    // 三个对话，一页一个往后翻
    let c2 = h.start("b");
    let c3 = h.start("c");
    h.wait_turns(&c2, 1, 5000);
    h.wait_turns(&c3, 1, 5000);
    let mut seen = vec![];
    let mut before = Value::Null;
    loop {
        let l = h.ok("list", json!({"max": 1, "before": before}));
        let s = &l["list"][0];
        seen.push(s["conv"].as_str().unwrap().to_string());
        if l["more"] != true {
            break;
        }
        before = json!([s["updated_ms"], s["conv"]]);
    }
    seen.sort();
    let mut want = vec![c, c2, c3];
    want.sort();
    assert_eq!(seen, want);
}

/// 参数不对、太长、不存在的对话。
#[test]
fn bad_args() {
    let h = H::new("args", quick(), &[]);
    assert_eq!(h.call("start", json!({"cwd": "/no/such/dir", "text": "x"})).unwrap_err().code, "bad_args");
    assert_eq!(h.call("send", json!({"conv": "nope", "text": "x"})).unwrap_err().code, "no_conv");
    let c = h.start("x");
    assert_eq!(h.call("send", json!({"conv": c, "text": "长".repeat(50_000)})).unwrap_err().code, "too_long");
    assert_eq!(h.call("frob", json!({})).unwrap_err().code, "bad_args");
    h.wait_turns(&c, 1, 5000);
}

/// 停着时换模型：记下，下次启动带 --model。
#[test]
fn set_model_when_stopped() {
    let mut t = quick();
    t.idle_stop = Duration::from_millis(500);
    let h = H::new("model", t, &[]);
    let c = h.start("x");
    h.wait_turns(&c, 1, 5000);
    h.wait_state(&c, "off", 5000);
    assert_eq!(
        h.ok("set_model", json!({"conv": c, "model": "claude-haiku-test"}))["model"],
        "claude-haiku-test"
    );
    h.send(&c, "y");
    h.wait_turns(&c, 2, 5000);
    assert!(h.log_lines("启动 claude：")[1].contains(r#""--model","claude-haiku-test""#));
    assert_eq!(h.summary(&c)["model"], "claude-haiku-test");
}

/// 问登录 shell 要 PATH（真的跑一次用户的 shell）。插件里最多等 5 秒（Q6）；这台机器负载高时用户的 shell 光起来就要 4 秒多，
/// 这里放宽到 15 秒只验做法对；到点拿不到的样子由 `login_path` 的超时分支管。
#[test]
fn login_shell_path() {
    let t = std::time::Instant::now();
    let p = finyard_claude::proc::login_path(Duration::from_secs(15));
    eprintln!("登录 shell 的 PATH（{} ms）：{p:?}", t.elapsed().as_millis());
    assert!(p.is_some_and(|p| p.contains("/usr/bin")));
    // 到点：返回 None，不卡住
    let t = std::time::Instant::now();
    assert!(finyard_claude::proc::login_path(Duration::from_millis(1)).is_none());
    assert!(t.elapsed() < Duration::from_secs(2));
}

// ───────────── Q6 新加的两条：写给 claude 不卡线程、读一行有上限

/// 一个假 claude 停住不读输入：写给它的排满（64 条），插件照停法停掉它，note「claude 不读输入，结束了」；
/// 同时另一个对话照常出字、按时收尾。
#[test]
fn deaf_claude_stopped_other_streams() {
    let mut t = quick();
    // 打断不停的那一条（5 秒）别先到
    t.interrupt_wait = Duration::from_secs(60);
    let h = H::new("deaf", t, &[]);
    let a = h.start("fake:deaf");
    h.wait_item(&a, 5000, |i| i["kind"] == "text" && i["text"] == "deaf");
    let pa = h.claude_pid(1);
    let b = h.start("fake:tick 60 33");
    h.wait_log("claude 起来了", 3000);
    // 每次打断写一条 control_request；管道（最多 64 KiB）加队列（64 条）很快排满
    let t0 = std::time::Instant::now();
    for _ in 0..5000 {
        h.agent.call("interrupt", json!({"conv": a}), Box::new(|_| {}));
    }
    let l = h.wait_log("它不读输入，停掉它", 5000);
    eprintln!("{} ms：{l}", t0.elapsed().as_millis());
    let items = h.wait_turns(&b, 1, 6000);
    let took = t0.elapsed();
    assert!(texts(&items).concat().matches('@').count() == 60, "另一个对话的字都到了");
    assert!(took < Duration::from_secs(5), "另一个对话照常：60 段 33 毫秒，{took:?} 收尾");
    let ms = wait_gone(&[pa], 5000);
    let ia = h.wait_turns(&a, 1, 3000);
    assert!(ia.iter().any(|i| i["kind"] == "note" && i["text"] == "claude 不读输入，结束了"), "{ia:?}");
    assert_eq!(last_kind(&ia, "turn_end")["result"], "error");
    eprintln!("另一个对话 {took:?} 收尾；停住的 claude 在开始停之后 {ms} ms 内没了");
}

/// 一行 40 MiB：读到换行为止丢掉、记日志，插件不崩；那个工具这一轮收尾时是 interrupted，后面的字照常收到。
#[test]
fn huge_line_dropped() {
    let h = H::new("huge", quick(), &[]);
    let c = h.start("fake:huge 40");
    let items = h.wait_turns(&c, 1, 30_000);
    let l = h.wait_log("超过 32 MiB，丢掉", 1000);
    assert_eq!(last_kind(&items, "tool")["state"], "interrupted");
    assert_eq!(texts(&items).last().unwrap(), "after huge");
    // 插件还在：再说一句照常
    h.send(&c, "again");
    h.wait_turns(&c, 2, 5000);
    eprintln!("{l}");
}
