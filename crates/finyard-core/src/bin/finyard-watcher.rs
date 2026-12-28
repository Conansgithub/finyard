//! 看门进程和闸门（D1、D5）。零 GUI 依赖；先冻后杀和主程序用同一份代码（`finyard_core::reap`）。
//!
//!   finyard-watcher --gate <插件程序> [参数…]   闸门：从标准输入读到 `go\n` 才换成插件程序。
//!                                               有 `FINYARD_CHAN=3` 时 3 号是递描述符的通道，留着
//!   finyard-watcher --watch <watcher.log>       看门：标准输入收登记，标准输出回确认
//!
//! 看门协议（每行一条）：
//!   看门 → 主程序  ready                    报到
//!   主程序 → 看门  reg <pid> <start_us>     登记；自己再查一遍启动时间，对得上才回 ok
//!   主程序 → 看门  done <pid> <start_us>    删登记，两样都对得上才删
//!   主程序 → 看门 dreg <pid> <唯一编号> 登记插件脱离了的后代：按唯一编号核对，对得上回 ok d
//!   主程序 → 看门  ddone <pid> <唯一编号>   删这个登记，回 done d
//!   看门 → 主程序  ok <pid> <start_us> | err <pid> <原因>   回 reg（带启动时间，主程序按这一对配）
//!   看门 → 主程序  ok d <pid> <编号> | err d <pid> <编号> <原因> | done d <pid> <编号>   回 dreg、ddone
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
    let args: Vec<OsString> = std::env::args_os().collect();
    let mode = args.get(1).and_then(|a| a.to_str());
    // 只留该留的。主程序那边建管道和设「执行时关闭」不是一步完成的，别的线程恰好在这时起子进程，
    // 描述符可能漏进来；在这里关掉，插件和看门进程都拿不到别人的管道。列不全就退出，不带着可能漏进来的描述符往下走。
    let keep = match mode {
        // 闸门：有通道时 3 号是它，先核对是本机数据报套接字，再从 4 号关
        Some("--gate") if std::env::var_os(finyard_plugin::chan::ENV).is_some_and(|v| v == "3") => {
            if !finyard_plugin::chan::is_local_dgram(3) {
                eprintln!("finyard-watcher：FINYARD_CHAN=3，可是 3 号不是本机的数据报套接字，不起插件");
                std::process::exit(1);
            }
            4
        }
        _ => 3,
    };
    let fail_at = match mode {
        Some("--gate") => {
            let n = test_n("FINYARD_GATE_TEST_LIST_FAIL");
            // SAFETY: 这时只有主线程。
            unsafe { std::env::remove_var("FINYARD_GATE_TEST_LIST_FAIL") };
            n
        }
        _ => test_n("FINYARD_TEST_WATCH_LIST_FAIL"),
    };
    if let Err(e) = close_from(keep, fail_at) {
        eprintln!("finyard-watcher：关描述符失败：{e}");
        std::process::exit(1);
    }
    match mode {
        Some("--gate") if args.len() >= 3 => gate(&args[2..]),
        Some("--watch") if args.len() == 3 => watch(std::path::Path::new(&args[2])),
        _ => {
            eprintln!("用法：finyard-watcher --gate <程序> [参数…] | --watch <日志文件>");
            std::process::exit(2);
        }
    }
}

/// 自己开着的描述符。问大小、取列表两次调用都要成功；取到的正好塞满缓冲就当可能没取全，加倍再取。
/// `fail_at` 是测试入口：第 1、2 次调用假装失败。
fn list_fds(fail_at: u64) -> Result<Vec<i32>, String> {
    let err = || std::io::Error::last_os_error();
    // SAFETY: 先问大小再按大小给缓冲。
    let need = if fail_at == 1 {
        -1
    } else {
        unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) }
    };
    if need <= 0 {
        return Err(format!("问描述符表多大失败：{}", err()));
    }
    let mut cap = need as usize * 2;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: 按缓冲的大小取。
        let got = if fail_at == 2 {
            -1
        } else {
            unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), cap as i32) }
        };
        if got <= 0 {
            return Err(format!("取描述符表失败：{}", err()));
        }
        if got as usize >= cap {
            cap *= 2;
            continue;
        }
        let n = got as usize / std::mem::size_of::<libc::proc_fdinfo>();
        // SAFETY: 内核填了 n 个。
        let list = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const libc::proc_fdinfo, n) };
        return Ok(list.iter().map(|i| i.proc_fd).collect());
    }
}

/// 关掉 `min` 号以后的全部；关完再列一次，确认一个不剩。
fn close_from(min: i32, fail_at: u64) -> Result<(), String> {
    for fd in list_fds(fail_at)?.into_iter().filter(|&fd| fd >= min) {
        // SAFETY: 只关列出来的号。
        unsafe { libc::close(fd) };
    }
    let left: Vec<i32> = list_fds(0)?.into_iter().filter(|&fd| fd >= min).collect();
    if left.is_empty() { Ok(()) } else { Err(format!("关完还剩 {left:?}")) }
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
    // 测试：回 done 之前先等这么久，再看一眼根进程还在不在
    let done_gens = std::env::var("FINYARD_TEST_DONE_DELAY_GENS").map_or(true, |l| l.split(',').any(|g| g.trim().parse() == Ok(wgen)));
    let done_delay = if done_gens { test_n("FINYARD_TEST_DONE_DELAY_MS") } else { 0 };
    // 测试：报到前先等一会儿（让启动请求排着），报到后马上退出
    if test_for_this_gen("FINYARD_TEST_DIE_AFTER_READY", wgen) {
        std::thread::sleep(Duration::from_millis(300));
        let _ = out.write_all(b"ready\n").and_then(|_| out.flush());
        std::process::exit(0);
    }

    // 测试：这一代收到的 reg 一条都不回，收到这么多条以后关掉标准输入（主程序再写就 EPIPE），标准输出留着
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
    // 脱离的后代：进程号 → 唯一编号。主程序没了时按编号收（reap_ids），不按组
    let mut dregs: BTreeMap<i32, u64> = BTreeMap::new();
    let dreg_delay = test_n("FINYARD_TEST_DREG_DELAY_MS");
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
                        format!("ok {pid} {start}")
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
            Some(("dreg", pid, uid)) => {
                std::thread::sleep(Duration::from_millis(dreg_delay));
                let reply = match reap::uniq(pid) {
                    Ok((u, _)) if u == uid => {
                        dregs.insert(pid, uid);
                        log.line(&format!("接管脱离的后代 {pid}（编号 {uid}）"));
                        format!("ok d {pid} {uid}")
                    }
                    _ => format!("err d {pid} {uid} gone"),
                };
                let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
            }
            Some(("ddone", pid, uid)) => {
                if dregs.get(&pid) == Some(&uid) {
                    dregs.remove(&pid);
                }
                let _ = writeln!(out, "done d {pid} {uid}").and_then(|_| out.flush());
            }
            _ if line.is_empty() => {}
            _ => log.line(&format!("看不懂的一行：{line}")),
        }
    }
    // 读到结尾：主程序没了。正常退出时登记都已删掉。
    if !regs.is_empty() {
        let roots: Vec<Ident> = regs.into_values().collect();
        let rep = reap::reap_all(&roots, Instant::now() + Duration::from_millis(500));
        log.line(&format!("主程序没了：{} 个登记，{}", roots.len(), rep.line()));
    }
    if !dregs.is_empty() {
        let ids: Vec<(i32, u64)> = dregs.into_iter().collect();
        let rep = reap::reap_ids(&ids, Instant::now() + Duration::from_millis(500));
        log.line(&format!("主程序没了：脱离的后代 {} 个，{}", ids.len(), rep.line()));
    }
}
