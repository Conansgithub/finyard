//! 递描述符的通道的测试角色。
//! - `fdrecv [deaf] [race]`：用小库。提供能力 `test.fd`：收到带描述符的 `serve`，往描述符里写一行「<插件 id> <method>」再关掉。
//!   回调 `sleep <毫秒>` 让主循环忙一会儿；回调 `callwait` 发一个没人回的同步调用，等到断了在标准错误写 `CALLWAIT <结果>`。
//!   `deaf`：先删掉 `FINYARD_CHAN`，小库不认通道，3 号一直没人读。
//!   `race`：装测试钩子：通道线程收到描述符、还没设「执行时关闭」时起两个子进程 `fdlist`，一个在 `pre_exec` 里调
//!   `close_leaked_fds`、一个不调，在标准错误写 `RACE fd=<号> with=<…> without=<…>`。
//! - `fdsdk`：F4 的描述符检查。先在标准错误写换成插件程序那一刻的 `FDS0`（开着哪些、3 号是不是本机数据报套接字、环境变量），
//!   小库初始化以后写 `FDS1`（通道挪到了哪、0、1、2 以外是不是都带「执行时关闭」、环境变量还在不在、子进程开着哪些）。
//! - `fdlist`：子进程。把自己开着的描述符写到标准输出。
use finyard_plugin::proto::CallError;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Serve};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::time::Duration;

fn open_fds() -> Vec<i32> {
    // SAFETY: F_GETFD 只是问。
    (0..4096).filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0).collect()
}

fn cloexec(fd: i32) -> bool {
    // SAFETY: F_GETFD 只是问。
    unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
}

fn ident(fd: i32) -> Option<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: st 是够大的缓冲。
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev as u64, st.st_ino))
}

pub fn fdlist() {
    println!("{:?}", open_fds());
}

/// 起一个 `fdlist`，拿回它开着的描述符。`close`：在 `pre_exec` 里调 `close_leaked_fds`。
fn child_fds(close: bool) -> String {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.arg("fdlist").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if close {
        // SAFETY: close_leaked_fds 照它的说明能在 pre_exec 里调。
        unsafe { c.pre_exec(finyard_plugin::close_leaked_fds) };
    }
    match c.output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(e) => format!("起不来：{e}"),
    }
}

fn race_hook(fd: i32) {
    eprintln!("RACE fd={fd} with={} without={}", child_fds(true), child_fds(false));
}

pub fn fdrecv(rest: &[String]) {
    if rest.iter().any(|a| a == "deaf") {
        // SAFETY: 这时只有主线程（安全计时器的线程不读环境变量）。
        unsafe { std::env::remove_var(finyard_plugin::chan::ENV) };
    }
    if rest.iter().any(|a| a == "race") {
        finyard_plugin::test_chan_hook(race_hook);
    }
    let me = std::env::var("FINYARD_PLUGIN_ID").unwrap_or_default();
    App::new(())
        .serve("test.fd", move |_, cx, req| match cx.take_fd() {
            Some(fd) => {
                let mut f = std::fs::File::from(fd);
                let _ = writeln!(f, "{me} {}", req.method);
                eprintln!("FDRECV {} {}", req.method, f.as_raw_fd());
                Serve::Now(Ok(json!({})))
            }
            None => Serve::Now(Err(CallError {
                code: "bad_args".into(),
                text: Some("没带描述符".into()),
            })),
        })
        .on("sleep", |_, _, _, args| {
            let ms = args.first().and_then(Value::as_u64).unwrap_or(1000);
            eprintln!("SLEEP {ms}");
            std::thread::sleep(Duration::from_millis(ms));
            Ok(())
        })
        .on("callwait", |_, cx, _, _| {
            let r = cx.call_timeout("test.nobody", "wait", json!({}), Duration::from_secs(30));
            eprintln!("CALLWAIT {r:?}");
            Ok(())
        })
        .run();
    eprintln!("FDRECV_END");
}

pub fn fdsdk() {
    let at_exec = open_fds();
    let id3 = ident(3);
    eprintln!(
        "FDS0 open={at_exec:?} chan3={} env={:?}",
        finyard_plugin::chan::is_local_dgram(3),
        std::env::var(finyard_plugin::chan::ENV).ok()
    );
    let app = App::new(());
    let now = open_fds();
    let moved = now.iter().copied().find(|&fd| fd != 3 && id3.is_some() && ident(fd) == id3);
    let not_cloexec: Vec<i32> = now.iter().copied().filter(|&fd| fd > 2 && !cloexec(fd)).collect();
    eprintln!(
        "FDS1 moved={} moved_cloexec={} not_cloexec={not_cloexec:?} env={:?} child={}",
        moved.is_some(),
        moved.is_some_and(cloexec),
        std::env::var(finyard_plugin::chan::ENV).ok(),
        child_fds(false)
    );
    app.run();
}
