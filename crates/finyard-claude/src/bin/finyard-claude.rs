//! Claude Code 插件（`finyard.claude`）。没有界面。
//! 经小库的 `serve` 提供 `agent`（Q2、Q3）：调用转给 `Agent::call`，订阅转给 `Agent::sub`，
//! 事件经 `Sender::emit` 发出去。收到 `bye` 时照 Q6 收掉全部 `claude`，等它们都退了才退出。
use finyard_claude::{Agent, Config, Err};
use finyard_plugin::proto::CallError;
use finyard_plugin::{App, Sender, Serve};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

extern "C" fn on_term(_: libc::c_int) {}

/// D5 在 `bye` 1 秒后对整组发 `SIGTERM`：插件要接住它不死，等 `claude` 退完。
/// 用一个什么都不做的处理函数，不设成忽略：忽略会传给之后起的 `claude`，处理函数在 `exec` 时会还原。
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
    let r = r.map_err(|e| CallError {
        code: e.code,
        text: Some(e.text),
    });
    if let Err(e) = tx.served(id, r) {
        eprintln!("回 {id} 失败（{e}），改回 too_large");
        let _ = tx.served(
            id,
            Err(CallError {
                code: "too_large".into(),
                text: Some(e.to_string()),
            }),
        );
    }
}

fn main() {
    // 在起任何 claude 之前装好
    catch_sigterm();
    let Some(data) = std::env::var_os("FINYARD_DATA_DIR").filter(|d| !d.is_empty()) else {
        eprintln!("没有 FINYARD_DATA_DIR，不是 finyard 起的，退出");
        std::process::exit(2);
    };
    let app = App::new(());
    let tx = app.sender();
    let mut cfg = Config::from_env(PathBuf::from(data), Arc::new(|s: &str| eprintln!("{s}")));
    // claude 退了：请主程序收掉它脱离出去的后代（X3）。在另一个线程上等回答，回了写一行日志
    let tx3 = tx.clone();
    cfg.reap = Some(Arc::new(move |pid: i32, uid: u64| {
        let tx = tx3.clone();
        std::thread::spawn(move || {
            let r = tx.call("host.procs", "reap", serde_json::json!({"pid": pid, "uid": uid}));
            eprintln!("claude（进程号 {pid}）的后代：host.procs reap 回 {r:?}");
        });
    }));
    // 事件发不出去（太大、管道断了）：断掉这个订阅，使用方照 Q3 第 4 步重订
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
    let agent = match Agent::start(cfg, sink) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("起不来：{e}");
            std::process::exit(1);
        }
    };
    let _ = me.set(agent.clone());
    let (a1, a2) = (agent.clone(), agent.clone());
    app.serve("agent", move |_, cx, req| {
        let (tx, id) = ((**cx).clone(), req.id);
        let reply = Box::new(move |r| served(&tx, id, r));
        // 回包和补的事件都在管对话的线程上按先后交给同一个写线程，served 一定在补的第一条 emit 前面
        if req.sub {
            a1.sub(id, &req.method, req.args.clone(), reply);
        } else {
            a1.call(&req.method, req.args.clone(), reply);
        }
        Serve::Later
    })
    .on_unsub(move |_, _, sub, reason| {
        eprintln!("订阅 {sub} 断了：{reason}");
        a2.unsub(sub);
        Ok(())
    })
    .run();
    // bye（或者管道断了）：小库的 run 返回了。管对话的线程打上「在关」，等全部 claude 退了才退出
    let t = std::time::Instant::now();
    let all = agent.shutdown(Duration::from_secs(10));
    eprintln!(
        "bye：claude {}，用了 {} ms，退出",
        if all { "全退了" } else { "10 秒没退完" },
        t.elapsed().as_millis()
    );
}
