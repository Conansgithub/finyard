//! 经核心测 bye、内存（前一半的两项）：用第 1 步那一套（testhost 和看门进程）起这个插件，testkit 的使用方 `agentcons`
//! 经核心调 `agent`（`tests/hostkit`）。都标了 `ignore`，跑法见 `scripts/claude-checks.sh`。
mod hostkit;
use finyard_core::procinfo::{footprint, mono_ms};
use hostkit::*;
use serde_json::json;
use std::time::{Duration, Instant};

const C1: &str = "test.c1";

/// `bye`：假 claude 起了后台子进程，停用插件：插件等 claude 退了才退，3 秒内一个不剩。
#[test]
#[ignore]
fn bye_through_host() {
    let mut k = Kit::new("bye", &[C1], &[], Some(&[]));
    let plugin = k.pid_of(CLAUDE);
    let work = k.work.clone();
    k.ok(C1, "start", json!({"cwd": work, "text": "fake:bg 300"}));
    // 发第一句之前那一行：可执行文件是假的
    let l = k.wait_plugin_log("启动 claude：", 1, 5000).remove(0);
    assert!(l.contains(&format!("启动 claude：{} ", env!("CARGO_BIN_EXE_fake-claude"))), "{l}");
    let claude = k.claude_pid(1);
    let t = Instant::now();
    let bg = loop {
        if let Ok(s) = std::fs::read_to_string(work.join("bg.pid"))
            && let Ok(p) = s.trim().parse::<i32>()
        {
            break p;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "后台命令没起来");
        std::thread::sleep(Duration::from_millis(20));
    };
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(plugin) && alive(claude) && alive(bg));
    let from = k.len();
    let t0 = mono_ms();
    k.cmd(&format!("disable {CLAUDE}"));
    let mut gone: [Option<f64>; 3] = [None; 3];
    let pids = [plugin, claude, bg];
    while gone.iter().any(Option::is_none) {
        for (i, p) in pids.iter().enumerate() {
            if gone[i].is_none() && !alive(*p) {
                gone[i] = Some(mono_ms() - t0);
            }
        }
        assert!(
            mono_ms() - t0 < 3000.0,
            "3 秒后还在：插件 {plugin} {} claude {claude} {} 后台 {bg} {}",
            alive(plugin),
            alive(claude),
            alive(bg)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let exited = k.wait_line(&format!("EXITED {CLAUDE} "), from, 3000);
    let at: f64 = exited.split("at=").nth(1).unwrap().split_whitespace().next().unwrap().parse().unwrap();
    let line = format!(
        "stop 之后多少毫秒没了：插件 {:?}，claude {:?}，后台命令 {:?}；主程序记的插件退出 {:.1} ms",
        gone[0],
        gone[1],
        gone[2],
        at - t0
    );
    k.note(&line);
    eprintln!("{line}");
    let log = k.plugin_log();
    let claude_out = log.lines().position(|l| l.contains("退了：")).expect("插件日志里有 claude 退了");
    let plugin_out = log.lines().position(|l| l.contains("bye：claude 全退了")).expect("插件日志里有全退了");
    assert!(claude_out < plugin_out, "插件等 claude 退了才退");
    assert!(gone[1].unwrap() <= gone[0].unwrap() + 5.0, "claude 先没");
    // 插件自己退的，主程序没走到 2 秒时的先冻后杀
    assert!(!k.all().iter().skip(from).any(|l| l.contains("REAPED") && l.contains(CLAUDE)));
    k.finish();
}

/// 内存：插件自己开着 3 个对话、每个 500 个条目时的 footprint。
#[test]
#[ignore]
fn memory_three_convs() {
    let mut k = Kit::new("mem", &[C1], &[], Some(&[]));
    let plugin = k.pid_of(CLAUDE);
    std::thread::sleep(Duration::from_millis(500));
    let base = footprint(plugin).unwrap();
    let work = k.work.clone();
    for _ in 0..3 {
        // user + 498 个工具 + turn_end = 500 个条目，每个工具输出 2 KiB
        k.ok(C1, "start", json!({"cwd": work, "text": "fake:many 498"}));
    }
    k.wait_plugin_log("claude 起来了", 3, 10000);
    let dir = k.home.join("data").join(CLAUDE).join("convs");
    let t = Instant::now();
    loop {
        let done = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| std::fs::read_to_string(e.path()).unwrap_or_default().contains("\"turn_end\""))
                    .count()
            })
            .unwrap_or(0);
        if done == 3 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "3 个对话没跑完");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let fp = footprint(plugin).unwrap();
    let bytes: u64 = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();
    let line = format!(
        "插件 footprint：起来时 {:.1} MB，3 个对话各 500 个条目后 {:.1} MB（底账一共 {:.1} MB）",
        base as f64 / 1e6,
        fp as f64 / 1e6,
        bytes as f64 / 1e6
    );
    k.note(&line);
    eprintln!("{line}");
    assert!(fp < 20 << 20, "超过 20 MB：{fp}");
    k.finish();
}

/// p3 第 9 条：读存盘慢（测试入口 `FINYARD_CLAUDE_LOAD_DELAY_MS=3000`，每本底账之前睡 3 秒，这里只有一本）时
/// ① 握手照常在核心的时限（1.5 秒）里完成；② 读完之前发来的 list、sub 读完后按先后回，内容对；
/// ③ 读的时候停用，插件 3 秒内退干净，不留进程。
#[test]
#[ignore]
fn slow_load_through_host() {
    let mut k = Kit::new("slow", &[C1], &[("FINYARD_CLAUDE_LOAD_DELAY_MS", "3000")], Some(&[]));
    let hs = |k: &Kit, from: usize| -> f64 {
        let l = k.wait_line(&format!(" HANDSHAKE {CLAUDE} "), from, 5000);
        l.split("ms=").nth(1).unwrap().trim().parse().unwrap()
    };
    let ms0 = hs(&k, 0);
    // 先有一个对话（等第一次读完）
    let work = k.work.clone();
    let conv = k.ok(C1, "start", json!({"cwd": work, "text": "hello"}))["conv"].as_str().unwrap().to_string();
    let end = Instant::now() + Duration::from_secs(10);
    while k.ok(C1, "history", json!({"conv": conv}))["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["kind"] != "turn_end")
    {
        assert!(Instant::now() < end, "第一轮没完");
        std::thread::sleep(Duration::from_millis(50));
    }
    // 重起插件：读存盘又睡 3 秒。一起来就发 list、sub
    let from = k.len();
    k.cmd(&format!("disable {CLAUDE}"));
    k.wait_state(CLAUDE, "stopped", from, 5000);
    let from = k.len();
    k.cmd(&format!("enable {CLAUDE}"));
    k.wait_state(CLAUDE, "running", from, 5000);
    let ms1 = hs(&k, from);
    let t1 = mono_ms();
    let g = k.len();
    k.cmd(&format!("cb {C1} call {}", json!(["list", {"max": 10}, 9001])));
    k.cmd(&format!("cb {C1} sub {}", json!(["sessions", {"since": 0}, 9002])));
    let (tl, list) = k.wait_got(C1, g, 10_000, |v| v["t"] == "reply" && v["tag"] == 9001);
    // subbed 是核心收下订阅就回的（P2「订阅从申请那一刻起就算数」），插件这边的回答看补来的事件
    let (_, subbed) = k.wait_got(C1, g, 10_000, |v| v["t"] == "subbed" && v["tag"] == 9002);
    assert!(tl - t1 >= 2500.0, "list 在读完之后才回：{:.0} ms", tl - t1);
    assert_eq!(list["ok"]["list"][0]["conv"], conv.as_str(), "{list}");
    let sub = subbed["sub"].as_u64().unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let ts = loop {
        let ev = k.events(C1, sub, g);
        if ev.iter().any(|e| e.1 == "summaries" && e.2["list"][0]["conv"] == conv.as_str()) {
            assert_eq!(ev[0].1, "info", "先 info 再补摘要（Q3）");
            break ev[0].0;
        }
        assert!(Instant::now() < end, "订阅补了这个对话的摘要");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(tl <= ts, "按先后：list 的回包在订阅补的事件前面");
    // 再重起，读的时候停用
    let from = k.len();
    k.cmd(&format!("disable {CLAUDE}"));
    k.wait_state(CLAUDE, "stopped", from, 5000);
    let from = k.len();
    k.cmd(&format!("enable {CLAUDE}"));
    k.wait_state(CLAUDE, "running", from, 5000);
    let ms2 = hs(&k, from);
    let plugin = k.pid_of(CLAUDE);
    std::thread::sleep(Duration::from_millis(300));
    let t0 = mono_ms();
    k.cmd(&format!("disable {CLAUDE}"));
    while alive(plugin) {
        assert!(mono_ms() - t0 < 3000.0, "3 秒后插件还在");
        std::thread::sleep(Duration::from_millis(5));
    }
    let gone = mono_ms() - t0;
    let line = format!(
        "RESULT 读存盘慢 3 秒：握手 {ms0:.1} / {ms1:.1} / {ms2:.1} ms；list 在重起后 {:.0} ms 回、订阅补的事件在它后面 {:.0} ms；读的时候停用，{gone:.0} ms 退了",
        tl - t1,
        ts - tl
    );
    k.note(&line);
    eprintln!("{line}");
    for m in [ms0, ms1, ms2] {
        assert!(m < 1500.0, "握手 {m} ms");
    }
    k.finish();
}

/// （X3）：假 claude 后台起了一个 `setsid` 的 `sleep`，然后 claude 被 `kill -9`（不是插件停的，没记下后代）
/// 插件在收尾时调 `host.procs` 的 `reap`，主程序按它跟住的那份收，1 秒内 `sleep` 没了。插件照常在跑。
#[test]
#[ignore]
fn reap_after_claude_killed() {
    let mut k = Kit::new("reapkill", &[C1], &[], Some(&[]));
    let work = k.work.clone();
    k.ok(C1, "start", json!({"cwd": work, "text": "fake:bg 300"}));
    let claude = k.claude_pid(1);
    let t = Instant::now();
    let bg = loop {
        if let Ok(s) = std::fs::read_to_string(work.join("bg.pid"))
            && let Ok(p) = s.trim().parse::<i32>()
        {
            break p;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "后台命令没起来");
        std::thread::sleep(Duration::from_millis(20));
    };
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(claude) && alive(bg));
    k.note(&format!("kill -9 claude（进程号 {claude}），后台的 sleep 是 {bg}"));
    let t0 = Instant::now();
    // SAFETY: 只是发信号；claude 是这一项起的（进程号从插件日志里取）。
    unsafe { libc::kill(claude, libc::SIGKILL) };
    while alive(bg) {
        assert!(t0.elapsed() < Duration::from_secs(3), "3 秒了后台的 sleep 还在");
        std::thread::sleep(Duration::from_millis(10));
    }
    let gone = t0.elapsed();
    let l = k.wait_plugin_log("host.procs reap 回", 1, 3000).remove(0);
    k.note(&format!("RESULT kill -9 claude 以后 {} ms 后台的 sleep 没了；{l}", gone.as_millis()));
    assert!(gone < Duration::from_secs(1), "{gone:?}");
    assert!(l.contains("\"reaped\": Number(1)"), "{l}");
    assert!(alive(k.pid_of(CLAUDE)), "插件跟着没了");
    k.finish();
}
