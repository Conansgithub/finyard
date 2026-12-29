//! 插件的可执行文件，经标准输入输出走真的插件协议：握手、`serve`、订阅、`bye`；清单过不过；常驻内存。
//! 内存的数打在输出里：`cargo test --release -p finyard-acp --test plugin -- --nocapture`。
mod common;
#[path = "../../finyard-freehand/tests/common/server.rs"]
mod server;
use common::*;
use finyard_core::procinfo::footprint;
use finyard_freehand::wire::Proto;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

struct Plugin {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    dir: PathBuf,
    next: u64,
    /// 收到的 `emit`、`call`
    seen: Vec<Value>,
}

impl Plugin {
    fn new(name: &str) -> Plugin {
        Self::with(name, fake())
    }

    /// 像核心那样起它：自己一组、同样的环境变量、标准错误进日志文件、先发 `hello`。
    /// 在隔离数据目录的 `agents.json` 里显式注册模拟代理 `fake-acp` 并设为默认，同时清空 `PATH` 隔离宿主机已装 CLI。
    fn with(name: &str, agent: PathBuf) -> Plugin {
        let dir = tmp(name);
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let agents_cfg = json!({
            "default_backend": "fake-acp",
            "agents": [{
                "id": "fake-acp",
                "name": "Fake ACP",
                "command": agent,
                "args": ["--fake-state", dir.join("state"), "--fake-log", dir.join("fake.log")]
            }]
        });
        std::fs::write(data.join("agents.json"), agents_cfg.to_string()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_finyard-acp"));
        cmd.env("FINYARD_PLUGIN_ID", "finyard.acp")
            .env("FINYARD_PLUGIN_DIR", &dir)
            .env("FINYARD_DATA_DIR", &data)
            .env("FINYARD_PROTOCOL", "1")
            // 隔离宿主机 PATH，且不等本机登录 shell 启动脚本
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "")
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(dir.join("plugin.log")).unwrap())
            .process_group(0);
        let mut child = finyard_acp::proc::alone(|| cmd.spawn()).unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for l in out.lines().map_while(Result::ok) {
                let v = serde_json::from_str(&l).unwrap_or_else(|_| panic!("不是协议的一行：{l}"));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut p = Plugin {
            stdin: child.stdin.take(),
            child,
            rx,
            dir,
            next: 100,
            seen: vec![],
        };
        p.write(json!({"t": "hello", "protocol": 1, "host": "0.1.0", "plugin_id": "finyard.acp", "limits": {}, "theme": {"dark": false}}));
        let hello = p.rx.recv_timeout(Duration::from_millis(1500)).expect("1.5 秒内没握手");
        assert_eq!((&hello["t"], &hello["protocol"]), (&json!("hello"), &json!(1)));
        p
    }

    fn write(&mut self, v: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{v}").unwrap();
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn serve(&mut self, method: &str, args: Value, sub: bool) -> Value {
        self.next += 1;
        let id = self.next;
        self.write(json!({"t": "serve", "id": id, "from": "test.ui", "cap": "agent", "method": method, "args": args, "sub": sub}));
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let v = self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("{method} 没回"));
            if v["t"] == "served" && v["id"] == id {
                assert!(v.get("err").is_none_or(Value::is_null), "{method}：{v}");
                return v["ok"].clone();
            }
            self.note(v);
        }
    }

    /// 记下别的消息；它调核心的，每个方法头一次回「还没准备好」，之后都回好。
    fn note(&mut self, v: Value) {
        if v["t"] == "call" {
            let first = self.calls(v["method"].as_str().unwrap()).is_empty();
            self.write(if first {
                json!({"t": "reply", "id": v["id"], "err": {"code": "not_ready", "text": ""}})
            } else {
                json!({"t": "reply", "id": v["id"], "ok": {}})
            });
        }
        self.seen.push(v);
    }

    /// 它这样调过核心的参数。
    fn calls(&self, method: &str) -> Vec<&Value> {
        self.seen
            .iter()
            .filter(|v| v["t"] == "call" && v["method"] == method)
            .map(|v| &v["args"])
            .collect()
    }

    /// 等到每个会话都是这个状态。
    fn wait_all(&mut self, state5: &str, n: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let l = self.serve("list", json!({}), false);
            if l["list"].as_array().unwrap().iter().filter(|s| s["state_5"] == state5).count() == n {
                return;
            }
            assert!(Instant::now() < end, "没等到 {n} 个 {state5}：{l:#}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn mem(&self) -> f64 {
        footprint(self.pid()).unwrap() as f64 / (1 << 20) as f64
    }

    fn start(&mut self, text: &str, extra: Value) -> String {
        let mut a = json!({"cwd": self.dir.join("work"), "text": text});
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.serve("start", a, false)["conv"].as_str().unwrap().to_string()
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for p in pids_with(&self.dir.display().to_string()) {
            finyard_core::reap::sig(p, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 核心收插件的样子：`bye`，1 秒后整组 `SIGTERM`。代理有的在跑、有的不理 `SIGTERM`、有的丢了 `setsid` 的后代：
/// 核心强杀（2 秒）之前全部收完，一个不剩，插件最后自己退。
#[test]
fn bye_leaves_no_orphans() {
    let mut p = Plugin::new("bye");
    let a = p.start("fake:bgleak 300", json!({}));
    p.start("fake:hang", json!({}));
    let c = p.start("fake:termignore", json!({}));
    p.wait_all("idle", 2);
    p.serve("send", json!({"conv": a, "text": "fake:hang"}), false);
    p.serve("send", json!({"conv": c, "text": "fake:bgleak 300"}), false);
    p.wait_all("working", 2);
    p.wait_all("idle", 1);
    let dir = p.dir.display().to_string();
    let agents: Vec<i32> = pids_with(&dir).into_iter().filter(|x| *x != p.pid()).collect();
    let bg: Vec<i32> = std::fs::read_to_string(p.dir.join("work/bg.pid"))
        .unwrap()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect();
    assert_eq!((agents.len(), bg.len()), (3, 2), "{agents:?} {bg:?}");
    assert!(agents.iter().chain(&bg).all(|x| alive(*x)));
    let t = Instant::now();
    p.write(json!({"t": "bye"}));
    let mut termed = false;
    let st = loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            break st;
        }
        if !termed && t.elapsed() >= Duration::from_secs(1) {
            termed = true;
            finyard_core::reap::sigpg(p.pid(), libc::SIGTERM);
        }
        assert!(t.elapsed() < Duration::from_secs(2), "2 秒还没退，会被核心强杀");
        std::thread::sleep(Duration::from_millis(5));
    };
    eprintln!("bye 以后 {} ms 退了：{st}", t.elapsed().as_millis());
    assert!(st.success());
    let left: Vec<i32> = agents.into_iter().chain(bg).filter(|x| alive(*x)).collect();
    assert_eq!(left, [0; 0], "留下了孤儿进程");
    let log = std::fs::read_to_string(p.dir.join("plugin.log")).unwrap();
    assert!(log.contains("代理全退了"), "{log}");
}

/// 主程序没了（管道断了）：和 `bye` 一样收光再退。
#[test]
fn closed_pipe_is_a_bye() {
    let mut p = Plugin::new("eof");
    p.start("fake:bgleak 300", json!({}));
    p.wait_all("idle", 1);
    let dir = p.dir.display().to_string();
    let bg = std::fs::read_to_string(p.dir.join("work/bg.pid")).unwrap().trim().parse().unwrap();
    p.stdin = None;
    let t = Instant::now();
    while p.child.try_wait().unwrap().is_none() {
        assert!(t.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pids_with(&dir), [0; 0]);
    assert!(!alive(bg));
}

/// 插件那一组整个被强杀：来不及收，核心也只管插件那一组。
/// 代理不理标准输入关了、又丢下父进程已经退了的后台命令，也都要没。
#[test]
fn killed_plugin_leaves_no_agents() {
    use finyard_core::reap::{Look, look, pgrp_members, sigpg};
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("killed-agent");
    let agent = dir.join("agent.sh");
    std::fs::write(
        &agent,
        format!("#!/bin/sh\n(/bin/sleep 300 >/dev/null 2>&1 &)\n{} \"$@\"\n/bin/sleep 300\n", fake().display()),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut p = Plugin::with("killed", agent.clone());
    p.start("你好", json!({}));
    p.wait_all("idle", 1);
    let pid = pids_with(&agent.display().to_string())[0];
    let Look::Found(id) = look(pid) else { panic!("代理不在") };
    assert_ne!(id.pgid, p.pid(), "代理和插件不在一组");
    assert_eq!(id.pgid, id.pid, "代理是自己那一组的组长");
    let all = pgrp_members(pid, None).unwrap();
    assert_eq!(all.len(), 3, "sh、fake-acp、后台的 sleep：{all:?}");
    sigpg(p.pid(), libc::SIGKILL);
    p.child.wait().unwrap();
    wait_gone(&all, 3000);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 经协议走一遍协调通道：令牌只到代理那里，插件的标准输出（发给核心的全部）、日志、数据目录里都没有。
/// 核心一时没准备好：`watch`、事实都过一会儿再报，报成为止，不会从此不说话。
#[test]
fn coord_token_stays_inside() {
    let secret = "nvq2.0739584216650173.VYXKPDHUOQWERMZA";
    let mut p = Plugin::new("token");
    std::fs::create_dir_all(p.dir.join("bin")).unwrap();
    let bridge = p.dir.join("bin/finyard-mcp");
    std::fs::copy("/usr/bin/true", &bridge).unwrap();
    p.serve("sessions", json!({"since": 0}), true);
    let c = p.start(
        "fake:mcpenv FINYARD_COORD_TOKEN",
        json!({"coord_env": {"token": secret, "endpoint": "unix:/tmp/x"}}),
    );
    p.serve("conv", json!({"conv": c, "since": 0}), true);
    p.wait_all("idle", 1);
    p.serve("send", json!({"conv": c, "text": "再来"}), false);
    std::thread::sleep(Duration::from_millis(300));
    p.wait_all("idle", 1);
    let h = p.serve("history", json!({"conv": c}), false);
    assert_eq!(texts(h["items"].as_array().unwrap()), ["env: 有", "echo: 再来"]);
    assert!(std::fs::read_to_string(p.dir.join("fake.log")).unwrap().contains(secret), "代理那边是收到了的");
    assert!(!p.seen.iter().any(|v| v.to_string().contains(secret)) && !h.to_string().contains(secret));
    assert!(!std::fs::read_to_string(p.dir.join("plugin.log")).unwrap().contains(secret));
    assert_eq!(dir_has(&p.dir.join("data"), secret), Vec::<PathBuf>::new());
    // 头一次没准备好的隔 250 毫秒再报
    std::thread::sleep(Duration::from_millis(600));
    p.serve("list", json!({}), false);
    let up = json!({"backends": ["fake-acp", "freehand"]});
    assert_eq!(p.calls("watch"), [&up, &up]);
    let ends: Vec<&Value> = p.calls("turn_end").iter().map(|a| &a["turn_seq"]).collect();
    assert_eq!(ends, [&json!(1), &json!(1), &json!(2)], "第一轮的报了两次，第二轮的照报");
    assert!(p.seen.iter().any(|v| v["t"] == "emit" && v["name"] == "info"));
}

/// 常驻内存：空载 ≤ 8 MB；10 个空闲会话，代理都还开着的时候、都回收了以后，各 ≤ 20 MB。
#[test]
fn memory_budget() {
    let mut p = Plugin::new("mem");
    p.serve("list", json!({}), false);
    std::thread::sleep(Duration::from_millis(500));
    let empty = p.mem();
    let convs: Vec<String> = (0..10).map(|_| p.start("fake:text 5000", json!({}))).collect();
    p.wait_all("idle", 10);
    std::thread::sleep(Duration::from_millis(1500));
    let open = p.mem();
    for c in &convs {
        p.serve("set_policy", json!({"conv": c, "idle_stop_secs": 1, "unload_secs": 1}), false);
    }
    p.wait_all("stopped", 10);
    std::thread::sleep(Duration::from_millis(2500));
    let closed = p.mem();
    let dir = p.dir.display().to_string();
    assert_eq!(pids_with(&dir), [0; 0], "代理都回收了");
    eprintln!("常驻内存：空载 {empty:.1} MB；10 个空闲会话，代理开着 {open:.1} MB，代理回收、条目卸载以后 {closed:.1} MB");
    assert!(empty <= 8.0, "空载 {empty:.1} MB");
    assert!(open <= 20.0 && closed <= 20.0, "10 个空闲会话 {open:.1} / {closed:.1} MB");
}

/// `freehand` 的命令：一个不理 `SIGTERM` 的，一个它的后代；带 `away` 的再有一个自己脱离出去的。
fn hold(p: &Plugin, server: &server::Server) {
    freehand(&p.dir.join("data"), &server.url);
    let sh = "trap '' TERM\n/bin/sleep 300 &\necho $! >> bg.pid\n\
        [ \"$1\" = away ] && { /usr/bin/perl -MPOSIX -e 'POSIX::setsid(); sleep 300' & echo $! >> bg.pid; }\n\
        echo $$ >> bg.pid\nwait\n";
    std::fs::write(p.dir.join("work/hold.sh"), sh).unwrap();
}

/// 一句话跑一次 `hold.sh`：说「后台」的放到后台，说「脱离」的带 `away`。
fn holder() -> server::Server {
    server::Server::handler(|g| {
        let m = g.json()["messages"].as_array().unwrap().last().unwrap().to_string();
        let cmd = if m.contains("脱离") { "sh hold.sh away" } else { "sh hold.sh" };
        match m.contains("跑起来") {
            true => server::run(Proto::Chat, "c1", json!({"command": cmd, "detach": m.contains("后台")})),
            false => server::say(Proto::Chat, "好"),
        }
    })
}

fn pids(p: &Plugin, n: usize) -> Vec<i32> {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let s = std::fs::read_to_string(p.dir.join("work/bg.pid")).unwrap_or_default();
        let v: Vec<i32> = s.lines().filter_map(|l| l.parse().ok()).collect();
        if v.len() >= n && s.ends_with('\n') {
            return v;
        }
        assert!(Instant::now() < end, "没跑起来：{s}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `freehand` 的命令也一样：`bye` 以后 2 秒内连后代全收完，插件自己退。
#[test]
fn bye_stops_freehand_commands() {
    let srv = holder();
    let mut p = Plugin::new("fh-bye");
    hold(&p, &srv);
    for text in ["跑起来", "后台跑起来", "脱离，跑起来"] {
        p.start(text, json!({"backend": "freehand"}));
    }
    let all = pids(&p, 7);
    assert!(all.iter().all(|x| alive(*x)), "{all:?}");
    let t = Instant::now();
    p.write(json!({"t": "bye"}));
    let st = loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            break st;
        }
        assert!(t.elapsed() < Duration::from_secs(2), "2 秒还没退，会被核心强杀");
        std::thread::sleep(Duration::from_millis(5));
    };
    eprintln!("bye 以后 {} ms 退了：{st}", t.elapsed().as_millis());
    let left: Vec<i32> = all.into_iter().filter(|x| alive(*x)).collect();
    assert_eq!((st.success(), left), (true, vec![]), "留下了孤儿进程");
}

/// 插件被强杀：守着每条命令的小进程把那一组收掉。
#[test]
fn killed_plugin_leaves_no_freehand_commands() {
    let srv = holder();
    let mut p = Plugin::new("fh-kill");
    hold(&p, &srv);
    p.start("跑起来", json!({"backend": "freehand"}));
    p.start("后台跑起来", json!({"backend": "freehand"}));
    let all = pids(&p, 4);
    assert!(all.iter().all(|x| alive(*x)), "{all:?}");
    finyard_core::reap::sigpg(p.pid(), libc::SIGKILL);
    p.child.wait().unwrap();
    wait_gone(&all, 3000);
}

/// 10 个 `freehand` 会话的常驻内存：都开着、第一次走 https（装上系统的根证书）以后、都停了以后，各 ≤ 20 MB。
#[test]
fn freehand_memory_budget() {
    let srv = server::Server::handler(|_| server::say(Proto::Chat, &"字".repeat(5000)));
    let mut p = Plugin::new("fh-mem");
    freehand(&p.dir.join("data"), &srv.url);
    p.serve("list", json!({}), false);
    std::thread::sleep(Duration::from_millis(500));
    let empty = p.mem();
    let convs: Vec<String> = (0..10).map(|_| p.start("说一段长的", json!({"backend": "freehand"}))).collect();
    p.wait_all("idle", 10);
    std::thread::sleep(Duration::from_millis(1500));
    let open = p.mem();
    p.serve("set_model", json!({"conv": convs[0], "model": "m-tls"}), false);
    p.serve("send", json!({"conv": convs[0], "text": "走 https"}), false);
    std::thread::sleep(Duration::from_millis(1500));
    let log = std::fs::read_to_string(p.dir.join("plugin.log")).unwrap();
    assert!(log.contains("秒后再试"), "没走到握手那一步：{log}");
    p.serve("interrupt", json!({"conv": convs[0]}), false);
    p.wait_all("idle", 10);
    let tls = p.mem();
    for c in &convs {
        p.serve("set_policy", json!({"conv": c, "idle_stop_secs": 1, "unload_secs": 1}), false);
    }
    p.wait_all("stopped", 10);
    std::thread::sleep(Duration::from_millis(2500));
    let closed = p.mem();
    eprintln!("freehand 常驻内存：空载 {empty:.1} MB；10 个会话开着 {open:.1} MB，走过 https {tls:.1} MB，都停了、条目卸载以后 {closed:.1} MB");
    assert!(open <= 20.0 && tls <= 20.0 && closed <= 20.0, "{open:.1} / {tls:.1} / {closed:.1} MB");
}

/// 清单过核心的检查：提供 `agent`，用的只有 `host.` 开头的（提供方不能用别的插件）。
#[test]
fn manifest_is_valid() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/acp/plugin.toml");
    let dir = tmp("manifest");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::copy(src, dir.join("plugin.toml")).unwrap();
    std::fs::copy("/usr/bin/true", dir.join("bin/finyard-acp")).unwrap();
    let m = finyard_core::manifest::read(&dir).unwrap().unwrap();
    assert_eq!(
        (m.id.as_str(), m.provides, m.uses),
        (
            "finyard.acp",
            vec!["agent".into()],
            vec!["host.coord".into(), "host.worktree".into(), "host.procs".into()]
        )
    );
    assert!(m.process.is_some() && m.ui.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
