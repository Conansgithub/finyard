//! 直接说协议的测试角色（F1 那一行里和进程有关的）。不用小库：有的要故意不守规矩。
//! 每个角色都自己回 `hello` 和 `ping`，除非它就是要不回。
//! `leave`、`stale` 只在第一次（数据目录里没有记号时）做那件事，之后重启的那一代照常说话。
use finyard_plugin::serde_json;
use std::io::{BufRead, Write};
use std::os::unix::process::CommandExt;
use std::sync::Mutex;
use std::time::Duration;

/// 万一测试没收掉，这些进程到点自己退，不会一直留在机器上。
const SAFETY_EXIT: Duration = Duration::from_secs(180);

static OUT: Mutex<()> = Mutex::new(());

fn send(line: &str) {
    let _g = OUT.lock().unwrap();
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(line.as_bytes());
    let _ = o.write_all(b"\n");
    let _ = o.flush();
}

pub fn safety_timer() {
    std::thread::spawn(|| {
        std::thread::sleep(SAFETY_EXIT);
        unsafe { libc::_exit(3) };
    });
}

fn ignore_term() {
    // SAFETY: 只是设信号处理方式。
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

/// 起一个子进程 `testkit child <同样的参数>`。`setsid`：让它自己一个会话，离开插件的进程组。
pub fn spawn_child(setsid: bool) {
    let exe = std::env::current_exe().unwrap();
    let mut c = std::process::Command::new(exe);
    c.arg("child")
        .args(std::env::args().skip(2))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    if setsid {
        // SAFETY: fork 之后 exec 之前只调 setsid。
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    // 不等它：子进程活得比这个进程长，由主程序、看门进程或测试收尾收掉
    #[allow(clippy::zombie_processes)]
    let _ = c.spawn().unwrap();
}

/// 子进程：忽略结束信号，睡着。
pub fn child() {
    ignore_term();
    std::thread::sleep(SAFETY_EXIT);
}

/// 读标准输入，回 hello 和 ping。`on` 拿到其余每一行。读到结尾时返回。
fn serve(mut on: impl FnMut(&str)) {
    for line in std::io::stdin().lock().lines() {
        let Ok(l) = line else { return };
        if l.contains("\"t\":\"hello\"") {
            send(r#"{"t":"hello","protocol":1,"sdk":"testkit-raw"}"#);
        } else if let Some(n) = l.strip_prefix(r#"{"t":"ping","n":"#).and_then(|r| r.strip_suffix('}')) {
            send(&format!(r#"{{"t":"pong","n":{n}}}"#));
        } else {
            on(&l);
        }
    }
}

fn wait_hello() {
    let mut l = String::new();
    while std::io::stdin().lock().read_line(&mut l).is_ok_and(|n| n > 0) {
        if l.contains("\"t\":\"hello\"") {
            send(r#"{"t":"hello","protocol":1,"sdk":"testkit-raw"}"#);
            return;
        }
        l.clear();
    }
    std::process::exit(0);
}

/// 回 ping，等到第一个 `view_open`，回 `view_ready`。读到结尾就退出。
fn wait_view_open() {
    let mut l = String::new();
    while std::io::stdin().lock().read_line(&mut l).is_ok_and(|n| n > 0) {
        let v: serde_json::Value = serde_json::from_str(&l).unwrap_or_default();
        match v["t"].as_str() {
            Some("ping") => send(&format!(r#"{{"t":"pong","n":{}}}"#, v["n"])),
            Some("view_open") => {
                send(&format!(r#"{{"t":"view_ready","view":{}}}"#, v["view"]));
                return;
            }
            _ => {}
        }
        l.clear();
    }
    std::process::exit(0);
}

fn open_fds() -> Vec<i32> {
    // SAFETY: F_GETFD 只是问。
    (0..4096).filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0).collect()
}

pub fn run(role: &str, rest: &[String]) {
    safety_timer();
    match role {
        // 换成插件程序那一刻先列描述符（F4 描述符第一项），之后照常说话。
        // 起 3 号是递描述符的通道：顺带写它是不是本机数据报套接字、环境变量
        "fds" => {
            let fds = open_fds();
            eprintln!(
                "FDS {fds:?} chan3={} env={:?}",
                finyard_plugin::chan::is_local_dgram(3),
                std::env::var(finyard_plugin::chan::ENV).ok()
            );
            serve(exit_on_bye);
        }
        // 不停发合法的设属性
        "flood" => {
            wait_hello();
            std::thread::spawn(|| serve(exit_on_bye));
            let pad = "x".repeat(100);
            let mut i = 0u64;
            loop {
                i += 1;
                send(&format!(r#"{{"t":"set","view":1,"name":"flood","value":"{i}{pad}"}}"#));
            }
        }
        // 握手后不再读输入。带 `ui`：先等第一个 `view_open`、回 `view_ready`，再不读
        "stall" => {
            wait_hello();
            if rest.iter().any(|a| a == "ui") {
                wait_view_open();
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // 不听话：忽略结束信号、bye 和输入结束；起同组的、setsid 的子进程。参数里的数是 setsid 子进程个数
        "stubborn" => {
            ignore_term();
            let n: usize = rest.iter().find_map(|a| a.parse().ok()).unwrap_or(1);
            // 子进程在另一个线程上起：300 个要一两秒，不能挡住握手
            std::thread::spawn(move || {
                spawn_child(false);
                for _ in 0..n {
                    spawn_child(true);
                }
            });
            serve(|_| {});
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // 起同组的、setsid 的子进程后自己退出（D6 第 1 条的对照）
        "leave" => {
            // 只在第一次：之后重启的那一代照常说话
            let mark = std::path::Path::new(&std::env::var_os("FINYARD_DATA_DIR").unwrap_or_default()).join("left");
            if mark.exists() {
                return serve(exit_on_bye);
            }
            let _ = std::fs::write(&mark, "");
            spawn_child(false);
            spawn_child(true);
            wait_hello();
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(0);
        }
        // 「根身份不符」用的无关进程组：不是插件，由测试直接起
        "victim" => {
            spawn_child(false);
            spawn_child(true);
            std::thread::sleep(SAFETY_EXIT);
        }
        // 发一批消息后自杀
        "stale" => {
            wait_hello();
            let me = std::process::id();
            // 第二次起：发几条带自己进程号的，然后照常说话
            let mark = std::path::Path::new(&std::env::var_os("FINYARD_DATA_DIR").unwrap_or_default()).join("stale");
            if mark.exists() {
                for i in 0..5 {
                    send(&format!(r#"{{"t":"set","view":1,"name":"stale","value":{{"pid":{me},"i":{i}}}}}"#));
                }
                return serve(exit_on_bye);
            }
            let _ = std::fs::write(&mark, "");
            for i in 0..200 {
                send(&format!(r#"{{"t":"set","view":1,"name":"stale","value":{{"pid":{me},"i":{i}}}}}"#));
            }
            // SAFETY: 对自己发信号。
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        }
        // 大量写标准错误，触发日志换文件
        "spam" => {
            let line = "s".repeat(1000);
            for i in 0..2500 {
                eprintln!("SPAM {i} {line}");
            }
            serve(exit_on_bye);
        }
        // 一直发不带换行的数据（64 MiB），然后一个换行、一条正确的。
        // 发的时候拿着输出锁：回 pong 的那个线程插不进来，免得 pong 拼进这一长串里
        "noline" => {
            wait_hello();
            let chunk = vec![b'x'; 64 * 1024];
            {
                let _g = OUT.lock().unwrap();
                let mut o = std::io::stdout().lock();
                for _ in 0..1024 {
                    if o.write_all(&chunk).is_err() {
                        std::process::exit(0);
                    }
                }
                let _ = o.write_all(b"\n").and_then(|_| o.flush());
            }
            send(r#"{"t":"set","view":1,"name":"ok","value":1}"#);
            eprintln!("NOLINE_DONE 64 MiB");
            serve(|l| {
                if l.contains("\"t\":\"warn\"") {
                    eprintln!("GOT {l}");
                }
                exit_on_bye(l)
            });
        }
        // 超长的一行、坏 JSON，然后一条正确的
        "badmsg" => {
            wait_hello();
            let long = format!(r#"{{"t":"set","view":1,"name":"long","value":"{}"}}"#, "x".repeat(1_500_000));
            send(&long);
            send(r#"{"t":"set","view":1,"#);
            send(r#"{"t":"set","view":1,"name":"ok","value":1}"#);
            serve(|l| {
                if l.contains("\"t\":\"warn\"") {
                    eprintln!("GOT {l}");
                }
                exit_on_bye(l)
            });
        }
        // 攒：发 n 条各 512 KiB 的设属性，然后照常说话（「全部插件合计」用）
        "hoard" => {
            wait_hello();
            std::thread::spawn(|| serve(exit_on_bye));
            let n: usize = rest.iter().find_map(|a| a.parse().ok()).unwrap_or(1);
            let big = "x".repeat(512 * 1024);
            for _ in 0..n {
                send(&format!(r#"{{"t":"set","view":1,"name":"hoard","value":"{big}"}}"#));
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("HOARD_DONE {n}");
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // 版本不对：回自己的版本 2，然后以退出码 1 退出（C2）
        "oldver" => {
            let mut l = String::new();
            let _ = std::io::stdin().lock().read_line(&mut l);
            send(r#"{"t":"hello","protocol":2,"sdk":"testkit-raw"}"#);
            std::process::exit(1);
        }
        // 调 host.plugins。收到 `cb` 名字是 `call`、参数 [方法, 参数, 个数]：一口气发这么多个 call。
        // 参数多给第 4 个就是调那一项核心能力（`host.worktree`、`host.needs`、`host.coord`），不给是 host.plugins。
        // 回包、事件、换主题都写回成属性，测试用主程序会打出来：
        // `reply` 的值带原始那一行的字节数；那一行不到 4000 字节时带整条，不然只带摘要。
        "caller" => {
            // hello 里的主题也写回（关了再开时主题在 hello 里，不另发 theme）
            let mut first = String::new();
            let _ = std::io::stdin().lock().read_line(&mut first);
            let hello: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
            send(r#"{"t":"hello","protocol":1,"sdk":"testkit-raw"}"#);
            send(&serde_json::json!({"t": "set", "view": 1, "name": "theme", "value": hello["theme"]["dark"]}).to_string());
            let next = std::sync::atomic::AtomicU64::new(1);
            serve(|l| {
                exit_on_bye(l);
                let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { return };
                match v["t"].as_str() {
                    Some("cb") if v["name"] == "call" => {
                        let a = &v["args"];
                        let n = a[2].as_u64().unwrap_or(1);
                        for _ in 0..n {
                            let id = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let cap = a[3].as_str().unwrap_or("host.plugins");
                            let c = serde_json::json!({"t": "call", "id": id, "cap": cap, "method": a[0], "args": a[1]});
                            send(&c.to_string());
                        }
                    }
                    Some("reply") => {
                        let mut r = serde_json::json!({
                            "id": v["id"],
                            "bytes": l.len(),
                            "err": v["err"]["code"],
                            "truncated": v["ok"]["truncated"],
                            "n": v["ok"].as_array().map(|a| a.len()).or(v["ok"]["lines"].as_array().map(|a| a.len())),
                        });
                        if l.len() < 4000 {
                            r["full"] = v.clone();
                        }
                        send(&serde_json::json!({"t": "set", "view": 1, "name": "reply", "value": r}).to_string());
                    }
                    Some("event") => send(&serde_json::json!({"t": "set", "view": 1, "name": "event", "value": v["data"]}).to_string()),
                    Some("theme") => send(&serde_json::json!({"t": "set", "view": 1, "name": "theme", "value": v["theme"]["dark"]}).to_string()),
                    _ => {}
                }
            });
        }
        // 连发 1 万个 `call`，每个的方法名都不一样、约 8 KiB。最多 8 个在等回包，
        // 每个之间停 1 毫秒（不超每秒 2000 条）。发完、回包都到了往标准错误写 `METHODS_DONE <收到的回包数>`
        "methods" => {
            wait_hello();
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                serve(|l| {
                    exit_on_bye(l);
                    if l.contains("\"t\":\"reply\"") {
                        let _ = tx.send(());
                    }
                })
            });
            let pad = "m".repeat(8 * 1024);
            let (mut got, mut sent) = (0u64, 0u64);
            while got < 10_000 {
                if sent < 10_000 && sent - got < 8 {
                    send(&serde_json::json!({"t": "call", "id": sent + 1, "cap": "host.plugins", "method": format!("m{sent}-{pad}"), "args": {}}).to_string());
                    sent += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                while rx.try_recv().is_ok() {
                    got += 1;
                }
                if sent - got >= 8 || sent == 10_000 {
                    match rx.recv_timeout(Duration::from_secs(5)) {
                        Ok(()) => got += 1,
                        Err(_) => break,
                    }
                }
            }
            eprintln!("METHODS_DONE {got}");
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // 一起来就退出：没握手就崩（「同在启动中里换了一代」用）
        "die" => std::process::exit(1),
        // 不回 hello
        "mute" => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        _ => {
            eprintln!("testkit：不认识的角色 {role}");
            std::process::exit(2);
        }
    }
}

fn exit_on_bye(l: &str) {
    if l == r#"{"t":"bye"}"# {
        std::process::exit(0);
    }
}
