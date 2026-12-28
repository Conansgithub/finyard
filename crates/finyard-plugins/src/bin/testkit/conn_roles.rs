//! 转交连接的一对测试角色。都用小库，看到的写成 `set`（`got`）回去。
//! - `connprov`：提供 `test.conn`。收到 `serve` 写回 `{t:"serve", id, conn, from_gen}`。带连接的照 `mode` 办：
//!   `ok`（默认）回 `{}`；`err` 回 `err` 码 `nope`；`none` 收下不回（之后 `answer [号]` 再回 `ok`）；`notake` 不拿连接、回 `ok`。
//!   拿了连接的：起一个线程一直读，读到结尾写回 `{t:"eof", id, n, sum}`；`args.send` 写了字节数的，同时往里写这么多再关写的一头。
//!   回调 `mode [名字]`、`answer [号]`、`child`（起一个子进程，写回它开着的描述符 `{t:"child", fds}`）、
//!   `serving [号]`（小库还把这个号记成在等回没有，写回 `{t:"serving", id, on}`）。带参数 `dropserve`：通道上来的 `serve` 一律丢掉。
//! - `conncons`：回调 `open [to, 参数, 发几字节]`：同步 `call_to_conn`，写回 `{t:"opened", ok|code, ms}`；拿到连接起一个线程，
//!   写这么多字节再关写的一头，同时读到结尾，写回 `{t:"eof", n, sum, ms}`（从调用开始算）。
//!   `then [to, 参数]`：不等的 `call_to_conn_then`，写回 `{t:"then", ok|code}`，拿到的连接一直读到结尾再写回 `eof`。
//!   `hold [to, 参数]`：同 `then`，拿到的连接留着不读不关（交付以后杀掉另一边用）。
//!   `calls [to, 个数]`：连着发不等的普通 `call_to_then`（`test.conn` 的 `plain`），写回每个的结果，看名额放没放。
//!   `late [to, 超时毫秒]`：在别的线程上同步 `call_to_conn_timeout`，写回 `{t:"late", ok|code}`（迟到的回包用）。
//!   `child`：同上。`on_peer` 写回 `{t:"peer", id, state}`。
//!   带参数 `dropreply`：装测试钩子，通道上来的回包一律丢掉（`b_conn_lost_reply`）。
use finyard_plugin::proto::{CallError, PluginMsg};
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Error, Sender, Serve};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

const CAP: &str = "test.conn";

fn set(tx: &Sender, v: Value) {
    let _ = tx.send(&PluginMsg::Set {
        view: 1,
        name: "got".into(),
        value: v,
    });
}

fn code_of(e: &Error) -> String {
    match e {
        Error::Remote(c) => c.code.clone(),
        e => format!("local:{e:?}"),
    }
}

/// 第 `i` 个字节（两边约定的图样，按位置算，传错位、少了、多了校验和都对不上）。
fn byte(i: u64) -> u8 {
    (i.wrapping_mul(2654435761) >> 13) as u8
}

/// 按图样写 `n` 个字节，再关写的一头。
fn write_pattern(mut s: &UnixStream, n: u64) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut i = 0;
    while i < n {
        let k = (n - i).min(buf.len() as u64) as usize;
        for (j, b) in buf[..k].iter_mut().enumerate() {
            *b = byte(i + j as u64);
        }
        if s.write_all(&buf[..k]).is_err() {
            break;
        }
        i += k as u64;
    }
    let _ = s.shutdown(std::net::Shutdown::Write);
}

/// 读到结尾：（字节数，和图样对上没有）。
fn read_all(mut s: &UnixStream) -> (u64, bool) {
    let (mut n, mut same) = (0u64, true);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return (n, same),
            Ok(k) => {
                same &= buf[..k].iter().enumerate().all(|(j, b)| *b == byte(n + j as u64));
                n += k as u64;
            }
        }
    }
}

/// 两个方向一起：写 `send` 个字节，读到结尾，写回 `eof`。
fn pump(tx: Sender, fd: OwnedFd, send: u64, tag: Value, t0: Instant) {
    std::thread::spawn(move || {
        let s = Arc::new(UnixStream::from(fd));
        let w = (send > 0).then(|| {
            let s = s.clone();
            std::thread::spawn(move || write_pattern(&s, send))
        });
        let (n, same) = read_all(&s);
        if let Some(w) = w {
            let _ = w.join();
        }
        set(
            &tx,
            json!({"t": "eof", "tag": tag, "n": n, "same": same, "ms": t0.elapsed().as_secs_f64() * 1e3}),
        );
    });
}

fn child(tx: &Sender) {
    let o = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("fdlist")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let fds = o.map_or_else(|e| format!("起不来：{e}"), |o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    set(tx, json!({"t": "child", "fds": fds}));
}

pub fn connprov(args: &[String]) {
    if args.iter().any(|a| a == "dropserve") {
        finyard_plugin::test_chan_drop_serve();
    }
    let mode = Rc::new(RefCell::new("ok".to_string()));
    let m2 = mode.clone();
    App::new(())
        .on("mode", move |_, _, _, a| {
            *m2.borrow_mut() = a[0].as_str().unwrap_or("ok").into();
            Ok(())
        })
        .on("answer", |_, cx, _, a| {
            let id = a[0].as_u64().unwrap_or(0);
            let r = cx.served(id, Ok(json!({})));
            set(cx, json!({"t": "answered", "id": id, "r": format!("{r:?}")}));
            Ok(())
        })
        .on("child", |_, cx, _, _| {
            child(cx);
            Ok(())
        })
        .on("serving", |_, cx, _, a| {
            let id = a[0].as_u64().unwrap_or(0);
            set(cx, json!({"t": "serving", "id": id, "on": finyard_plugin::test_serving(cx, id)}));
            Ok(())
        })
        .serve(CAP, move |_, cx, req| {
            let tx: Sender = (**cx).clone();
            set(
                &tx,
                json!({"t": "serve", "id": req.id, "method": req.method, "conn": req.conn, "from_gen": req.from_gen}),
            );
            if !req.conn {
                return Serve::Now(Ok(json!({})));
            }
            let m = mode.borrow().clone();
            if m != "notake"
                && let Some(fd) = cx.take_fd()
            {
                pump(tx, fd, req.args["send"].as_u64().unwrap_or(0), json!(req.id), Instant::now());
            }
            match m.as_str() {
                "err" => Serve::Now(Err(CallError {
                    code: "nope".into(),
                    text: Some("测试：不给".into()),
                })),
                "none" => Serve::Later,
                _ => Serve::Now(Ok(json!({"session": format!("s{}", req.id)}))),
            }
        })
        .run();
}

pub fn conncons(args: &[String]) {
    if args.iter().any(|a| a == "dropreply") {
        finyard_plugin::test_chan_drop_reply();
    }
    let held: Rc<RefCell<Vec<OwnedFd>>> = Rc::default();
    let held2 = held.clone();
    App::new(())
        .on("open", |_, cx, _, a| {
            let t0 = Instant::now();
            let send = a.get(2).and_then(Value::as_u64).unwrap_or(0);
            match cx.call_to_conn(a[0].as_str().unwrap_or(""), CAP, "open", &a[1]) {
                Ok((v, fd)) => {
                    set(cx, json!({"t": "opened", "ok": v, "ms": t0.elapsed().as_secs_f64() * 1e3}));
                    pump((**cx).clone(), fd, send, json!("open"), t0);
                }
                Err(e) => set(cx, json!({"t": "opened", "code": code_of(&e), "ms": t0.elapsed().as_secs_f64() * 1e3})),
            }
            Ok(())
        })
        .on("then", |_, cx, _, a| {
            let t0 = Instant::now();
            cx.call_to_conn_then(a[0].as_str().unwrap_or(""), CAP, "open", &a[1], move |_, cx, r| {
                match r {
                    Ok((v, fd)) => {
                        set(cx, json!({"t": "then", "ok": v}));
                        pump((**cx).clone(), fd, 0, json!("then"), t0);
                    }
                    Err(e) => set(cx, json!({"t": "then", "code": code_of(&e)})),
                }
                Ok(())
            })?;
            Ok(())
        })
        .on("hold", move |_, cx, _, a| {
            let held = held2.clone();
            cx.call_to_conn_then(a[0].as_str().unwrap_or(""), CAP, "open", &a[1], move |_, cx, r| {
                match r {
                    Ok((v, fd)) => {
                        held.borrow_mut().push(fd);
                        set(cx, json!({"t": "held", "ok": v}));
                    }
                    Err(e) => set(cx, json!({"t": "held", "code": code_of(&e)})),
                }
                Ok(())
            })?;
            Ok(())
        })
        .on("calls", |_, cx, _, a| {
            for i in 0..a[1].as_u64().unwrap_or(1) {
                cx.call_to_then(a[0].as_str().unwrap_or(""), CAP, "plain", json!({}), move |_, cx, r| {
                    match r {
                        Ok(_) => set(cx, json!({"t": "plain", "i": i, "ok": true})),
                        Err(e) => set(cx, json!({"t": "plain", "i": i, "code": code_of(&e)})),
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })
        .on("child", |_, cx, _, _| {
            child(cx);
            Ok(())
        })
        .on("late", |_, cx, _, a| {
            let tx: Sender = (**cx).clone();
            let (to, ms) = (a[0].as_str().unwrap_or("").to_string(), a[1].as_u64().unwrap_or(1000));
            std::thread::spawn(move || {
                let r = tx.call_to_conn_timeout(&to, CAP, "open", json!({}), std::time::Duration::from_millis(ms));
                match r {
                    Ok((v, _fd)) => set(&tx, json!({"t": "late", "ok": v})),
                    Err(e) => set(&tx, json!({"t": "late", "code": code_of(&e)})),
                }
            });
            Ok(())
        })
        .on_peer(|_, cx, p| {
            set(cx, json!({"t": "peer", "id": p.id, "state": p.state}));
            Ok(())
        })
        .run();
    drop(held);
}
