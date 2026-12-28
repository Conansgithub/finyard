//! 集成检查：插件进程从启动到回收的完整生命周期。不开窗口。
//!
//! 都标了 `ignore`：要起几百个进程、要等几十秒，不放进平常的 `cargo test`。
//! 跑法见 `scripts/lifecycle.sh`（先编 `testkit`，再一项一项跑：`--ignored --test-threads=1`）。
//!
//! 每项起一个不带界面的测试用主程序（`examples/testhost.rs`），从外面杀它、杀插件。
//! 所有相关进程的参数里都带这一项独有的标记（数据目录的路径），收尾按标记查全系统进程列表；
//! 查进程列表失败算检查失败，不算没有残留（F1）。原始输出写到 `evidence/step1/lifecycle-<项>.txt`。
use finyard_core::procinfo::{footprint, mono_ms};
use finyard_core::reap::{self, Look};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::*;

// ───────────────────────────── 开头先解决的两条（REVIEW-3）

/// 看门进程报到后停止读、管道被填满：之后每个启动请求都在 250 毫秒左右得到「登记失败」，
/// 管家线程还能处理取消；没有一个放行。
/// 写缓冲积压 5 秒后看门进程算死一次、被换掉；换了以后新的启动请求能放行。
/// 闸门要等看门进程说删了登记才回收。这个看门进程不读，删登记写不进去，
/// 所以闸门留成僵尸（占着进程号）、等它的线程和管道都留着，直到它 5 秒后被换掉。线程、文件数回到基线
/// 改成从换掉那一刻起 1 秒内核对（绝对截止）。1.5 秒那一刻核对的是：每个登记都有结论、没有放行、没有活着的闸门。
#[test]
#[ignore]
fn r1_watcher_stops_reading() {
    let mut r = Run::new(
        "r1-pipe-full",
        &[("FINYARD_TEST_WATCHER_STALL_GENS", "0"), ("FINYARD_TEST_WATCHER_FILL", "200000")],
    );
    let ready0 = r.wait("WATCHER_READY 0", 5000);
    let w0 = r.watcher_pid(0);
    std::thread::sleep(Duration::from_millis(300));
    let (th0, fd0, ..) = r.stats();
    for i in 0..5 {
        r.start(&format!("p{i}"), "kit", "");
    }
    let mut worst: f64 = 0.0;
    for i in 0..5 {
        let s = r.wait(&format!("SPAWNED p{i} "), 5000);
        let e = r.wait(&format!("GEN_END p{i} "), 3000);
        assert!(e.contains("看门进程没确认"), "{e}");
        let d = t_of(&e) - t_of(&s);
        worst = worst.max(d);
        r.note(&format!("p{i}：起闸门到登记失败 {d:.1} ms"));
        assert!((230.0..=450.0).contains(&d), "p{i} 用了 {d} ms");
    }
    // 管道还满着：再起一个、马上取消，取消当场有结论；再起一个，照样 250 毫秒左右失败
    r.start("c", "kit", "");
    r.wait("SPAWNED c ", 5000);
    let t0 = mono_ms();
    r.cmd("stop c");
    let st = r.wait("STATE c 6 Stopped", 2000);
    r.note(&format!("取消：stop 到「已停」{:.1} ms", t_of(&st) - t0));
    assert!(t_of(&st) - t0 < 200.0);
    r.start("q", "kit", "");
    let s = r.wait("SPAWNED q ", 5000);
    let e = r.wait("GEN_END q ", 3000);
    let d = t_of(&e) - t_of(&s);
    r.note(&format!("取消之后再起：{d:.1} ms 登记失败"));
    assert!((230.0..=450.0).contains(&d));
    std::thread::sleep(Duration::from_millis(1500));
    let ids = ["p0", "p1", "p2", "p3", "p4", "c", "q"];
    let concluded = ids.iter().filter(|id| r.count(&format!("GEN_END {id} ")) == 1).count();
    // 进程表里僵尸的命令行不带参数（没有标记），这里找的是还活着的闸门
    let gates: Vec<String> = r.ps().into_iter().filter(|p| p.cmd.contains("--gate")).map(|p| p.cmd).collect();
    let (th1, fd1, stuck, _) = r.stats();
    r.note(&format!(
        "1.5 秒后：{concluded}/7 个登记有结论，放行 {}，活着的闸门 {gates:?}；等着回收的这时线程 {th0} → {th1}，文件 {fd0} → {fd1}；最慢一个 {worst:.1} ms",
        r.count("RELEASED")
    ));
    assert_eq!((concluded, r.count("RELEASED")), (7, 0));
    assert!(gates.is_empty() && stuck == 0);
    // 积压 5 秒：不读的那个被杀掉、回收，算死一次；新的报到后，启动请求能放行
    let down = r.wait("WATCHER_DOWN 0", 6000);
    let d = t_of(&down) - t_of(&ready0);
    let old_alive = matches!(reap::look(w0), Look::Found(_));
    r.note(&format!("报到（缓冲从这时起积压）到算死一次 {d:.1} ms：{down}；旧看门进程还在 {old_alive}"));
    assert!(down.contains("5 秒不读") && (4950.0..=5300.0).contains(&d) && !old_alive, "{down}");
    // 换掉的那一刻起 1 秒内：闸门都回收了，线程、文件数回到基线（每个插件一直开着自己的日志文件，7 个）
    let t_down = t_of(&down);
    let back = loop {
        let (th, fd, stuck, _) = r.stats();
        let t = mono_ms() - t_down;
        if (th, fd, stuck) == (th0, fd0 + 7, 0) || t > 1000.0 {
            break (th, fd, stuck, t);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    r.note(&format!(
        "换掉看门进程后 {:.1} ms：线程 {th0} → {}，文件 {fd0} → {}（7 个插件日志），THREAD_STUCK {}",
        back.3, back.0, back.1, back.2
    ));
    assert!((back.0, back.1, back.2) == (th0, fd0 + 7, 0) && back.3 <= 1000.0, "{back:?}");
    r.wait("WATCHER_READY 1", 3000);
    r.start("ok", "kit", "");
    let run = r.wait("STATE ok 8 Running", 5000);
    r.note(&format!("换了看门进程以后：{run}"));
    r.finish();
}

/// 报到之前取消启动：请求当场有结论，之后报到了也不放行。
#[test]
#[ignore]
fn r2a_cancel_before_ready() {
    let mut r = Run::new("r2a-cancel-before-ready", &[("FINYARD_TEST_NO_READY_GENS", "0")]);
    r.start("a", "kit", "");
    r.wait("SPAWNED a 1", 5000);
    std::thread::sleep(Duration::from_millis(300));
    let t0 = mono_ms();
    r.cmd("stop a");
    let st = r.wait("STATE a 1 Stopped", 2000);
    let end = r.wait("GEN_END a 1", 10);
    r.note(&format!("取消：{:.1} ms 有结论（{end}）", t_of(&st) - t0));
    assert!(t_of(&st) - t0 < 200.0);
    assert!(!r.ps().iter().any(|p| p.cmd.contains("--gate")), "闸门进程还在");
    // 5 秒后第 0 代算死一次，第 1 代报到：排着的登记已撤销，不会发出去、不会放行
    r.wait("WATCHER_DOWN 0", 7000);
    r.wait("WATCHER_READY 1", 3000);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(r.count("RELEASED"), 0);
    r.note("新看门进程报到后 600 ms：没有放行");
    r.finish();
}

/// 崩溃恢复到 3 秒时取消还排着的登记：看门进程刚被杀、新的不报到，插件同时崩了。
#[test]
#[ignore]
fn r2b_cancel_at_recover_deadline() {
    let mut r = Run::new("r2b-cancel-at-3s", &[("FINYARD_TEST_NO_READY_GENS", "1")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let w0 = r.watcher_pid(0);
    let p = r.pid_of("a");
    sig(w0, libc::SIGKILL);
    sig(p, libc::SIGKILL);
    r.note(&format!("kill -9 看门进程 {w0} 和插件 {p}"));
    let ex = r.wait("EXITED a 1", 3000);
    let at: f64 = ex.split("at=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
    r.wait("SPAWNED a 2", 3000);
    let err = r.wait("STATE a 2 Error", 5000);
    assert!(err.contains("3 秒内没恢复"), "{err}");
    let d = t_of(&err) - at;
    r.note(&format!("根进程退出到「出错：3 秒内没恢复」{d:.1} ms"));
    assert!((2990.0..=3150.0).contains(&d), "{d}");
    assert!(!r.ps().iter().any(|p| p.cmd.contains("--gate")), "闸门进程还在");
    r.wait("WATCHER_DOWN 1", 4000);
    r.wait("WATCHER_READY 2", 3000);
    std::thread::sleep(Duration::from_millis(600));
    assert!(!r.all().iter().any(|l| l.contains("RELEASED a 2")), "迟到的放行");
    r.note("第 2 代看门进程报到后 600 ms：第 2 代插件没有放行");
    r.finish();
}

/// 清理的截止管到一轮里面：列进程慢、缓冲要加倍很多次、3 个根同时重新登记失败，
/// 一共一次清理，不超过 500 毫秒加一点余量。
#[test]
#[ignore]
fn r3_reap_deadline_inside_round() {
    let env = [
        ("FINYARD_TEST_LIST_SLOW_MS", "40"),
        ("FINYARD_TEST_LIST_CAP", "1"),
        ("FINYARD_TEST_REG_DELAY_MS", "600"),
        ("FINYARD_TEST_REG_DELAY_GENS", "1"),
    ];
    let mut r = Run::new("r3-reap-deadline", &env);
    for id in ["a", "b", "c"] {
        r.start(id, "kit-child", "");
    }
    for id in ["a", "b", "c"] {
        r.wait(&format!("HANDSHAKE {id} "), 5000);
    }
    std::thread::sleep(Duration::from_millis(500));
    let w0 = r.watcher_pid(0);
    sig(w0, libc::SIGKILL);
    r.note(&format!("kill -9 看门进程 {w0}"));
    let un = r.wait("WATCHER_UNWATCHED", 3000);
    // （R2-2）：清理改由主程序拿着回收锁做，报告是主程序的 REAPED 行
    let rep = r.wait("REAPED ", 3000);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(r.count("REAPED "), 1, "同一批失败的根要共用一次清理");
    assert!(un.split(' ').nth(2).unwrap().split(',').count() == 3, "{un}");
    let ms: f64 = rep.split("用时 ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
    r.note(&format!("一次清理 3 个根：{ms} ms（{rep}）"));
    let roots = rep.split("REAPED ").nth(1).unwrap().split(' ').next().unwrap().split(',').count();
    assert!(roots == 3 && rep.contains("没扫稳 1"), "{rep}");
    assert!(ms <= 600.0, "{ms}");
    for id in ["a", "b", "c"] {
        let e = r
            .all()
            .into_iter()
            .find(|l| l.contains(&format!("STATE {id} ")) && l.contains("Error"))
            .unwrap_or_default();
        assert!(e.contains("看门进程没接管"), "{e}");
    }
    let left = r.wait_gone(mono_ms(), 3000, |p| p.cmd.contains("finyard-watcher --watch"));
    r.note(&format!("插件进程：{left:?}"));
    assert!(left.is_ok());
    r.finish();
}

// ───────────────────────────── 方案页的目标

/// 杀掉一个插件：60 秒内 3 次。前两次退出到新一代握手完都不超过 3 秒、旧一代的后代都没了；
/// 第 3 次后是「出错」，之后 10 秒内没有新进程。
#[test]
#[ignore]
fn kill_plugin_three_times() {
    let mut r = Run::new("kill-plugin", &[]);
    r.start("a", "kit-child", "");
    let t_start = Instant::now();
    for n in 1..=3u64 {
        r.wait(&format!("STATE a {n} Running"), 5000);
        std::thread::sleep(Duration::from_millis(500));
        let p = r.pid_of("a");
        let kids: Vec<i32> = r.ps().into_iter().filter(|x| x.ppid == p).map(|x| x.pid).collect();
        assert_eq!(kids.len(), 1, "kit-child 应有 1 个同组子进程");
        sig(p, libc::SIGKILL);
        r.note(&format!("第 {n} 次 kill -9 {p}（子进程 {kids:?}）"));
        let ex = r.wait(&format!("EXITED a {n} "), 3000);
        let at: f64 = ex.split("at=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        if n < 3 {
            let hs = r.wait(&format!("HANDSHAKE a {} ", n + 1), 4000);
            let d = t_of(&hs) - at;
            let alive: Vec<i32> = kids.iter().copied().filter(|&k| matches!(reap::look(k), Look::Found(_))).collect();
            r.note(&format!("第 {n} 次：退出到新一代握手完 {d:.1} ms；旧一代后代还在的 {alive:?}"));
            assert!(d <= 3000.0, "{d}");
            assert!(alive.is_empty());
        } else {
            let e = r.wait("STATE a 3 Error", 3000);
            r.note(&format!("第 3 次后：{e}"));
            let spawned = r.count("SPAWNED a ");
            std::thread::sleep(Duration::from_secs(10));
            assert_eq!(r.count("SPAWNED a "), spawned, "10 秒内又起了新进程");
            let plugins: Vec<String> = r.ps().into_iter().filter(|p| p.cmd.contains("/testkit ")).map(|p| p.cmd).collect();
            r.note(&format!("之后 10 秒：没有新一代；testkit 进程 {plugins:?}"));
            assert!(plugins.is_empty());
        }
    }
    r.note(&format!("3 次一共用了 {:.1} 秒（要在 60 秒内）", t_start.elapsed().as_secs_f64()));
    assert!(t_start.elapsed() < Duration::from_secs(60));
    r.finish();
}

/// 插件卡住：SIGSTOP 到「没响应」不超过 5 秒；SIGCONT 回到「在跑」，还是同一代。
#[test]
#[ignore]
fn hang_detected() {
    let mut r = Run::new("hang", &[]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let p = r.pid_of("a");
    let t0 = mono_ms();
    sig(p, libc::SIGSTOP);
    r.note(&format!("SIGSTOP {p}"));
    let u = r.wait("STATE a 1 Unresponsive", 6000);
    let d = t_of(&u) - t0;
    r.note(&format!("到「没响应」{d:.1} ms"));
    assert!(d <= 5000.0);
    let t1 = mono_ms();
    sig(p, libc::SIGCONT);
    let back = r.wait_n("STATE a 1 Running", 2, 3000);
    r.note(&format!("SIGCONT 到「在跑」{:.1} ms，同一代", t_of(&back) - t1));
    assert_eq!(r.count("GEN_END"), 0);
    let (_, _, _, gap) = r.stats();
    r.note(&format!("调用方的线程一轮最长 {gap} ms"));
    r.finish();
}

/// 强杀主程序 5 次：带一个听话的插件和 stubborn，都不超过 3 秒，没有残留。
#[test]
#[ignore]
fn kill_host_five_times() {
    for i in 0..5 {
        let mut r = Run::new(&format!("kill-host-{i}"), &[]);
        r.start("kit", "kit-child", "");
        r.start("stub", "stubborn", "1");
        r.wait("STATE kit 1 Running", 5000);
        r.wait("STATE stub 2 Running", 5000);
        std::thread::sleep(Duration::from_millis(500));
        let before: Vec<String> = r.ps().into_iter().map(|p| format!("{} {} {}", p.pid, p.ppid, p.cmd)).collect();
        r.note(&format!("强杀前带标记的进程 {} 个：{before:?}", before.len()));
        assert!(before.len() >= 7, "主程序、看门、kit 和子进程、stubborn 和 2 个子进程");
        let t0 = mono_ms();
        r.kill_host();
        let gone = r.wait_gone(t0, 3000, |_| false);
        r.note(&format!("第 {i} 次：{gone:?}"));
        assert!(gone.is_ok(), "{gone:?}");
        std::thread::sleep(Duration::from_millis(100));
        r.finish();
    }
}

/// 轻插件进程的内存：发行版 testkit 听话的那个，`ri_phys_footprint` 不超过 5 MB。
#[test]
#[ignore]
fn light_plugin_memory() {
    let rel = bin_dir().join("../release/testkit");
    assert!(rel.exists(), "先 cargo build --release -p finyard-plugins");
    let mut r = Run::new("plugin-memory", &[]);
    link(&rel, &r.home.join("plugins/kit/testkit"));
    r.start("kit", "kit", "");
    r.wait("STATE kit 1 Running", 5000);
    let p = r.pid_of("kit");
    let mut worst = 0;
    for s in 0..10 {
        std::thread::sleep(Duration::from_millis(500));
        let f = footprint(p).expect("查内存失败，算检查失败");
        worst = worst.max(f);
        r.note(&format!("第 {s} 次：{f} 字节（{:.2} MB）", f as f64 / 1048576.0));
    }
    assert!(worst <= 5 << 20, "{worst}");
    r.finish();
}

// ───────────────────────────── F4 里和进程有关的

/// 正常退出：3 秒内全部插件进程没了（带 stubborn，走完 bye、SIGTERM、先冻后杀）。
#[test]
#[ignore]
fn normal_quit() {
    let mut r = Run::new("quit", &[]);
    r.start("kit", "kit-child", "");
    r.start("stub", "stubborn", "1");
    r.wait("STATE kit 1 Running", 5000);
    r.wait("STATE stub 2 Running", 5000);
    std::thread::sleep(Duration::from_millis(500));
    let t0 = mono_ms();
    r.cmd("quit");
    let gone = r.wait_gone(t0, 3000, |p| p.pid == r.host_pid);
    r.wait("SHUTDOWN_DONE", 3000);
    r.note(&format!("quit 到插件进程全没了：{gone:?}"));
    assert!(gone.is_ok());
    r.finish();
}

/// F4「正常退出和崩溃」的后一半：发行版构建下测试命令 `panic`，主线程 panic，`panic = "abort"` 让整个进程立刻死掉；
/// 看门进程 3 秒内收掉全部插件，`watcher.log` 里有一行。用的是发行版的测试用主程序和看门进程。
/// 真主程序 `finyard` 的 `panic` 命令要开窗口，这里不跑。
#[test]
#[ignore]
fn host_panic_release() {
    let rel = bin_dir().join("../release");
    for b in ["examples/testhost", "finyard-watcher"] {
        assert!(
            rel.join(b).exists(),
            "没有发行版的 {b}：先 cargo build --release -p finyard-core --bins --examples（scripts/lifecycle.sh 会做）"
        );
    }
    let mut r = Run::make("lifecycle", "host-panic", &[], None, true);
    std::fs::create_dir_all(r.home.join("builtin")).unwrap();
    for (b, to) in [("examples/testhost", "testhost"), ("finyard-watcher", "finyard-watcher")] {
        let to = r.home.join("dist").join(to);
        std::fs::remove_file(&to).unwrap();
        link(&rel.join(b), &to);
    }
    r.launch();
    r.start("kit", "kit-child", "");
    r.start("stub", "stubborn", "1");
    r.wait("STATE kit 1 Running", 5000);
    r.wait("STATE stub 2 Running", 5000);
    std::thread::sleep(Duration::from_millis(500));
    let before = r.ps().len();
    r.note(&format!("panic 之前带标记的进程 {before} 个"));
    assert!(before >= 7, "主程序、看门、kit 和子进程、stubborn 和 2 个子进程");
    let t0 = mono_ms();
    r.cmd("panic");
    let gone = r.wait_gone(t0, 3000, |_| false);
    let status = r.wait_host_exit(3000);
    r.note(&format!("panic 到插件全没了：{gone:?}；主程序退出：{status:?}"));
    assert!(gone.is_ok(), "{gone:?}");
    assert_eq!(status, Some(libc::SIGABRT), "主程序不是 abort 掉的（发行版该是 panic = \"abort\"）");
    let log = std::fs::read_to_string(r.home.join("logs/watcher.log")).unwrap_or_default();
    let line = log.lines().find(|l| l.contains("主程序没了")).map(str::to_string);
    r.note(&format!("watcher.log：{line:?}"));
    assert!(line.is_some(), "watcher.log 里没有记录：{log}");
    r.finish();
}

/// 看门进程被杀：100 毫秒内重新登记完；再强杀主程序，没有残留。
/// 100 毫秒从发 SIGKILL 的那一刻算：发现它死之前的时间也算进去。
/// 用的是测试用主程序打出 `WATCHER_UP` 那一行的时刻，比管家真正登记完还晚（主循环一轮 10 毫秒），只会算多不会算少。
#[test]
#[ignore]
fn watcher_killed_then_host_killed() {
    let mut r = Run::new("watcher-killed", &[]);
    r.start("kit", "kit-child", "");
    r.start("stub", "stubborn", "1");
    r.wait("STATE kit 1 Running", 5000);
    r.wait("STATE stub 2 Running", 5000);
    let w0 = r.watcher_pid(0);
    let t_kill = mono_ms();
    sig(w0, libc::SIGKILL);
    let up = r.wait("WATCHER_UP 1", 3000);
    let d = t_of(&up) - t_kill;
    r.note(&format!("kill -9 看门进程 {w0}：{up}；从发 SIGKILL 到打出这一行 {d:.1} ms"));
    assert!(d <= 100.0 && ms_field(&up) <= 100.0 && up.contains("regs=2"), "{d} {up}");
    std::thread::sleep(Duration::from_millis(300));
    let t0 = mono_ms();
    r.kill_host();
    let gone = r.wait_gone(t0, 3000, |_| false);
    r.note(&format!("再强杀主程序：{gone:?}"));
    assert!(gone.is_ok());
    r.finish();
}

/// 可执行文件第一次执行：每次换成新拷的文件，5 次都到「在跑」，没有「看门进程没确认」。
#[test]
#[ignore]
fn first_exec_five_times() {
    for i in 1..=5 {
        let mut r = Run::with_bins("first-exec", &[], Some(i));
        r.start("kit", "kit", "");
        let ready = r.wait("WATCHER_READY 0", 6000);
        let run = r.wait("STATE kit 1 ", 6000);
        assert!(run.contains("Starting"));
        let hs = r.wait("STATE kit 1 Running", 6000);
        let rel = r.wait("RELEASED kit 1", 10);
        let pong = r.wait("PONG1 kit 1", 3000);
        r.note(&format!(
            "第 {i} 次：看门进程起到报到 {} ms，起闸门到放行 {} ms，放行到第一个 pong {} ms（{hs}）",
            ms_field(&ready),
            ms_field(&rel),
            ms_field(&pong)
        ));
        assert_eq!(r.count("没确认"), 0);
        let name = format!("first-exec-{i}");
        r.name = name;
        r.finish();
    }
}

/// 看门进程不报到：5 秒后算死一次、起下一个；连着 3 个都不报到，「出错：看门进程起不来」。
/// 这期间调用方的线程两次来叫之间没有被卡住。
#[test]
#[ignore]
fn watcher_never_ready() {
    let mut r = Run::new("watcher-noready", &[("FINYARD_TEST_NO_READY", "1")]);
    let t0 = mono_ms();
    r.start("kit", "kit", "");
    for g in 0..3 {
        let d = r.wait(&format!("WATCHER_DOWN {g}"), 7000);
        r.note(&format!("第 {g} 代：{:.1} ms 算死一次（{d}）", t_of(&d) - t0));
    }
    let e = r.wait("STATE kit 1 Error", 3000);
    r.note(&format!("{:.1} ms：{e}", t_of(&e) - t0));
    assert!(e.contains("看门进程起不来"));
    r.wait("WATCHER_GAVEUP", 10);
    let (_, _, _, gap) = r.stats();
    r.note(&format!("调用方的线程一轮最长 {gap} ms（每 10 ms 一轮）"));
    assert!(gap <= 50, "{gap}");
    assert!(!r.ps().iter().any(|p| p.cmd.contains("--gate")));
    r.finish();
}

/// 登记超时：看门进程每条登记晚 600 毫秒确认。约 250 毫秒报失败；迟到的确认到了以后没有放行，
/// 闸门进程不在了，插件程序从没换上。
#[test]
#[ignore]
fn registration_timeout() {
    let mut r = Run::new("reg-timeout", &[("FINYARD_TEST_REG_DELAY_MS", "600")]);
    r.wait("WATCHER_READY 0", 5000);
    r.start("kit", "kit", "");
    let s = r.wait("SPAWNED kit 1", 3000);
    let gate: i32 = s.rsplit(' ').next().unwrap().parse().unwrap();
    let e = r.wait("GEN_END kit 1", 3000);
    let d = t_of(&e) - t_of(&s);
    r.note(&format!("起闸门到登记失败 {d:.1} ms：{e}"));
    assert!((230.0..=400.0).contains(&d) && e.contains("看门进程没确认"));
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(r.count("RELEASED"), 0);
    let gate_alive = matches!(reap::look(gate), Look::Found(_));
    let started: Vec<_> = std::fs::read_dir(r.home.join("data/kit"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    r.note(&format!("迟到的确认之后：闸门进程还在 {gate_alive}，插件程序留下的记号 {started:?}"));
    assert!(!gate_alive && started.is_empty());
    r.finish();
}

/// 根身份不符：让看门进程登记一个无关的进程组，启动时间早 1 秒，然后关掉它的输入。
/// 看门进程记「根身份不符」，冻住 0、杀掉 0，无关的进程都还在、没被停住。
#[test]
#[ignore]
fn root_identity_mismatch() {
    let r = Run::new("mismatch", &[]);
    let tag = r.tag();
    let mut victim = Command::new(r.home.join("dist/testkit"))
        .args(["victim", &tag])
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let Look::Found(id) = reap::look(victim.id() as i32) else { panic!() };
    let log = r.home.join("mismatch-watcher.log");
    let mut w = Command::new(r.home.join("dist/finyard-watcher"))
        .arg("--watch")
        .arg(&log)
        .env("FINYARD_TEST_ALLOW_FAKE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(w.stdout.take().unwrap()).lines();
    assert_eq!(out.next().unwrap().unwrap(), "ready");
    let mut inp = w.stdin.take().unwrap();
    writeln!(inp, "regfake {} {}", id.pid, id.start_us - 1_000_000).unwrap();
    assert!(out.next().unwrap().unwrap().starts_with("ok"));
    drop(inp);
    let t = Instant::now();
    while w.try_wait().unwrap().is_none() {
        assert!(t.elapsed() < Duration::from_secs(5), "看门进程没退出");
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = std::fs::read_to_string(&log).unwrap();
    let victims: Vec<Ps> = r.ps().into_iter().filter(|p| p.cmd.contains("victim") || p.cmd.contains(" child ")).collect();
    let mut r = r;
    r.note(&format!("watcher.log：{}", text.trim()));
    r.note(&format!(
        "无关的进程：{:?}",
        victims.iter().map(|p| format!("{} {} {}", p.pid, p.stat, p.cmd)).collect::<Vec<_>>()
    ));
    assert!(text.contains("冻住 0，杀掉 0") && text.contains("根身份不符 1"), "{text}");
    assert_eq!(victims.len(), 3);
    assert!(victims.iter().all(|p| !p.stat.contains('T')), "有被停住的");
    // 收尾：victim 是测试直接起的子进程，没回收，杀它不会杀错；它的两个子进程在收尾按标记核对后杀掉
    let _ = victim.kill();
    let _ = victim.wait();
    r.finish_expect_residue();
}

/// 多个插件一起收：3 个插件，其中两个各起 300 个 setsid 子进程。共用一个截止，没扫稳 0，没有残留。
/// 主程序这边（正常退出）和看门进程那边（强杀主程序）各一次。
#[test]
#[ignore]
fn multi_reap_shared_deadline() {
    for (case, quit) in [("host", true), ("watcher", false)] {
        let mut r = Run::new(&format!("multi-{case}"), &[]);
        r.start("f1", "stubborn", "300");
        r.start("f2", "stubborn", "300");
        r.start("s", "stubborn", "1");
        for id in ["f1", "f2", "s"] {
            r.wait(&format!("STATE {id} "), 5000);
        }
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let n = r.ps().len();
            if n >= 2 + 3 + 2 * 301 + 2 {
                r.note(&format!("带标记的进程 {n} 个"));
                break;
            }
            assert!(Instant::now() < end, "30 秒内子进程没起齐：{n}");
            std::thread::sleep(Duration::from_millis(200));
        }
        let t0 = mono_ms();
        if quit {
            r.cmd("quit");
            let rep = r.wait("REAPED", 5000);
            r.note(&rep);
            assert!(rep.contains("没扫稳 0"), "{rep}");
            let killed: usize = rep.split("杀掉 ").nth(1).unwrap().split('，').next().unwrap().parse().unwrap();
            assert!(killed >= 600, "{killed}");
            assert_eq!(r.count("REAPED"), 1, "一次清理，共用一个截止");
        } else {
            r.kill_host();
        }
        let gone = r.wait_gone(t0, 5000, |p| quit && p.pid == r.host_pid);
        r.note(&format!("{case}：{gone:?}"));
        assert!(gone.is_ok());
        if !quit {
            std::thread::sleep(Duration::from_millis(200));
            let w = r.file("logs/watcher.log");
            r.note(&format!("watcher.log：{}", w.trim()));
            assert!(w.contains("没扫稳 0") && w.contains("3 个登记"), "{w}");
        }
        r.finish();
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// 已知收不到 1（对照，D6 第 1 条）：插件起一个同组子进程和一个 setsid 子进程后自己退出。
/// 同组的被收掉；setsid 的留下，父进程是 1。留下的由收尾杀掉。
/// 以后默认跟住后代、收得到它：这一项照清单写了 `detached = "keep"` 起（`x_track_keep` 是同一件事的新检查）。
#[test]
#[ignore]
fn known_leak_setsid_after_parent_exit() {
    let mut r = Run::new("leak-setsid", &[]);
    r.start_keep("lv", "leave", "");
    r.wait("EXITED lv 1", 5000);
    std::thread::sleep(Duration::from_millis(500));
    let kids: Vec<Ps> = r.ps().into_iter().filter(|p| p.cmd.contains(" child ")).collect();
    r.note(&format!(
        "留下的：{:?}",
        kids.iter().map(|p| format!("{} ppid={} {}", p.pid, p.ppid, p.cmd)).collect::<Vec<_>>()
    ));
    assert_eq!(kids.len(), 1, "同组的应已收掉，setsid 的应留下");
    assert_eq!(kids[0].ppid, 1);
    r.finish_expect_residue();
}

/// 已知收不到 2（对照，D6 第 2 条）：杀看门进程后立刻强杀主程序。
/// 听话的插件 3 秒内自己退出；stubborn 和它的后代留下。留下的由收尾杀掉。
#[test]
#[ignore]
fn known_leak_watcher_and_host_killed() {
    let mut r = Run::new("leak-gap", &[]);
    r.start("kit", "kit", "");
    r.start("stub", "stubborn", "1");
    r.wait("STATE kit 1 Running", 5000);
    r.wait("STATE stub 2 Running", 5000);
    std::thread::sleep(Duration::from_millis(500));
    let kit = r.pid_of("kit");
    let w0 = r.watcher_pid(0);
    sig(w0, libc::SIGKILL);
    r.kill_host();
    std::thread::sleep(Duration::from_secs(3));
    let left: Vec<Ps> = r.ps();
    r.note(&format!(
        "3 秒后：{:?}",
        left.iter().map(|p| format!("{} {}", p.pid, p.cmd)).collect::<Vec<_>>()
    ));
    assert!(!left.iter().any(|p| p.pid == kit), "听话的插件应自己退出");
    assert_eq!(left.iter().filter(|p| p.cmd.contains("stubborn") || p.cmd.contains(" child ")).count(), 3);
    r.finish_expect_residue();
}

/// 插件发得太多：这一代被结束（发得太多），第 3 次后「出错」，另一个插件不受影响，
/// 测试用主程序的内存峰值不超过基线加 50 MB。
#[test]
#[ignore]
fn flood() {
    let mut r = Run::new("flood", &[]);
    r.start("kit", "kit", "");
    r.wait("STATE kit 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let base = footprint(r.host_pid).expect("查内存失败");
    r.start("fl", "flood", "");
    let mut peak = base;
    let end = Instant::now() + Duration::from_secs(20);
    while !r.all().iter().any(|l| l.contains("STATE fl ") && l.contains("Error")) {
        peak = peak.max(footprint(r.host_pid).expect("查内存失败"));
        assert!(Instant::now() < end, "20 秒内 flood 没到出错");
        std::thread::sleep(Duration::from_millis(10));
    }
    let ends: Vec<String> = r.all().into_iter().filter(|l| l.contains("GEN_END fl")).collect();
    let last = r.all().into_iter().rev().find(|l| l.contains("STATE fl ")).unwrap();
    r.note(&format!("flood 各代结束：{ends:?}；最后：{last}"));
    assert_eq!(ends.len(), 3);
    assert!(ends.iter().all(|l| l.contains("发得太多")));
    // 直接先冻后杀，不发 bye、不等 SIGTERM：判定到根进程退出（已回收，进程号查不到了）
    for e in &ends {
        let g = e.split(' ').nth(3).unwrap();
        let ex = r.wait(&format!("EXITED fl {g} "), 3000);
        let d = at_field(&ex) - at_field(e);
        r.note(&format!("第 {g} 代：判定「发得太多」到进程没了 {d:.1} ms"));
        assert!(d <= 500.0, "{d}");
    }
    assert!(!r.ps().iter().any(|p| p.cmd.contains("testkit flood")), "flood 进程还在");
    assert!(last.contains("Error"));
    std::thread::sleep(Duration::from_secs(2));
    let pongs_ok = r.count("STATE kit 1 Unresponsive") == 0 && r.count("GEN_END kit") == 0;
    r.note(&format!(
        "内存：基线 {base}，峰值 {peak}，涨了 {:.1} MB；另一个插件照常 {pongs_ok}",
        (peak - base) as f64 / 1048576.0
    ));
    assert!(pongs_ok);
    assert!(peak <= base + (50 << 20));
    r.finish();
}

/// 插件不读输入：发出队列满，这一代被结束（不读输入），早于「没响应」。
#[test]
#[ignore]
fn stall() {
    let mut r = Run::new("stall", &[]);
    r.start("st", "stall", "");
    r.wait("STATE st 1 Running", 5000);
    let t0 = mono_ms();
    r.cmd("blast st 3000 1024");
    let e = r.wait("GEN_END st 1", 5000);
    r.note(&format!("开始每毫秒发 1 KB 的 cb 到结束 {:.1} ms：{e}", t_of(&e) - t0));
    assert!(e.contains("不读输入"));
    assert_eq!(r.count("Unresponsive"), 0);
    let p = r.pid_of("st");
    let ex = r.wait("EXITED st 1 ", 3000);
    let d = at_field(&ex) - at_field(&e);
    let alive = matches!(reap::look(p), Look::Found(_));
    r.note(&format!("判定「不读输入」到进程没了 {d:.1} ms；进程还在 {alive}"));
    assert!(d <= 500.0 && !alive, "{d}");
    r.finish();
}

/// 超长行、坏 JSON：各自丢掉、有日志、回了 warn；这一代没被结束；之后的正确消息照常收到。
#[test]
#[ignore]
fn bad_lines() {
    let mut r = Run::new("badmsg", &[]);
    r.start("bm", "badmsg", "");
    r.wait("STATE bm 1 Running", 5000);
    let ok = r.wait(r#""name":"ok""#, 3000);
    std::thread::sleep(Duration::from_millis(1500));
    let log = r.file("logs/plugins/bm.log");
    r.note(&format!("之后的正确消息：{ok}"));
    assert!(log.contains("丢掉超长的一行") && log.contains("丢掉解析不了的 JSON"), "{log}");
    assert!(
        log.contains(r#"GOT {"t":"warn","code":"line"}"#) && log.contains(r#"GOT {"t":"warn","code":"type"}"#),
        "{log}"
    );
    assert_eq!(r.count("GEN_END"), 0);
    assert!(r.count(r#""name":"long""#) == 0);
    r.finish();
}

/// 旧一代的东西进不了新一代：stale 发一批消息后自杀，新一代收到的里没有旧一代的。
/// 主程序每轮只取 1 条，旧一代死的时候收进队列里还排着它的消息。
#[test]
#[ignore]
fn stale_messages_dropped() {
    let mut r = Run::new("stale", &[]);
    r.cmd("slowpop 1");
    r.start("sl", "stale", "");
    r.wait("STATE sl 2 Running", 10_000);
    r.wait_n("MSG sl 2 ", 5, 3000);
    std::thread::sleep(Duration::from_millis(500));
    let all = r.all();
    let pid_of_gen = |g: &str| -> i32 {
        let l = all.iter().find(|l| l.contains(&format!("SPAWNED sl {g} "))).unwrap();
        l.rsplit(' ').next().unwrap().parse().unwrap()
    };
    let mut seen = 0;
    for l in all.iter().filter(|l| l.contains("MSG sl ")) {
        let g = l.split(' ').nth(3).unwrap();
        let pid: i32 = l.split("\"pid\":").nth(1).unwrap().split([',', '}']).next().unwrap().parse().unwrap();
        assert_eq!(pid, pid_of_gen(g), "第 {g} 代收到了别的代的消息：{l}");
        seen += 1;
    }
    let log = r.file("logs/plugins/sl.log");
    let voided: Vec<&str> = log.lines().filter(|l| l.contains("作废")).collect();
    r.note(&format!("收到 {seen} 条，每条都属于它那一代；作废的：{voided:?}"));
    assert!(voided.iter().any(|l| !l.contains("作废 0 条")), "这一项要有被作废的才有意义");
    assert_eq!(r.count("MSG sl 2 "), 5, "新一代只收到自己发的 5 条");
    assert_eq!(r.count("DROP_OLD"), 0);
    r.finish();
}

/// 描述符：换成插件程序那一刻只有 0、1、2，加上 3 号的通道：本机数据报套接字，环境里有 FINYARD_CHAN=3。
#[test]
#[ignore]
fn fds_at_exec() {
    let mut r = Run::new("fds", &[]);
    r.start("fd", "fds", "");
    r.wait("STATE fd 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(300));
    let log = r.file("logs/plugins/fd.log");
    let line = log.lines().find(|l| l.contains("FDS ")).unwrap_or_default().to_string();
    r.note(&line);
    assert!(line.ends_with(r#"FDS [0, 1, 2, 3] chan3=true env=Some("3")"#), "{line}");
    r.finish();
}

/// 线程回收：重启一个插件 20 次，线程数、打开的文件数回到基线，THREAD_STUCK 为 0。
#[test]
#[ignore]
fn thread_reclaim() {
    let mut r = Run::new("threads", &[]);
    r.start("kit", "kit", "");
    r.wait("STATE kit 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let (th0, fd0, ..) = r.stats();
    for n in 2..=21 {
        r.cmd("restart kit");
        r.wait(&format!("STATE kit {n} Running"), 5000);
    }
    std::thread::sleep(Duration::from_millis(2000));
    let (th1, fd1, stuck, _) = r.stats();
    r.note(&format!("重启 20 次：线程 {th0} → {th1}，文件 {fd0} → {fd1}，THREAD_STUCK {stuck}"));
    assert_eq!((th1, fd1, stuck), (th0, fd0, 0));
    r.finish();
}

/// 日志换文件：spam 写 2.5 MB 标准错误，插件日志到 1 MB 换文件，旧的只留 1 个。
#[test]
#[ignore]
fn plugin_log_rotates() {
    let mut r = Run::new("spam", &[]);
    r.start("sp", "spam", "");
    r.wait("STATE sp 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(2000));
    let dir = r.home.join("logs/plugins");
    let mut files: Vec<(String, u64)> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into(), e.metadata().unwrap().len()))
        .collect();
    files.sort();
    r.note(&format!("{files:?}"));
    assert_eq!(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["sp.log", "sp.log.1"]);
    assert!(files.iter().all(|f| f.1 <= 1 << 20));
    assert!(files[1].1 > 900_000);
    r.finish();
}

/// 全部插件合起来 32 MiB：5 个插件各攒 5 MiB 没处理的，第 6 个攒到 7 MiB 时合计超了。
/// 被结束的是攒得最多的那一个，别的照常。
#[test]
#[ignore]
fn inbox_total_over() {
    let mut r = Run::new("total", &[]);
    r.cmd("slowpop 0"); // 主程序一条都不取
    for i in 1..=5 {
        r.start(&format!("h{i}"), "hoard", "10");
    }
    for i in 1..=5 {
        r.wait(&format!("STATE h{i} {i} Running"), 5000);
    }
    let end = Instant::now() + Duration::from_secs(10);
    while (1..=5).any(|i| !r.file(&format!("logs/plugins/h{i}.log")).contains("HOARD_DONE")) {
        assert!(Instant::now() < end, "10 秒内没攒完");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(r.count("GEN_END"), 0, "5 个各 5 MiB，合计 25 MiB，还没超");
    r.start("big", "hoard", "15");
    let e = r.wait("GEN_END big 6", 5000);
    r.note(&format!("第 6 个攒到合计超 32 MiB：{e}"));
    assert!(e.contains("发得太多") && e.contains("crash=true"));
    let log = r.file("logs/plugins/big.log");
    let voided = log.lines().find(|l| l.contains("作废")).unwrap_or_default().to_string();
    r.note(&format!("它当时攒的：{voided}"));
    assert!(voided.contains("作废 14 条"), "合计第一次超过 32 MiB 是它的第 14 条：{voided}");
    std::thread::sleep(Duration::from_secs(2));
    let others: Vec<String> = r
        .all()
        .into_iter()
        .filter(|l| l.contains("GEN_END h") || (l.contains("STATE h") && !l.contains("Starting") && !l.contains("Running")))
        .collect();
    r.note(&format!("另外 5 个的结束或状态变化：{others:?}"));
    assert!(others.is_empty());
    r.finish();
}

/// 版本不对：插件回 protocol 2 后退出。标出错，原因里写明双方的版本，不自动重启。跑 10 个，查先后顺序不靠运气。
#[test]
#[ignore]
fn wrong_version() {
    let mut r = Run::new("version", &[]);
    for i in 1..=10 {
        r.start(&format!("v{i}"), "oldver", "");
    }
    for i in 1..=10 {
        let e = r.wait(&format!("STATE v{i} {i} Error"), 5000);
        assert!(e.contains("主程序 1") && e.contains("插件 2"), "{e}");
        if i == 1 {
            r.note(&e);
        }
    }
    std::thread::sleep(Duration::from_secs(2));
    r.note(&format!(
        "10 个都是「版本不对」；起过的代数 {}，意外结束 {}",
        r.count(" SPAWNED "),
        r.count("crash=true")
    ));
    assert_eq!((r.count(" SPAWNED "), r.count("crash=true")), (10, 0), "不自动重启");
    assert!(!r.ps().iter().any(|p| p.cmd.contains("oldver")));
    r.finish();
}

/// 握手超时：插件 1.5 秒内不回 hello。标出错，进程收干净，不自动重启。
#[test]
#[ignore]
fn handshake_timeout() {
    let mut r = Run::new("handshake", &[]);
    r.wait("WATCHER_READY 0", 5000);
    r.start("m", "mute", "");
    let rel = r.wait("RELEASED m 1", 5000);
    let p = r.pid_of("m");
    let e = r.wait("GEN_END m 1", 3000);
    let d = at_field(&e) - t_of(&rel);
    r.note(&format!("放行到判定 {d:.1} ms：{e}"));
    assert!(e.contains("握手超时") && (1450.0..=1600.0).contains(&d), "{d}");
    let ex = r.wait("EXITED m 1", 4000);
    let st = r.wait("STATE m 1 Error", 1000);
    let alive = matches!(reap::look(p), Look::Found(_));
    r.note(&format!(
        "判定到进程没了 {:.1} ms（bye、1 秒、SIGTERM）；{st}；进程还在 {alive}",
        at_field(&ex) - at_field(&e)
    ));
    assert!(st.contains("握手超时") && !alive);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(r.count(" SPAWNED "), 1, "不自动重启");
    assert!(!r.ps().iter().any(|p| p.cmd.contains("mute")));
    r.finish();
}

// ───────────────────────────── 后的第二轮（进程管理）

/// 6-2：`wait_gone` 的截止从触发的那一刻算。造一个触发后 3.1 秒才没的进程，200 毫秒后才开始等
/// 要判不过（旧写法从进函数算 3 秒，会判过）。
#[test]
#[ignore]
fn wait_gone_counts_from_trigger() {
    let r = Run::new("gone-deadline", &[]);
    let tag = r.tag();
    // 进程的参数里带标记；自己一个进程组，收的时候连 sleep 一起收
    let mut c = Command::new("/bin/sh").args(["-c", "sleep 30; :", &tag]).process_group(0).spawn().unwrap();
    let pid = c.id() as i32;
    let t0 = mono_ms();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(3100));
        // 自己起的、还没回收的直接子进程：进程号不会被别人占
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    });
    std::thread::sleep(Duration::from_millis(200));
    let gone = r.wait_gone(t0, 3000, |p| p.cmd.contains("finyard-watcher") || p.cmd.contains("testhost"));
    c.wait().unwrap();
    let mut r = r;
    r.note(&format!("触发后 3.1 秒才没的进程、晚 200 毫秒才开始等：{gone:?}"));
    assert!(gone.is_err(), "超过 3 秒才没的也判过了：{gone:?}");
    let again = r.wait_gone(t0, 6000, |p| p.cmd.contains("finyard-watcher") || p.cmd.contains("testhost"));
    r.note(&format!("同一个进程、截止 6 秒：{again:?}"));
    assert!(again.is_ok_and(|ms| (3100.0..6000.0).contains(&ms)));
    r.finish();
}

/// 1-1：根进程退出后，先等看门进程说删了登记，再回收。看门进程回 `done` 之前先等 300 毫秒、
/// 再看一眼根进程：回收了的话那时已经查不到（「不在了」），没回收是僵尸、还占着进程号（「还在」）。
#[test]
#[ignore]
fn unregister_before_reap() {
    let mut r = Run::new("done-before-reap", &[("FINYARD_TEST_DONE_DELAY_MS", "300")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let p = r.pid_of("a");
    let t0 = mono_ms();
    sig(p, libc::SIGKILL);
    let ex = r.wait("EXITED a 1 ", 3000);
    let d = t_of(&ex) - t0;
    let end = Instant::now() + Duration::from_secs(2);
    let line = loop {
        let log = r.file("logs/watcher.log");
        if let Some(l) = log.lines().find(|l| l.contains(&format!("TEST_DONE {p}"))) {
            break l.to_string();
        }
        assert!(Instant::now() < end, "2 秒内 watcher.log 里没有 TEST_DONE {p}");
        std::thread::sleep(Duration::from_millis(20));
    };
    r.note(&format!("kill -9 到打出回收（EXITED）{d:.1} ms；watcher.log：{line}"));
    assert!(line.contains("还占着进程号"), "看门进程删登记之前根进程已经被回收了：{line:?}");
    assert!(d >= 300.0, "没等看门进程回话就回收了：{d}");
    r.wait("STATE a 2 Running", 3000);
    r.finish();
}

/// 1-1 的另一头（D5 的规矩）：看门进程读了 `done` 却一直不回话。5 秒算它死一次、杀掉换新的
/// （死了的手里什么登记都没有），然后才回收根进程。不会一直等。
#[test]
#[ignore]
fn done_unanswered_watcher_replaced() {
    let env = [("FINYARD_TEST_DONE_DELAY_MS", "60000"), ("FINYARD_TEST_DONE_DELAY_GENS", "0")];
    let mut r = Run::new("done-unanswered", &env);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let w0 = r.watcher_pid(0);
    let p = r.pid_of("a");
    let t0 = mono_ms();
    sig(p, libc::SIGKILL);
    let down = r.wait("WATCHER_DOWN 0", 7000);
    let ex = r.wait("EXITED a 1 ", 3000);
    let d = t_of(&ex) - t0;
    let old_alive = matches!(reap::look(w0), Look::Found(_));
    r.note(&format!("{down}；kill -9 插件到回收 {d:.1} ms；旧看门进程还在 {old_alive}"));
    assert!(down.contains("删登记 5 秒没回话") && !old_alive, "{down}");
    assert!((4900.0..=6000.0).contains(&d), "{d}");
    r.wait("WATCHER_READY 1", 3000);
    r.finish();
}

/// 1-3：看门进程报到后马上死了，报到和读到结尾被一次读到，又有登记在等：只算死一次，
/// 新起的看门进程不被杀。死亡次数照实记：之后再杀一次，是第 2 次，不放弃。
#[test]
#[ignore]
fn watcher_ready_then_dies_counts_once() {
    let env = [("FINYARD_TEST_DIE_AFTER_READY_GENS", "0"), ("FINYARD_TEST_KEEPER_READ_DELAY_MS", "50")];
    let mut r = Run::new("ready-then-die", &env);
    // 第 0 代看门进程报到前先等 300 毫秒：这个启动请求排着，报到那一刻才写给它（写失败）
    r.start("a", "kit", "");
    let run = r.wait("STATE a 1 Running", 5000);
    let all = r.all();
    let at = |pat: &str| all.iter().position(|l| l.contains(pat));
    assert!(at("SPAWNED a 1").unwrap() < at("WATCHER_READY 0").expect("第 0 代没报到"), "启动请求没排着");
    std::thread::sleep(Duration::from_millis(1000));
    let downs: Vec<String> = r.all().into_iter().filter(|l| l.contains("WATCHER_DOWN")).collect();
    r.note(&format!("报到后马上死：{downs:?}；{run}"));
    assert_eq!(downs.len(), 1, "一次退出算了不止一次：{downs:?}");
    let w1 = r.watcher_pid(1);
    assert!(matches!(reap::look(w1), Look::Found(_)), "新起的看门进程被杀了");
    sig(w1, libc::SIGKILL);
    r.wait("WATCHER_DOWN 1", 3000);
    r.wait("WATCHER_UP 2", 3000);
    std::thread::sleep(Duration::from_millis(300));
    r.note(&format!("再杀一次：放弃了 {}", r.count("WATCHER_GAVEUP")));
    assert_eq!(r.count("WATCHER_GAVEUP"), 0, "死 2 次就放弃了：死亡次数多记了");
    r.finish();
}

/// 1-4：旧一代的「没响应」盖不到新一代头上。插件停住，心跳定时器判出没响应以后、交出去之前停 2.5 秒
/// （测试入口）；这期间插件被杀、新一代起来在跑。之后旧一代的「没响应」要丢掉，不发出来。
#[test]
#[ignore]
fn stale_unresponsive_dropped() {
    let mut r = Run::new("stale-unresponsive", &[("FINYARD_TEST_TICK_PAUSE_MS", "2500")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let p = r.pid_of("a");
    sig(p, libc::SIGSTOP);
    r.note(&format!("SIGSTOP {p}"));
    // 最晚 4.25 秒判出没响应（D3）；停 2.5 秒，最早 5.5 秒才交出去。4.6 秒杀掉它
    std::thread::sleep(Duration::from_millis(4600));
    sig(p, libc::SIGKILL);
    r.note(&format!("kill -9 {p}"));
    r.wait("STATE a 2 Running", 8000);
    std::thread::sleep(Duration::from_millis(3000));
    let all = r.all();
    let tail: Vec<&String> = all.iter().filter(|l| l.contains("STATE a ")).collect();
    r.note(&format!("状态：{tail:?}"));
    let log = r.file("logs/plugins/a.log");
    assert!(
        log.contains("第 1 代：最早一个没回的 ping 超过 3 秒：没响应"),
        "这一项要真判出过旧一代的没响应：{log}"
    );
    // 旧一代判出的没响应一条都不许发出来：发成第 1 代的、或者被当成当前这一代（第 2 代）的都不行
    assert_eq!(r.count("Unresponsive"), 0, "旧一代的没响应发出来了");
    assert!(tail.last().unwrap().contains("STATE a 2 Running"));
    r.finish();
}

/// 3-3：合计超了的通知排着两条：处理第二条时合计已经降下来，不能再结束一个。
/// 管家处理每条「合计超了」之前先停 300 毫秒（测试入口），big 的下一条 20 毫秒后就到，第二条排起来。
#[test]
#[ignore]
fn inbox_total_over_queued() {
    let mut r = Run::new("total-queued", &[("FINYARD_TEST_TOTAL_OVER_DELAY_MS", "300")]);
    r.cmd("slowpop 0");
    for i in 1..=5 {
        r.start(&format!("h{i}"), "hoard", "10");
    }
    for i in 1..=5 {
        r.wait(&format!("STATE h{i} {i} Running"), 5000);
    }
    let end = Instant::now() + Duration::from_secs(10);
    while (1..=5).any(|i| !r.file(&format!("logs/plugins/h{i}.log")).contains("HOARD_DONE")) {
        assert!(Instant::now() < end, "10 秒内没攒完");
        std::thread::sleep(Duration::from_millis(100));
    }
    r.start("big", "hoard", "15");
    let e = r.wait("GEN_END big 6", 5000);
    std::thread::sleep(Duration::from_secs(2));
    let host = r.file("logs/host.log");
    let stale = host.lines().filter(|l| l.contains("合计已经不超了")).count();
    // big 意外结束后自动重启，新一代又攒，又会超：只看另外 5 个有没有被结束
    let ends: Vec<String> = r.all().into_iter().filter(|l| l.contains("GEN_END")).collect();
    r.note(&format!("{e}；排着的旧通知 {stale} 条没结束谁；结束的：{ends:?}"));
    assert!(stale >= 1, "这一项要真排起过第二条通知");
    assert!(ends.iter().all(|l| l.contains("GEN_END big ")), "合计降下来以后又结束了别的：{ends:?}");
    r.finish();
}

/// 1-7：收尾线程起不来（测试入口让前 2 次假装起不来）：记日志，过一会儿再起，插件照样被收掉。
#[test]
#[ignore]
fn stopper_retry() {
    let mut r = Run::new("stopper-retry", &[("FINYARD_TEST_STOPPER_FAIL", "2")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let p = r.pid_of("a");
    let t0 = mono_ms();
    r.cmd("stop a");
    let st = r.wait("STATE a 1 Stopped", 3000);
    let d = t_of(&st) - t0;
    let host = r.file("logs/host.log");
    let tries = host.lines().filter(|l| l.contains("起不了收尾线程")).count();
    let alive = matches!(reap::look(p), Look::Found(_));
    r.note(&format!("停用到「已停」{d:.1} ms；起不了收尾线程 {tries} 次；进程还在 {alive}"));
    assert!(tries == 2 && !alive, "{tries} {alive}");
    r.finish();
}

/// 6-10：插件一直发不带换行的数据（64 MiB），到单行上限就按规矩丢，直到换行。主程序内存不跟着涨，
/// 之后的正确消息照常收到，这一代不结束。
#[test]
#[ignore]
fn no_newline_stream() {
    let mut r = Run::new("noline", &[]);
    r.start("kit", "kit", "");
    r.wait("STATE kit 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(1000));
    let base = footprint(r.host_pid).expect("查内存失败");
    r.start("nl", "noline", "");
    let mut peak = base;
    let end = Instant::now() + Duration::from_secs(20);
    while !r.all().iter().any(|l| l.contains("MSG nl ") && l.contains(r#""name":"ok""#)) {
        peak = peak.max(footprint(r.host_pid).expect("查内存失败"));
        assert!(Instant::now() < end, "20 秒内没收到后面那条正确的消息");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let log = r.file("logs/plugins/nl.log");
    let sent = log.lines().find(|l| l.contains("NOLINE_DONE")).unwrap_or_default().to_string();
    r.note(&format!(
        "{sent}；内存：基线 {base}，峰值 {peak}，涨了 {:.2} MB",
        (peak as f64 - base as f64) / 1048576.0
    ));
    assert!(!sent.is_empty(), "插件没发完");
    assert!(log.contains("丢掉超长的一行") && log.contains(r#"GOT {"t":"warn","code":"line"}"#), "{log}");
    assert_eq!(r.count("GEN_END"), 0);
    assert_eq!(r.count("Unresponsive"), 0);
    assert!(peak <= base + (8 << 20), "主程序内存涨了 {} 字节", peak - base);
    r.finish();
}

/// 1-2：60 秒内看门进程已经死了两次，两条登记同时到点；处理第一条时往看门进程写 `done` 失败（第三次死），
/// 登记表被清空。管家不能 panic：两条都得到结论，放弃再起看门进程；之后的启动请求回「看门进程起不来」
/// （管家线程死了的话回的是「等不到结论」，发行版整个主程序都没了）。
/// 第 2 代看门进程报到前先等 300 毫秒、收到 2 条 reg 后不回话并关掉标准输入（测试入口）。
#[test]
#[ignore]
fn expire_when_watcher_dies_midway() {
    let env = [("FINYARD_TEST_DEAF_AFTER_REGS", "2"), ("FINYARD_TEST_DEAF_AFTER_REGS_GENS", "2")];
    let mut r = Run::new("expire-midway", &env);
    for wgen in 0..2 {
        r.wait(&format!("WATCHER_READY {wgen} "), 5000);
        let w = r.watcher_pid(wgen);
        assert!(r.ps().iter().any(|p| p.pid == w && p.cmd.contains("--watch")), "不碰没带标记的进程");
        sig(w, libc::SIGKILL);
        r.wait(&format!("WATCHER_DOWN {wgen}"), 3000);
    }
    r.wait("WATCHER_SPAWNED 2 ", 3000);
    r.start("a", "kit", "");
    r.start("b", "kit", "");
    let ea = r.wait("GEN_END a 1", 3000);
    let eb = r.wait("GEN_END b 2", 3000);
    let gave = r.wait("WATCHER_GAVEUP", 3000);
    r.note(&format!("{ea}；{eb}；{gave}"));
    let all = r.all();
    let at = |pat: &str| all.iter().position(|l| l.contains(pat)).unwrap();
    assert!(at("SPAWNED b 2") < at("WATCHER_READY 2"), "两条登记没排着一起发");
    r.start("c", "kit", "");
    let ec = r.wait("GEN_END c 3", 3000);
    r.note(&format!("之后再起一个：{ec}"));
    assert!(ec.contains("看门进程起不来"), "看门管家没在了：{ec}");
    assert_eq!(r.count("RELEASED"), 0);
    r.finish();
}

/// 测试约定补的：等着看门进程回「删了」的时候，它 60 秒内第 3 次死、主程序放弃它
/// 等着的回收也要放行（死了的手里什么都没有），线程、文件数回到基线。
/// 先杀两次看门进程；第 2 代读了 `done` 一直不回（测试入口）；插件被杀以后在等回话，这时杀第 2 代。
#[test]
#[ignore]
fn watcher_gave_up_releases_waiting_reap() {
    let env = [("FINYARD_TEST_DONE_DELAY_MS", "60000"), ("FINYARD_TEST_DONE_DELAY_GENS", "2")];
    let mut r = Run::new("gaveup-releases", &env);
    for wgen in 0..2 {
        r.wait(&format!("WATCHER_READY {wgen} "), 5000);
        let w = r.watcher_pid(wgen);
        assert!(r.ps().iter().any(|p| p.pid == w && p.cmd.contains("--watch")), "不碰没带标记的进程");
        sig(w, libc::SIGKILL);
        r.wait(&format!("WATCHER_DOWN {wgen}"), 3000);
    }
    r.wait("WATCHER_READY 2 ", 5000);
    std::thread::sleep(Duration::from_millis(300));
    let (th0, fd0, ..) = r.stats();
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let p = r.pid_of("a");
    sig(p, libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(1500));
    let (thw, fdw, ..) = r.stats();
    let waiting = r.count("EXITED a 1 ") == 0;
    r.note(&format!("插件被杀 1.5 秒后：还在等删登记 {waiting}；线程 {th0} → {thw}，文件 {fd0} → {fdw}"));
    assert!(waiting, "这一项要真有等着回话的回收");
    let w2 = r.watcher_pid(2);
    assert!(r.ps().iter().any(|x| x.pid == w2 && x.cmd.contains("--watch")));
    let t0 = mono_ms();
    sig(w2, libc::SIGKILL);
    r.wait("WATCHER_GAVEUP", 3000);
    let ex = r.wait("EXITED a 1 ", 3000);
    let d = t_of(&ex) - t0;
    r.note(&format!("杀第 2 代看门进程到回收 {d:.1} ms：{ex}"));
    assert!(d <= 500.0, "放弃以后等着的回收没放行：{d}");
    // 崩溃后自动重启那一次会因为看门进程起不来而出错；之后线程、文件数要回到基线：
    // 多了插件日志 1 个，少了放弃的看门进程的两条管道（它的输入、输出），所以文件数是基线减 1
    r.wait("STATE a ", 3000);
    let end = Instant::now() + Duration::from_secs(3);
    let back = loop {
        let (th, fd, stuck, _) = r.stats();
        if (th, fd, stuck) == (th0, fd0 - 1, 0) || Instant::now() > end {
            break (th, fd, stuck);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    r.note(&format!("放弃以后：线程 {th0} → {}，文件 {fd0} → {}，THREAD_STUCK {}", back.0, back.1, back.2));
    assert_eq!(back, (th0, fd0 - 1, 0));
    r.finish();
}

// ───────────────────────────── 复核找出来的几处

/// 进程表里这个进程的状态：`None` 是查不到了，`Some("Z")` 是僵尸。
fn stat_of(pid: i32) -> Option<String> {
    let out = Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// R2-1：看门管家处理第一个删登记之前卡住 8 秒（测试入口），主程序这边等「删了」6 秒到点。
/// 不能照旧回收：先杀掉看门进程、等它退出，再回收。所以打出回收（EXITED）的时候看门进程已经不在了（僵尸或者查不到）。
/// 之后管家醒来，发现看门进程死了，换新的。自动重启的那一代在管家卡住时登记不上，3 秒到点照 D1 出错，这里只看它有结论。
#[test]
#[ignore]
fn done_keeper_stuck_kills_watcher() {
    let mut r = Run::new("done-keeper-stuck", &[("FINYARD_TEST_KEEPER_DONE_PAUSE_MS", "8000")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let w0 = r.watcher_pid(0);
    let p = r.pid_of("a");
    let t0 = mono_ms();
    sig(p, libc::SIGKILL);
    let ex = r.wait("EXITED a 1 ", 9000);
    let st = stat_of(w0);
    let d = t_of(&ex) - t0;
    r.note(&format!("kill -9 插件到回收 {d:.1} ms；那时看门进程 {w0} 的状态 {st:?}"));
    assert!(st.as_deref().is_none_or(|s| s.starts_with('Z')), "回收根进程的时候看门进程还活着：{st:?}");
    assert!((5900.0..8000.0).contains(&d), "{d}");
    let host_log = r.file("logs/host.log");
    assert!(host_log.contains("杀了看门进程"), "host.log 里没有记下杀看门进程");
    let g2 = r.wait("STATE a 2 ", 8000);
    r.wait("WATCHER_DOWN 0", 5000);
    r.wait("WATCHER_READY 1", 5000);
    r.note(&format!("自动重启的那一代：{g2}"));
    r.finish();
}

/// R2-2：重新登记失败，主程序的清理在拿回收锁之前停 1.5 秒（测试入口）；这期间根进程自己退出（这里 kill -9），
/// 等它的线程删完登记、回收了它。清理轮到时不能再按旧身份认领它的进程组：根进程已经回收了，跳过，不出清理报告。
/// 原文的先后：清理线程只拿着旧身份，根进程回收以后照样把根算成「不存在」、对组号发信号。
#[test]
#[ignore]
fn rereg_fail_root_reaped_before_cleanup() {
    let env = [
        ("FINYARD_TEST_REG_DELAY_MS", "600"),
        ("FINYARD_TEST_REG_DELAY_GENS", "1"),
        ("FINYARD_TEST_STOP_PAUSE_MS", "1500"),
    ];
    let mut r = Run::new("rereg-root-reaped", &env);
    r.start("a", "kit-child", "");
    r.wait("HANDSHAKE a ", 5000);
    std::thread::sleep(Duration::from_millis(300));
    let p = r.pid_of("a");
    let w0 = r.watcher_pid(0);
    sig(w0, libc::SIGKILL);
    let un = r.wait("WATCHER_UNWATCHED", 3000);
    assert!(un.contains(&p.to_string()), "{un}");
    sig(p, libc::SIGKILL);
    let ex = r.wait("EXITED a 1 ", 3000);
    std::thread::sleep(Duration::from_millis(2500));
    let all = r.all();
    let at_exit = all.iter().position(|l| l.contains("EXITED a 1 ")).unwrap();
    let late: Vec<&String> = all.iter().skip(at_exit).filter(|l| l.contains("REAPED ")).collect();
    r.note(&format!("{un}；{ex}；根进程回收以后的清理报告 {late:?}"));
    assert!(late.is_empty(), "根进程回收以后清理还按旧身份动了它的组：{late:?}");
    let e = all.iter().find(|l| l.contains("STATE a ") && l.contains("Error")).cloned().unwrap_or_default();
    assert!(e.contains("看门进程没接管"), "{e}");
    r.finish();
}

// ───────────────────────────── 第二次复核找出来的几处

/// S1：看门进程死了，管家回收它时拿着进程号的锁卡住 12 秒（测试入口 `FINYARD_TEST_KEEPER_REAP_HOLD_MS`）。
/// 这时插件根进程退出：等「删了」6 秒到点，去杀看门进程，拿锁也只等 2 秒，拿不到就不回收、留成僵尸，这一代照样结束。
/// 原文的先后：拿锁没有截止，管家卡多久，这一代就晚多久。
#[test]
#[ignore]
fn kill_watcher_lock_has_deadline() {
    let mut r = Run::new("kill-watcher-lock", &[("FINYARD_TEST_KEEPER_REAP_HOLD_MS", "12000")]);
    r.start("a", "kit", "");
    r.wait("STATE a 1 Running", 5000);
    let w0 = r.watcher_pid(0);
    let p = r.pid_of("a");
    sig(w0, libc::SIGKILL);
    // 让管家读到看门进程没了、进到回收里拿着锁停住
    std::thread::sleep(Duration::from_millis(300));
    let t0 = mono_ms();
    sig(p, libc::SIGKILL);
    let ex = r.wait("EXITED a 1 ", 10_000);
    let d = t_of(&ex) - t0;
    let st = stat_of(p);
    let down = r.count("WATCHER_DOWN 0");
    r.note(&format!(
        "kill -9 插件到这一代结束 {d:.1} ms：{ex}；那时根进程 {p} 的状态 {st:?}；管家报过看门进程没了 {down} 次"
    ));
    assert_eq!(down, 0, "管家没卡住，这一项没造出来");
    assert!((7900.0..8600.0).contains(&d), "最多晚 8 秒：{d}");
    assert!(ex.contains("没回收"), "{ex}");
    assert!(r.file("logs/host.log").contains("拿不到看门进程号的锁"), "host.log 里没记下拿不到锁");
    // 管家醒过来以后照常换新的看门进程
    r.wait("WATCHER_DOWN 0", 8000);
    r.wait("WATCHER_READY 1", 5000);
    r.finish();
}

// ---- 递描述符的通道----

/// 某个进程开着的描述符（按号排）。
fn fds_of(pid: i32) -> Vec<i32> {
    // SAFETY: 先问大小再按大小给缓冲。
    unsafe {
        let need = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
        assert!(need > 0, "列不出 {pid} 的描述符");
        let mut buf = vec![0u8; need as usize * 2];
        let got = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), buf.len() as i32);
        let n = got.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
        let list = std::slice::from_raw_parts(buf.as_ptr() as *const libc::proc_fdinfo, n);
        let mut v: Vec<i32> = list.iter().map(|i| i.proc_fd).collect();
        v.sort();
        v
    }
}

/// `v_chan_fd`：主程序经通道给 fdrecv 递一个管道的写端和一条 `serve`，插件往里写一行，主程序读到。
/// F4 最后一项：两个插件同时起，往 a 递的 b 收不到。另：看门进程只开着 0、1、2。
#[test]
#[ignore]
fn v_chan_fd() {
    let mut r = Run::new("chan-fd", &[]);
    r.start("a", "fdrecv", "");
    r.start("b", "fdrecv", "");
    r.wait("STATE a 1 Running", 5000);
    r.wait("STATE b 2 Running", 5000);
    r.cmd("sendfd a hi");
    r.wait("SENDFD a ok=1 err=-", 3000);
    let l = r.wait("FDLINE a 0 ", 3000);
    r.note(&l);
    assert!(l.ends_with("FDLINE a 0 a hi"), "{l}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!r.file("logs/plugins/b.log").contains("FDRECV"), "b 收到了递给 a 的");
    let w = fds_of(r.watcher_pid(0));
    r.note(&format!("看门进程开着 {w:?}"));
    assert_eq!(w, [0, 1, 2]);
    r.finish();
}

/// `v_chan_full`：fdrecv 不读通道，主程序连着递：先是成功，后来当场失败（ENOBUFS 或 EAGAIN），这一代照常在跑；
/// 停掉插件以后，主程序打开的描述符数回到起插件之前。
#[test]
#[ignore]
fn v_chan_full() {
    let mut r = Run::new("chan-full", &[]);
    // 基线在起过、停过一次以后量：插件日志这些按插件留着的不算（同 thread_reclaim）；每一代漏一个照样量得出
    r.start("d", "fdrecv", "deaf");
    r.wait("STATE d 1 Running", 5000);
    r.cmd("stop d");
    r.wait("STATE d 1 Stopped", 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let (_, fd0, ..) = r.stats();
    r.cmd("restart d");
    r.wait("STATE d 2 Running", 5000);
    r.cmd("sendfd d x 5000");
    let l = r.wait("SENDFD d ", 10_000);
    r.note(&l);
    let ok: usize = l
        .split("ok=")
        .nth(1)
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    assert!(ok > 0 && ok < 5000, "{l}");
    assert!(l.contains("Some(55)") || l.contains("Some(35)"), "不是 ENOBUFS、EAGAIN：{l}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        r.count("STATE d 2 "),
        r.count("STATE d 2 Running") + r.count("STATE d 2 Starting"),
        "这一代被结束了"
    );
    r.cmd("stop d");
    r.wait("STATE d 2 Stopped", 5000);
    r.wait_n("FDEOF d ", ok, 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let (_, fd1, ..) = r.stats();
    r.note(&format!("递成功 {ok} 个以后失败；描述符 {fd0} → {fd1}"));
    assert_eq!(fd1, fd0);
    r.finish();
}

/// `v_chan_race`：通道线程收到描述符、还没设「执行时关闭」时（测试钩子），起两个子进程：
/// `pre_exec` 里调了 `close_leaked_fds` 的只有 0、1、2；没调的多拿到那一个（证明这个空当是真的）。之后照常处理。
#[test]
#[ignore]
fn v_chan_race() {
    let mut r = Run::new("chan-race", &[]);
    r.start("c", "fdrecv", "race");
    r.wait("STATE c 1 Running", 5000);
    r.cmd("sendfd c x");
    r.wait("FDLINE c 0 c x", 5000);
    let log = r.file("logs/plugins/c.log");
    let l = log.lines().find(|l| l.contains("RACE ")).unwrap_or_default().to_string();
    r.note(&l);
    let fd = l.split("fd=").nth(1).and_then(|v| v.split_whitespace().next()).unwrap();
    assert!(l.contains("with=[0, 1, 2] "), "{l}");
    assert!(l.ends_with(&format!("without=[0, 1, 2, {fd}]")), "{l}");
    r.finish();
}

/// `v_chan_dropped`（3a 这一半）：主循环忙着时递 20 个：排得下的 16 个处理了，排不下的 4 个当场丢掉、描述符关了（读端马上读到结尾）。
#[test]
#[ignore]
fn v_chan_dropped() {
    let mut r = Run::new("chan-drop", &[]);
    r.start("d", "fdrecv", "");
    r.wait("STATE d 1 Running", 5000);
    r.cmd("cb d sleep [2500]");
    std::thread::sleep(Duration::from_millis(300));
    r.cmd("sendfd d x 20");
    r.wait("SENDFD d ok=20 err=-", 3000);
    std::thread::sleep(Duration::from_millis(800));
    let (eof, line) = (r.count("FDEOF d "), r.count("FDLINE d "));
    r.note(&format!("主循环忙着时：读到结尾 {eof} 个，写了一行的 {line} 个"));
    assert_eq!((eof, line), (4, 0));
    r.wait_n("FDLINE d ", 16, 5000);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.count("FDEOF d "), 4);
    assert_eq!(r.file("logs/plugins/d.log").matches("通道上丢掉一条").count(), 4);
    r.finish();
}

/// 开工时处理（3a）：主循环忙着、排满 16 个描述符时收到 `bye`：结束不用等队列有空位，排着的描述符都关了（一个都没被处理），
/// 插件 1 秒内自己退出（没等到 SIGTERM）。同步调用回「断了」、标准输入结束那一种在 finyard-plugins 的 `tests/sdk.rs`（`chan_end_*`）。
#[test]
#[ignore]
fn v_chan_bye_full() {
    let mut r = Run::new("chan-bye", &[]);
    r.start("d", "fdrecv", "");
    r.wait("STATE d 1 Running", 5000);
    r.cmd("cb d sleep [700]");
    std::thread::sleep(Duration::from_millis(100));
    r.cmd("sendfd d x 17");
    r.wait("SENDFD d ok=17 err=-", 3000);
    r.wait("FDEOF d ", 2000);
    assert_eq!(r.count("FDEOF d "), 1, "排不下的第 17 个应该当场丢掉");
    let t0 = mono_ms();
    r.cmd("stop d");
    let s = r.wait("STATE d 1 Stopped", 5000);
    r.wait_n("FDEOF d ", 17, 3000);
    let log = r.file("logs/plugins/d.log");
    r.note(&format!("bye 到退出 {:.0} ms", t_of(&s) - t0));
    assert!(t_of(&s) - t0 < 1000.0, "插件没在 1 秒内退出");
    assert_eq!(r.count("FDLINE d "), 0, "bye 以后还处理了排着的");
    assert!(log.contains("FDRECV_END"), "{log}");
    r.finish();
}

/// `v_gate_closed`：闸门列描述符失败（第 1 次调用、第 2 次调用各一回）：插件一行没跑。
/// 闸门退出在主程序看来和换不成插件程序一样，是这一代意外结束：照 D4 重起，1 分钟内第 3 次以后出错。
#[test]
#[ignore]
fn v_gate_closed() {
    for n in ["1", "2"] {
        let mut r = Run::new(&format!("gate-closed-{n}"), &[("FINYARD_TEST_GATE_LIST_FAIL", n)]);
        r.start("k", "kit", "");
        let e = r.wait("STATE k 3 Error", 8000);
        r.note(&format!("第 {n} 次调用失败：{e}"));
        let data = r.home.join("data/k");
        let started = std::fs::read_dir(&data).map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("started-")));
        assert!(!started.unwrap_or(false), "插件程序跑起来了");
        assert!(r.file("logs/plugins/k.log").contains("关描述符失败"), "{}", r.file("logs/plugins/k.log"));
        r.finish();
    }
}

/// `v_gate_closed` 的看门那一半：看门进程列描述符失败就退出，当「看门进程起不来」，插件不起。
#[test]
#[ignore]
fn v_watch_closed() {
    let mut r = Run::new("watch-closed", &[("FINYARD_TEST_WATCH_LIST_FAIL", "2")]);
    r.start("k", "kit", "");
    let e = r.wait("STATE k 1 Error", 30_000);
    r.note(&e);
    assert!(e.contains("看门进程起不来"), "{e}");
    assert!(!r.ps().iter().any(|p| p.cmd.contains("--gate")));
    r.finish();
}

/// F4 第 2 项：小库初始化以后，通道挪到了别的号上、带「执行时关闭」；0、1、2 以外都带；环境里没有 FINYARD_CHAN；
/// 它起的子进程只有 0、1、2。第 1 项见 `fds_at_exec`。
#[test]
#[ignore]
fn fds_after_sdk() {
    let mut r = Run::new("fds-sdk", &[]);
    r.start("s", "fdsdk", "");
    r.wait("STATE s 1 Running", 5000);
    std::thread::sleep(Duration::from_millis(300));
    let log = r.file("logs/plugins/s.log");
    let l0 = log.lines().find(|l| l.contains("FDS0 ")).unwrap_or_default().to_string();
    let l1 = log.lines().find(|l| l.contains("FDS1 ")).unwrap_or_default().to_string();
    r.note(&l0);
    r.note(&l1);
    assert!(l0.ends_with(r#"FDS0 open=[0, 1, 2, 3] chan3=true env=Some("3")"#), "{l0}");
    assert!(
        l1.ends_with("FDS1 moved=true moved_cloexec=true not_cloexec=[] env=None child=[0, 1, 2]"),
        "{l1}"
    );
    r.finish();
}
