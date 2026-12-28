//! 集成检查：后代进程追踪与 `host.procs` 的 `reap`。不开窗口。
//!
//! 都标了 `ignore`，跑法见 `scripts/track.sh`（一项一项跑，每项跑完按标记查全系统进程列表）。原始输出在 `evidence/step1/track-*.txt`。
//! 被跟的「后台进程」是 testkit 的 `forker-sleep`，命令行带着测试标记，查残留找得到；`forker` 插件把每个要跟的进程
//! 写进数据目录的 `answers`，表里有没有它看插件日志里主程序写的「后代 <号>（编号 <编号>）脱离了」。
mod common;
use common::*;
use finyard_core::reap;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

fn new(name: &str, env: &[(&str, &str)]) -> Run {
    Run::make("track", name, env, None, false)
}

/// 先放好内置插件再 `launch`。
fn new_builtin(name: &str, env: &[(&str, &str)]) -> Run {
    let r = Run::make("track", name, env, None, true);
    std::fs::create_dir_all(r.home.join("builtin")).unwrap();
    std::fs::create_dir_all(r.home.join("plugins")).unwrap();
    r
}

/// 放一个插件文件夹：`forker`，清单写 `uses`。
fn put(r: &Run, base: &Path, dir: &str, id: &str, uses: &[&str]) {
    let d = base.join(dir);
    std::fs::create_dir_all(&d).unwrap();
    link(&r.home.join("dist/testkit"), &d.join("testkit"));
    let uses = uses.iter().map(|u| format!("\"{u}\"")).collect::<Vec<_>>().join(", ");
    let toml = format!(
        "id = \"{id}\"\nname = \"测试 {id}\"\nversion = \"0.1\"\nprotocol = 1\nuses = [{uses}]\n[process]\nexec = \"testkit\"\nargs = [\"forker\", \"{}\"]\n",
        r.tag()
    );
    std::fs::write(d.join("plugin.toml"), toml).unwrap();
}

/// `forker` 记下的：（种类，进程号，唯一编号）。
fn answers(r: &Run, id: &str) -> Vec<(String, i32, u64)> {
    r.file(&format!("data/{id}/answers"))
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split(' ').collect();
            Some((w.first()?.to_string(), w.get(1)?.parse().ok()?, w.get(2)?.parse().ok()?))
        })
        .collect()
}

fn answer(r: &Run, id: &str, kind: &str) -> (i32, u64) {
    answers(r, id)
        .into_iter()
        .find(|a| a.0 == kind)
        .map(|a| (a.1, a.2))
        .unwrap_or_else(|| panic!("没有 {kind}"))
}

/// 主程序登记给看门进程的脱离的后代（插件日志里那一行）。
fn dregs(r: &Run, id: &str) -> BTreeSet<(i32, u64)> {
    r.file(&format!("logs/plugins/{id}.log"))
        .lines()
        .filter_map(|l| {
            let rest = l.split("后代 ").nth(1)?;
            let (pid, rest) = rest.split_once("（编号 ")?;
            let (uid, rest) = rest.split_once('）')?;
            rest.starts_with("脱离了").then_some(())?;
            Some((pid.parse().ok()?, uid.parse().ok()?))
        })
        .collect()
}

fn alive(pid: i32, uid: u64) -> bool {
    reap::alive_uid(pid, uid, Instant::now())
}

/// 等插件日志里有 `pat`。
fn wait_log(r: &Run, id: &str, pat: &str, ms: u64) -> String {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        if let Some(l) = r.file(&format!("logs/plugins/{id}.log")).lines().find(|l| l.contains(pat)) {
            return l.to_string();
        }
        assert!(
            Instant::now() < end,
            "{ms} ms 内插件日志里没有「{pat}」：\n{}",
            r.file(&format!("logs/plugins/{id}.log"))
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 这些都没了（最多等 `ms`）。返回还活着的。
fn gone_within(list: &[(i32, u64)], ms: u64) -> Vec<(i32, u64)> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let left: Vec<(i32, u64)> = list.iter().copied().filter(|(p, u)| alive(*p, *u)).collect();
        if left.is_empty() || Instant::now() >= end {
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 测试自己收掉留下的（`keep`、降级那几项）。
fn kill_all(list: &[(i32, u64)]) {
    for (p, u) in list {
        reap::sig_uid(*p, *u, libc::SIGKILL);
    }
}

/// 先单独断言「查进程列表成功」（X5 开头），查失败算不过，不当成空列表。
fn ps_ok() {
    assert!(reap::all_pids(None).is_ok_and(|v| !v.is_empty()), "查进程列表失败");
}

fn start_forker(r: &mut Run, id: &str, keep: bool) -> u64 {
    if keep {
        r.start_keep(id, "forker", "");
    } else {
        r.start(id, "forker", "");
    }
    let l = r.wait(&format!("STATE {id} "), 5000);
    let g: u64 = l.split_whitespace().nth(3).unwrap().parse().unwrap();
    r.wait(&format!("STATE {id} {g} Running"), 5000);
    g
}

/// 四种写法跑 `n` 次，返回（种类，样本数，漏了几个）。
/// 脱离的最多登记 256 个（X3），所以一轮每种最多 50 个（共 200 个）；轮与轮之间测试自己收掉上一轮的，等跟的线程看见它们退出。
fn four(r: &mut Run, n: u64) -> Vec<(String, usize, usize)> {
    let mut done = 0;
    while done < n {
        let k = (n - done).min(50);
        let before = answers(r, "fo").len();
        r.cmd(&format!("cb fo four [{k}]"));
        let rounds = r.file("logs/plugins/fo.log").matches("DONE four").count();
        let end = Instant::now() + Duration::from_millis(60_000 + k * 4 * 400);
        while r.file("logs/plugins/fo.log").matches("DONE four").count() == rounds {
            assert!(Instant::now() < end, "这一轮没做完");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        done += k;
        if done < n {
            let round: Vec<(i32, u64)> = answers(r, "fo").into_iter().skip(before).map(|a| (a.1, a.2)).collect();
            kill_all(&round);
            assert!(gone_within(&round, 3000).is_empty(), "上一轮的没收掉");
            std::thread::sleep(Duration::from_millis(1000));
        }
    }
    let ans = answers(r, "fo");
    let table = dregs(r, "fo");
    (1..=4)
        .map(|s| {
            let k = format!("s{s}");
            let mine: Vec<_> = ans.iter().filter(|a| a.0 == k).collect();
            let missed = mine.iter().filter(|a| !table.contains(&(a.1, a.2))).count();
            (k, mine.len(), missed)
        })
        .collect()
}

fn n_runs() -> u64 {
    std::env::var("FINYARD_TRACK_N").ok().and_then(|v| v.parse().ok()).unwrap_or(20)
}

/// `x_track_four`：四种写法各起 n 次（平时 20，验收 150，`FINYARD_TRACK_N`），机器闲时：表里逐个对得上，漏 0 个；
/// 每种的样本数正好 n。停了以后全没了。
#[test]
#[ignore]
fn x_track_four() {
    ps_ok();
    let mut r = new("four", &[]);
    start_forker(&mut r, "fo", false);
    let n = n_runs();
    let res = four(&mut r, n);
    r.note(&format!("闲时 {n} 次：{res:?}"));
    for (k, got, missed) in &res {
        assert_eq!(*got as u64, n, "{k} 的样本数不是 {n}");
        assert_eq!(*missed, 0, "{k} 漏了 {missed} 个");
    }
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    let all: Vec<(i32, u64)> = answers(&r, "fo").into_iter().map(|a| (a.1, a.2)).collect();
    let left = gone_within(&all, 3000);
    r.note(&format!("停了以后还活着的 {}", left.len()));
    assert!(left.is_empty(), "{left:?}");
    r.finish();
}

/// `x_track_four` 满载那一轮：12 个（核数加 2）`yes` 占满。漏的照实记下（用户交互档应该是 0）。
#[test]
#[ignore]
fn x_track_four_load() {
    ps_ok();
    let mut r = new("four-load", &[]);
    start_forker(&mut r, "fo", false);
    let hogs: Vec<_> = (0..std::thread::available_parallelism().map_or(10, |n| n.get()) + 2)
        .map(|_| std::process::Command::new("/usr/bin/yes").stdout(std::process::Stdio::null()).spawn().unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let n = n_runs();
    let res = four(&mut r, n);
    for mut h in hogs {
        let _ = h.kill();
        let _ = h.wait();
    }
    r.note(&format!("满载 {n} 次：{res:?}"));
    for (k, got, missed) in &res {
        assert_eq!(*got as u64, n, "{k} 的样本数不是 {n}");
        assert_eq!(*missed, 0, "{k} 满载时漏了 {missed} 个");
    }
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    let all: Vec<(i32, u64)> = answers(&r, "fo").into_iter().map(|a| (a.1, a.2)).collect();
    assert!(gone_within(&all, 3000).is_empty());
    r.finish();
}

/// `x_track_regroup`：孙进程换了组、父亲还活着时停用插件：孙进程和它父亲都没了。
#[test]
#[ignore]
fn x_track_regroup() {
    ps_ok();
    let mut r = new("regroup", &[]);
    start_forker(&mut r, "fo", false);
    r.cmd("cb fo regroup");
    wait_log(&r, "fo", "DONE regroup", 5000);
    let (g, p) = (answer(&r, "fo", "regroup"), answer(&r, "fo", "regroup-parent"));
    assert!(alive(g.0, g.1) && alive(p.0, p.1));
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    assert!(gone_within(&[g, p], 3000).is_empty(), "换了组的孙进程或它父亲还在");
    r.finish();
}

/// `x_track_late_fork`：`sh -c '睡的 & echo $!'` 连做 100 次，子进程 fork 完马上退出：表里都有，停用以后全没了。
/// 再用钩子各做 10 次：（1）sh 的 `NOTE_FORK` 压 200 毫秒才列子进程（这期间 sh 退出、孩子过继给 1 号）；
/// （2）刚查到 sh 的编号、还没挂上监听时压 200 毫秒（这期间 sh 退出）。两种都靠补扫找到。
#[test]
#[ignore]
fn x_track_late_fork() {
    ps_ok();
    let cases: [(&str, &str, usize, &str); 3] = [
        ("plain", "FINYARD_TEST_TRACK_HOLD_FORK_MS", 100, "0"),
        ("fork", "FINYARD_TEST_TRACK_HOLD_FORK_MS", 10, "200"),
        ("add", "FINYARD_TEST_TRACK_HOLD_ADD_MS", 10, "200"),
    ];
    for (name, key, n, hold) in cases {
        let mut r = new(&format!("late-{name}"), &[(key, hold)]);
        start_forker(&mut r, "fo", false);
        let extra = if hold == "0" { String::new() } else { ", 50, 600".into() };
        r.cmd(&format!("cb fo late [{n}{extra}]"));
        wait_log(&r, "fo", "DONE late", 60_000);
        std::thread::sleep(Duration::from_millis(300 + hold.parse::<u64>().unwrap() * 2));
        let ans: Vec<(i32, u64)> = answers(&r, "fo").into_iter().map(|a| (a.1, a.2)).collect();
        let table = dregs(&r, "fo");
        let missed = ans.iter().filter(|a| !table.contains(a)).count();
        r.note(&format!("{name}（{key}={hold}）：起了 {}，表里没有的 {missed}", ans.len()));
        assert_eq!(ans.len(), n);
        assert_eq!(missed, 0);
        r.cmd("stop fo");
        r.wait("STATE fo 1 Stopped", 10_000);
        assert!(gone_within(&ans, 3000).is_empty());
        r.finish();
    }
}

/// `x_track_kill_host`：`forker` 起一个脱离的，强杀主程序。（c）看门进程回了 `ok` 以后：3 秒内它没了，`watcher.log` 有收它的那行。
/// （a）钩子压住父亲退出的处理（还没 `dreg`）、（b）看门进程晚 2 秒才处理 `dreg`：照实记下，不算不过（X4 的空当）。
#[test]
#[ignore]
fn x_track_kill_host() {
    ps_ok();
    let cases: [(&str, &[(&str, &str)]); 3] = [
        ("c", &[]),
        ("a", &[("FINYARD_TEST_TRACK_HOLD_EXIT_MS", "3000")]),
        ("b", &[("FINYARD_TEST_DREG_DELAY_MS", "2000")]),
    ];
    for (case, env) in cases {
        let mut r = new(&format!("killhost-{case}"), env);
        start_forker(&mut r, "fo", false);
        r.cmd("cb fo detach [1]");
        wait_log(&r, "fo", "DONE detach", 5000);
        let x = answer(&r, "fo", "detach");
        if case == "c" {
            let end = Instant::now() + Duration::from_secs(3);
            while !r.file("logs/watcher.log").contains(&format!("接管脱离的后代 {}", x.0)) {
                assert!(Instant::now() < end, "看门进程 3 秒没接管");
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            std::thread::sleep(Duration::from_millis(300));
        }
        r.kill_host();
        let left = gone_within(&[x], 3000);
        r.note(&format!(
            "（{case}）强杀主程序 3 秒后脱离的那个：{}",
            if left.is_empty() { "没了" } else { "还在" }
        ));
        if case == "c" {
            assert!(left.is_empty(), "看门进程接管了却没收掉");
            assert!(
                r.file("logs/watcher.log").contains("主程序没了：脱离的后代 1 个"),
                "{}",
                r.file("logs/watcher.log")
            );
            r.finish();
        } else {
            kill_all(&left);
            r.finish_expect_residue();
        }
    }
}

/// `x_track_keep`：同样的插件按 `keep` 起：停了以后脱离的那个还在，父进程是 1（测试收尾杀掉）。
#[test]
#[ignore]
fn x_track_keep() {
    ps_ok();
    let mut r = new("keep", &[]);
    start_forker(&mut r, "fo", true);
    r.cmd("cb fo detach [1]");
    wait_log(&r, "fo", "DONE detach", 5000);
    let x = answer(&r, "fo", "detach");
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    std::thread::sleep(Duration::from_millis(1000));
    let ppid = r.ps().into_iter().find(|p| p.pid == x.0).map(|p| p.ppid);
    r.note(&format!("keep：停了 1 秒后脱离的那个 {:?}", ppid));
    assert!(alive(x.0, x.1), "keep 的也收了");
    assert_eq!(ppid, Some(1));
    assert!(dregs(&r, "fo").is_empty(), "keep 的不该跟");
    kill_all(&[x]);
    r.finish();
}

/// `x_track_nowatch`：钩子让挂根的监听失败：插件照常跑，停了照常收掉根，`TRACK` 记了一次（`health` 的 `track`）。
#[test]
#[ignore]
fn x_track_nowatch() {
    ps_ok();
    let mut r = new("nowatch", &[("FINYARD_TEST_TRACK_NOWATCH", "1")]);
    start_forker(&mut r, "fo", false);
    let t = r.wait("TRACK fo 1 ", 3000);
    r.note(&t);
    assert!(t.contains("这一代不跟"));
    r.cmd("cb fo detach [1]");
    wait_log(&r, "fo", "DONE detach", 5000);
    let x = answer(&r, "fo", "detach");
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    r.wait("EXITED fo 1", 3000);
    // 没跟：脱离的那个照第 1 步留下（测试自己收）
    kill_all(&[x]);
    r.finish();
}

/// `x_track_fail`：钩子让一个脱离的后代收不掉：`EXITED` 里写「还剩 1 个」、看门进程接管了它（登记没删），新一代照样起来。
#[test]
#[ignore]
fn x_track_fail() {
    ps_ok();
    let mut r = new("fail", &[("FINYARD_TEST_TRACK_KILL_FAIL", "1")]);
    start_forker(&mut r, "fo", false);
    r.cmd("cb fo detach [1]");
    wait_log(&r, "fo", "DONE detach", 5000);
    let x = answer(&r, "fo", "detach");
    let end = Instant::now() + Duration::from_secs(3);
    while !r.file("logs/watcher.log").contains(&format!("接管脱离的后代 {}", x.0)) {
        assert!(Instant::now() < end, "看门进程 3 秒没接管");
        std::thread::sleep(Duration::from_millis(10));
    }
    r.cmd("restart fo");
    let e = r.wait("EXITED fo 1 ", 5000);
    r.note(&e);
    assert!(e.contains("还剩 1 个（看门进程接管了 1 个，未接管 0 个）"), "{e}");
    r.wait("STATE fo 2 Running", 5000);
    r.wait("TRACK fo 1 ", 1000);
    assert!(alive(x.0, x.1));
    kill_all(&[x]);
    r.finish();
}

/// `x_track_cap`：起 300 个脱离的：前 256 个登记，后面的不登记、`TRACK` 记了；停了以后 300 个全没了（表里照样有它们）。
#[test]
#[ignore]
fn x_track_cap() {
    ps_ok();
    let mut r = new("cap", &[]);
    start_forker(&mut r, "fo", false);
    r.cmd("cb fo detach [300]");
    wait_log(&r, "fo", "DONE detach", 120_000);
    std::thread::sleep(Duration::from_millis(500));
    let n = dregs(&r, "fo").len();
    r.note(&format!("起了 {} 个，登记了 {n} 个", answers(&r, "fo").len()));
    assert_eq!(n, 256);
    assert!(r.all().iter().any(|l| l.contains("TRACK fo 1 脱离的后代满了")));
    r.cmd("stop fo");
    r.wait("STATE fo 1 Stopped", 10_000);
    let all: Vec<(i32, u64)> = answers(&r, "fo").into_iter().map(|a| (a.1, a.2)).collect();
    assert_eq!(all.len(), 300);
    assert!(gone_within(&all, 5000).is_empty());
    r.finish();
}

/// 进程用了多少 CPU（用户态加内核态，`ps` 的 `time`，到百分之一秒）。
fn cpu_of(pid: i32) -> Duration {
    let o = std::process::Command::new("/bin/ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let (m, sec) = t.split_once(':').unwrap_or_else(|| panic!("查不到 {pid} 的 CPU：{t:?}"));
    Duration::from_secs_f64(m.parse::<f64>().unwrap() * 60.0 + sec.parse::<f64>().unwrap())
}

/// `x_track_cost`：插件每秒起 800 个 `/usr/bin/true`，连着 5 秒：主程序 CPU 比不跟（`keep`）时多不超过一个核的 5%（250 毫秒）。
/// 量的是发行版的测试用主程序（发给人的是发行版；调试版的跟的线程慢几倍，量出来不算数）。
#[test]
#[ignore]
fn x_track_cost() {
    ps_ok();
    let rel = bin_dir().join("../release");
    for b in ["examples/testhost", "finyard-watcher"] {
        assert!(
            rel.join(b).exists(),
            "没有发行版的 {b}：先 cargo build --release -p finyard-core --bins --examples（scripts/lifecycle.sh 会做）"
        );
    }
    let mut used = vec![];
    for keep in [true, false] {
        let mut r = Run::make("track", &format!("cost-{}", if keep { "keep" } else { "reap" }), &[], None, true);
        for (b, to) in [("examples/testhost", "testhost"), ("finyard-watcher", "finyard-watcher")] {
            let to = r.home.join("dist").join(to);
            std::fs::remove_file(&to).unwrap();
            link(&rel.join(b), &to);
        }
        std::fs::create_dir_all(r.home.join("builtin")).unwrap();
        r.launch();
        start_forker(&mut r, "fo", keep);
        std::thread::sleep(Duration::from_millis(500));
        let c0 = cpu_of(r.host_pid);
        r.cmd("cb fo cost [5, 800]");
        wait_log(&r, "fo", "DONE cost", 20_000);
        let c1 = cpu_of(r.host_pid);
        let spawned = wait_log(&r, "fo", "COST 起了", 1000);
        r.note(&format!(
            "{}：5 秒里主程序用了 {:?} CPU；{}",
            if keep { "不跟" } else { "跟" },
            c1 - c0,
            spawned.split("COST ").nth(1).unwrap_or("")
        ));
        let n: u64 = spawned
            .split("起了 ")
            .nth(1)
            .and_then(|t| t.split(' ').next())
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        assert!(n >= 3600, "5 秒只起了 {n} 个，不到每秒 720 个，这一次量的不算数");
        used.push(c1 - c0);
        r.cmd("stop fo");
        r.wait("STATE fo 1 Stopped", 10_000);
        r.finish();
    }
    let more = used[1].saturating_sub(used[0]);
    eprintln!("跟比不跟多用 {more:?}（线 250 ms）");
    assert!(more <= Duration::from_millis(250), "多用了 {more:?}");
}

// ---- host.procs 的 reap：要经插件表核对 uses，用清单起（内置插件默认启用）----

fn reap_reply(r: &Run, id: &str, nth: usize) -> String {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let log = r.file(&format!("logs/plugins/{id}.log"));
        if let Some(l) = log.lines().filter(|l| l.contains("REAP ")).nth(nth - 1) {
            return l.split("REAP ").nth(1).unwrap().to_string();
        }
        assert!(Instant::now() < end, "5 秒没回第 {nth} 个 reap：\n{log}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `x_reap_call`：A 起一个脱离的 B，杀掉 A，调 `reap`（A）：回 `reaped:1`，B 没了。
/// 另外：编号对不上的、另一个插件的活进程、同一个插件上一代起的：`not_found`；没写 `uses` 的、用户插件没同意过的：`denied`。
#[test]
#[ignore]
fn x_reap_call() {
    ps_ok();
    let mut r = new_builtin("reap-call", &[]);
    put(&r, &r.home.join("builtin"), "fo", "fo", &["host.procs"]);
    put(&r, &r.home.join("builtin"), "fo2", "fo2", &["host.procs"]);
    put(&r, &r.home.join("builtin"), "nu", "nu", &[]);
    put(&r, &r.home.join("plugins"), "un", "un", &["host.procs"]);
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"un":{"enabled":true,"dir":"un","uses":[]}}}"#).unwrap();
    r.launch();
    for id in ["fo", "fo2", "nu", "un"] {
        r.wait(&format!("STATE {id} "), 5000);
    }
    std::thread::sleep(Duration::from_millis(800));
    r.cmd("cb fo reapcall");
    let got = reap_reply(&r, "fo", 1);
    let b = answer(&r, "fo", "B");
    r.note(&format!("reap A：{got}"));
    assert!(got.contains(r#""failed": Number(0), "reaped": Number(1)"#), "{got}");
    assert!(gone_within(&[b], 1000).is_empty(), "B 还在");
    // 编号对不上
    r.cmd("cb fo detach [1]");
    wait_log(&r, "fo", "DONE detach", 5000);
    let x = answer(&r, "fo", "detach");
    r.cmd(&format!("cb fo reap [{}, {}]", x.0, x.1 + 1));
    assert!(reap_reply(&r, "fo", 2).contains("not_found"));
    // 另一个插件的活进程
    r.cmd("cb fo2 detach [1]");
    wait_log(&r, "fo2", "DONE detach", 5000);
    let y = answer(&r, "fo2", "detach");
    r.cmd(&format!("cb fo reap [{}, {}]", y.0, y.1));
    assert!(reap_reply(&r, "fo", 3).contains("not_found"));
    assert!(alive(y.0, y.1), "收了别的插件的");
    // 同一个插件上一代起的
    r.cmd("restart fo");
    r.wait("EXITED fo ", 5000);
    std::thread::sleep(Duration::from_millis(800));
    r.cmd(&format!("cb fo reap [{}, {}]", x.0, x.1));
    assert!(reap_reply(&r, "fo", 4).contains("not_found"));
    // 没写 uses、没同意过
    for id in ["nu", "un"] {
        r.cmd(&format!("cb {id} reap [{}, {}]", y.0, y.1));
        let g = reap_reply(&r, id, 1);
        r.note(&format!("{id}：{g}"));
        assert!(g.contains("denied"), "{id}：{g}");
    }
    assert!(alive(y.0, y.1));
    r.cmd("quit");
    r.wait("SHUTDOWN_DONE", 10_000);
    assert!(gone_within(&[x, y], 3000).is_empty());
    r.finish();
}

/// `x_reap_race`：钩子让后代的退出事件压 500 毫秒才处理，A 一死马上调 `reap`：先处理事件再收，照样收掉 B。
#[test]
#[ignore]
fn x_reap_race() {
    ps_ok();
    let mut r = new_builtin("reap-race", &[("FINYARD_TEST_TRACK_HOLD_EXIT_MS", "500")]);
    put(&r, &r.home.join("builtin"), "fo", "fo", &["host.procs"]);
    r.launch();
    r.wait("STATE fo ", 5000);
    std::thread::sleep(Duration::from_millis(800));
    r.cmd("cb fo reapcall [0]");
    let got = reap_reply(&r, "fo", 1);
    r.note(&format!("reap A：{got}"));
    assert!(got.contains(r#""failed": Number(0), "reaped": Number(1)"#), "{got}");
    let b = answer(&r, "fo", "B");
    assert!(gone_within(&[b], 1000).is_empty());
    r.cmd("quit");
    r.wait("SHUTDOWN_DONE", 10_000);
    r.finish();
}

/// `x_reap_group`：A 自己一个组，A 的孩子 B；插件另起的 S（不是 A 的后代）加进 A 的组；`reap`（A）：B 没了，A、S 还在。
#[test]
#[ignore]
fn x_reap_group() {
    ps_ok();
    let mut r = new_builtin("reap-group", &[]);
    put(&r, &r.home.join("builtin"), "fo", "fo", &["host.procs"]);
    r.launch();
    r.wait("STATE fo ", 5000);
    std::thread::sleep(Duration::from_millis(800));
    r.cmd("cb fo group");
    let got = reap_reply(&r, "fo", 1);
    let (a, b, s) = (answer(&r, "fo", "A"), answer(&r, "fo", "B"), answer(&r, "fo", "S"));
    r.note(&format!("reap A：{got}"));
    assert!(got.contains(r#""failed": Number(0), "reaped": Number(1)"#), "{got}");
    assert!(gone_within(&[b], 1000).is_empty(), "A 的孩子还在");
    assert!(alive(a.0, a.1) && alive(s.0, s.1), "收了不是 A 后代的，或者收了 A 自己");
    r.cmd("quit");
    r.wait("SHUTDOWN_DONE", 10_000);
    assert!(gone_within(&[a, s], 3000).is_empty());
    r.finish();
}
