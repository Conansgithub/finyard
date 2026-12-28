//! 假的主程序：起 `testkit`，隔着管道和它说话，核对小库守住了的每一条。
//! 每一步等待都有时限，到点就失败；进程在 `Drop` 里杀掉并回收。

use finyard_plugin::proto::{HostMsg, Limits};
use finyard_plugin::serde_json::{self, Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(5);

struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Receiver<(Instant, String)>,
    err: Receiver<String>,
}

fn lines(r: impl std::io::Read + Send + 'static) -> Receiver<(Instant, String)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for l in BufReader::new(r).lines() {
            let Ok(l) = l else { break };
            if tx.send((Instant::now(), l)).is_err() {
                break;
            }
        }
    });
    rx
}

impl Host {
    fn spawn() -> Host {
        Host::spawn_with(&[], None, None)
    }

    /// `fd3`：放到插件的 3 号（不带「执行时关闭」）；`chan`：设不设 `FINYARD_CHAN`，设成什么。
    fn spawn_with(args: &[&str], fd3: Option<OwnedFd>, chan: Option<&str>) -> Host {
        let mut c = Command::new(env!("CARGO_BIN_EXE_testkit"));
        c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(v) = chan {
            c.env("FINYARD_CHAN", v);
        }
        if let Some(fd) = &fd3 {
            let raw = fd.as_raw_fd();
            // SAFETY: fork 之后 exec 之前只调 dup2、fcntl。
            unsafe {
                c.pre_exec(move || {
                    let r = if raw == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(raw, 3) };
                    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
                });
            }
        }
        let mut child = c.spawn().unwrap();
        drop(fd3);
        let out = lines(child.stdout.take().unwrap());
        let errs = lines(child.stderr.take().unwrap());
        let (tx, err) = channel();
        std::thread::spawn(move || {
            for (_, l) in errs {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Host {
            stdin: child.stdin.take(),
            child,
            out,
            err,
        }
    }

    fn send(&mut self, v: Value) {
        let mut l = v.to_string();
        l.push('\n');
        self.stdin.as_mut().unwrap().write_all(l.as_bytes()).unwrap();
    }

    fn hello(protocol: u32) -> Value {
        let theme = json!({"desk": "#E2DED4", "dark": false}).as_object().unwrap().clone();
        let h = HostMsg::Hello {
            protocol,
            host: "0.1.0".into(),
            plugin_id: "finyard.testkit".into(),
            limits: Limits::DEFAULT,
            theme,
        };
        serde_json::to_value(h).unwrap()
    }

    /// 下一行，解析成 JSON。到点没有就失败。
    fn recv_at(&self, t: Duration) -> (Instant, Value) {
        let (at, l) = self.out.recv_timeout(t).unwrap_or_else(|e| panic!("{t:?} 内没收到插件的消息：{e}"));
        (at, serde_json::from_str(&l).unwrap_or_else(|e| panic!("协议管道里有一行不是 JSON：{l:?}：{e}")))
    }

    fn recv(&self) -> Value {
        self.recv_at(T).1
    }

    /// 一直收到某个属性的 `set`，返回它的值。中间的别的消息丢掉。
    fn wait_set(&self, name: &str) -> Value {
        let end = Instant::now() + T;
        loop {
            let v = self.recv_at(end.saturating_duration_since(Instant::now())).1;
            if v["t"] == "set" && v["name"] == name {
                return v["value"].clone();
            }
        }
    }

    fn nothing_for(&self, t: Duration) {
        if let Ok((_, l)) = self.out.recv_timeout(t) {
            panic!("不该收到任何东西，收到了：{}", &l[..l.len().min(200)]);
        }
    }

    fn handshake(&mut self) {
        self.send(Host::hello(1));
        let v = self.recv_at(Duration::from_millis(1500)).1;
        assert_eq!(v, json!({"t": "hello", "protocol": 1, "sdk": "finyard-plugin 0.1.0"}));
    }

    /// 握手并开一个视图，等它的 `view_ready`。
    fn open(&mut self, view: u64) {
        self.send(json!({"t": "view_open", "view": view, "w": 600, "h": 400}));
        assert_eq!(self.recv(), json!({"t": "view_ready", "view": view}));
    }

    fn cb(&mut self, view: u64, name: &str, args: Value) {
        self.send(json!({"t": "cb", "view": view, "name": name, "args": args}));
    }

    fn wait_exit(&mut self, t: Duration) -> Option<ExitStatus> {
        let end = Instant::now() + t;
        while Instant::now() < end {
            if let Some(s) = self.child.try_wait().unwrap() {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn stderr_line(&self, starts: &str) -> String {
        let end = Instant::now() + T;
        loop {
            let l = self.err.recv_timeout(end.saturating_duration_since(Instant::now())).expect("标准错误里没等到");
            if l.starts_with(starts) {
                return l;
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ready() -> Host {
    let mut h = Host::spawn();
    h.handshake();
    h.open(7);
    h
}

#[test]
fn handshake_in_time() {
    let mut h = Host::spawn();
    let t0 = Instant::now();
    h.handshake();
    eprintln!("握手用了 {:?}", t0.elapsed());
}

#[test]
fn wrong_version_answers_then_exits() {
    let mut h = Host::spawn();
    h.send(Host::hello(2));
    assert_eq!(
        h.recv_at(Duration::from_millis(1500)).1,
        json!({"t": "hello", "protocol": 1, "sdk": "finyard-plugin 0.1.0"})
    );
    let st = h.wait_exit(Duration::from_secs(1)).expect("版本不对，1 秒内没退出");
    assert_eq!(st.code(), Some(1));
}

#[test]
fn println_goes_to_stderr() {
    let mut h = ready();
    h.cb(7, "print", json!([]));
    // 协议管道里下一条就是 `printed`，没有 STDOUT-MARK。
    assert_eq!(h.recv(), json!({"t": "set", "view": 7, "name": "printed", "value": true}));
    assert_eq!(h.stderr_line("STDOUT-MARK"), "STDOUT-MARK");
}

#[test]
fn two_threads_lines_stay_whole() {
    let mut h = ready();
    h.cb(7, "flood", json!([]));
    let mut seen = [0u32; 2];
    loop {
        let v = h.recv(); // 每一行都能解析成 JSON，否则 recv 失败
        if v["name"] == "flood_done" {
            break;
        }
        assert_eq!(v["name"], "flood");
        let t = v["value"]["t"].as_u64().unwrap() as usize;
        assert_eq!(v["value"]["i"], seen[t]); // 同一个线程的按顺序到
        assert_eq!(v["value"]["pad"].as_str().unwrap().len(), 200);
        seen[t] += 1;
    }
    assert_eq!(seen, [1000, 1000]);
}

#[test]
fn proto_fds_cloexec_and_child_sees_only_012() {
    let mut h = ready();
    h.cb(7, "fds", json!([]));
    let v = h.wait_set("fds");
    assert_eq!(v["cloexec"], json!([true, true]), "{v}");
    assert!(v["fds"][0].as_i64().unwrap() > 2 && v["fds"][1].as_i64().unwrap() > 2, "{v}");
    assert_eq!(v["child_exit"], 0);
    // 子进程写在它的标准输出上，到的是插件的标准错误。
    assert_eq!(h.stderr_line("FDS "), "FDS open=[0, 1, 2] null0=true err1=true err2=true");
}

#[test]
fn pong_after_handler_returns() {
    let mut h = ready();
    h.cb(7, "sleep", json!([]));
    let t0 = Instant::now();
    h.send(json!({"t": "ping", "n": 42}));
    assert_eq!(h.recv(), json!({"t": "set", "view": 7, "name": "slept", "value": true}));
    let (at, v) = h.recv_at(T);
    assert_eq!(v, json!({"t": "pong", "n": 42}));
    let ms = at.duration_since(t0).as_millis();
    eprintln!("pong 在 ping 之后 {ms} 毫秒到");
    assert!(ms >= 480, "{ms}");
}

#[test]
fn views_and_callbacks() {
    let mut h = ready();
    h.open(8);
    h.cb(7, "fill", json!([]));
    let mut got: Vec<Value> = (0..8).map(|_| h.recv()).collect();
    got.sort_by_key(|v| v["view"].as_u64());
    let want = |v: u64| {
        vec![
            json!({"t": "set", "view": v, "name": "title", "value": format!("v{v}")}),
            json!({"t": "list", "view": v, "name": "rows", "reset": [{"v": v, "i": 0}, {"v": v, "i": 1}]}),
            json!({"t": "list", "view": v, "name": "rows", "row": 1, "value": {"v": v, "i": 9}}),
            json!({"t": "set", "view": v, "name": "all", "value": "x"}),
        ]
    };
    let mut expect = want(7);
    expect.extend(want(8));
    assert_eq!(got, expect);
    // cb 到对的处理函数：add-one 写 count，不是别的。
    h.cb(8, "add-one", json!([5]));
    assert_eq!(h.recv(), json!({"t": "set", "view": 8, "name": "count", "value": 5}));
    h.send(json!({"t": "view_close", "view": 8}));
    h.cb(7, "send-to", json!([8]));
    assert_eq!(h.recv(), json!({"t": "set", "view": 7, "name": "result", "value": "Err(ViewClosed(8))"}));
}

#[test]
fn over_limit_refused_on_the_spot() {
    let mut h = ready();
    h.cb(7, "big", json!([]));
    let v = h.recv(); // 下一条就是结果：超限的一条都没发出来
    assert_eq!(v["name"], "big_result");
    let r: Vec<&str> = v["value"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert_eq!(
        r,
        [
            "Err(ValueTooLarge { bytes: 1100002, max: 1024000 })",
            "Err(TooManyRows { rows: 2001, max: 2000 })",
            "Err(LineTooLong { bytes: 1100040, max: 1048576 })",
            "Err(TooManyRows { rows: 2001, max: 2000 })",
        ]
    );
    h.nothing_for(Duration::from_millis(200));
}

/// 收下一条 `call`，返回它的 `id`。
fn take_call(h: &Host) -> (Instant, u64) {
    let (at, v) = h.recv_at(T);
    assert_eq!(v["t"], "call", "{v}");
    assert_eq!((&v["cap"], &v["method"], &v["args"]), (&json!("host.plugins"), &json!("list"), &json!({})));
    (at, v["id"].as_u64().unwrap())
}

#[test]
fn call_ok_timeout_and_late_reply() {
    let mut h = ready();
    // 正常回包。
    h.cb(7, "call", json!([]));
    let (_, id) = take_call(&h);
    h.send(json!({"t": "reply", "id": id, "ok": ["a"]}));
    assert_eq!(h.wait_set("call")["r"], r#"Ok(Array [String("a")])"#);
    // 错误回包。
    h.cb(7, "call", json!([]));
    let (_, id) = take_call(&h);
    h.send(json!({"t": "reply", "id": id, "err": {"code": "denied", "text": "不给"}}));
    assert_eq!(h.wait_set("call")["r"], r#"Err(Remote(CallError { code: "denied", text: Some("不给") }))"#);
    // 2 秒超时，不回。
    h.cb(7, "call", json!([2]));
    let (at, late) = take_call(&h);
    let (done, v) = h.recv_at(T);
    let ms = done.duration_since(at).as_millis() as i64;
    eprintln!("超时：假主程序量 {ms} 毫秒，插件自己量 {} 毫秒", v["value"]["ms"]);
    assert_eq!(v["value"]["r"], "Err(Timeout)");
    assert!((ms - 2000).abs() <= 200, "{ms}");
    // 迟到的回包丢掉，下一个 call 拿到自己的。
    h.send(json!({"t": "reply", "id": late, "ok": "late"}));
    h.cb(7, "call", json!([]));
    let (_, id) = take_call(&h);
    assert_ne!(id, late);
    h.send(json!({"t": "reply", "id": id, "ok": "fresh"}));
    assert_eq!(h.wait_set("call")["r"], r#"Ok(String("fresh"))"#);
}

#[test]
fn confirm_and_notify() {
    let mut h = ready();
    let ask = |h: &mut Host| {
        h.cb(7, "confirm", json!([]));
        let v = h.recv();
        let req = v["req"].clone();
        let want =
            json!({"t": "confirm", "req": req, "view": 7, "title": "删除？", "text": "删了就没了", "buttons": ["删除", "取消"], "danger": 0, "cancel": 1});
        assert_eq!(v, want);
        req
    };
    for (answer, want) in [
        (json!({"answer": 0}), "Button(0)"),
        (json!({"answer": null, "reason": "busy"}), "Busy"),
        (json!({"answer": null, "reason": "view_closed"}), "ViewClosed"),
    ] {
        let req = ask(&mut h);
        let mut m = json!({"t": "confirm_result", "req": req});
        m.as_object_mut().unwrap().extend(answer.as_object().unwrap().clone());
        h.send(m);
        assert_eq!(h.wait_set("answer"), want);
    }
    h.cb(7, "notify", json!([]));
    assert_eq!(h.recv(), json!({"t": "notify", "level": "info", "text": "已保存"}));
}

#[test]
fn exits_on_eof() {
    let mut h = ready();
    h.stdin = None;
    let st = h.wait_exit(Duration::from_secs(1)).expect("关掉管道后 1 秒内没退出");
    assert_eq!(st.code(), Some(0));
}

#[test]
fn exits_on_bye() {
    let mut h = ready();
    h.send(json!({"t": "bye"}));
    let st = h.wait_exit(Duration::from_secs(1)).expect("bye 后 1 秒内没退出");
    assert_eq!(st.code(), Some(0));
}

#[test]
fn unknown_message_ignored() {
    let mut h = ready();
    h.send(json!({"t": "made_up", "x": 1}));
    h.cb(7, "add-one", json!([1]));
    assert_eq!(h.recv(), json!({"t": "set", "view": 7, "name": "count", "value": 1}));
    assert!(h.child.try_wait().unwrap().is_none());
}

#[test]
fn call_waiting_still_pongs_and_queues_cb() {
    let mut h = ready();
    h.cb(7, "call", json!([10]));
    let (t0, id) = take_call(&h);
    h.cb(7, "add-one", json!([1])); // 等回包期间到的回调
    let mut worst = 0;
    for n in 1..=4 {
        std::thread::sleep(Duration::from_secs(1));
        let sent = Instant::now();
        h.send(json!({"t": "ping", "n": n}));
        // 下一条就是这个 pong：排着的 add-one 还没处理。
        let (at, v) = h.recv_at(Duration::from_millis(500));
        assert_eq!(v, json!({"t": "pong", "n": n}));
        worst = worst.max(at.duration_since(sent).as_millis());
    }
    eprintln!("等 call 的 4 秒里，pong 最慢 {worst} 毫秒");
    assert!(worst <= 200, "{worst}");
    assert!(t0.elapsed() >= Duration::from_secs(4));
    h.send(json!({"t": "reply", "id": id, "ok": "slow"}));
    assert_eq!(h.recv()["value"]["r"], r#"Ok(String("slow"))"#);
    assert_eq!(h.recv(), json!({"t": "set", "view": 7, "name": "count", "value": 1}));
}

#[test]
fn eof_wakes_waiting_calls() {
    // 主循环里的 call 和别的线程上的 call，都是 10 秒超时。
    for (name, args) in [("call", json!([10])), ("call-thread", json!([]))] {
        let mut h = ready();
        h.cb(7, name, args);
        take_call(&h);
        let t0 = Instant::now();
        h.stdin = None;
        assert_eq!(h.stderr_line("CALL "), "CALL Err(Closed)", "{name}");
        let st = h.wait_exit(Duration::from_secs(1)).expect("1 秒内没退出");
        eprintln!("{name}：关管道后 {:?} 退出", t0.elapsed());
        assert_eq!(st.code(), Some(0));
    }
}

// ---- 递描述符的通道----

/// 读端在 `t` 内读到结尾（写端都关了）、中间没读到东西。
fn eof_within(r: &mut std::io::PipeReader, t: Duration) -> bool {
    // SAFETY: 设非阻塞再读。
    unsafe {
        let fl = libc::fcntl(r.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(r.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    let end = Instant::now() + t;
    let mut b = [0u8; 64];
    while Instant::now() < end {
        match r.read(&mut b) {
            Ok(0) => return true,
            Ok(_) => return false,
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    false
}

fn serve_msg(id: u64) -> Vec<u8> {
    json!({"t": "serve", "id": id, "from": "test", "cap": "test.fd", "method": "w", "args": {}})
        .to_string()
        .into_bytes()
}

/// `v_chan_old`：没有 FINYARD_CHAN、3 号空着：小库不认通道，照常握手、处理标准输入来的消息（没带描述符的 `serve` 回错）。
#[test]
fn chan_old_no_env() {
    let mut h = Host::spawn_with(&["fdrecv"], None, None);
    h.handshake();
    h.send(json!({"t": "serve", "id": 3, "from": "test", "cap": "test.fd", "method": "w", "args": {}}));
    let v = h.recv();
    assert_eq!(v["t"], "served", "{v}");
    assert_eq!(v["err"]["code"], "bad_args", "{v}");
}

/// FINYARD_CHAN=3、可是 3 号是个管道：小库写一行日志、关掉 3 号、当没有通道，照常握手。
#[test]
fn chan_bad_fd3() {
    let (mut r, w) = std::io::pipe().unwrap();
    let mut h = Host::spawn_with(&["fdrecv"], Some(w.into()), Some("3"));
    h.handshake();
    assert!(h.stderr_line("finyard-plugin：FINYARD_CHAN 不对").contains("当没有通道"));
    assert!(eof_within(&mut r, Duration::from_secs(1)), "小库没关掉 3 号");
}

/// `v_chan_eof`：有通道、通道上什么都没有时关掉标准输入：插件 1 秒内退出。
#[test]
fn chan_eof() {
    let (_host, plug) = finyard_plugin::chan::pair().unwrap();
    let mut h = Host::spawn_with(&["fdrecv"], Some(plug), Some("3"));
    h.handshake();
    let t0 = Instant::now();
    h.stdin = None;
    let st = h.wait_exit(Duration::from_secs(1));
    assert!(st.is_some_and(|s| s.success()), "1 秒内没退出：{st:?}");
    eprintln!("关掉标准输入到退出 {:?}", t0.elapsed());
}

/// 开工时处理（3a）：主循环在同步调用里等着，通道上排满 16 个描述符（第 17 个当场丢），这时结束（`bye`、标准输入结束各一回）：
/// 同步调用回「断了」，排着的描述符都关了、一个都没被处理，插件 1 秒内退出。
#[test]
fn chan_end_while_call_waits() {
    for bye in [true, false] {
        let (host, plug) = finyard_plugin::chan::pair().unwrap();
        let mut h = Host::spawn_with(&["fdrecv"], Some(plug), Some("3"));
        h.handshake();
        h.cb(1, "callwait", json!([]));
        let call = h.recv();
        assert_eq!(call["t"], "call", "{call}");
        let mut ends = vec![];
        for i in 0..17 {
            let (r, w) = std::io::pipe().unwrap();
            finyard_plugin::chan::send(host.as_fd(), &serve_msg(100 + i), w.as_fd()).unwrap();
            ends.push(r);
        }
        assert!(eof_within(&mut ends[16], Duration::from_secs(1)), "排不下的第 17 个没当场关");
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        if bye {
            h.send(json!({"t": "bye"}));
        } else {
            h.stdin = None;
        }
        assert_eq!(h.stderr_line("CALLWAIT "), "CALLWAIT Err(Closed)");
        let st = h.wait_exit(Duration::from_secs(1));
        assert!(st.is_some_and(|s| s.success()), "bye={bye}：1 秒内没退出：{st:?}");
        eprintln!("bye={bye}：结束到退出 {:?}", t0.elapsed());
        for (i, r) in ends.iter_mut().enumerate().take(16) {
            assert!(eof_within(r, Duration::from_secs(1)), "bye={bye}：第 {i} 个没关，或者被处理了");
        }
    }
}
