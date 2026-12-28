//! SSH 插件的测试角色 `sshcons`：当终端用，`uses = ["ssh.shell"]`。
//! 看到的都写成 `set`（`got`）回去，测试用主程序打成 `MSG … {"name":"got","value":{…}}`。
//! - `open [标签, 参数]`：不等的 `call_to_conn_then`（`finyard.ssh` 的 `ssh.shell` `open`），写回 `{t:"opened", tag, ok|code, ms}`。
//!   拿到的连接起一个线程一直读，读到的字节记在这个标签下；读到结尾写回 `{t:"eof", tag, ms}`（从 `open` 算）。
//! - `want [标签, 字, 号]`：从这个标签上一次对上的地方往后找这段字（按字节），找到写回 `{t:"seen", tag, id, ms, text}`
//!   （`text` 是从上次对上到这次的那一段，最多后 600 个字），之后从这里往后找。已经到了的马上回。
//! - `type [标签, 字]`：往连接里写。`close [标签]`：两个方向都关掉、丢掉。
//! - `resize [会话号, 列, 行]`、`hosts`：调 `ssh.shell` 的方法，写回 `{t:"resize"|"hosts", ok|code}`。
//! - `on_peer` 写回 `{t:"peer", id, state}`。
use finyard_plugin::proto::PluginMsg;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Error, Sender};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const TO: &str = "finyard.ssh";
const CAP: &str = "ssh.shell";
/// 一个标签最多记这么多字节，多了丢前面的
const KEEP: usize = 4 << 20;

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

fn s(a: &[Value], i: usize) -> String {
    a.get(i).and_then(Value::as_str).unwrap_or("").to_string()
}

#[derive(Default)]
struct Term {
    w: Option<UnixStream>,
    bytes: Vec<u8>,
    /// 上一次对上的地方
    cursor: usize,
    wants: Vec<(Vec<u8>, u64)>,
    t0: Option<Instant>,
}

type Terms = Arc<Mutex<HashMap<String, Term>>>;

/// 按先后核对等着的字：前一个对上了才找下一个。
fn check(tx: &Sender, tag: &str, t: &mut Term) {
    while let Some((pat, id)) = t.wants.first().cloned() {
        let hay = &t.bytes[t.cursor.min(t.bytes.len())..];
        let Some(at) = hay.windows(pat.len().max(1)).position(|w| w == pat.as_slice()) else {
            return;
        };
        let end = t.cursor + at + pat.len();
        let text = String::from_utf8_lossy(&t.bytes[t.cursor..end]).into_owned();
        let tail: String = text.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
        let ms = t.t0.map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1e3);
        set(tx, json!({"t": "seen", "tag": tag, "id": id, "ms": ms, "text": tail}));
        t.cursor = end;
        t.wants.remove(0);
    }
}

fn reader(tx: Sender, terms: Terms, tag: String, mut r: UnixStream) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = r.read(&mut buf).unwrap_or(0);
            let mut all = terms.lock().expect("终端表");
            let Some(t) = all.get_mut(&tag) else { return };
            if n == 0 {
                let ms = t.t0.map_or(0.0, |t0| t0.elapsed().as_secs_f64() * 1e3);
                set(&tx, json!({"t": "eof", "tag": tag, "ms": ms}));
                return;
            }
            t.bytes.extend_from_slice(&buf[..n]);
            if t.bytes.len() > KEEP {
                let cut = t.bytes.len() - KEEP;
                t.bytes.drain(..cut);
                t.cursor = t.cursor.saturating_sub(cut);
            }
            check(&tx, &tag, t);
        }
    });
}

pub fn sshcons() {
    let terms: Terms = Arc::default();
    App::new(terms)
        .on("open", |terms, cx, _, a| {
            let (tag, args, t0) = (s(a, 0), a.get(1).cloned().unwrap_or(json!({})), Instant::now());
            terms.lock().expect("终端表").insert(
                tag.clone(),
                Term {
                    t0: Some(t0),
                    ..Term::default()
                },
            );
            cx.call_to_conn_then(TO, CAP, "open", &args, move |terms, cx, r| {
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                match r {
                    Ok((v, fd)) => {
                        let c = UnixStream::from(fd);
                        let w = c.try_clone().ok();
                        if let Some(t) = terms.lock().expect("终端表").get_mut(&tag) {
                            t.w = w;
                        }
                        set(cx, json!({"t": "opened", "tag": tag, "ok": v, "ms": ms}));
                        reader((**cx).clone(), terms.clone(), tag, c);
                    }
                    Err(e) => set(cx, json!({"t": "opened", "tag": tag, "code": code_of(&e), "ms": ms})),
                }
                Ok(())
            })?;
            Ok(())
        })
        .on("want", |terms, cx, _, a| {
            let (tag, pat, id) = (s(a, 0), s(a, 1), a.get(2).and_then(Value::as_u64).unwrap_or(0));
            if let Some(t) = terms.lock().expect("终端表").get_mut(&tag) {
                t.wants.push((pat.into_bytes(), id));
                check(cx, &tag, t);
            }
            Ok(())
        })
        .on("type", |terms, _, _, a| {
            let (tag, text) = (s(a, 0), s(a, 1));
            if let Some(w) = terms.lock().expect("终端表").get_mut(&tag).and_then(|t| t.w.as_mut()) {
                let _ = w.write_all(text.as_bytes());
            }
            Ok(())
        })
        .on("close", |terms, _, _, a| {
            if let Some(w) = terms.lock().expect("终端表").get_mut(&s(a, 0)).and_then(|t| t.w.take()) {
                let _ = w.shutdown(Shutdown::Both);
            }
            Ok(())
        })
        .on("resize", |_, cx, _, a| {
            let args = json!({"session": s(a, 0), "cols": a.get(1), "rows": a.get(2)});
            cx.call_to_then(TO, CAP, "resize", args, |_, cx, r| {
                match r {
                    Ok(v) => set(cx, json!({"t": "resize", "ok": v})),
                    Err(e) => set(cx, json!({"t": "resize", "code": code_of(&e)})),
                }
                Ok(())
            })?;
            Ok(())
        })
        .on("hosts", |_, cx, _, _| {
            cx.call_to_then(TO, CAP, "hosts", json!({}), |_, cx, r| {
                match r {
                    Ok(v) => set(cx, json!({"t": "hosts", "ok": v})),
                    Err(e) => set(cx, json!({"t": "hosts", "code": code_of(&e)})),
                }
                Ok(())
            })?;
            Ok(())
        })
        .on_peer(|_, cx, p| {
            set(cx, json!({"t": "peer", "id": p.id, "state": p.state}));
            Ok(())
        })
        .run();
}
