//! 对话插件的进程级检查（第 2 步工序 6 修改 C）：起真的 `finyard-chat`，测试自己当主程序和 Claude Code 插件，
//! 一条一条按协议回，能把回包的先后、迟到、断订阅摆成想要的样子。不开窗口、不起 claude。
//! 每项有总时限；插件是这一项自己起的子进程，结束时关它的标准输入，等它退出，2 秒不退按进程号杀掉。
mod common;
use finyard_plugin::serde_json::{self, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_finyard-chat");
const PEER: &str = "finyard.claude";

/// 一个视图上插件发来的属性、列表（照主程序的做法拼起来）。
#[derive(Default, Debug)]
struct ViewState {
    props: BTreeMap<String, Value>,
}

struct Plug {
    child: Child,
    w: Option<ChildStdin>,
    rx: Receiver<Value>,
    /// 收到的全部消息（按先后）
    log: Vec<Value>,
    /// 还没被 `take_*` 拿走的调用、订阅申请
    calls: Vec<Value>,
    views: BTreeMap<u64, ViewState>,
    pings: u64,
    /// 照主程序核对（C4：改完以后整张不超过 2000 行）拒掉的、要降级画的
    rejected: Vec<String>,
}

impl Plug {
    fn start() -> Plug {
        let mut child = Command::new(BIN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("起 finyard-chat");
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines() {
                let Ok(l) = l else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&l)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let w = child.stdin.take();
        let mut p = Plug {
            child,
            w,
            rx,
            log: vec![],
            calls: vec![],
            views: BTreeMap::new(),
            pings: 0,
            rejected: vec![],
        };
        p.send(json!({"t":"hello","protocol":1,"host":"test","plugin_id":"finyard.chat","limits":{},"theme":{}}));
        p.wait("握手", 5000, |m| m["t"] == "hello");
        p
    }

    fn send(&mut self, v: Value) {
        let mut l = serde_json::to_string(&v).unwrap();
        l.push('\n');
        self.w.as_mut().unwrap().write_all(l.as_bytes()).unwrap();
    }

    fn take(&mut self, m: Value) {
        match m["t"].as_str().unwrap_or("") {
            "ui" | "list" => {
                let v = self.views.entry(m["view"].as_u64().unwrap()).or_default();
                self.rejected.extend(common::apply(&mut v.props, &m));
            }
            "call" | "sub" => self.calls.push(m.clone()),
            _ => {}
        }
        self.log.push(m);
    }

    /// 收消息，直到 `f` 说找到了；返回找到的那条。到点就失败。
    fn wait(&mut self, what: &str, ms: u64, mut f: impl FnMut(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            match self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(m) => {
                    let hit = f(&m);
                    self.take(m.clone());
                    if hit {
                        return m;
                    }
                }
                Err(RecvTimeoutError::Timeout) => panic!("{ms} 毫秒内没等到：{what}"),
                Err(RecvTimeoutError::Disconnected) => panic!("插件退出了，没等到：{what}"),
            }
        }
    }

    /// 收消息，直到 `f` 看拼起来的样子说行了。到点就失败（机器忙时插件慢，不用固定的等）。
    fn until(&mut self, what: &str, ms: u64, mut f: impl FnMut(&Plug) -> bool) {
        let end = Instant::now() + Duration::from_millis(ms);
        while !f(self) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{ms} 毫秒内没等到：{what}");
            if let Ok(m) = self.rx.recv_timeout(left.min(Duration::from_millis(50))) {
                self.take(m);
            }
        }
    }

    /// 先等插件把之前发给它的都处理完（发一个 `ping`，它按顺序处理，回了 `pong` 前面的就都处理过了），再收一会儿。
    fn drain(&mut self, ms: u64) {
        self.pings += 1;
        let n = self.pings;
        self.send(json!({"t":"ping","n":n}));
        self.wait("pong", 30_000, |m| m["t"] == "pong" && m["n"] == n);
        let end = Instant::now() + Duration::from_millis(ms);
        while let Ok(m) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            self.take(m);
        }
    }

    /// 等插件发出一个调用（或订阅申请）`method`，拿走它。
    fn call(&mut self, method: &str, ms: u64) -> Value {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(i) = self.calls.iter().position(|c| c["method"] == method) {
                return self.calls.remove(i);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!("{ms} 毫秒内插件没调 {method}；排着的：{:?}", self.calls);
            }
            if let Ok(m) = self.rx.recv_timeout(left) {
                self.take(m);
            }
        }
    }

    /// 这段时间里插件没调 `method`。
    fn no_call(&mut self, method: &str, ms: u64) {
        self.drain(ms);
        assert!(!self.calls.iter().any(|c| c["method"] == method), "插件不该调 {method}：{:?}", self.calls);
    }

    fn ok(&mut self, call: &Value, v: Value) {
        self.send(json!({"t":"reply","id":call["id"],"ok":v}));
    }

    fn err(&mut self, call: &Value, code: &str) {
        self.send(json!({"t":"reply","id":call["id"],"err":{"code":code}}));
    }

    fn peer(&mut self, state: &str) {
        self.send(json!({"t":"peer","id":PEER,"name":"Claude Code","caps":["agent"],"state":state}));
    }

    fn open(&mut self, view: u64) {
        self.send(json!({"t":"view_open","view":view,"w":400,"h":600}));
        self.wait("view_ready", 3000, |m| m["t"] == "view_ready" && m["view"] == view);
    }

    fn cb(&mut self, view: u64, name: &str, args: Value) {
        self.send(json!({"t":"cb","view":view,"name":name,"args":args}));
    }

    fn event(&mut self, sub: u64, name: &str, data: Value) {
        self.send(json!({"t":"event","sub":sub,"name":name,"data":data}));
    }

    fn unsub(&mut self, sub: u64, reason: &str) {
        self.send(json!({"t":"unsub","sub":sub,"reason":reason}));
    }

    fn prop(&self, view: u64, name: &str) -> Value {
        self.views.get(&view).and_then(|v| v.props.get(name)).cloned().unwrap_or(Value::Null)
    }

    /// 插件发出的 `unsub` 的号。
    fn unsubs(&self) -> Vec<u64> {
        self.log.iter().filter(|m| m["t"] == "unsub").filter_map(|m| m["sub"].as_u64()).collect()
    }

    fn notes(&self) -> Vec<String> {
        self.log
            .iter()
            .filter(|m| m["t"] == "notify")
            .map(|m| m["text"].as_str().unwrap_or("").to_string())
            .collect()
    }

    /// 起来、Claude 插件 up、开视图 1，回掉会话列表的第一页和订阅（空的）。返回会话列表订阅的号。
    fn up_with_list(sums: Vec<Value>) -> (Plug, u64) {
        let mut p = Plug::start();
        p.peer("up");
        p.open(1);
        let l = p.call("list", 3000);
        p.ok(&l, json!({"list": sums, "rev": 1, "more": false}));
        let s = p.call("sessions", 3000);
        p.ok(&s, json!(null));
        (p, s["id"].as_u64().unwrap())
    }
}

impl Drop for Plug {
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

fn sum(conv: &str, updated: u64, rev: u64) -> Value {
    json!({"conv": conv, "title": format!("对话 {conv}"), "cwd": "/tmp", "state": "idle", "updated_ms": updated,
        "rev": rev, "bars": [0,1,2,3,0,1,2,3,0,1,2,3,0,1,2,3,0,1,2,3], "queued": [], "turns": 1, "total_usd": 0.0, "bg": 0})
}

fn item(n: u64, kind: &str, text: &str, rev: u64) -> Value {
    json!({"n": n, "rev": rev, "kind": kind, "at_ms": 1, "text": text})
}

/// 条目 `lo..=hi`：你的话、回答、一轮完了轮着来。
fn items(lo: u64, hi: u64) -> Vec<Value> {
    (lo..=hi)
        .map(|n| match n % 3 {
            1 => item(n, "user", &format!("问 {n}"), n),
            2 => item(n, "text", &format!("答 {n}"), n),
            _ => json!({"n": n, "rev": n, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.0, "ms": 1}),
        })
        .collect()
}

/// 对话的行里的条目号（不算还没成为条目的）。
fn line_ns(p: &Plug, view: u64) -> Vec<i64> {
    p.prop(view, "lines")
        .as_array()
        .map(|a| a.iter().filter_map(|l| l["n"].as_i64()).filter(|n| *n > 0).collect())
        .unwrap_or_default()
}

/// 主程序数行数的办法（嵌套的数组也算，`proto::rows`）。
fn rows(v: &Value) -> u64 {
    finyard_plugin::proto::rows(v)
}

/// 会话列表里点开一个对话，回 `history`（`items`、`more`），回订阅。返回订阅的调用。
fn open_conv(p: &mut Plug, view: u64, conv: &str, its: Vec<Value>, rev: u64, more: bool) -> Value {
    p.cb(view, "open", json!([conv]));
    let h = p.call("history", 3000);
    assert_eq!(h["args"]["conv"], conv);
    p.ok(&h, json!({"items": its, "rev": rev, "more": more}));
    let s = p.call("conv", 3000);
    p.ok(&s, json!(null));
    p.drain(100);
    s
}

// ---------------- p4 第 1 条：嵌套的数组也算行数 ----------------

/// 1000 个会话，每个带 20 格的动静条：一棵树放不下（最多 500 个节点）。插件发出去的树不许超，会话列表不许超过 800 KiB；
/// 往下滚能看到后面的，一个都不漏，每一屏从头看起、开头是刚看过的；点「回到最近的」回到第一个。
#[test]
fn sessions_fit_row_limit() {
    let sums: Vec<Value> = (0..1000).map(|i| sum(&format!("c{i:03}"), 2000 - i, i + 1)).collect();
    let (mut p, _) = Plug::up_with_list(sums);
    p.drain(200);
    let check = |p: &Plug| {
        let s = p.prop(1, "sessions");
        let r = common::nodes::count(&p.prop(1, "ui"));
        let b = serde_json::to_string(&s).unwrap().len();
        assert!(r <= common::nodes::MAX_NODES, "一棵树 {r} 个节点，放不下");
        assert!(p.rejected.is_empty(), "{:?}", p.rejected);
        assert!(b <= 800 * 1024, "会话列表 {b} 字节");
        s
    };
    let s = check(&p);
    assert_eq!(s[1]["conv"], "c000", "第一个不是最近的：{}", s[1]);
    assert_eq!(p.prop(1, "more"), json!(true), "装不下的没标「更多」");
    // 往下滚到底：后面的放进来
    let convs = |s: &Value| -> Vec<String> {
        let all = s.as_array().unwrap().iter().filter(|r| r["group"] == false);
        all.map(|r| r["conv"].as_str().unwrap().to_string()).collect()
    };
    let mut seen: BTreeSet<String> = convs(&s).into_iter().collect();
    let mut last = s;
    for _ in 0..10 {
        let list = |p: &Plug| p.prop(1, "ui")["children"].as_array().unwrap().iter().find(|n| n["type"] == "list").unwrap()["seq"].clone();
        let seq = list(&p);
        p.cb(1, "load-more", json!([]));
        p.drain(100);
        let s = check(&p);
        assert_ne!(list(&p), seq, "换了一屏没从头看起");
        assert!(convs(&last).contains(&convs(&s)[0]), "换了一屏，开头不是刚看过的");
        seen.extend(convs(&s));
        last = s;
        if seen.contains("c999") {
            break;
        }
    }
    assert_eq!(seen.len(), 1000, "往下滚到不了最后一个会话，或者漏了");
    assert_eq!(p.prop(1, "more"), json!(false));
    assert_eq!(p.prop(1, "sess-top"), json!(true), "前面丢掉了，没给「回到最近的」");
    p.cb(1, "to-top", json!([]));
    p.drain(100);
    let s = check(&p);
    assert_eq!(s[1]["conv"], "c000");
    assert_eq!(p.prop(1, "sess-top"), json!(false));
}

/// 1100 个回答，每个一块：外层不到 1500 行，按主程序的数法超过 2000 行。插件发的不许超过。
#[test]
fn conv_lines_fit_row_limit() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let its: Vec<Value> = (1..=1100).map(|n| item(n, "text", &format!("答 {n}"), n)).collect();
    // 一页给不了 1100 个（Q2 最多 200 个），这里是测试自己当提供方，故意一次给全
    open_conv(&mut p, 1, "a", its, 1100, false);
    p.until("对话的行", 20_000, |p| line_ns(p, 1).last() == Some(&1100));
    let l = p.prop(1, "lines");
    let n = l.as_array().unwrap().len();
    assert!(n > 0);
    assert!(rows(&l) <= 2000, "对话 {n} 行，按嵌套算 {} 行，超过 2000", rows(&l));
    assert_eq!(line_ns(&p, 1).last(), Some(&1100), "跟着最新时最后一条不在");
    assert_eq!(p.prop(1, "older"), json!(true));
}

// ---------------- p4 第 2 条：退出再开同一个对话，旧回调不许留订阅 ----------------

#[test]
fn reopen_drops_stale_callbacks() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    // 打开 A，history 不回就回到列表（A 被放掉），再打开 A
    p.cb(1, "open", json!(["a"]));
    let h1 = p.call("history", 3000);
    p.cb(1, "back", json!([]));
    p.cb(1, "open", json!(["a"]));
    let h2 = p.call("history", 3000);
    // 旧的先回：不许拿它去订
    p.ok(&h1, json!({"items": items(1, 3), "rev": 3, "more": false}));
    p.ok(&h2, json!({"items": items(1, 3), "rev": 3, "more": false}));
    let s = p.call("conv", 3000);
    p.ok(&s, json!(null));
    p.no_call("conv", 300);
    // 再来一次：订阅的回包迟到（第一次的订阅还没回就回到列表、再打开）
    p.cb(1, "back", json!([]));
    p.drain(100);
    assert!(p.unsubs().contains(&s["id"].as_u64().unwrap()), "放掉 A 时没撤订阅");
    p.cb(1, "open", json!(["a"]));
    let h3 = p.call("history", 3000);
    p.ok(&h3, json!({"items": items(1, 3), "rev": 3, "more": false}));
    let s3 = p.call("conv", 3000);
    p.cb(1, "back", json!([]));
    p.cb(1, "open", json!(["a"]));
    let h4 = p.call("history", 3000);
    p.ok(&h4, json!({"items": items(1, 3), "rev": 3, "more": false}));
    let s4 = p.call("conv", 3000);
    // 旧的订阅后接通：插件要撤掉它，留新的
    p.ok(&s3, json!(null));
    p.ok(&s4, json!(null));
    p.drain(300);
    let un = p.unsubs();
    assert!(un.contains(&s3["id"].as_u64().unwrap()), "旧回调接通的订阅没撤：{un:?}");
    assert!(!un.contains(&s4["id"].as_u64().unwrap()), "把新的订阅撤了");
    // 新的那个照常收事件
    p.event(
        s4["id"].as_u64().unwrap(),
        "items",
        json!({"items": [item(4, "user", "新的一句", 4)], "rev": 4}),
    );
    p.drain(200);
    assert_eq!(line_ns(&p, 1).last(), Some(&4), "新的订阅收不到事件");
}

// ---------------- p4 第 3 条：会话列表的旧重试不许盖掉接好的订阅 ----------------

#[test]
fn sessions_retry_keeps_live_sub() {
    let mut p = Plug::start();
    p.peer("up");
    p.open(1);
    let l = p.call("list", 3000);
    p.err(&l, "broken");
    // 重试定时器设好了（1 秒）；到点前新开一个视图，接通订阅
    p.open(2);
    let l2 = p.call("list", 1000);
    p.ok(&l2, json!({"list": [sum("a", 1, 1)], "rev": 1, "more": false}));
    let s = p.call("sessions", 3000);
    p.ok(&s, json!(null));
    // 旧定时器到点：不许再订
    p.no_call("list", 2500);
    assert!(!p.calls.iter().any(|c| c["method"] == "sessions"), "又订了一次会话列表：{:?}", p.calls);
    assert!(!p.unsubs().contains(&s["id"].as_u64().unwrap()));
}

// ---------------- p4 第 4 条：订阅送来的旧条目不许改往前翻的游标 ----------------

#[test]
fn old_update_keeps_history_cursor() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(801, 1000), 1000, true);
    let sub = s["id"].as_u64().unwrap();
    // 第 2 条（还没拿过的）改了
    p.event(sub, "items", json!({"items": [item(2, "text", "改过的第 2 条", 1001)], "rev": 1001}));
    p.drain(100);
    p.cb(1, "load-older", json!([]));
    let h = p.call("history", 3000);
    assert_eq!(h["args"]["before"], 801, "往前翻的游标被旧条目改了：{}", h["args"]);
    p.ok(&h, json!({"items": items(601, 800), "rev": 1001, "more": true}));
    p.drain(100);
    let ns = line_ns(&p, 1);
    assert_eq!(ns.first(), Some(&601), "往前翻以后这一屏不从 601 起：{:?}", &ns[..5.min(ns.len())]);
    assert_eq!(p.prop(1, "older"), json!(true), "前面还有，没显示「更早的消息」");
}

// ---------------- p4 第 5 条：会话列表 slow 以后从收到过的最大 rev 接着订 ----------------

#[test]
fn sessions_slow_resubscribes_from_rev() {
    let (mut p, sub) = Plug::up_with_list((0..3).map(|i| sum(&format!("c{i}"), 10 - i, i + 1)).collect());
    p.event(sub, "summaries", json!({"list": [sum("c1", 9, 7)]}));
    p.drain(100);
    p.unsub(sub, "slow");
    let s = p.call("sessions", 3000);
    assert_eq!(s["args"]["since"], 7, "slow 以后没从收到过的最大 rev 订：{}", s["args"]);
    assert!(!p.calls.iter().any(|c| c["method"] == "list"), "slow 以后又从第一页拿了");
    // 断着的时候第二页的 c2 改了名：接着订补来的摘要要换上
    p.ok(&s, json!(null));
    let mut c2 = sum("c2", 8, 8);
    c2["title"] = json!("改过的名字");
    p.event(s["id"].as_u64().unwrap(), "summaries", json!({"list": [c2]}));
    p.drain(100);
    let ss = p.prop(1, "sessions");
    assert!(ss.as_array().unwrap().iter().any(|r| r["title"] == "改过的名字"), "补来的改名没换上");
    // too_far：从头拿
    p.unsub(s["id"].as_u64().unwrap(), "slow");
    let s2 = p.call("sessions", 5000);
    p.err(&s2, "too_far");
    let l = p.call("list", 3000);
    assert!(l["args"].get("before").is_none_or(Value::is_null), "too_far 以后要从第一页起");
}

// ---------------- p4 第 6 条：插件的缓存有上限 ----------------

/// 一直开着的对话不停地来新条目：插件记着的条目有上限（按 `sizes` 测试命令看不到，改看往前翻要不要再拿）。
/// 来 600 个 20 KiB 的回答（12 MiB）以后往前翻，最前面那些要重新向 Claude 插件拿（说明放掉过）。
#[test]
fn cache_is_bounded() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    let sub = s["id"].as_u64().unwrap();
    let big = "字".repeat(7000);
    // 一次 5 条（100 KiB），等它收完再发下一批，不撞读得慢的上限
    for k in 0..120 {
        let batch: Vec<Value> = (0..5).map(|j| item(4 + k * 5 + j, "text", &big, 4 + k * 5 + j)).collect();
        p.event(sub, "items", json!({"items": batch, "rev": 4 + k * 5 + 4}));
        p.wait("对话的行", 10000, |m| m["t"] == "list" && m["name"] == "lines");
    }
    p.drain(500);
    assert!(!p.log.iter().any(|m| m["t"] == "unsub"), "读得慢被断了，这一项量不成");
    let ns = line_ns(&p, 1);
    assert_eq!(ns.last(), Some(&603));
    // 一路往前翻到第 1 条：放掉过的要重新拿
    let mut fetched = 0;
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
        let before_first = line_ns(&p, 1).first().copied();
        p.cb(1, "load-older", json!([]));
        // 等这一下有结果：这一屏往前挪了，或者插件要拿一页
        p.until("往前翻的结果", 20_000, |p| {
            line_ns(p, 1).first().copied() != before_first || p.calls.iter().any(|c| c["method"] == "history")
        });
        if let Some(i) = p.calls.iter().position(|c| c["method"] == "history") {
            let h = p.calls.remove(i);
            let before = h["args"]["before"].as_u64().unwrap();
            let lo = before.saturating_sub(40).max(1);
            let page: Vec<Value> = (lo..before)
                .map(|n| if n <= 3 { items(n, n).remove(0) } else { item(n, "text", &big, n) })
                .collect();
            p.ok(&h, json!({"items": page, "rev": 603, "more": lo > 1}));
            fetched += 1;
            p.until("拿到的一页放上来", 20_000, |p| line_ns(p, 1).first().copied() != before_first);
        }
        if line_ns(&p, 1).first() == Some(&1) {
            break;
        }
    }
    assert_eq!(line_ns(&p, 1).first(), Some(&1), "往前翻到不了第 1 条");
    assert!(fetched > 0, "600 个 20 KiB 的条目全留在插件里，没放掉过");
}

// ---------------- p4 第 8、11 条：复制整条 ----------------

/// 最后一轮的开头不在手里（只拿了末尾）：复制前先往前补，补全了再复制，不许只复制后一半。
#[test]
fn copy_fetches_whole_turn() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    // 第 1 条你的话，2..=11 是回答，12 是一轮完了；只给 8..=12
    let all: Vec<Value> = (1..=12)
        .map(|n| match n {
            1 => item(1, "user", "问", 1),
            12 => json!({"n": 12, "rev": 12, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.0, "ms": 1}),
            n => item(n, "text", &format!("段{n};"), n),
        })
        .collect();
    open_conv(&mut p, 1, "a", all[7..].to_vec(), 12, true);
    p.cb(1, "copy", json!([12, 7]));
    let h = p.call("history", 3000);
    assert_eq!(h["args"]["before"], 8);
    p.ok(&h, json!({"items": all[3..7].to_vec(), "rev": 12, "more": true}));
    let h2 = p.call("history", 3000);
    assert_eq!(h2["args"]["before"], 4);
    p.ok(&h2, json!({"items": all[0..3].to_vec(), "rev": 12, "more": false}));
    let c = p.wait("写剪贴板", 3000, |m| m["t"] == "clip");
    let want: String = (2..=11).map(|n| format!("段{n};")).collect();
    assert_eq!((&c["text"], &c["token"]), (&json!(want), &json!(7)));
}

/// 拿全这一轮用了太久，凭条过期了：不悄悄失败，说一声；再点一次不用重新拿，马上复制。
#[test]
fn copy_too_late_says_so() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let end = json!({"n": 3, "rev": 3, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.0, "ms": 1});
    open_conv(&mut p, 1, "a", vec![end], 3, true);
    p.cb(1, "copy", json!([3, 1]));
    let h = p.call("history", 3000);
    std::thread::sleep(Duration::from_millis(2100));
    p.ok(
        &h,
        json!({"items": [item(1, "user", "问", 1), item(2, "text", "答", 2)], "rev": 3, "more": false}),
    );
    p.wait("说一声", 3000, |m| m["t"] == "notify");
    assert!(p.notes().iter().any(|t| t.contains("再点一次")), "{:?}", p.notes());
    assert!(!p.log.iter().any(|m| m["t"] == "clip"), "拿着过期的凭条写剪贴板");
    p.cb(1, "copy", json!([3, 2]));
    let c = p.wait("写剪贴板", 3000, |m| m["t"] == "clip");
    assert_eq!((&c["text"], &c["token"]), (&json!("答"), &json!(2)));
    p.no_call("history", 100);
}

/// 整轮超过一条消息的上限（1 MiB）：不复制，弹一条通知说清楚。
#[test]
fn copy_too_big_says_so() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let big = "x".repeat(16 * 1024);
    let mut its = vec![item(1, "user", "问", 1)];
    its.extend((2..=70).map(|n| item(n, "text", &big, n)));
    its.push(json!({"n": 71, "rev": 71, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.0, "ms": 1}));
    open_conv(&mut p, 1, "a", its, 71, false);
    p.cb(1, "copy", json!([71, 1]));
    p.wait("通知", 3000, |m| m["t"] == "notify");
    assert!(p.notes().iter().any(|t| t.contains("复制不了")), "没说复制不了：{:?}", p.notes());
    assert!(!p.log.iter().any(|m| m["t"] == "clip"), "超了还写剪贴板");
}

// ---------------- p4 第 9 条：连着 slow，等的时间翻倍 ----------------

#[test]
fn slow_backoff_doubles() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    p.unsub(s["id"].as_u64().unwrap(), "slow");
    let t0 = Instant::now();
    let s2 = p.call("conv", 4000);
    let d1 = t0.elapsed();
    p.ok(&s2, json!(null));
    p.drain(50);
    p.unsub(s2["id"].as_u64().unwrap(), "slow");
    let t1 = Instant::now();
    let s3 = p.call("conv", 6000);
    let d2 = t1.elapsed();
    p.ok(&s3, json!(null));
    p.drain(50);
    p.unsub(s3["id"].as_u64().unwrap(), "slow");
    let t2 = Instant::now();
    let s4 = p.call("conv", 8000);
    let d3 = t2.elapsed();
    // 1、2、4 秒（每秒看一次到点没有，所以各自可能晚 1 秒）：第三次至少 4 秒
    assert!(d3 >= Duration::from_millis(3900), "连着 slow 没翻倍：{d1:?}、{d2:?}、{d3:?}");
    p.ok(&s4, json!(null));
}

// ---------------- p4 第 10 条：重取快照以后，往前翻的视图不许停在空的地方 ----------------

#[test]
fn snapshot_resets_views() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    open_conv(&mut p, 1, "a", items(801, 1000), 1000, true);
    p.cb(1, "load-older", json!([]));
    let h = p.call("history", 3000);
    p.ok(&h, json!({"items": items(601, 800), "rev": 1000, "more": true}));
    p.drain(100);
    assert_eq!(line_ns(&p, 1).first(), Some(&601));
    // Claude 插件重启：从头拿，只拿回最后那些
    p.peer("down");
    p.drain(50);
    p.peer("up");
    let l = p.call("list", 3000);
    p.ok(&l, json!({"list": [sum("a", 1, 1)], "rev": 1, "more": false}));
    let h = p.call("history", 3000);
    p.ok(&h, json!({"items": items(901, 1100), "rev": 1100, "more": true}));
    let s = p.call("conv", 3000);
    p.ok(&s, json!(null));
    p.drain(200);
    let ns = line_ns(&p, 1);
    assert!(!ns.is_empty(), "重取以后这一屏空了");
    assert_eq!(ns.last(), Some(&1100));
}

// ---------------- p4 第 12 条：新对话的回包迟到，不许把视图切回去 ----------------

#[test]
fn late_start_keeps_view() {
    let (mut p, _) = Plug::up_with_list(vec![]);
    p.cb(1, "new-conv", json!([]));
    p.cb(1, "folder", json!(["/tmp"]));
    p.cb(1, "send", json!(["第一句"]));
    let st = p.call("start", 3000);
    p.cb(1, "back", json!([]));
    p.drain(100);
    assert_eq!(p.prop(1, "mode"), json!(0));
    p.ok(&st, json!({"conv": "n1"}));
    p.drain(200);
    assert_eq!(p.prop(1, "mode"), json!(0), "start 回来把视图切走了");
}

// ---------------- p4 第 13 条：本地处理的命令不许一直挂成「你的话」 ----------------

#[test]
fn local_command_clears_pending() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    p.cb(1, "send", json!(["/help"]));
    let c = p.call("send", 3000);
    p.drain(50);
    assert!(p.prop(1, "lines").as_array().unwrap().iter().any(|l| l["text"] == "/help"));
    p.ok(&c, json!({"queued": false, "qid": null}));
    p.event(
        s["id"].as_u64().unwrap(),
        "items",
        json!({"items": [{"n": 4, "rev": 4, "kind": "note", "at_ms": 1, "what": "blocked", "text": "这里不能用 /help"}], "rev": 4}),
    );
    p.drain(200);
    let ls = p.prop(1, "lines");
    assert!(!ls.as_array().unwrap().iter().any(|l| l["text"] == "/help"), "本地命令还挂着：{ls}");
}

// ---------------- 第 2 轮 q4 第 1 条：重订时先送来的新条目不许把后送来的、号小一点的新条目挡掉 ----------------

#[test]
fn resub_keeps_new_lower_items() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(1, 10), 10, false);
    p.unsub(s["id"].as_u64().unwrap(), "slow");
    let s2 = p.call("conv", 4000);
    assert_eq!(s2["args"]["since"], 10);
    p.ok(&s2, json!(null));
    // 断着时新出了 11、12，后来 11 又改了：补订先送 12，再送改过的 11（Q3 按 rev 排）
    p.event(
        s2["id"].as_u64().unwrap(),
        "items",
        json!({"items": [item(12, "text", "第 12 条", 12), item(11, "text", "改过的第 11 条", 13)], "rev": 13}),
    );
    p.drain(200);
    let ns = line_ns(&p, 1);
    assert!(ns.contains(&11) && ns.contains(&12), "补订以后缺条目：{ns:?}");
}

// ---------------- 第 2 轮 q4 第 2 条：收起的工具的全文也受缓存上限管 ----------------

/// 一轮里 300 个收起的工具，每个输出 16 KiB（合起来 4.8 MiB，超过 4 MiB）。工具行收着，只画摘要：
/// 插件要把全文放掉（点开时向 Claude 插件再拿）。改之前整段都在「这一屏」里受保护，一条都不放，点开也不会去拿。
#[test]
fn collapsed_tools_bounded() {
    collapsed_tools(false);
}

/// 同上，工具都带 Claude 插件给的 `cut: true`（输出截短过，Q4）。插件放掉全文用自己的记号，不看也不改这个字段：
/// 照样放掉、点开时去拿；拿回来的还带 `cut: true`，不许当成没拿，同一页只拿一次，拿完就停（第 3 轮 v3 第 2 条）。
#[test]
fn collapsed_cut_tools_bounded() {
    collapsed_tools(true);
}

fn collapsed_tools(cut: bool) {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let s = open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    let sub = s["id"].as_u64().unwrap();
    let out = "o".repeat(16 * 1024);
    let tool = |n: u64| {
        json!({"n": n, "rev": n, "kind": "tool", "at_ms": 1, "name": "Bash", "summary": format!("命令 {n}"),
        "input": "ls", "output": out, "state": "done", "ms": 10, "cut": cut})
    };
    p.event(sub, "items", json!({"items": [item(4, "user", "跑", 4)], "rev": 4}));
    for k in 0..60u64 {
        let batch: Vec<Value> = (0..5).map(|j| tool(5 + k * 5 + j)).collect();
        p.event(sub, "items", json!({"items": batch, "rev": 5 + k * 5 + 4}));
        p.drain(0);
    }
    p.drain(200);
    assert!(!p.log.iter().any(|m| m["t"] == "unsub"), "读得慢被断了，这一项量不成");
    // 点开工具行：前面那些的全文要重新拿
    let t0 = Instant::now();
    p.cb(1, "tools", json!([5]));
    let h = p.call("history", 5000);
    let before = h["args"]["before"].as_u64().unwrap();
    assert!(before > 5 && before <= 12, "补全文从第一个工具往后拿：{}", h["args"]);
    // 照 Claude 插件那样回（`before` 前面的 `max` 条），直到插件不再要
    let mut h = Some(h);
    let mut trips = 0;
    let mut pages = BTreeSet::new();
    while let Some(c) = h.take() {
        trips += 1;
        let (b, m) = (c["args"]["before"].as_u64().unwrap(), c["args"]["max"].as_u64().unwrap());
        assert!(pages.insert(b), "同一页拿了两次：before {b}");
        p.ok(
            &c,
            json!({"items": (b.saturating_sub(m).max(5)..b).map(tool).collect::<Vec<_>>(), "rev": 304, "more": true}),
        );
        p.drain(50);
        if let Some(i) = p.calls.iter().position(|c| c["method"] == "history") {
            h = Some(p.calls.remove(i));
        }
        assert!(trips < 60, "一直在拿");
    }
    eprintln!("RESULT 点开到全文放好 {:.1} ms，往返 {trips} 次", t0.elapsed().as_secs_f64() * 1e3);
    let l = p.prop(1, "lines");
    let row = l.as_array().unwrap().iter().find(|l| l["kind"] == 2).expect("工具行");
    let tools = row["tools"].as_array().unwrap();
    let full = tools.iter().filter(|t| t["output"].as_str().map(str::len) == Some(16 * 1024)).count();
    assert!(full > 10, "拿回来的全文没放上：{full} 个");
    let tip = format!("（后面 {} 个工具的输出太多，没放）", 300 - full);
    assert_eq!(tools[full]["output"], json!(tip), "没说后面还有几个没放");
    let size = serde_json::to_string(row).unwrap().len();
    assert!(size < 300 * 1024, "点开的工具行 {size} 字节，太大");
    // 收起再点开：全文已经在手里，不再拿；收起的不叠出第二串
    p.cb(1, "tools", json!([5]));
    p.cb(1, "tools", json!([5]));
    p.no_call("history", 300);
}

// ---------------- 第 2 轮 q4 第 3 条：拿下一页时到点的重试不许被吃掉 ----------------

#[test]
fn sessions_retry_survives_paging() {
    let mut p = Plug::start();
    p.peer("up");
    p.open(1);
    let l = p.call("list", 3000);
    p.ok(&l, json!({"list": [sum("a", 9, 1)], "rev": 1, "more": true}));
    let s = p.call("sessions", 3000);
    p.ok(&s, json!(null));
    p.drain(50);
    // 往下翻：下一页先不回；会话列表订阅被 slow 断，1 秒后要重订
    p.cb(1, "load-more", json!([]));
    let page = p.call("list", 3000);
    p.unsub(s["id"].as_u64().unwrap(), "slow");
    p.no_call("sessions", 2500);
    p.ok(&page, json!({"list": [sum("b", 5, 2)], "rev": 2, "more": false}));
    // 页回来以后：照样重订
    let s2 = p.call("sessions", 3000);
    assert_eq!(s2["args"]["since"], 1);
}

// ---------------- 第 2 轮 q4 第 4 条：连着两句发不出去，两句都留着 ----------------

#[test]
fn unsent_queue_keeps_both() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    p.cb(1, "send", json!(["A"]));
    let a = p.call("send", 3000);
    p.cb(1, "send", json!(["B"]));
    let b = p.call("send", 3000);
    p.err(&a, "broken");
    p.err(&b, "broken");
    p.drain(100);
    assert!(
        p.prop(1, "unsent").as_str().unwrap().starts_with("有 2 句"),
        "没发出去的少了：{}",
        p.prop(1, "unsent")
    );
    // 输入框里写着 C 时点「换回」：主程序拿出 C 交过来，放进最早的那句。一直点，几句轮着来，哪句都不丢
    for (say, back) in [("C", "A"), ("A", "B"), ("B", "C"), ("C", "A")] {
        swap(&mut p, say, back);
        assert!(p.prop(1, "unsent").as_str().unwrap().starts_with("有 2 句"), "{}", p.prop(1, "unsent"));
    }
    // 连着点了两下，第二下时输入框已经是空的：还是请主程序放最早的那句（B），先回来的那次算数，只去掉一句
    p.cb(1, "swap", json!(["A"]));
    p.cb(1, "swap", json!([""]));
    p.drain(100);
    let seq = p.prop(1, "offer")["seq"].as_i64().unwrap();
    assert_eq!(p.prop(1, "offer")["text"], "B");
    p.cb(1, "took", json!([seq - 1]));
    p.cb(1, "took", json!([seq - 100]));
    p.drain(100);
    assert!(p.prop(1, "unsent").as_str().unwrap().starts_with("有 2 句"), "{}", p.prop(1, "unsent"));
    swap(&mut p, "B", "C");
}

/// 点一次「换回」：输入框里的 `say` 交给插件，插件请主程序放进 `back`，主程序放好了说一声。
fn swap(p: &mut Plug, say: &str, back: &str) {
    p.cb(1, "swap", json!([say]));
    p.drain(100);
    let o = p.prop(1, "offer");
    assert!(o["text"] == back, "放回来的不是最早的那句");
    p.cb(1, "took", json!([o["seq"]]));
    p.drain(100);
    assert!(p.prop(1, "offer").is_null(), "放好了还在请主程序放");
}

/// 撤回排着的一句：号照提供方给的原样带回去，数还是数，字符串还是字符串。
#[test]
fn unqueue_sends_the_id_as_given() {
    let mut a = sum("a", 1, 1);
    a["queued"] = json!([{"qid": 7, "preview": "甲"}, {"qid": "q-2", "preview": "乙"}]);
    let (mut p, _) = Plug::up_with_list(vec![a]);
    open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    let q = p.prop(1, "queued");
    assert_eq!((&q[0]["preview"], &q[1]["preview"]), (&json!("甲"), &json!("乙")));
    for (row, want) in [(0, json!(7)), (1, json!("q-2"))] {
        p.cb(1, "unqueue", json!([q[row]["qid"]]));
        let c = p.call("unqueue", 3000);
        assert_eq!(c["args"]["qid"], want);
        p.ok(&c, json!(null));
    }
    assert!(p.rejected.is_empty(), "{:?}", p.rejected);
}

/// 两个对话里条目号一样的两道题，「自己写」是两个输入框：换过去不带着上一个对话打了一半的字。
#[test]
fn own_answer_box_is_per_conversation() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 2, 1), sum("b", 1, 2)]);
    let ask = json!({"n": 2, "rev": 2, "kind": "choice", "at_ms": 1, "req": "r", "state": "waiting",
        "questions": [{"question": "几天", "header": "", "options": [{"label": "7"}], "multi": false}]});
    let mut keys = vec![];
    for conv in ["a", "b"] {
        open_conv(&mut p, 1, conv, vec![item(1, "user", "问", 1), ask.clone()], 2, false);
        p.cb(1, "write-opt", json!([2, 0]));
        p.drain(100);
        let card = p.prop(1, common::FEED)[1].clone();
        let kids = card["children"].as_array().unwrap().iter();
        let own = kids.clone().find(|k| k["type"] == "input").unwrap_or_else(|| panic!("没有输入框：{card}"));
        assert_eq!(own["submit"]["args"][2], json!({"input": own["key"]}));
        keys.push(own["key"].clone());
    }
    assert_ne!(keys[0], keys[1]);
}

/// 上一句还在路上时又交来一句（按得比变灰快）：主程序已经把字拿出来了，插件要留着，不能悄悄没了。
#[test]
fn second_words_while_starting_are_kept() {
    let (mut p, _) = Plug::up_with_list(vec![]);
    p.cb(1, "new-conv", json!([]));
    p.cb(1, "folder", json!(["/tmp"]));
    p.cb(1, "send", json!(["第一句"]));
    p.cb(1, "send", json!(["第二句"]));
    p.call("start", 3000);
    p.no_call("start", 100);
    assert_eq!(p.prop(1, "offer")["text"], "第二句");
    assert!(p.prop(1, "unsent").as_str().unwrap().contains("一句没发出去"));
}

// ---------------- 第 3 轮 v3 新增：「换回」两段长字都不丢 ----------------

/// 审查里的例子：A、C 各 16000 个 U+0001 加 4000 组「a 后接 7 个 U+0301」（各 2 万个字，转 JSON 约 15 万字节）。
/// A 发出去失败（too_long）排着，输入框里是 C，点「换回」。界面回的这条要在主程序一条消息的上限（256 KiB）以内，
/// 不然被丢掉，C 就没了。回完以后 A 放回输入框，C 排着，再点一次又一字不差地回来。
#[test]
fn swap_back_long_keeps_both() {
    let long = |c: char| "\u{1}".repeat(16000) + &format!("{c}{}", "\u{301}".repeat(7)).repeat(4000);
    let (a, c) = (long('a'), long('c'));
    assert!(serde_json::to_string(&a).unwrap().len() > 150_000);
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    open_conv(&mut p, 1, "a", items(1, 3), 3, false);
    p.cb(1, "send", json!([a]));
    let s = p.call("send", 3000);
    p.err(&s, "too_long");
    p.drain(100);
    assert!(p.prop(1, "offer")["text"] == json!(a));
    let msg = json!({"t":"cb","view":1,"name":"swap","args":[c]});
    let size = serde_json::to_string(&msg).unwrap().len() + 1;
    assert!(
        size as u64 <= finyard_plugin::proto::Limits::DEFAULT.host_line_bytes,
        "「换回」回的一条 {size} 字节，超了主程序一条消息的上限，会被丢掉"
    );
    swap(&mut p, &c, &a);
    swap(&mut p, &a, &c);
    assert!(p.rejected.is_empty(), "主程序拒收了");
}

// ---------------- 第 2 轮 q4 第 5 条：一行一行改时中间也不许超过 2000 行 ----------------

/// 原来正好 2000 行（按嵌套数）。一次改两条：前一条多一个块、后一条少一个块，最后还是 2000。
/// 照先后一行一行发，第一行改完是 2001 行，主程序拒收。插件要换整张，或者先发减少的。
#[test]
fn row_updates_never_exceed_rows() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    // 第 1 条一块；第 2 条三块；第 3..=999 条各一块：999 行 + 1001 块 = 2000
    let three = "一\n```\n二\n```\n三";
    let mut its: Vec<Value> = vec![item(1, "text", "一块", 1), item(2, "text", three, 2)];
    its.extend((3..=999).map(|n| item(n, "text", &format!("答 {n}"), n)));
    let s = open_conv(&mut p, 1, "a", its, 999, false);
    p.until("对话的行", 20_000, |p| line_ns(p, 1).last() == Some(&999));
    assert_eq!(rows(&p.prop(1, "lines")), 2000);
    assert!(p.rejected.is_empty(), "{:?}", p.rejected);
    p.event(
        s["id"].as_u64().unwrap(),
        "items",
        json!({"items": [item(1, "text", "一\n```\n二\n```", 1000), item(2, "text", "一\n```\n二\n```", 1001)], "rev": 1001}),
    );
    p.drain(200);
    assert!(p.rejected.is_empty(), "主程序拒收了：{:?}", p.rejected);
    let l = p.prop(1, "lines");
    assert_eq!(rows(&l), 2000);
    assert_eq!(l[0]["blocks"].as_array().unwrap().len(), 2);
    assert_eq!(l[1]["blocks"].as_array().unwrap().len(), 2);
}

// ---------------- 第 2 轮 q4 第 6 条：一条回答的块超过 2000 个，照样显示出来 ----------------

#[test]
fn many_blocks_still_shown() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let text = "```\nx\n```\nx\n".repeat(1100);
    assert!(text.len() < 16 * 1024);
    open_conv(&mut p, 1, "a", vec![item(1, "user", "问", 1), item(2, "text", &text, 2)], 2, false);
    p.drain(100);
    let l = p.prop(1, "lines");
    assert!(rows(&l) <= 2000, "{} 行", rows(&l));
    let row = l.as_array().and_then(|a| a.iter().find(|x| x["n"] == 2)).expect("这一条回答没显示出来");
    let all: String = row["blocks"].as_array().unwrap().iter().map(|b| b["text"].as_str().unwrap()).collect();
    assert_eq!(all.matches('x').count(), 2200, "字丢了");
}

// ---------------- 第 2 轮 q4 第 7 条：新对话的第一句是本地命令，不许一直挂着 ----------------

#[test]
fn start_local_command_clears_pending() {
    let (mut p, _) = Plug::up_with_list(vec![]);
    p.cb(1, "new-conv", json!([]));
    p.cb(1, "folder", json!(["/tmp"]));
    p.cb(1, "send", json!(["/help"]));
    let st = p.call("start", 3000);
    p.ok(&st, json!({"conv": "n1", "qid": null}));
    let h = p.call("history", 3000);
    p.ok(
        &h,
        json!({"items": [{"n": 1, "rev": 1, "kind": "note", "at_ms": 1, "what": "blocked", "text": "这里不能用 /help"}], "rev": 1, "more": false}),
    );
    let s = p.call("conv", 3000);
    p.ok(&s, json!(null));
    p.drain(200);
    let ls = p.prop(1, "lines");
    assert!(!ls.as_array().unwrap().iter().any(|l| l["text"] == "/help"), "本地命令还挂着：{ls}");
    // 照常的第一句（qid 是号）照旧挂着，等你的话的条目
    p.cb(1, "back", json!([]));
    p.cb(1, "new-conv", json!([]));
    p.cb(1, "folder", json!(["/tmp"]));
    p.cb(1, "send", json!(["你好"]));
    let st = p.call("start", 3000);
    p.ok(&st, json!({"conv": "n2", "qid": 1}));
    let h = p.call("history", 3000);
    p.ok(&h, json!({"items": [], "rev": 0, "more": false}));
    p.drain(200);
    assert!(p.prop(1, "lines").as_array().unwrap().iter().any(|l| l["text"] == "你好"));
}

// ---------------- 第 2 轮 q4 第 8、9 条：认代码块的围栏 ----------------

fn monos(row: &Value) -> Vec<bool> {
    row["blocks"].as_array().unwrap().iter().map(|b| b["mono"] == true).collect()
}

/// 一个代码块比一屏（800 KiB）还长，这一屏从代码块中间开始：留下的照样是代码，结尾的围栏后面的说明是正文。
#[test]
fn window_mid_code_block() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let code = "let x = 1;\n".repeat(1400);
    let mut its = vec![item(1, "user", "写", 1), item(2, "text", &format!("```rust\n{code}"), 2)];
    its.extend((3..=60).map(|n| item(n, "text", &code, n)));
    its.push(item(61, "text", "let y = 2;\n```\n说明", 61));
    open_conv(&mut p, 1, "a", its, 61, false);
    p.until("对话的行", 20_000, |p| line_ns(p, 1).last() == Some(&61));
    let l = p.prop(1, "lines");
    let a = l.as_array().unwrap();
    assert!(a[0]["n"].as_u64().unwrap() > 2, "这一屏没从代码块中间开始：{}", a[0]["n"]);
    assert_eq!(monos(&a[0]), vec![true], "从代码块中间开始的那一条不是代码");
    assert_eq!(monos(a.last().unwrap()), vec![true, false], "结尾的围栏认反了");
}

/// 工具前面那段回答最后没换行，工具后面的回答以围栏开头：不许拿前一段的半行去认。
#[test]
fn fence_resets_after_tool() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    let its = vec![
        item(1, "user", "看", 1),
        item(2, "text", "先读文件。", 2),
        json!({"n": 3, "rev": 3, "kind": "tool", "at_ms": 1, "name": "Read", "summary": "读 a", "input": "", "output": "", "state": "done", "ms": 1}),
        item(4, "text", "```rust\nlet a = 1;\n```\n说完了", 4),
    ];
    open_conv(&mut p, 1, "a", its, 4, false);
    let l = p.prop(1, "lines");
    let row = l.as_array().unwrap().iter().find(|x| x["n"] == 4).unwrap().clone();
    assert_eq!(monos(&row), vec![true, false], "{row}");
}

// ---------------- 第 2 轮 q4 第 10 条：早点的复制迟到回来，不许盖掉后一次复制 ----------------

#[test]
fn late_copy_keeps_latest() {
    let (mut p, _) = Plug::up_with_list(vec![sum("a", 1, 1)]);
    // 第 1 轮：1 你的话、2..=4 回答、5 完了（只给 3..）；第 2 轮：6 你的话、7 回答、8 完了
    let end = |n: u64| json!({"n": n, "rev": n, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.0, "ms": 1});
    let its = vec![
        item(3, "text", "A3", 3),
        item(4, "text", "A4", 4),
        end(5),
        item(6, "user", "问二", 6),
        item(7, "text", "B", 7),
        end(8),
    ];
    open_conv(&mut p, 1, "a", its, 8, true);
    p.cb(1, "copy", json!([5, 1]));
    let h = p.call("history", 3000);
    p.cb(1, "copy", json!([8, 2]));
    let c = p.wait("写剪贴板", 3000, |m| m["t"] == "clip");
    assert_eq!((&c["text"], &c["token"]), (&json!("B"), &json!(2)));
    p.ok(
        &h,
        json!({"items": [item(1, "user", "问一", 1), item(2, "text", "A2", 2)], "rev": 8, "more": false}),
    );
    p.drain(200);
    assert_eq!(p.log.iter().filter(|m| m["t"] == "clip").count(), 1, "早点的复制盖掉了后一次");
}
