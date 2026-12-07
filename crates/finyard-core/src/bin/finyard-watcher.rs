//! 看门进程和闸门（D1、D5）。不链接 Slint；先冻后杀和主程序用同一份代码（`finyard_core::reap`）。
//!
//!   finyard-watcher --gate <插件程序> [参数…]   闸门：从标准输入读到 `go\n` 才换成插件程序
//!   finyard-watcher --watch <watcher.log>       看门：标准输入收登记，标准输出回确认
//!
//! 看门协议（每行一条）：
//!   看门 → 主程序  ready                    报到
//!   主程序 → 看门  reg <pid> <start_us>     登记；自己再查一遍启动时间，对得上才回 ok
//!   主程序 → 看门  done <pid> <start_us>    删登记，两样都对得上才删
//!   看门 → 主程序  ok <pid> | err <pid> <原因>   回 reg
//!   看门 → 主程序  done <pid>              回 done：每一行 done 都按顺序回一行，不管删没删到。
//!                                          主程序收到它才回收根进程（D5「先删登记、后回收」）
use finyard_core::log::Rotating;
use finyard_core::reap::{self, Ident, Look};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

fn main() {
    // 只留 0、1、2。主程序那边建管道和设「执行时关闭」不是一步完成的，别的线程恰好在这时起子进程，
    // 描述符可能漏进来；在这里关掉，插件和看门进程都拿不到别人的管道。
    close_from(3);
    let args: Vec<OsString> = std::env::args_os().collect();
    match args.get(1).and_then(|a| a.to_str()) {
        Some("--gate") if args.len() >= 3 => gate(&args[2..]),
        Some("--watch") if args.len() == 3 => watch(std::path::Path::new(&args[2])),
        _ => {
            eprintln!("用法：finyard-watcher --gate <程序> [参数…] | --watch <日志文件>");
            std::process::exit(2);
        }
    }
}

fn close_from(min: i32) {
    // SAFETY: 先问大小再按大小给缓冲；之后只 close 列出来的号。
    unsafe {
        let need = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
        if need <= 0 {
            return;
        }
        let mut buf = vec![0u8; need as usize * 2];
        let got = libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), buf.len() as i32);
        let n = got.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
        let list = std::slice::from_raw_parts(buf.as_ptr() as *const libc::proc_fdinfo, n);
        for fd in list.iter().map(|i| i.proc_fd).filter(|&fd| fd >= min) {
            libc::close(fd);
        }
    }
}

/// 闸门：只读这 3 个字节。逐字节读，不多读，插件读到的第一行就是 `hello`。
fn gate(cmd: &[OsString]) {
    let mut got = [0u8; 3];
    for b in got.iter_mut() {
        // SAFETY: 读一个字节进有效的缓冲。
        if unsafe { libc::read(0, (b as *mut u8).cast(), 1) } != 1 {
            // 主程序没了（读到结尾）或出错：插件代码一行都不跑
            unsafe { libc::_exit(0) };
        }
    }
    if &got != b"go\n" {
        unsafe { libc::_exit(0) };
    }
    let err = std::process::Command::new(&cmd[0]).args(&cmd[1..]).exec();
    eprintln!("finyard-watcher：换成插件程序失败：{err}");
    std::process::exit(127);
}

/// 测试入口（F1）：`FINYARD_TEST_*` 只在测试里设。`gens` 形如 `0,2`，空表示每一代都算。
fn test_for_this_gen(key: &str, wgen: u64) -> bool {
    match std::env::var(format!("{key}_GENS")) {
        Ok(list) => list.split(',').any(|g| g.trim().parse() == Ok(wgen)),
        Err(_) => std::env::var(key).is_ok(),
    }
}

fn test_n(key: &str) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn watch(log_path: &std::path::Path) {
    // SAFETY: 只是设信号处理方式。
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let log = Rotating::new(log_path.to_path_buf(), 1 << 20);
    let mut out = std::io::stdout();
    let wgen: u64 = std::env::var("FINYARD_WATCHER_GEN").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let no_ready = test_for_this_gen("FINYARD_TEST_NO_READY", wgen);
    let stall = test_for_this_gen("FINYARD_TEST_WATCHER_STALL", wgen);
    // 不给 `_GENS` 时每一代都晚
    let delay_gens = std::env::var("FINYARD_TEST_REG_DELAY_GENS").map_or(true, |l| l.split(',').any(|g| g.trim().parse() == Ok(wgen)));
    let delay = if delay_gens { test_n("FINYARD_TEST_REG_DELAY_MS") } else { 0 };
    let allow_fake = std::env::var("FINYARD_TEST_ALLOW_FAKE").is_ok();
    // 测试：回 done 之前先等这么久，再看一眼根进程还在不在（审查 1-1 的检查看它）
    let done_gens = std::env::var("FINYARD_TEST_DONE_DELAY_GENS").map_or(true, |l| l.split(',').any(|g| g.trim().parse() == Ok(wgen)));
    let done_delay = if done_gens { test_n("FINYARD_TEST_DONE_DELAY_MS") } else { 0 };
    // 测试：报到前先等一会儿（让启动请求排着），报到后马上退出（审查 1-3 的先后）
    if test_for_this_gen("FINYARD_TEST_DIE_AFTER_READY", wgen) {
        std::thread::sleep(Duration::from_millis(300));
        let _ = out.write_all(b"ready\n").and_then(|_| out.flush());
        std::process::exit(0);
    }

    // 测试：这一代收到的 reg 一条都不回，收到这么多条以后关掉标准输入（主程序再写就 EPIPE），标准输出留着（审查 1-2）
    let deaf_after = if test_for_this_gen("FINYARD_TEST_DEAF_AFTER_REGS", wgen) {
        test_n("FINYARD_TEST_DEAF_AFTER_REGS")
    } else {
        0
    };
    if deaf_after > 0 {
        // 报到之前先等一会儿，让启动请求排着，报到时一起发出（截止一样）
        std::thread::sleep(Duration::from_millis(300));
    }
    if !no_ready {
        let _ = out.write_all(b"ready\n").and_then(|_| out.flush());
    }
    let mut regs_seen = 0;
    if stall {
        // 测试：报到后不再读。主程序死了（被过继给 launchd）就退出，不留下来。
        loop {
            std::thread::sleep(Duration::from_millis(100));
            // SAFETY: 只是系统调用。
            if unsafe { libc::getppid() } == 1 {
                return;
            }
        }
    }
    let mut regs: BTreeMap<i32, Ident> = BTreeMap::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let w: Vec<&str> = line.split_whitespace().collect();
        let parsed = match w.as_slice() {
            [cmd, pid, start] => pid.parse::<i32>().ok().zip(start.parse::<u64>().ok()).map(|(p, s)| (*cmd, p, s)),
            _ => None,
        };
        match parsed {
            // 不回话；收够了就关掉标准输入
            Some(("reg", _, _)) if deaf_after > 0 && regs_seen + 1 < deaf_after => regs_seen += 1,
            Some(("reg", _, _)) if deaf_after > 0 => {
                // SAFETY: 关自己的标准输入。之后不再读它。
                unsafe { libc::close(0) };
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    // SAFETY: 只是系统调用。主程序没了就退出，不留下来
                    if unsafe { libc::getppid() } == 1 {
                        return;
                    }
                }
            }
            Some(("reg", pid, start)) => {
                regs_seen += 1;
                std::thread::sleep(Duration::from_millis(delay));
                let reply = match reap::look(pid) {
                    Look::Found(id) if id.start_us == start => {
                        regs.insert(pid, id);
                        format!("ok {pid}")
                    }
                    Look::Found(_) => format!("err {pid} start-mismatch"),
                    Look::Gone => format!("err {pid} gone"),
                    Look::Unknown(e) => format!("err {pid} unverifiable-{e}"),
                };
                // 主程序那头死了写会失败：不要紧，下一轮读就是结尾
                let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
            }
            Some(("regfake", pid, start_us)) if allow_fake => {
                regs.insert(
                    pid,
                    Ident {
                        pid,
                        start_us,
                        pgid: pid,
                        ppid: 0,
                    },
                );
                let _ = writeln!(out, "ok {pid}").and_then(|_| out.flush());
            }
            Some(("done", pid, start)) => {
                if regs.get(&pid).is_some_and(|id| id.start_us == start) {
                    regs.remove(&pid);
                }
                if done_delay > 0 {
                    std::thread::sleep(Duration::from_millis(done_delay));
                    // 僵尸查不到启动时间（proc_pidinfo 回 ESRCH），但还占着进程号：发 0 号信号能成
                    let root = match reap::sig(pid, 0) {
                        reap::Sent::Ok => "还占着进程号",
                        reap::Sent::NoSuch => "不在了",
                        _ => "查不了",
                    };
                    log.line(&format!("TEST_DONE {pid}：回话之前根进程{root}"));
                }
                let _ = writeln!(out, "done {pid}").and_then(|_| out.flush());
            }
            _ if line.is_empty() => {}
            _ => log.line(&format!("看不懂的一行：{line}")),
        }
    }
    // 读到结尾：主程序没了。正常退出时登记都已删掉。
    if regs.is_empty() {
        return;
    }
    let roots: Vec<Ident> = regs.into_values().collect();
    let rep = reap::reap_all(&roots, Instant::now() + Duration::from_millis(500));
    log.line(&format!("主程序没了：{} 个登记，{}", roots.len(), rep.line()));
}
