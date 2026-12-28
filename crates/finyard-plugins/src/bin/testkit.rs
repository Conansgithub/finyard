//! 测试用插件。只装进测试用的插件目录，不随程序发行。
//!
//! 角色由第一个参数定（主程序会去掉 `FINYARD_TEST_*` 环境变量，所以不用环境变量）：
//! - 不给：`kit`，按回调名做各项检查要的事，结果写回属性。
//! - `fds-child <设备号> <inode>`：`fds` 回调起的子进程。列自己的描述符，结果写到标准输出。
//! - `kit-child`：`kit`，另起一个同组的子进程 `child`。
//! - 不用小库、直接说协议的：`flood`、`stall`、`stubborn`、
//!   `leave`、`victim`、`stale`、`spam`、`badmsg`、`fds`、`child`、`hoard`、`oldver`、`mute`、`caller`、`die`；
//!   加了 `methods`（1 万个不同方法名的 `call`）；加了 `noline`（64 MiB 不带换行的数据），
//!   `stall ui`（等到视图开了、回了 `view_ready` 再不读）。
//!
//! - 带界面的：`ticker`、`form`、`badmsg ui`、`stale ui`；
//!   加了 `asker`（确认框、通知条）；加了 `slowgone`、`slowbad`（握手前动自己的文件夹）。
//!   加了 `badnames`（1 万个不同的错名字）。
//!   `badui` 就是 `form` 加一个写错的界面文件；`flood` 用上面那个。
//!
//! - 插件给插件：`p2p`（直接说协议）、`sdkprov`、`sdkcons`（用小库）；
//!   后一半加了 `agentcons`（调 Claude Code 插件的 `agent`）。
//! - 递描述符的通道：`fdrecv`、`fdsdk`、`fdlist`。
//! - 声明式界面：`decl`、`needprov`（decl_roles.rs）。
//! - 跟住后代：`forker`、`forker-r`、`forker-sleep`。
//!
//! 后面的参数里可以带一个测试标记，测试靠它在全系统进程列表里找残留；这里不看它。

use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error, Sender};
use std::time::{Duration, Instant};

#[path = "testkit/canvas_roles.rs"]
mod canvas_roles;
#[path = "testkit/conn_roles.rs"]
mod conn_roles;
#[path = "testkit/decl_roles.rs"]
mod decl_roles;
#[path = "testkit/fd_roles.rs"]
mod fd_roles;
#[path = "testkit/p2p_roles.rs"]
mod p2p_roles;
#[path = "testkit/roles.rs"]
mod roles;
#[path = "testkit/ssh_roles.rs"]
mod ssh_roles;
#[path = "testkit/track_roles.rs"]
mod track_roles;
#[path = "testkit/ui_roles.rs"]
mod ui_roles;

/// `slowgone`、`slowbad` 要动的文件夹：里面有 `plugin.toml`，并且在数据根目录（`FINYARD_HOME`）下面（都解开软链接再比）。
/// 数据根目录先看主程序给的 `FINYARD_DATA_DIR`（`<根>/data/<id>`，离屏检查不设 `FINYARD_HOME`），没有再看 `FINYARD_HOME`。
fn slow_target_ok(d: &std::path::Path) -> Result<(), String> {
    let from_data = std::env::var_os("FINYARD_DATA_DIR")
        .filter(|h| !h.is_empty())
        .and_then(|p| std::path::Path::new(&p).parent()?.parent().map(|r| r.to_path_buf()));
    let home = from_data
        .or_else(|| std::env::var_os("FINYARD_HOME").filter(|h| !h.is_empty()).map(Into::into))
        .ok_or("没设 FINYARD_HOME，也没有 FINYARD_DATA_DIR")?;
    let home = home.canonicalize().map_err(|e| format!("数据根目录 {}：{e}", home.display()))?;
    let d = d.canonicalize().map_err(|e| e.to_string())?;
    // 不跟软链接看（R1-1）：清单是软链接的话，跟着写会写到文件夹外面
    match std::fs::symlink_metadata(d.join("plugin.toml")) {
        Ok(m) if m.file_type().is_symlink() => return Err("plugin.toml 是软链接".into()),
        Ok(m) if m.is_file() => {}
        _ => return Err("里面没有 plugin.toml".into()),
    }
    if d == home || !d.starts_with(&home) {
        return Err(format!("不在 FINYARD_HOME（{}）下面", home.display()));
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // 插件程序真的换上了：留个记号。`fds` 要先列描述符，不在这里开文件
    if args
        .get(1)
        .is_some_and(|r| !matches!(r.as_str(), "fds" | "fdsdk" | "fdlist" | "forker-r" | "forker-sleep"))
        && let Some(d) = std::env::var_os("FINYARD_DATA_DIR")
    {
        // 内容是收到的参数，一行一个
        let _ = std::fs::write(std::path::Path::new(&d).join(format!("started-{}", std::process::id())), args[1..].join("\n"));
    }
    match args.get(1).map(String::as_str) {
        Some("fds-child") => return fds_child(&args[2], &args[3]),
        Some("child") => return roles::child(),
        // 终端的 z_term_fgswitch：在终端里前台跑，收到挂断以后把终端交给自己起的另一组，两组都不理挂断
        Some("fgswitch") => return fgswitch(),
        Some("kit-child") => roles::spawn_child(false),
        Some("kit") | None => {}
        // 带界面的
        // 万一没人收，180 秒后自己退
        Some(r @ ("ticker" | "form" | "asker" | "longset" | "badnames" | "badmsg" | "stale" | "canvas"))
            if matches!(r, "ticker" | "form" | "asker" | "longset" | "badnames" | "canvas") || args.iter().any(|a| a == "ui") =>
        {
            roles::safety_timer();
            match r {
                "canvas" => canvas_roles::canvas(),
                "ticker" => ui_roles::ticker(),
                "form" => ui_roles::form(),
                "asker" => ui_roles::asker(),
                "longset" => ui_roles::longset(),
                "badnames" => ui_roles::badnames(),
                "badmsg" => ui_roles::badmsg(),
                _ => ui_roles::stale(),
            }
            return;
        }
        // 补一轮：用 ticker 的界面，视图一开就连发 50 条设 seq（1 到 50），之后不再发（编和画分两轮后消息不丢）
        Some("burst") => {
            roles::safety_timer();
            return ui_roles::burst();
        }
        // 握手前先等 1 秒的 ticker（插件管理「手脚要快」）
        Some("slow") => {
            roles::safety_timer();
            std::thread::sleep(Duration::from_secs(1));
            return ui_roles::ticker();
        }
        // 握手之前先动自己的文件夹（slowgone 删掉整个文件夹，slowbad 把清单写坏），之后不握手，等着被结束。
        // 「握手当中文件夹没了、清单坏了」那两项用：动的时刻不靠检查程序抢
        Some(r @ ("slowgone" | "slowbad")) => {
            roles::safety_timer();
            let dir = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent()?.parent().map(std::path::Path::to_path_buf));
            if let Some(d) = dir {
                // 设防：只动 FINYARD_HOME 下面、带 plugin.toml 的插件文件夹。直接在 target/release/ 下带这个角色跑，
                // 往上两级是整个 target/，不能删
                if let Err(why) = slow_target_ok(&d) {
                    eprintln!("{r}：不动 {}：{why}", d.display());
                    std::process::exit(3);
                }
                // 测试入口：看过以后、打开以前停住，让检查在这时把清单换成软链接。
                // 设了 FINYARD_TEST_SLOW_GATE=<目录>：先建 <目录>/checked，等 <目录>/go 出现（最多 5 秒）
                if let Some(g) = std::env::var_os("FINYARD_TEST_SLOW_GATE").map(std::path::PathBuf::from) {
                    let _ = std::fs::write(g.join("checked"), "");
                    let end = std::time::Instant::now() + Duration::from_secs(5);
                    while !g.join("go").exists() && std::time::Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let done = if r == "slowgone" {
                    std::fs::remove_dir_all(&d)
                } else {
                    // 看过以后才换成软链接的也不跟（R1-1）：O_NOFOLLOW 打开软链接直接失败
                    {
                        use std::io::Write;
                        use std::os::unix::fs::OpenOptionsExt;
                        std::fs::OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .custom_flags(libc::O_NOFOLLOW)
                            .open(d.join("plugin.toml"))
                            .and_then(|mut f| f.write_all(b"id = \"test.slow\"\nname = \"\xe6\x85\xa2\xe7\x9a\x84\"\n"))
                    }
                };
                eprintln!("{r}：动了 {}：{done:?}", d.display());
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // 只有进程，起来先往标准错误写 300 行，之后每 2 秒写一行（插件管理看日志）。用小库的定时回调
        Some("chatter") => {
            roles::safety_timer();
            return chatter(args.iter().any(|a| a == "long"));
        }
        // 插件给插件的一对测试插件（p2p_roles.rs）
        Some(r @ ("p2p" | "sdkprov" | "sdkcons" | "agentcons")) => {
            roles::safety_timer();
            match r {
                "p2p" => p2p_roles::raw(args.get(2).map(String::as_str)),
                "sdkprov" => p2p_roles::sdkprov(),
                "agentcons" => p2p_roles::agentcons(),
                _ => p2p_roles::sdkcons(),
            }
            return;
        }
        // 声明式界面（decl_roles.rs）
        Some(r @ ("decl" | "needprov")) => {
            roles::safety_timer();
            return if r == "decl" { decl_roles::decl() } else { decl_roles::needprov() };
        }
        // 跟住后代（track_roles.rs）
        Some("forker-r") => return track_roles::r_side(&args[2]),
        Some("forker-sleep") => return track_roles::sleep_role(),
        Some("forker") => {
            roles::safety_timer();
            return track_roles::forker();
        }
        // 转交连接（conn_roles.rs）
        Some("connprov") => {
            roles::safety_timer();
            return conn_roles::connprov(&args[2..]);
        }
        Some("conncons") => {
            roles::safety_timer();
            return conn_roles::conncons(&args[2..]);
        }
        // SSH 插件的使用方（ssh_roles.rs）
        Some("sshcons") => {
            roles::safety_timer();
            return ssh_roles::sshcons();
        }
        // 递描述符的通道（fd_roles.rs）
        Some("fdlist") => return fd_roles::fdlist(),
        Some(r @ ("fdrecv" | "fdsdk")) => {
            roles::safety_timer();
            match r {
                "fdrecv" => fd_roles::fdrecv(&args[2..]),
                _ => fd_roles::fdsdk(),
            }
            return;
        }
        Some(role) => return roles::run(role, &args[2..]),
    }
    App::new(())
        .on("add-one", |_, cx, view, args| {
            cx.set(view, "count", args.first().cloned().unwrap_or(Value::Null))
        })
        .on("sleep", |_, cx, view, _| {
            std::thread::sleep(Duration::from_millis(500));
            cx.set(view, "slept", true)
        })
        .on("print", |_, cx, view, _| {
            println!("STDOUT-MARK");
            cx.set(view, "printed", true)
        })
        .on("flood", |_, cx, view, _| {
            let threads: Vec<_> = (0..2)
                .map(|t| {
                    let tx = Sender::clone(cx);
                    std::thread::spawn(move || (0..1000).try_for_each(|i| tx.set(view, "flood", json!({"t": t, "i": i, "pad": "x".repeat(200)}))))
                })
                .collect();
            for t in threads {
                t.join().unwrap()?;
            }
            cx.set(view, "flood_done", true)
        })
        .on("fill", |_, cx, _, _| {
            for v in cx.views() {
                cx.set(v, "title", format!("v{v}"))?;
                cx.list_reset(v, "rows", [json!({"v": v, "i": 0}), json!({"v": v, "i": 1})])?;
                cx.list_row(v, "rows", 1, json!({"v": v, "i": 9}))?;
            }
            cx.set_all("all", "x")
        })
        .on("send-to", |_, cx, view, args| {
            let target = args[0].as_u64().unwrap();
            let r = cx.set(target, "late", 1);
            cx.set(view, "result", format!("{r:?}"))
        })
        .on("big", |_, cx, view, _| {
            let big = "x".repeat(1_100_000);
            let rows: Vec<Value> = (0..2001).map(|i| json!({"i": i})).collect();
            let r = [
                cx.set(view, "big", &big),
                cx.list_reset(view, "rows", &rows),
                cx.notify(Level::Info, &big),
                cx.list_row(view, "rows", 0, json!({"a": rows})),
            ];
            cx.set(view, "big_result", r.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>())
        })
        .on("call", |_, cx, view, args| {
            let t0 = Instant::now();
            let r = match args.first().and_then(Value::as_u64) {
                Some(s) => cx.call_timeout("host.plugins", "list", json!({}), Duration::from_secs(s)),
                None => cx.call("host.plugins", "list", json!({})),
            };
            eprintln!("CALL {r:?}");
            cx.set(view, "call", json!({"r": format!("{r:?}"), "ms": t0.elapsed().as_millis() as u64}))
        })
        .on("call-thread", |_, cx, _, _| {
            // 别的线程上的 call。主循环在这里等它，所以不读输入。
            let tx = Sender::clone(cx);
            let r = std::thread::spawn(move || tx.call("host.plugins", "list", json!({}))).join().unwrap();
            eprintln!("CALL {r:?}");
            Ok(())
        })
        .on("confirm", |_, cx: &Ctx<()>, view, _| {
            cx.confirm(
                view,
                "删除？",
                "删了就没了",
                &["删除", "取消"],
                Some(0),
                Some(1),
                move |_, cx, a| cx.set(view, "answer", format!("{a:?}")),
            )?;
            Ok(())
        })
        .on("notify", |_, cx, _, _| cx.notify(Level::Info, "已保存"))
        .on("fds", |_, cx, view, _| {
            let (r, w) = finyard_plugin::proto_fds().unwrap();
            let cloexec = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0;
            let (dev, ino) = ident(2).unwrap();
            let exe = std::env::current_exe().unwrap();
            let st = std::process::Command::new(exe).args(["fds-child", &dev.to_string(), &ino.to_string()]).status();
            let code = st.map_err(|e| Error::Encode(e.to_string()))?.code();
            cx.set(view, "fds", json!({"fds": [r, w], "cloexec": [cloexec(r), cloexec(w)], "child_exit": code}))
        })
        .run();
}

/// 描述符指向的东西：（设备号，inode）。
fn ident(fd: i32) -> Option<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: st 是够大的缓冲。
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev as u64, st.st_ino))
}

fn fds_child(dev: &str, ino: &str) {
    let open: Vec<i32> = (0..4096).filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0).collect();
    let null = std::fs::File::open("/dev/null").unwrap();
    let null_id = ident(std::os::fd::AsRawFd::as_raw_fd(&null));
    let err_id = Some((dev.parse().unwrap(), ino.parse().unwrap()));
    // 先开 /dev/null 会多占一个号，所以 open 在它之前列。
    println!(
        "FDS open={open:?} null0={} err1={} err2={}",
        ident(0) == null_id,
        ident(1) == err_id,
        ident(2) == err_id
    );
}

fn chatter(long: bool) {
    let mut n = 0u64;
    App::new(())
        .on_theme(move |_, _, _| {
            if n == 0 {
                for i in 0..300 {
                    eprintln!("chatter 起来 {i}");
                }
                if long {
                    eprintln!("chatter 长 {}", "长".repeat(2000));
                }
                n = 1;
            }
            Ok(())
        })
        .every(Duration::from_secs(2), {
            let mut i = 0u64;
            move |_, _| {
                i += 1;
                eprintln!("chatter tick {i}");
                Ok(())
            }
        })
        .run();
}

/// `z_term_fgswitch`：前台程序收到挂断以后把终端交给自己起的另一组（那一组也不理挂断），自己也不退。
/// 两个都写一行 `FGSWITCH <进程号> <组号>` 到标准输出，检查按进程号核对它们都没了。
fn fgswitch() {
    static HUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn on_hup(_: libc::c_int) {
        HUP.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    // SAFETY: 处理函数只设一个原子量。
    unsafe { libc::signal(libc::SIGHUP, on_hup as *const () as libc::sighandler_t) };
    println!("FGSWITCH {} {}", std::process::id(), unsafe { libc::getpgrp() });
    loop {
        if HUP.swap(false, std::sync::atomic::Ordering::SeqCst) {
            // SAFETY: fork 以后孩子只调 setpgid、signal、tcsetpgrp、sleep 这类系统调用。
            unsafe {
                let pid = libc::fork();
                if pid == 0 {
                    libc::setpgid(0, 0);
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                    libc::tcsetpgrp(0, libc::getpgrp());
                    loop {
                        libc::sleep(100);
                    }
                }
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
