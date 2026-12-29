//! 统一的外部代理插件（`finyard.acp`）。没有界面。
//! 经小库的 `serve` 提供 `agent`：调用转给 `Agent::call`，订阅转给 `Agent::sub`，事件经 `Sender::emit` 发出去。
//! 和核心的协调通道经 [`Link`] 接：握手以后 `watch`，核心发来的 `deliver` 转给它。
//! 收到 `bye` 时停掉全部外部代理，等它们和它们的后代都没了才退出。
use finyard_acp::{Agent, Config, Err, Link, Log, Reap, Timing, proc, registry};
use finyard_core::coord::CAP_COORD;
use finyard_plugin::proto::CallError;
use finyard_plugin::{App, Error, Sender, Serve};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

extern "C" fn on_term(_: libc::c_int) {}

/// 核心在 `bye` 1 秒后对整组发 `SIGTERM`：插件要接住它不死，等代理退完。
/// 用一个什么都不做的处理函数，不设成忽略：忽略会传给之后起的代理，处理函数在 `exec` 时会还原。
fn catch_sigterm() {
    // SAFETY: 处理函数什么都不做，是异步信号安全的。
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// 回一个 `serve`。回包太大（不该有：history、list 都按 160 KiB 截）就改回 `too_large`，使用方不用等到超时。
fn served(tx: &Sender, id: u64, r: Result<Value, Err>) {
    let error = |code: String, text: String| CallError { code, text: Some(text) };
    if let Err(e) = tx.served(id, r.map_err(|e| error(e.code, e.text))) {
        eprintln!("回 {id} 失败（{e}），改回 too_large");
        let _ = tx.served(id, Err(error("too_large".into(), e.to_string())));
    }
}

/// 代理退了以后，请主程序把它脱离出去的后代再收一遍。自己按快照收过了，这里兜住快照没拍到的。
/// 另开一个线程一个一个来：同一代同时只办一个，办一次最多 1 秒，不让收代理的那个线程等。
fn reaper(tx: Sender) -> std::io::Result<Reap> {
    let (to, rx) = mpsc::channel::<(i32, u64)>();
    std::thread::Builder::new().name("finyard-acp-reap".into()).spawn(move || {
        for (pid, uid) in rx {
            for _ in 0..10 {
                match tx.call("host.procs", "reap", json!({"pid": pid, "uid": uid})) {
                    Err(Error::Remote(e)) if e.code == "busy" => std::thread::sleep(Duration::from_millis(300)),
                    // 主程序不认得它了：没有留下什么
                    Err(Error::Remote(e)) if e.code == "not_found" => break,
                    Err(Error::Remote(e)) if matches!(e.code.as_str(), "denied" | "unknown_cap" | "unknown_method") => {
                        return eprintln!("主程序不给 host.procs（{}），之后只靠自己收", e.code);
                    }
                    Err(e) => {
                        eprintln!("请主程序收 {pid} 的后代没成：{e}");
                        break;
                    }
                    Ok(v) => {
                        if v["reaped"] != 0 || v["failed"] != 0 {
                            eprintln!("主程序又收了 {pid} 留下的后代：{v}");
                        }
                        break;
                    }
                }
            }
        }
    })?;
    Ok(Arc::new(move |pid, uid| {
        let _ = to.send((pid, uid));
    }))
}

/// 协调工具桥 `finyard-mcp` 可能在的地方：本机指定的、本插件里、待处理插件里、主程序旁边
/// （直接摆开的一套里插件在 `plugins/`；`.app` 里插件在 `Contents/Resources/plugins/`，主程序在 `Contents/MacOS/`）。
/// 都是绝对路径：起它的是代理，那时已经换到会话的文件夹了。
fn bridges(env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty()).map(|v| proc::absolute(&PathBuf::from(v)));
    let mut out: Vec<PathBuf> = set("FINYARD_MCP_BIN").into_iter().collect();
    if let Some(dir) = set("FINYARD_PLUGIN_DIR") {
        for rel in ["bin/finyard-mcp", "../needs/bin/finyard-mcp", "../../finyard-mcp", "../../../MacOS/finyard-mcp"] {
            out.push(dir.join(rel));
        }
    }
    out
}

fn main() {
    // 在起任何代理之前装好
    catch_sigterm();
    let Some(data) = std::env::var_os("FINYARD_DATA_DIR").filter(|d| !d.is_empty()) else {
        eprintln!("没有 FINYARD_DATA_DIR，不是 finyard 起的，退出");
        std::process::exit(2);
    };
    // 状态：告诉过核心能起哪些代理了没有
    let app = App::new(false);
    let tx = app.sender();
    // 事件发不出去（太大、管道断了）：断掉这个订阅，使用方会重新订
    let me: Arc<OnceLock<Agent>> = Arc::default();
    let (tx2, me2) = (tx.clone(), me.clone());
    let sink = Arc::new(move |sub: u64, name: &str, data: Value| {
        if let Err(e) = tx2.emit(sub, name, data) {
            eprintln!("订阅 {sub} 的 {name} 发不出去（{e}），断掉：slow");
            let _ = tx2.end_sub(sub, "slow");
            if let Some(a) = me2.get() {
                a.unsub(sub);
            }
        }
    });
    let log: Log = Arc::new(|s: &str| eprintln!("{s}"));
    let data_dir = PathBuf::from(data);
    let agents_file = std::env::var_os("FINYARD_ACP_AGENTS_FILE").filter(|v| !v.is_empty()).map(PathBuf::from);
    // 兼容旧 agents.json 的 `registry.refresh: true` 后台自动刷新（默认 false 不联网）
    {
        let af = agents_file.clone().unwrap_or_else(|| data_dir.join(registry::AGENTS));
        let cat = registry::Catalog::load(&data_dir, &af, &log);
        if cat.local.refresh {
            let dir = data_dir.clone();
            let log2 = log.clone();
            let _ = std::thread::Builder::new()
                .name("finyard-acp-registry".into())
                .spawn(move || drop(registry::refresh(&dir, &registry::CurlFetcher, registry::now_secs(), &log2)));
        }
    }
    let tx3 = tx.clone();
    let call = Arc::new(move |cap: &str, method: &str, args: Value, wait: Duration| tx3.call_timeout(cap, method, args, wait));
    // 共享握手态与最新后端列表：握手前只记最新值；握手后每次热重载立刻重新同步 host.coord/watch
    let watch_state: Arc<Mutex<(bool, Vec<String>)>> = Arc::new(Mutex::new((false, vec![])));
    let started = Link::start(call, me.clone(), log.clone()).and_then(|link| {
        let facts = link.clone();
        let ws = watch_state.clone();
        let link_watch = link.clone();
        let on_backends = Arc::new(move |names: Vec<String>| {
            let mut g = ws.lock().unwrap();
            g.1 = names.clone();
            if g.0 {
                link_watch.up(names);
            }
        });
        let cfg = Config {
            data_dir,
            backends: vec![],
            default_backend: None,
            catalog_mode: true,
            agents_file,
            apply_env_overrides: true,
            on_backends: Some(on_backends),
            fetcher: None,
            login_shell: std::env::var_os("SHELL").filter(|v| !v.is_empty()).map(PathBuf::from),
            bridges: bridges(|k| std::env::var_os(k)),
            timing: Timing::default(),
            log,
            facts: Arc::new(move |method, args| facts.fact(method, args)),
            reap: Some(reaper(tx.clone())?),
        };
        Ok((link, Agent::start(cfg, sink)?))
    });
    let (link, agent) = match started {
        Ok(a) => a,
        Err(e) => {
            eprintln!("起不来：{e}");
            std::process::exit(1);
        }
    };
    let _ = me.set(agent.clone());
    let (a1, a2) = (agent.clone(), agent.clone());
    let link2 = link.clone();
    let ws2 = watch_state.clone();
    app.serve("agent", move |_, cx, req| {
        let (tx, id) = ((**cx).clone(), req.id);
        let reply = Box::new(move |r| served(&tx, id, r));
        // 回包和补的事件都在引擎线程上按先后交给同一个写线程，served 一定在补的第一条 emit 前面
        if req.sub {
            a1.sub(id, &req.method, req.args.clone(), reply);
        } else {
            a1.call(&req.method, req.args.clone(), reply);
        }
        Serve::Later
    })
    // 握手完了会先给一次主题：从这时起能调核心
    .on_theme(move |up, _, _| {
        if !std::mem::replace(up, true) {
            let names = {
                let mut g = ws2.lock().unwrap();
                g.0 = true;
                g.1.clone()
            };
            link.up(names);
        }
        Ok(())
    })
    .on_event(move |_, _, cap, name, data| {
        if cap == CAP_COORD && name == "deliver" {
            link2.deliver(data.clone());
        }
        Ok(())
    })
    .on_unsub(move |_, _, sub, reason| {
        eprintln!("订阅 {sub} 断了：{reason}");
        a2.unsub(sub);
        Ok(())
    })
    .run();
    // bye（或者管道断了）：小库的 run 返回了。全部代理没了才退出
    let t = std::time::Instant::now();
    let all = agent.shutdown(Duration::from_secs(10));
    eprintln!(
        "bye：代理{}，用了 {} ms，退出",
        if all { "全退了" } else { " 10 秒没退完" },
        t.elapsed().as_millis()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 指定的相对路径变成绝对的；`.app` 里也找得到主程序旁边的那个；空的当没设。
    #[test]
    fn bridge_paths() {
        let l = bridges(|k| (k == "FINYARD_MCP_BIN").then(|| "x/finyard-mcp".into()));
        assert_eq!(l, [std::env::current_dir().unwrap().join("x/finyard-mcp")]);
        assert!(bridges(|_| Some("".into())).is_empty());
        let app = std::env::temp_dir().join(format!("fya-app-{}/finyard.app/Contents", std::process::id()));
        let plugin = app.join("Resources/plugins/acp");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::create_dir_all(app.join("MacOS")).unwrap();
        std::fs::copy("/usr/bin/true", app.join("MacOS/finyard-mcp")).unwrap();
        let l = bridges(|k| (k == "FINYARD_PLUGIN_DIR").then(|| plugin.clone().into()));
        let found = l.iter().find(|p| proc::is_exec(p)).expect("没找到").canonicalize().unwrap();
        assert_eq!(found, app.join("MacOS/finyard-mcp").canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(app.ancestors().nth(2).unwrap());
        // 直接摆开的一套：主程序、`finyard-mcp`、`plugins/` 并排
        let flat = std::env::temp_dir().join(format!("fya-flat-{}", std::process::id()));
        let plugin = flat.join("plugins/acp");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::copy("/usr/bin/true", flat.join("finyard-mcp")).unwrap();
        let l = bridges(|k| (k == "FINYARD_PLUGIN_DIR").then(|| plugin.clone().into()));
        let found = l.iter().find(|p| proc::is_exec(p)).expect("没找到").canonicalize().unwrap();
        assert_eq!(found, flat.join("finyard-mcp").canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&flat);
    }
}
