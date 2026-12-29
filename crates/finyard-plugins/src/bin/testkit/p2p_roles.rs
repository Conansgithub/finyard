//! 插件给插件的测试插件（工序 3）。都按测试用主程序发来的 `cb` 办事，看到的写成 `set` 回去
//! （测试用主程序打 `MSG <id> <代> {"t":"set",…,"name":"got","value":{…}}`）。
//!
//! - `p2p`：不用小库，直接说协议。能当提供方也能当使用方，也能故意不守规矩。
//!   第二个参数写了提供方的 `id`：回完 `hello` 马上调它一次（`agent`/`early`），看紧跟着握手的调用会不会被丢。
//!   `cb` 的名字：
//!   - `send [对象]`：原样发这一行。
//!   - `calls [to, cap, method, 个数, 内容字节, sub]`：连着发这么多个 `call`（`sub` 为真发 `sub`）。
//!   - `emit [号, 条数, 字节, 间隔毫秒, 名字]`：给这个订阅连着发事件，`data` 带发出时的单调钟（`t`），
//!     使用方收到时算出经过多久（`lat`）。
//!   - `mode [ok|none|slow|big|badcode]`：收到 `serve` 怎么回。`ok` 当场回 `ok`（带 `args`）；`none` 不回；
//!     `slow` 方法是 `slow` 的 3 秒后回，别的当场回；`big` 回 200 KiB 的 `ok`；`badcode` 回 `err` 码不合规则。
//!   - `stall [毫秒]`：这么久不读输入（不回 ping）。
//!   - `exit`：马上退出（崩）。
//! - `sdkprov`：用小库的提供方。`serve("agent")`：`echo` 当场回 `args`；`later` 之后从别的线程回、回两次；
//!   订阅当场接，接着按 `args` 的 `{every_ms, n, bytes}` 从别的线程发事件。`on_unsub` 写回 `unsub`。
//! - `sdkcons`：用小库的使用方。`cb`：`sub [to, method, 参数]`（同步等接通，写回 `subbed`）；
//!   `call [to, method, 参数, 超时秒]`（同步等，写回 `called` 和自己的内存）；`then [to, method, 参数]`（不等）。
//!   `on_sub_event` 只数条数、记最后一条的经过；`on_unsub`、`on_peer` 写回。`count` 写回收到的事件数和内存。
//! - `agentcons`：用小库调外部代理插件（默认 `finyard.acp`）的 `agent` 能力。`cb`：
//!   `call [method, 参数, 记号]`（不等，回包写回 `{t:"reply", tag, ok}` 或 `{t:"reply", tag, code}`）；
//!   `sub [method, 参数, 记号]`（同步等接通，写回 `{t:"subbed", tag, sub}` 或 `code`）；`unsub [号]`。
//!   每条订阅事件原样写回 `{t:"event", sub, name, data}`；`delta` 的字里有「@<单调钟毫秒>;」的，
//!   加上 `lat`：每一个记号到收到这一刻过了多少毫秒。`on_unsub`、`on_peer` 写回。
use finyard_plugin::proto::{CallError, PluginMsg};
use finyard_plugin::serde_json::{self, Value, json};
use finyard_plugin::{App, Sender, Serve};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static OUT: Mutex<()> = Mutex::new(());

fn send(line: &str) {
    let _g = OUT.lock().unwrap();
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(line.as_bytes());
    let _ = o.write_all(b"\n");
    let _ = o.flush();
}

fn mono_ms() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts 是有效的输出位置。
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

fn footprint() -> u64 {
    // SAFETY: 问自己的 rusage。
    unsafe {
        let mut ri: libc::rusage_info_v2 = std::mem::zeroed();
        if libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&mut ri as *mut libc::rusage_info_v2).cast()) == 0 {
            ri.ri_phys_footprint
        } else {
            0
        }
    }
}

fn report(v: Value) {
    send(&json!({"t": "set", "view": 1, "name": "got", "value": v}).to_string());
}

/// 收到的一条，写成摘要回去。
fn summary(l: &str, v: &Value) -> Value {
    let mut s = json!({"t": v["t"], "bytes": l.len()});
    for k in ["id", "sub", "reason", "name", "state", "from", "method", "caps", "code"] {
        if !v[k].is_null() {
            s[k] = v[k].clone();
        }
    }
    if !v["err"].is_null() {
        s["code"] = v["err"]["code"].clone();
    }
    if !v["ok"].is_null() {
        s["ok"] = true.into();
    }
    if v["t"] == "serve" && v["sub"] == true {
        s["is_sub"] = true.into();
    }
    // 提供方收到的 `args` 有哪几个顶层键（核心拿掉了什么，从这里看）
    if let Some(a) = v["args"].as_object() {
        s["keys"] = a.keys().cloned().collect::<Vec<_>>().into();
    }
    if let Some(t) = v["data"]["t"].as_f64() {
        s["lat"] = json!(mono_ms() - t);
    }
    s
}

/// `early` 是提供方的 `id` 时：回完 `hello` 紧跟着调它一次 `agent`/`early`（审查 07-p1-1）。
pub fn raw(early: Option<&str>) {
    let mode = Arc::new(Mutex::new(String::from("ok")));
    let next = Arc::new(AtomicU64::new(1));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(l) = line else { return };
        let Ok(v) = serde_json::from_str::<Value>(&l) else { continue };
        match v["t"].as_str() {
            Some("hello") => {
                send(r#"{"t":"hello","protocol":1,"sdk":"testkit-p2p"}"#);
                if let Some(to) = early {
                    let id = next.fetch_add(1, Ordering::SeqCst);
                    send(&json!({"t": "call", "id": id, "cap": "agent", "to": to, "method": "early", "args": {}}).to_string());
                }
            }
            Some("ping") => send(&format!(r#"{{"t":"pong","n":{}}}"#, v["n"])),
            Some("bye") => std::process::exit(0),
            Some("cb") => {
                let a = v["args"].as_array().cloned().unwrap_or_default();
                cb(v["name"].as_str().unwrap_or(""), &a, &mode, &next);
            }
            Some("serve") => {
                report(summary(&l, &v));
                let id = v["id"].as_u64().unwrap_or(0);
                let m = mode.lock().unwrap().clone();
                match m.as_str() {
                    "none" => {}
                    "big" => send(&json!({"t": "served", "id": id, "ok": {"pad": "b".repeat(200 * 1024)}}).to_string()),
                    "badcode" => send(&json!({"t": "served", "id": id, "err": {"code": "Bad Code"}}).to_string()),
                    "slow" if v["method"] == "slow" => {
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(3));
                            send(&json!({"t": "served", "id": id, "ok": {"slow": true}}).to_string());
                        });
                    }
                    _ => send(&json!({"t": "served", "id": id, "ok": {"args": v["args"]}}).to_string()),
                }
            }
            _ => report(summary(&l, &v)),
        }
    }
}

fn cb(name: &str, a: &[Value], mode: &Mutex<String>, next: &AtomicU64) {
    match name {
        "send" => send(&a[0].to_string()),
        "mode" => *mode.lock().unwrap() = a[0].as_str().unwrap_or("ok").into(),
        // 读输入的就是这个线程：睡着就不读
        "stall" => std::thread::sleep(Duration::from_millis(a[0].as_u64().unwrap_or(0))),
        "exit" => std::process::exit(1),
        "calls" => {
            let n = a[3].as_u64().unwrap_or(1);
            let pad = "c".repeat(a[4].as_u64().unwrap_or(0) as usize);
            let t = if a.get(5).and_then(Value::as_bool) == Some(true) { "sub" } else { "call" };
            for _ in 0..n {
                let id = next.fetch_add(1, Ordering::SeqCst);
                send(&json!({"t": t, "id": id, "cap": a[1], "to": a[0], "method": a[2], "args": {"pad": pad}}).to_string());
            }
        }
        "emit" => {
            let (sub, n, bytes, every) = (
                a[0].as_u64().unwrap_or(0),
                a[1].as_u64().unwrap_or(1),
                a[2].as_u64().unwrap_or(0),
                a[3].as_u64().unwrap_or(0),
            );
            let name = a.get(4).and_then(Value::as_str).unwrap_or("items").to_string();
            std::thread::spawn(move || {
                let pad = "e".repeat(bytes as usize);
                for i in 0..n {
                    send(&json!({"t": "emit", "sub": sub, "name": name, "data": {"t": mono_ms(), "i": i, "pad": pad}}).to_string());
                    if every > 0 {
                        std::thread::sleep(Duration::from_millis(every));
                    }
                }
                eprintln!("EMIT_DONE {n}");
            });
        }
        _ => {}
    }
}

fn set(tx: &Sender, v: Value) {
    let _ = tx.send(&PluginMsg::Set {
        view: 1,
        name: "got".into(),
        value: v,
    });
}

pub fn sdkprov() {
    App::new(())
        .serve("agent", |_, cx, req| {
            let tx: Sender = (**cx).clone();
            set(
                &tx,
                json!({"t": "serve", "id": req.id, "method": req.method, "from": req.from, "is_sub": req.sub}),
            );
            if req.sub {
                let (id, every, n, bytes) = (
                    req.id,
                    req.args["every_ms"].as_u64().unwrap_or(0),
                    req.args["n"].as_u64().unwrap_or(0),
                    req.args["bytes"].as_u64().unwrap_or(0) as usize,
                );
                std::thread::spawn(move || {
                    // 先让「接了」那条回包出去
                    std::thread::sleep(Duration::from_millis(20));
                    let pad = "e".repeat(bytes);
                    for i in 0..n {
                        if let Err(e) = tx.emit(id, "items", json!({"t": mono_ms(), "i": i, "pad": pad})) {
                            eprintln!("EMIT_ERR {e}");
                            break;
                        }
                        if every > 0 {
                            std::thread::sleep(Duration::from_millis(every));
                        }
                    }
                    eprintln!("EMIT_DONE {n}");
                });
                return Serve::Now(Ok(json!({})));
            }
            match req.method.as_str() {
                "echo" => Serve::Now(Ok(req.args.clone())),
                "later" => {
                    let id = req.id;
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(100));
                        let a = tx.served(id, Ok(json!({"n": 1})));
                        let b = tx.served(id, Ok(json!({"n": 2})));
                        let bad = tx.emit(id, "Bad Name", json!({}));
                        let big = tx.served(id, Ok(json!("x".repeat(200 * 1024))));
                        set(
                            &tx,
                            json!({"t": "later", "a": format!("{a:?}"), "b": format!("{b:?}"), "bad": format!("{bad:?}"), "big": format!("{big:?}")}),
                        );
                    });
                    Serve::Later
                }
                m => Serve::Now(Err(CallError {
                    code: "no_method".into(),
                    text: Some(format!("没有 {m}")),
                })),
            }
        })
        .on_unsub(|_, cx, sub, reason| {
            set(cx, json!({"t": "unsub", "sub": sub, "reason": reason}));
            Ok(())
        })
        .run();
}

pub fn sdkcons() {
    let mut events = 0u64;
    let mut last_lat = 0.0f64;
    App::new(())
        .on("sub", |_, cx, _, a| {
            let r = cx.sub(a[0].as_str().unwrap_or(""), "agent", a[1].as_str().unwrap_or(""), &a[2]);
            set(cx, json!({"t": "subbed", "r": format!("{r:?}")}));
            Ok(())
        })
        .on("call", |_, cx, _, a| {
            let secs = a.get(3).and_then(Value::as_u64).unwrap_or(10);
            let r = cx.call_to_timeout(
                a[0].as_str().unwrap_or(""),
                "agent",
                a[1].as_str().unwrap_or(""),
                &a[2],
                Duration::from_secs(secs),
            );
            set(cx, json!({"t": "called", "r": format!("{r:?}"), "mem": footprint()}));
            Ok(())
        })
        .on("then", |_, cx, _, a| {
            cx.call_to_then(a[0].as_str().unwrap_or(""), "agent", a[1].as_str().unwrap_or(""), &a[2], |_, cx, r| {
                set(cx, json!({"t": "then", "r": format!("{r:?}")}));
                Ok(())
            })?;
            Ok(())
        })
        .on("count", move |_, cx, _, _| {
            set(cx, json!({"t": "count", "mem": footprint()}));
            Ok(())
        })
        .on_sub_event(move |_, cx, sub, _, data| {
            events += 1;
            if let Some(t) = data["t"].as_f64() {
                last_lat = mono_ms() - t;
            }
            if events.is_multiple_of(100) {
                set(cx, json!({"t": "events", "sub": sub, "n": events, "lat": last_lat, "mem": footprint()}));
            }
            Ok(())
        })
        .on_unsub(|_, cx, sub, reason| {
            set(cx, json!({"t": "unsub", "sub": sub, "reason": reason, "mem": footprint()}));
            Ok(())
        })
        .on_peer(|_, cx, p| {
            set(cx, json!({"t": "peer", "id": p.id, "state": p.state, "caps": p.caps}));
            Ok(())
        })
        .run();
}

const AGENT_PEER: &str = "finyard.acp";

/// 出字里的「@<毫秒>;」记号，到现在过了多少毫秒。
fn marks_lat(text: &str) -> Vec<f64> {
    let now = mono_ms();
    text.split('@')
        .skip(1)
        .filter_map(|p| p.split(';').next()?.parse::<f64>().ok())
        .map(|t| now - t)
        .collect()
}

fn code_of(e: &finyard_plugin::Error) -> String {
    match e {
        finyard_plugin::Error::Remote(c) => c.code.clone(),
        e => format!("local:{e}"),
    }
}

pub fn agentcons() {
    App::new(())
        .on("call", |_, cx, _, a| {
            let tag = a.get(2).cloned().unwrap_or(Value::Null);
            // 60 秒：第一次起外部代理可能要等登录 shell 的 PATH（最多 15 秒）
            cx.call_to_then_timeout(
                AGENT_PEER,
                "agent",
                a[0].as_str().unwrap_or(""),
                &a[1],
                Duration::from_secs(60),
                move |_, cx, r| {
                    match r {
                        Ok(v) => set(cx, json!({"t": "reply", "tag": tag, "ok": v})),
                        Err(e) => set(cx, json!({"t": "reply", "tag": tag, "code": code_of(&e)})),
                    }
                    Ok(())
                },
            )?;
            Ok(())
        })
        .on("sub", |_, cx, _, a| {
            let tag = a.get(2).cloned().unwrap_or(Value::Null);
            match cx.sub(AGENT_PEER, "agent", a[0].as_str().unwrap_or(""), &a[1]) {
                Ok(id) => set(cx, json!({"t": "subbed", "tag": tag, "sub": id})),
                Err(e) => set(cx, json!({"t": "subbed", "tag": tag, "code": code_of(&e)})),
            }
            Ok(())
        })
        .on("unsub", |_, cx, _, a| {
            cx.unsub(a[0].as_u64().unwrap_or(0))?;
            Ok(())
        })
        .on_sub_event(|_, cx, sub, name, data| {
            let mut v = json!({"t": "event", "sub": sub, "name": name, "data": data});
            if name == "delta" {
                let lat = marks_lat(data["text"].as_str().unwrap_or(""));
                if !lat.is_empty() {
                    v["lat"] = json!(lat);
                }
            }
            set(cx, v);
            Ok(())
        })
        .on_unsub(|_, cx, sub, reason| {
            set(cx, json!({"t": "unsub", "sub": sub, "reason": reason}));
            Ok(())
        })
        .on_peer(|_, cx, p| {
            set(cx, json!({"t": "peer", "id": p.id, "state": p.state}));
            Ok(())
        })
        .run();
}
