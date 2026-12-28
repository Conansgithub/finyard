//! 任务 11 的检查：找插件、读清单、启用记录、状态、`host.plugins`。不开窗口。
//!
//! 都标了 `ignore`，跑法见 `scripts/discovery.sh`（一项一项跑，每项跑完按标记查全系统进程列表）。
//! 原始输出写到 `evidence/step1/discovery-<项>.txt`。
//! 插件状态看测试用主程序打的 `PLUGIN <键> <id> <状态> gen=… since=… <整条>`；
//! `caller` 插件的回包、事件、主题看 `MSG <id> <代> {"t":"set",…,"name":"reply|event|theme","value":…}`。
mod common;
use common::*;
use finyard_core::procinfo::mono_ms;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LIGHT: &str = include_str!("../../../plugins/light/theme.toml");
const DARK: &str = include_str!("../../../plugins/dark/theme.toml");

fn new(name: &str, env: &[(&str, &str)]) -> Run {
    Run::make("discovery", name, env, None, false)
}

/// 先放好内置插件、设置，再 `launch`。
fn new_prepared(name: &str, env: &[(&str, &str)]) -> Run {
    let r = Run::make("discovery", name, env, None, true);
    std::fs::create_dir_all(r.home.join("builtin")).unwrap();
    std::fs::create_dir_all(r.home.join("plugins")).unwrap();
    r
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn proc_toml(id: &str, role: &str, uses: bool) -> String {
    let uses = if uses { "uses = [\"host.plugins\"]\n" } else { "" };
    format!("id = \"{id}\"\nname = \"测试 {id}\"\nversion = \"0.1\"\nprotocol = 1\n{uses}[process]\nexec = \"testkit\"\nargs = [\"{role}\"]\n")
}

fn theme_toml(id: &str) -> String {
    format!("id = \"{id}\"\nname = \"主题 {id}\"\nversion = \"0.1\"\n[theme]\nfile = \"theme.toml\"\n")
}

/// 在 `base` 下放一个插件文件夹：清单 + testkit（硬链接）+ 主题值文件。
fn put(r: &Run, base: &Path, dir: &str, toml: &str) -> PathBuf {
    let d = base.join(dir);
    std::fs::create_dir_all(&d).unwrap();
    link(&r.home.join("dist/testkit"), &d.join("testkit"));
    std::fs::write(d.join("theme.toml"), LIGHT).unwrap();
    std::fs::write(d.join("plugin.toml"), toml).unwrap();
    d
}

fn user(r: &Run) -> PathBuf {
    r.home.join("plugins")
}

fn builtin(r: &Run) -> PathBuf {
    r.home.join("builtin")
}

/// 核心的插件表（`list` 命令）。
fn list(r: &mut Run) -> Vec<Value> {
    let n = r.count(" LIST ");
    r.cmd("list");
    let l = r.wait_n(" LIST ", n + 1, 6000);
    let v: Value = serde_json::from_str(l.split_once(" LIST ").unwrap().1).unwrap();
    v.as_array().unwrap().clone()
}

fn entry<'a>(l: &'a [Value], key: &str) -> Option<&'a Value> {
    l.iter().find(|e| e["key"] == key)
}

/// 等这个键的插件到这个状态（`PLUGIN` 行），从第 `from` 行起。
fn wait_state(r: &Run, key: &str, st: &str, from: usize, ms: u64) -> String {
    let id_any = format!("PLUGIN {key} ");
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        if let Some(l) = r.all().iter().skip(from).find(|l| l.contains(&id_any) && plugin_state(l) == st) {
            return l.clone();
        }
        assert!(
            Instant::now() < end,
            "[{}] {ms} ms 内 {key} 没到「{st}」。最后的状态：{:?}",
            r.name,
            last_state(r, key)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 同 [`wait_state`]，但要比 `generation` 新的一代。
fn wait_newer(r: &Run, key: &str, st: &str, generation: u64, from: usize, ms: u64) -> String {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let hit = r
            .all()
            .iter()
            .skip(from)
            .find(|l| l.contains(&format!("PLUGIN {key} ")) && plugin_state(l) == st && plugin_json(l)["generation"].as_u64() > Some(generation))
            .cloned();
        if let Some(l) = hit {
            return l;
        }
        assert!(Instant::now() < end, "[{}] {ms} ms 内 {key} 没有比第 {generation} 代新的「{st}」", r.name);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn plugin_state(l: &str) -> &str {
    l.split_whitespace().nth(4).unwrap_or("")
}

fn last_state(r: &Run, key: &str) -> Option<String> {
    let pat = format!("PLUGIN {key} ");
    r.all().iter().rev().find(|l| l.contains(&pat)).map(|l| plugin_state(l).to_string())
}

fn plugin_json(l: &str) -> Value {
    serde_json::from_str(&l[l.find('{').unwrap()..]).unwrap()
}

/// `caller` 写回的属性：`MSG <id> <代> {set…}` 里的 value。从第 `from` 行起第 `n` 个。
fn caller_msgs(r: &Run, id: &str, name: &str, from: usize) -> Vec<(f64, Value)> {
    let pat = format!(" MSG {id} ");
    r.all()
        .iter()
        .skip(from)
        .filter(|l| l.contains(&pat))
        .filter_map(|l| {
            let v: Value = serde_json::from_str(&l[l.find('{')?..]).ok()?;
            (v["name"] == name).then(|| (t_of(l), v["value"].clone()))
        })
        .collect()
}

fn wait_msgs(r: &Run, id: &str, name: &str, from: usize, n: usize, ms: u64) -> Vec<(f64, Value)> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let v = caller_msgs(r, id, name, from);
        if v.len() >= n {
            return v;
        }
        assert!(
            Instant::now() < end,
            "[{}] {ms} ms 内 {id} 的 {name} 只有 {} 个，要 {n} 个：{v:?}",
            r.name,
            v.len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 让 `caller` 插件发 `n` 个 call，等第一个回包，返回它。
fn call(r: &mut Run, caller: &str, method: &str, args: Value) -> Value {
    let from = r.all().len();
    r.cmd(&format!("cb {caller} call {}", json!([method, args, 1])));
    wait_msgs(r, caller, "reply", from, 1, 7000).remove(0).1
}

/// 命令行里带这个路径的进程（插件进程的命令行是它的可执行文件）。
fn procs_in(r: &Run, dir: &Path) -> Vec<String> {
    let d = dir.to_string_lossy().to_string();
    r.ps()
        .into_iter()
        .filter(|p| p.cmd.contains(&d))
        .map(|p| format!("{} {}", p.pid, p.cmd))
        .collect()
}

fn alive(pid: i32) -> bool {
    // 只问不发信号
    unsafe { libc::kill(pid, 0) == 0 }
}

// ───────────────────────────── F2：文件夹放进去到出现

/// 三种放法各 5 次：从放好的那一刻到列表里以「已发现」出现都不超过 2 秒；这期间没有为它起任何进程。
/// 接着「新用户插件不会自己跑」：出现以后 10 秒内，没有它们的进程。
#[test]
#[ignore]
fn dropin_appears() {
    let mut r = new("dropin", &[]);
    std::thread::sleep(Duration::from_millis(500));
    let stage = r.home.join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let mut worst: f64 = 0.0;
    let mut all = vec![];
    let mut dirs = vec![];
    for (kind, i) in (0..3).flat_map(|k| (0..5).map(move |i| (k, i))) {
        let dir = format!("drop-{kind}-{i}");
        let id = format!("test.dropin{kind}{i}");
        let toml = proc_toml(&id, "kit", false);
        let from = r.all().len();
        let done = match kind {
            // 复制到同一磁盘的临时目录，再 mv 进插件目录
            0 | 2 => {
                let s = stage.join(&dir);
                std::fs::create_dir_all(&s).unwrap();
                std::fs::copy(r.home.join("dist/testkit"), s.join("testkit")).unwrap();
                std::fs::write(s.join("plugin.toml"), &toml).unwrap();
                // 另一个文件夹每 200 毫秒写一次
                let busy = (kind == 2).then(|| {
                    let p = user(&r).join("busy");
                    std::fs::create_dir_all(&p).unwrap();
                    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let s2 = stop.clone();
                    let h = std::thread::spawn(move || {
                        let mut n = 0;
                        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
                            std::fs::write(p.join("f"), format!("{n}")).unwrap();
                            n += 1;
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    });
                    std::thread::sleep(Duration::from_millis(700));
                    (stop, h)
                });
                std::fs::rename(&s, user(&r).join(&dir)).unwrap();
                let t = mono_ms();
                let l = wait_state(&r, &format!("u/{dir}"), "discovered", from, 3000);
                if let Some((stop, h)) = busy {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    h.join().unwrap();
                }
                (t, l)
            }
            // 逐个文件慢慢复制，清单最后写
            _ => {
                let d = user(&r).join(&dir);
                std::fs::create_dir_all(&d).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                std::fs::copy(r.home.join("dist/testkit"), d.join("testkit")).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                std::fs::write(d.join("README"), "x").unwrap();
                std::thread::sleep(Duration::from_millis(400));
                std::fs::write(d.join("plugin.toml"), &toml).unwrap();
                let t = mono_ms();
                (t, wait_state(&r, &format!("u/{dir}"), "discovered", from, 3000))
            }
        };
        let ms = t_of(&done.1) - done.0;
        let what = ["mv", "慢慢复制、清单最后写", "别的文件夹每 200 ms 写一次时 mv"][kind];
        r.note(&format!("RESULT {what} 第 {} 次：放好 → 已发现 {ms:.1} ms", i + 1));
        worst = worst.max(ms);
        all.push(ms);
        assert!(r.count(&format!("SPAWNED {id} ")) == 0, "为 {id} 起了进程");
        dirs.push((id, user(&r).join(&dir)));
        std::thread::sleep(Duration::from_millis(300));
    }
    r.note(&format!("RESULT 15 次最慢 {worst:.1} ms，全部 {all:?}"));
    assert!(worst <= 2000.0, "最慢 {worst} ms，超过 2 秒");
    // 新用户插件不会自己跑：出现以后 10 秒内，没有它们的进程
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        for (id, d) in &dirs {
            assert_eq!(r.count(&format!("SPAWNED {id} ")), 0, "{id} 自己起来了");
            let p = procs_in(&r, d);
            assert!(p.is_empty(), "{id} 有进程：{p:?}");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let l = list(&mut r);
    for (id, _) in &dirs {
        let e = l.iter().find(|e| e["id"] == id.as_str()).unwrap();
        assert_eq!(e["state"], "discovered", "{e}");
    }
    r.note("RESULT 新用户插件 10 秒内没有进程，15 个都还是「已发现」");
    r.finish();
}

// ───────────────────────────── B3：人能做的三个动作

#[test]
#[ignore]
fn enable_disable_restart() {
    let mut r = new("actions", &[]);
    let d = put(&r, &user(&r), "k", &proc_toml("test.k", "kit", false));
    put(&r, &user(&r), "th", &theme_toml("test.th"));
    wait_state(&r, "u/k", "discovered", 0, 3000);
    wait_state(&r, "u/th", "discovered", 0, 3000);
    let from = r.all().len();
    let t = mono_ms();
    r.cmd("enable test.k");
    let l = wait_state(&r, "u/k", "running", from, 5000);
    r.note(&format!("RESULT 启用 → 在跑 {:.1} ms，{}", t_of(&l) - t, l));
    let g1 = plugin_json(&l)["generation"].as_u64().unwrap();
    let pid = r.pid_of("test.k");
    let rec: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(rec["plugins"]["test.k"], json!({"enabled": true, "dir": "k", "uses": []}));

    let from = r.all().len();
    r.cmd("again test.k");
    let l = wait_newer(&r, "u/k", "running", g1, from, 8000);
    let g2 = plugin_json(&l)["generation"].as_u64().unwrap();
    assert!(g2 > g1, "重启没换一代：{g1} → {g2}");
    assert!(!alive(pid), "旧一代的进程 {pid} 还在");
    r.note(&format!("RESULT 重启：第 {g1} 代 → 第 {g2} 代，旧进程 {pid} 在不在：{}", alive(pid)));

    let from = r.all().len();
    let pid = r.pid_of("test.k");
    r.cmd("disable test.k");
    wait_state(&r, "u/k", "stopped", from, 5000);
    assert!(!alive(pid), "停用后进程 {pid} 还在");
    assert!(procs_in(&r, &d).is_empty());
    let rec: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(rec["plugins"]["test.k"], json!({"enabled": false, "dir": "k", "uses": []}));
    r.note("RESULT 停用：进程没了，状态「已停」，记录是 false");

    let from = r.all().len();
    r.cmd("enable test.th");
    wait_state(&r, "u/th", "enabled", from, 3000);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(r.count("SPAWNED test.th "), 0);
    r.note("RESULT 只有数据的插件：启用后「已启用」，没有进程");
    r.finish();
}

/// 任务 18（审查 2-7，B3「下次起时才用新的」）：插件在跑，改清单里的参数，点重启：新一代收到的是新参数。
/// 再改一次，强杀它让它崩溃后自动重启：同样收到新的。testkit 起来时把收到的参数写进数据目录的 `started-<进程号>`。
#[test]
#[ignore]
fn restart_uses_new_manifest() {
    let mut r = new("newargs", &[]);
    let toml = |v: &str| proc_toml("test.k", "kit", false).replace("args = [\"kit\"]", &format!("args = [\"kit\", \"{v}\"]"));
    let d = put(&r, &user(&r), "k", &toml("v1"));
    wait_state(&r, "u/k", "discovered", 0, 3000);
    let from = r.all().len();
    r.cmd("enable test.k");
    let l = wait_state(&r, "u/k", "running", from, 5000);
    let args_of = |r: &Run, pid: i32| std::fs::read_to_string(r.home.join(format!("data/test.k/started-{pid}"))).unwrap_or_default();
    let pid1 = r.pid_of("test.k");
    assert!(args_of(&r, pid1).lines().any(|a| a == "v1"), "第一代收到的参数不对：{:?}", args_of(&r, pid1));
    // 改清单，等核心读到（记录变了会打一行 PLUGIN），再点重启
    let mut g = plugin_json(&l)["generation"].as_u64().unwrap();
    for (v, how) in [("v2", "人点重启"), ("v3", "崩溃后自动重启")] {
        let n = r.count("PLUGIN u/k ");
        std::fs::write(d.join("plugin.toml"), toml(v)).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while r.count("PLUGIN u/k ") == n {
            assert!(Instant::now() < end, "5 秒内核心没读到新清单");
            std::thread::sleep(Duration::from_millis(20));
        }
        let old = r.pid_of("test.k");
        std::thread::sleep(Duration::from_millis(300));
        assert!(alive(old) && r.pid_of("test.k") == old, "清单一改，这一代就被换掉了（B3：照旧跑）");
        let from = r.all().len();
        if how == "人点重启" {
            r.cmd("again test.k");
        } else {
            sig(old, libc::SIGKILL);
        }
        let l = wait_newer(&r, "u/k", "running", g, from, 8000);
        g = plugin_json(&l)["generation"].as_u64().unwrap();
        let pid = r.pid_of("test.k");
        let got = args_of(&r, pid);
        r.note(&format!(
            "RESULT {how}：清单改成 {v} 以后，第 {g} 代（进程 {pid}）收到的参数 {:?}",
            got.lines().collect::<Vec<_>>()
        ));
        assert_ne!(pid, old);
        assert!(got.lines().any(|a| a == v), "{how}：新一代收到的不是新参数：{got:?}");
    }
    r.finish();
}

/// 停用 → 关掉主程序再开 → 还是「已停」，没有它的进程，没有等着的重启。
#[test]
#[ignore]
fn disable_persists() {
    let mut r = new("persist", &[]);
    let d = put(&r, &user(&r), "k", &proc_toml("test.k", "kit", false));
    wait_state(&r, "u/k", "discovered", 0, 3000);
    r.cmd("enable test.k");
    wait_state(&r, "u/k", "running", 0, 5000);
    let from = r.all().len();
    r.cmd("disable test.k");
    wait_state(&r, "u/k", "stopped", from, 5000);
    r.quit(8000);
    assert!(procs_in(&r, &d).is_empty());
    let from = r.launch();
    let l = wait_state(&r, "u/k", "stopped", from, 3000);
    r.note(&format!("RESULT 再开后：{l}"));
    // 等 3 秒：没有它的进程、没有新一代（等着的重启是 0.2、0.5 秒）
    std::thread::sleep(Duration::from_secs(3));
    let spawned = r.all().iter().skip(from).filter(|l| l.contains("SPAWNED test.k ")).count();
    assert_eq!(spawned, 0, "再开后起了它");
    assert!(procs_in(&r, &d).is_empty());
    assert_eq!(last_state(&r, "u/k").as_deref(), Some("stopped"));
    r.note("RESULT 再开后 3 秒：还是「已停」，没有进程，没有新一代");
    r.finish();
}

/// 下次启动：启用过的都起来；上次「出错」的再试一次。
#[test]
#[ignore]
fn next_launch() {
    let mut r = new("relaunch", &[]);
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    put(&r, &user(&r), "m", &proc_toml("test.m", "mute", false));
    wait_state(&r, "u/a", "discovered", 0, 3000);
    wait_state(&r, "u/m", "discovered", 0, 3000);
    r.cmd("enable test.a");
    r.cmd("enable test.m");
    wait_state(&r, "u/a", "running", 0, 5000);
    let l = wait_state(&r, "u/m", "error", 0, 5000);
    r.note(&format!("RESULT 第一次：{l}"));
    r.quit(8000);
    let from = r.launch();
    let a = wait_state(&r, "u/a", "running", from, 5000);
    r.wait_from("SPAWNED test.m ", from, 5000);
    let m = wait_state(&r, "u/m", "error", from, 5000);
    r.note(&format!("RESULT 再开后：{a}"));
    r.note(&format!("RESULT 再开后：上次出错的又起了一次，又是 {m}"));
    r.finish();
}

/// 没有启用记录的内置插件起来了；同样的文件夹放在用户目录里不会。
#[test]
#[ignore]
fn builtin_default_enabled() {
    let mut r = new_prepared("builtin-default", &[]);
    put(&r, &builtin(&r), "bk", &proc_toml("test.bk", "kit", false));
    r.launch();
    let l = wait_state(&r, "b/bk", "running", 0, 5000);
    r.note(&format!("RESULT 内置、没有记录：{l}"));
    assert!(!r.file("settings.json").contains("test.bk"), "不该替它写记录");
    r.quit(8000);
    // 同一个 FINYARD_HOME，不带内置；同样的文件夹放进用户目录
    r.builtin = false;
    std::fs::rename(builtin(&r).join("bk"), user(&r).join("bk")).unwrap();
    let from = r.launch();
    let l = wait_state(&r, "u/bk", "discovered", from, 3000);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(r.all().iter().skip(from).filter(|l| l.contains("SPAWNED test.bk ")).count(), 0);
    assert!(procs_in(&r, &user(&r).join("bk")).is_empty());
    r.note(&format!("RESULT 放在用户目录：{l}，3 秒内没有进程"));
    r.finish();
}

// ───────────────────────────── B1、B4：清单有错、重名

#[test]
#[ignore]
fn manifest_errors() {
    let mut r = new("manifest", &[]);
    let base = "name = \"n\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"testkit\"\n";
    let cases: Vec<(&str, String, &str)> = vec![
        ("bad-toml", "id = [\n".into(), "读不出来"),
        (
            "no-name",
            "id = \"test.noname\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"testkit\"\n".into(),
            "缺 name",
        ),
        ("dotdot", format!("id = \"..\"\n{base}"), "id 不合规则"),
        ("dotx", format!("id = \".x\"\n{base}"), "id 不合规则"),
        ("upper", format!("id = \"Test.Up\"\n{base}"), "id 不合规则"),
        ("long", format!("id = \"{}\"\n{base}", "a".repeat(65)), "id 不合规则"),
        (
            "ui-only",
            "id = \"test.uionly\"\nname = \"n\"\nversion = \"1\"\n[ui]\nfile = \"theme.toml\"\n".into(),
            "有 [ui] 就必须有 [process]",
        ),
        (
            "outside",
            "id = \"test.outside\"\nname = \"n\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"out\"\n".into(),
            "不在插件文件夹里",
        ),
    ];
    for (dir, toml, _) in &cases {
        let d = put(&r, &user(&r), dir, toml);
        if *dir == "outside" {
            // 软链接指到文件夹外面
            std::os::unix::fs::symlink(r.home.join("dist/testkit"), d.join("out")).unwrap();
            std::fs::write(d.join("plugin.toml"), toml).unwrap();
        }
    }
    for (dir, _, _) in &cases {
        wait_state(&r, &format!("u/{dir}"), "manifest_error", 0, 3000);
    }
    let from = r.all().len();
    let long = "a".repeat(65);
    for id in ["test.noname", "..", ".x", "Test.Up", long.as_str(), "test.uionly", "test.outside"] {
        r.cmd(&format!("enable {id}"));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let l = list(&mut r);
    for (dir, _, why) in &cases {
        let e = entry(&l, &format!("u/{dir}")).unwrap();
        assert_eq!(e["state"], "manifest_error", "{e}");
        let reason = e["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{dir}：原因「{reason}」里没有「{why}」");
        r.note(&format!("RESULT {dir}：清单有错，原因「{reason}」"));
    }
    let refused = r.all().iter().skip(from).filter(|l| l.contains(" REFUSED enable ")).count();
    assert_eq!(refused, 7, "7 个启用都该被拒");
    assert_eq!(r.count(" SPAWNED "), 0, "起了进程");
    assert!(!r.file("settings.json").contains("enabled"), "不该写启用记录");
    r.note("RESULT 7 个启用都被拒，没有进程，没有启用记录");
    r.finish();
}

#[test]
#[ignore]
fn duplicates() {
    let mut r = new_prepared("dup", &[]);
    put(&r, &builtin(&r), "bd", &proc_toml("test.dupb", "kit", false));
    put(&r, &user(&r), "ub", &proc_toml("test.dupb", "kit", false));
    put(&r, &user(&r), "y1", &proc_toml("test.dy", "kit", false));
    put(&r, &user(&r), "y2", &proc_toml("test.dy", "kit", false));
    put(&r, &user(&r), "z1", &proc_toml("test.dz", "kit", false));
    put(&r, &user(&r), "z2", &proc_toml("test.dz", "kit", false));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.dy":{"enabled":true,"dir":"y1"}}}"#).unwrap();
    r.launch();
    wait_state(&r, "b/bd", "running", 0, 5000);
    wait_state(&r, "u/y1", "running", 0, 5000);
    for k in ["u/ub", "u/y2", "u/z1", "u/z2"] {
        wait_state(&r, k, "duplicate", 0, 3000);
    }
    let from = r.all().len();
    r.cmd("enable test.dz");
    r.wait_from("REFUSED enable test.dz", from, 3000);
    std::thread::sleep(Duration::from_millis(500));
    let l = list(&mut r);
    for (k, st, why) in [
        ("b/bd", "running", ""),
        ("u/ub", "duplicate", "和内置插件重名"),
        ("u/y1", "running", ""),
        ("u/y2", "duplicate", "和 y1 重名"),
        ("u/z1", "duplicate", "和 z2 重名"),
        ("u/z2", "duplicate", "和 z1 重名"),
    ] {
        let e = entry(&l, k).unwrap();
        assert_eq!((e["state"].as_str().unwrap(), e["reason"].as_str().unwrap()), (st, why), "{e}");
        r.note(&format!("RESULT {k}：{st} {why}"));
    }
    assert_eq!(r.count("SPAWNED test.dupb "), 1);
    assert_eq!(r.count("SPAWNED test.dy "), 1);
    assert_eq!(r.count("SPAWNED test.dz "), 0);
    r.note("RESULT 重名的不能启用：test.dz 的启用被拒，没有为重名的那几份起进程");
    r.finish();
}

// ───────────────────────────── A4 那张表

#[test]
#[ignore]
fn a4_cases() {
    let mut r = new("a4", &[("FINYARD_TRACE", "1")]);
    // 复制到一半：先「清单有错」，写完变好
    let d = user(&r).join("half");
    std::fs::create_dir_all(&d).unwrap();
    link(&r.home.join("dist/testkit"), &d.join("testkit"));
    let full = proc_toml("test.half", "kit", false);
    std::fs::write(d.join("plugin.toml"), &full[..full.len() / 2]).unwrap();
    let l = wait_state(&r, "u/half", "manifest_error", 0, 3000);
    r.note(&format!("RESULT 复制到一半：{l}"));
    let from = r.all().len();
    std::fs::write(d.join("plugin.toml"), &full).unwrap();
    wait_state(&r, "u/half", "discovered", from, 3000);
    r.note("RESULT 写完：变成「已发现」");

    // 没有清单的文件夹不列出
    let n = user(&r).join("nomani");
    std::fs::create_dir_all(&n).unwrap();
    link(&r.home.join("dist/testkit"), &n.join("testkit"));
    std::thread::sleep(Duration::from_millis(2000));
    assert!(list(&mut r).iter().all(|e| e["dir"] != "nomani"));
    r.note("RESULT 没有清单的文件夹 2 秒后不在列表里");

    // 改名：旧的「不在了」、新的要重新启用
    put(&r, &user(&r), "r1", &proc_toml("test.ren", "kit", false));
    wait_state(&r, "u/r1", "discovered", 0, 3000);
    r.cmd("enable test.ren");
    wait_state(&r, "u/r1", "running", 0, 5000);
    let pid = r.pid_of("test.ren");
    let from = r.all().len();
    std::fs::rename(user(&r).join("r1"), user(&r).join("r2")).unwrap();
    wait_state(&r, "u/r1", "gone", from, 6000);
    wait_state(&r, "u/r2", "discovered", from, 3000);
    assert!(!alive(pid), "改名后旧进程还在");
    r.note(&format!("RESULT 改名：u/r1「不在了」，u/r2「已发现」，进程 {pid} 收掉了"));

    // 删除：先收进程再「不在了」
    put(&r, &user(&r), "d1", &proc_toml("test.del", "kit", false));
    wait_state(&r, "u/d1", "discovered", 0, 3000);
    r.cmd("enable test.del");
    wait_state(&r, "u/d1", "running", 0, 5000);
    let pid = r.pid_of("test.del");
    let from = r.all().len();
    std::fs::remove_dir_all(user(&r).join("d1")).unwrap();
    let gone = wait_state(&r, "u/d1", "gone", from, 6000);
    let exited = r.wait_from("EXITED test.del ", from, 100);
    assert!(t_of(&exited) <= t_of(&gone), "先「不在了」后收进程");
    assert!(!alive(pid));
    r.note(&format!("RESULT 删除：进程退出 {:.1}，「不在了」{:.1}", t_of(&exited), t_of(&gone)));

    // 文件夹回来且对得上：照启用记录恢复
    let from = r.all().len();
    put(&r, &user(&r), "d1", &proc_toml("test.del", "kit", false));
    let l = wait_state(&r, "u/d1", "running", from, 5000);
    r.note(&format!("RESULT 文件夹回来：{l}"));

    // 插件目录本身被删：监听重建后完整扫一次
    let from = r.all().len();
    let pid = r.pid_of("test.del");
    std::fs::remove_dir_all(user(&r)).unwrap();
    let scan = r.wait_from("SCANNED full", from, 5000);
    assert!(user(&r).is_dir(), "插件目录没重建");
    wait_state(&r, "u/d1", "gone", from, 6000);
    assert!(!alive(pid));
    let from2 = r.all().len();
    put(&r, &user(&r), "after", &proc_toml("test.after", "kit", false));
    let l = wait_state(&r, "u/after", "discovered", from2, 3000);
    r.note(&format!("RESULT 插件目录被删：{scan}；之后放进去的照样出现 {l}"));
    r.finish();
}

/// 空闲 30 秒内没有 `SCAN`。
#[test]
#[ignore]
fn no_periodic_scan() {
    let mut r = new("idle", &[("FINYARD_TRACE", "1")]);
    put(&r, &user(&r), "k", &proc_toml("test.k", "kit", false));
    wait_state(&r, "u/k", "discovered", 0, 3000);
    r.cmd("enable test.k");
    wait_state(&r, "u/k", "running", 0, 5000);
    std::thread::sleep(Duration::from_secs(2));
    let n = r.count("SCAN ");
    let t = mono_ms();
    std::thread::sleep(Duration::from_secs(30));
    let after = r.count("SCAN ");
    r.note(&format!("RESULT 空闲前 SCAN {n} 次；空闲 {:.0} ms 后 {after} 次", mono_ms() - t));
    assert_eq!(n, after, "空闲时扫了");
    assert!(n >= 1);
    r.finish();
}

// ───────────────────────────── C9：host.plugins

/// 内置、写了 uses 的 `test.bcall`；内置、没写的 `test.bnouse`；用户目录里写了的 `test.ucall`；目标 `test.t`。
fn callers(name: &str, env: &[(&str, &str)]) -> Run {
    let mut r = new_prepared(name, env);
    put(&r, &builtin(&r), "bcall", &proc_toml("test.bcall", "caller", true));
    put(&r, &builtin(&r), "bnouse", &proc_toml("test.bnouse", "caller", false));
    put(&r, &user(&r), "ucall", &proc_toml("test.ucall", "caller", true));
    put(&r, &user(&r), "t", &proc_toml("test.t", "kit", false));
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.ucall":{"enabled":true,"dir":"ucall"},"test.t":{"enabled":true,"dir":"t"}}}"#,
    )
    .unwrap();
    r.launch();
    for k in ["b/bcall", "b/bnouse", "u/ucall", "u/t"] {
        wait_state(&r, k, "running", 0, 5000);
    }
    r
}

#[test]
#[ignore]
fn permissions() {
    let mut r = callers("perm", &[]);
    for c in ["test.ucall", "test.bnouse"] {
        for (m, a) in [("disable", json!({"id": "test.t"})), ("list", json!({})), ("restart", json!({"id": "test.t"}))] {
            let v = call(&mut r, c, m, a);
            assert_eq!(v["err"], "denied", "{c} {m}：{v}");
        }
        r.note(&format!("RESULT {c}：disable、list、restart 都回 denied"));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(last_state(&r, "u/t").as_deref(), Some("running"));
    assert_eq!(r.count("SPAWNED test.t "), 1, "目标被重启过");
    r.note("RESULT 目标 test.t 还在跑，还是第一代");
    let v = call(&mut r, "test.bcall", "disable", json!({"id": "test.bcall"}));
    assert_eq!(v["err"], "denied", "{v}");
    r.note("RESULT test.bcall 停自己：denied");
    let v = call(&mut r, "test.bcall", "list", json!({}));
    assert_eq!(v["err"], Value::Null, "{v}");
    let from = r.all().len();
    let v = call(&mut r, "test.bcall", "disable", json!({"id": "test.t"}));
    assert_eq!(v["full"]["ok"]["state"], "stopped", "{v}");
    wait_state(&r, "u/t", "stopped", from, 100);
    r.note("RESULT test.bcall：list 成功；disable test.t 成功，test.t「已停」");
    r.finish();
}

/// 让 `caller` 插件调一项核心能力（不是 `host.plugins` 的那几项），返回回包。
fn call_cap(r: &mut Run, caller: &str, cap: &str, method: &str, args: Value) -> Value {
    let from = r.all().len();
    r.cmd(&format!("cb {caller} call {}", json!([method, args, 1, cap])));
    wait_msgs(r, caller, "reply", from, 1, 7000).remove(0).1
}

/// `host.worktree`、`host.needs`、`host.coord` 的门，经真的管道走一遍：
/// - 人通道 `host.needs`：只有内置、有界面、不提供能力、写了 `uses` 的 `test.needsui` 进得去；
///   内置没界面的、用户放进来的、提供方都回 `denied`；
/// - 插件通道 `host.coord`：内置、写了 `uses` 的才行；里面没有回答类的方法；
/// - `host.worktree`：写了 `uses` 的才行，在一个真的 git 仓库上 `list`；
/// - 用户放进来的要用 `host.worktree`：启用确认框里写着，人照着这一份启用了才用得上；清单后来多写的，没重新问过的回 `denied`。
#[test]
#[ignore]
fn host_caps() {
    // test.uneeds 是用户放进来、带界面的：正式的主程序连它的清单都不收，这里放它进来，才查得到人通道那一道门自己也不认它
    let mut r = new_prepared("hostcaps", &[("TESTHOST_USER_SLINT", "1")]);
    let toml = |id: &str, extra: &str, ui: bool| {
        let ui = if ui { "[ui]\nfile = \"theme.toml\"\n" } else { "" };
        proc_toml(id, "caller", false).replace("[process]", &format!("{extra}\n[process]")) + ui
    };
    put(&r, &builtin(&r), "needsui", &toml("test.needsui", "uses = [\"host.needs\"]", true));
    put(&r, &builtin(&r), "noui", &toml("test.noui", "uses = [\"host.needs\"]", false));
    put(
        &r,
        &builtin(&r),
        "prov",
        &toml("test.prov", "provides = [\"agent\"]\nuses = [\"host.coord\", \"host.worktree\"]", false),
    );
    put(&r, &user(&r), "uneeds", &toml("test.uneeds", "uses = [\"host.needs\", \"host.coord\"]", true));
    // 没启用过的；启用过、清单后来多写了 host.worktree 的
    put(&r, &user(&r), "uwt", &toml("test.uwt", "uses = [\"host.worktree\"]", false));
    put(&r, &user(&r), "ulate", &toml("test.ulate", "uses = [\"host.worktree\"]", false));
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.uneeds":{"enabled":true,"dir":"uneeds","uses":["host.needs","host.coord"]},"test.ulate":{"enabled":true,"dir":"ulate","uses":[]}}}"#,
    )
    .unwrap();
    r.launch();
    for k in ["b/needsui", "b/noui", "b/prov", "u/uneeds", "u/ulate"] {
        wait_state(&r, k, "running", 0, 5000);
    }
    // 人通道
    let v = call_cap(&mut r, "test.needsui", "host.needs", "list", json!({}));
    assert_eq!(v["full"]["ok"], json!({"list": []}), "{v}");
    let v = call_cap(&mut r, "test.needsui", "host.needs", "answer", json!({"req_id": "n1", "choice": 0}));
    assert_eq!(v["err"], "bad_args", "{v}");
    let v = call_cap(
        &mut r,
        "test.needsui",
        "host.needs",
        "answer",
        json!({"provider_gen": 1, "conv": "c1", "req_id": "n1", "choice": 0}),
    );
    assert_eq!(v["err"], "gone", "{v}");
    for c in ["test.noui", "test.prov", "test.uneeds"] {
        for (m, a) in [
            ("list", json!({})),
            ("answer", json!({"provider_gen": 1, "conv": "c1", "req_id": "n1", "choice": 0})),
        ] {
            let v = call_cap(&mut r, c, "host.needs", m, a);
            assert_eq!(v["err"], "denied", "{c} {m}：{v}");
        }
    }
    r.note("RESULT host.needs：test.needsui 进得去（list 空、answer 要 provider_gen/conv/req_id 全给）；没界面的、提供方、用户插件都回 denied");
    // 插件通道
    for c in ["test.needsui", "test.noui", "test.uneeds"] {
        let v = call_cap(&mut r, c, "host.coord", "watch", json!({}));
        assert_eq!(v["err"], "denied", "{c}：{v}");
    }
    let v = call_cap(&mut r, "test.prov", "host.coord", "watch", json!({}));
    assert_eq!(v["err"], Value::Null, "{v}");
    let v = call_cap(&mut r, "test.prov", "host.coord", "need_open", json!({}));
    assert_eq!(v["err"], "bad_args", "{v}");
    for m in ["answer", "approve", "assign"] {
        let v = call_cap(
            &mut r,
            "test.prov",
            "host.coord",
            m,
            json!({"provider_gen": 1, "conv": "c1", "req_id": "n1", "choice": 0}),
        );
        let want = if m == "assign" { "denied" } else { "unknown_method" };
        assert_eq!(v["err"], want, "{m}：{v}");
    }
    r.note("RESULT host.coord：只有内置、写了 uses 的进得去；提供方调 answer、approve 回 unknown_method，调人的 assign 回 denied");
    // 工作区
    let repo = r.home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).status();
    assert!(git.is_ok_and(|s| s.success()), "这一项要本机有 git");
    let v = call_cap(&mut r, "test.prov", "host.worktree", "list", json!({"repo_root": repo.to_str().unwrap()}));
    let l = &v["full"]["ok"]["list"];
    assert_eq!(
        (l.as_array().map(|a| a.len()), &l[0]["main"], &l[0]["path"]),
        (Some(1), &json!(true), &json!(repo.to_str().unwrap())),
        "{v}"
    );
    let not_repo = r.home.join("plugins");
    let v = call_cap(
        &mut r,
        "test.prov",
        "host.worktree",
        "status",
        json!({"worktree_path": not_repo.to_str().unwrap()}),
    );
    assert_eq!(v["err"], "not_repo", "{v}");
    let v = call_cap(&mut r, "test.prov", "host.worktree", "prune", json!({}));
    assert_eq!(v["err"], "unknown_method", "{v}");
    let v = call_cap(&mut r, "test.needsui", "host.worktree", "list", json!({"repo_root": repo.to_str().unwrap()}));
    assert_eq!(v["err"], "denied", "{v}");
    let v = call_cap(&mut r, "test.prov", "host.nothing", "list", json!({}));
    assert_eq!(v["err"], "unknown_cap", "{v}");
    r.note("RESULT host.worktree：写了 uses 的 list 到 1 个主工作区；不是仓库回 not_repo；没写 uses 的回 denied；不认识的能力回 unknown_cap");
    // 用户放进来的：清单多写了、没问过人的，一样写了 uses 也不行
    let ask_repo = json!({"repo_root": repo.to_str().unwrap()});
    let v = call_cap(&mut r, "test.ulate", "host.worktree", "list", ask_repo.clone());
    assert_eq!(v["err"], "denied", "{v}");
    assert_eq!(entry(&list(&mut r), "u/ulate").unwrap()["uses_changed"], true);
    let from = r.all().len();
    r.cmd("disable test.ulate");
    wait_state(&r, "u/ulate", "stopped", from, 5000);
    // 两个都要先问，确认框里写着这一项；照确认框那一份启用以后用得上
    for (id, key) in [("test.uwt", "u/uwt"), ("test.ulate", "u/ulate")] {
        let l = list(&mut r);
        let e = entry(&l, key).unwrap();
        let text = e["ask"]["text"].as_str().unwrap_or("").to_string();
        assert_eq!(text.lines().last(), Some("会用：新建和删除 git 工作区"), "{id}：{text}");
        let (from, copy) = (r.all().len(), e["copy"].as_str().unwrap().to_string());
        r.cmd(&format!("enable_copy {id} {copy}"));
        wait_state(&r, key, "running", from, 5000);
        let v = call_cap(&mut r, id, "host.worktree", "list", ask_repo.clone());
        assert_eq!(v["full"]["ok"]["list"].as_array().map(|a| a.len()), Some(1), "{id}：{v}");
        let rec: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
        assert_eq!(rec["plugins"][id]["uses"], json!(["host.worktree"]));
    }
    r.note("RESULT 用户插件要 host.worktree：没问过人的回 denied；确认框写着「会用：新建和删除 git 工作区」，照它启用以后能 list");
    r.finish();
}

/// 任务 23（R1-2）：确认框的 `copy` 要核对磁盘上现在这一份。没启用过的用户插件 `test.a`（作者甲）记下 `copy`；
/// 把整个文件夹换成同路径、同 id、作者乙的另一份，下一次扫描以前（文件通知要静 300 毫秒才扫）带旧 `copy` 启用：
/// 回 `changed`，不启用、不起进程。核对这一次回话确实在扫描以前到（不然没造出先后，算失败）。
/// 扫完以后带新的 `copy` 能启用。
#[test]
#[ignore]
fn confirm_copy_reread_disk() {
    let mut r = new_prepared("copy-disk", &[("FINYARD_TRACE", "1")]);
    put(&r, &builtin(&r), "bcall", &proc_toml("test.bcall", "caller", true));
    let toml = |who: &str| proc_toml("test.a", "kit", false).replace("version", &format!("author = \"{who}\"\nversion"));
    put(&r, &user(&r), "a", &toml("甲"));
    r.launch();
    wait_state(&r, "b/bcall", "running", 0, 5000);
    wait_state(&r, "u/a", "discovered", 0, 5000);
    let l = list(&mut r);
    let a = entry(&l, "u/a").unwrap();
    assert_eq!(a["author"], "甲");
    let copy = a["copy"].as_str().unwrap().to_string();
    // 另一份先摆在插件目录外面，再两次改名换进去
    let stage = put(&r, &r.home.join("stage"), "a", &toml("乙"));
    std::fs::rename(user(&r).join("a"), r.home.join("old-a")).unwrap();
    std::fs::rename(&stage, user(&r).join("a")).unwrap();
    let scans = r.count("SCAN ");
    let v = call(&mut r, "test.bcall", "enable", json!({"id": "test.a", "copy": copy}));
    let early = r.count("SCAN ") == scans;
    r.note(&format!("RESULT 换掉文件夹、扫描以前带旧 copy 启用：{v}；回话时还没扫 {early}"));
    assert!(early, "回话以前已经扫过了：没造出「扫描以前」的先后");
    assert_eq!(v["err"], "changed", "{v}");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(last_state(&r, "u/a").as_deref(), Some("discovered"));
    assert!(procs_in(&r, &user(&r).join("a")).is_empty(), "起了进程");
    let l = list(&mut r);
    let a = entry(&l, "u/a").unwrap();
    assert_eq!(a["author"], "乙");
    let copy2 = a["copy"].as_str().unwrap().to_string();
    assert_ne!(copy, copy2);
    let v = call(&mut r, "test.bcall", "enable", json!({"id": "test.a", "copy": copy2}));
    assert_eq!(v["err"], Value::Null, "{v}");
    wait_state(&r, "u/a", "running", 0, 5000);
    r.note("RESULT 扫完以后带新 copy：启用了，在跑");
    r.finish();
}

/// 固定的插件（B3，任务 15 追加）：内置、写了 uses 的 `test.bcall` 是固定的。另一个固定的 `test.bcall2` 去停它、在跑时重启它：都回 denied；
/// 主程序这边的入口停它：还在跑、还是第一代，settings.json 里没有多出它的停用记录。`list` 里它的 `fixed` 是真，别的是假。
#[test]
#[ignore]
fn fixed_plugin() {
    let mut r = new_prepared("fixed", &[]);
    put(&r, &builtin(&r), "bcall", &proc_toml("test.bcall", "caller", true));
    put(&r, &builtin(&r), "bcall2", &proc_toml("test.bcall2", "caller", true));
    put(&r, &builtin(&r), "bnouse", &proc_toml("test.bnouse", "caller", false));
    r.launch();
    for k in ["b/bcall", "b/bcall2", "b/bnouse"] {
        wait_state(&r, k, "running", 0, 5000);
    }
    let l = list(&mut r);
    let fixed: Vec<(String, bool)> = l.iter().map(|e| (e["id"].as_str().unwrap_or("").to_string(), e["fixed"] == true)).collect();
    r.note(&format!("RESULT list 的 fixed：{fixed:?}"));
    assert_eq!(entry(&l, "b/bcall").unwrap()["fixed"], true);
    assert_eq!(entry(&l, "b/bnouse").unwrap()["fixed"], false);
    for m in ["disable", "restart"] {
        let v = call(&mut r, "test.bcall2", m, json!({"id": "test.bcall"}));
        assert_eq!(v["err"], "denied", "{m}：{v}");
    }
    r.note("RESULT test.bcall2 停用、重启在跑的 test.bcall：都回 denied");
    r.cmd("disable test.bcall");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(last_state(&r, "b/bcall").as_deref(), Some("running"));
    assert_eq!(r.count("SPAWNED test.bcall "), 1, "test.bcall 被重启过");
    let set = std::fs::read_to_string(r.home.join("settings.json")).unwrap_or_default();
    assert!(!set.contains("test.bcall\""), "settings.json 里多了它的记录：{set}");
    r.note(&format!("RESULT 主程序的入口停用 test.bcall：还在跑、第一代；settings.json「{set}」"));
    r.finish();
}

/// `list` 和核心的状态一致；`watch` 之后状态一变就收到 `changed`，只带变了的那一个。
#[test]
#[ignore]
fn list_and_watch() {
    let mut r = callers("listwatch", &[]);
    put(&r, &user(&r), "w", &proc_toml("test.w", "kit", false));
    wait_state(&r, "u/w", "discovered", 0, 3000);
    let v = call(&mut r, "test.bcall", "list", json!({}));
    let core = list(&mut r);
    let mine: Vec<(String, String)> = v["full"]["ok"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["key"].to_string(), e["state"].to_string()))
        .collect();
    let theirs: Vec<(String, String)> = core.iter().map(|e| (e["key"].to_string(), e["state"].to_string())).collect();
    assert_eq!(mine, theirs);
    for e in v["full"]["ok"].as_array().unwrap() {
        let last = last_state(&r, e["key"].as_str().unwrap());
        assert_eq!(last.as_deref(), e["state"].as_str(), "{e}");
    }
    r.note(&format!("RESULT list 的 {} 项和核心的插件表、PLUGIN 事件一致：{mine:?}", mine.len()));
    let v = call(&mut r, "test.bcall", "watch", json!({}));
    assert_eq!(v["err"], Value::Null);
    let from = r.all().len();
    r.cmd("enable test.w");
    wait_state(&r, "u/w", "running", from, 5000);
    wait_msgs(&r, "test.bcall", "event", from, 2, 3000);
    std::thread::sleep(Duration::from_millis(300));
    let ev = caller_msgs(&r, "test.bcall", "event", from).into_iter().map(|e| e.1).collect::<Vec<_>>();
    for e in &ev {
        assert!(e.is_object() && e["key"] == "u/w", "changed 只带变了的那一个：{e}");
    }
    let states: Vec<&str> = ev.iter().map(|e| e["state"].as_str().unwrap()).collect();
    assert_eq!(states.first(), Some(&"starting"));
    assert_eq!(states.last(), Some(&"running"));
    r.note(&format!(
        "RESULT watch 之后启用 test.w：收到 {} 个 changed，都只带 u/w，状态 {states:?}",
        ev.len()
    ));
    r.finish();
}

/// `state_since_unix_ms`：状态换了它才改；同一个状态里再来通知、有人调 list、同在启动中换了一代，不改；
/// 主程序重启后从那时起算。
#[test]
#[ignore]
fn state_since() {
    let mut r = callers("since", &[]);
    put(&r, &user(&r), "s", &proc_toml("test.s", "kit", false));
    put(&r, &user(&r), "die", &proc_toml("test.die", "die", false));
    let disc = wait_state(&r, "u/s", "discovered", 0, 3000);
    wait_state(&r, "u/die", "discovered", 0, 3000);
    let since = |l: &str| plugin_json(l)["state_since_unix_ms"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let from = r.all().len();
    let t0 = unix_ms();
    r.cmd("enable test.s");
    let st = wait_state(&r, "u/s", "starting", from, 3000);
    let run = wait_state(&r, "u/s", "running", from, 5000);
    assert!(since(&disc) < t0 && since(&st) >= t0 && since(&run) >= since(&st), "{disc}\n{st}\n{run}");
    r.note(&format!("RESULT 启用：启动中 since={}，在跑 since={}", since(&st), since(&run)));
    // 有人调 list、同一个状态里再来通知（往它的文件夹里写文件，会重扫）
    let s_run = since(&run);
    for _ in 0..3 {
        let v = call(&mut r, "test.bcall", "list", json!({}));
        let e = v["full"]["ok"].as_array().unwrap().iter().find(|e| e["key"] == "u/s").unwrap().clone();
        assert_eq!(e["state_since_unix_ms"], s_run);
    }
    let from = r.all().len();
    std::fs::write(user(&r).join("s/note.txt"), "x").unwrap();
    r.wait_from("SCANNED notify", from, 3000);
    let l = list(&mut r);
    assert_eq!(entry(&l, "u/s").unwrap()["state_since_unix_ms"], s_run);
    r.note("RESULT 调 3 次 list、往它文件夹里写文件触发重扫：在跑的 since 都没变");
    // 同在「启动中」里换了一代：一起来就退出的插件，前两次崩溃都回到启动中，第 3 次出错
    let from = r.all().len();
    r.cmd("enable test.die");
    let err = wait_state(&r, "u/die", "error", from, 8000);
    let starting: Vec<String> = r
        .all()
        .iter()
        .skip(from)
        .filter(|l| l.contains("PLUGIN u/die ") && plugin_state(l) == "starting")
        .cloned()
        .collect();
    let gens: std::collections::BTreeSet<u64> = starting.iter().map(|l| plugin_json(l)["generation"].as_u64().unwrap()).collect();
    let sinces: std::collections::BTreeSet<u64> = starting.iter().map(|l| since(l)).collect();
    assert!(gens.len() >= 3, "启动中里只看到 {gens:?} 代");
    assert_eq!(sinces.len(), 1, "启动中里 since 变了：{sinces:?}");
    assert!(since(&err) > *sinces.iter().next().unwrap());
    r.note(&format!(
        "RESULT 启动中换了 {} 代（{gens:?}），since 一直是 {sinces:?}；出错 since={}",
        gens.len(),
        since(&err)
    ));
    // 主程序重启后从那时起算
    r.quit(10_000);
    let t1 = unix_ms();
    let from = r.launch();
    let run = wait_state(&r, "u/s", "running", from, 5000);
    let st = r.all().iter().skip(from).find(|l| l.contains("PLUGIN u/s ")).cloned().unwrap();
    assert!(since(&st) >= t1 && since(&run) >= t1, "{st}\n{run}");
    r.note(&format!("RESULT 重开（{t1}）后：第一条 {st}"));
    r.finish();
}

/// 17 个并发 call：第 17 个立刻回 busy，这一代没被结束。
#[test]
#[ignore]
fn call_overload() {
    let mut r = callers("calls", &[]);
    // 不回 hello 的插件：启用要等 1.5 秒握手超时才有结论，16 个 call 一直在等
    put(&r, &user(&r), "m", &proc_toml("test.m", "mute", false));
    wait_state(&r, "u/m", "discovered", 0, 3000);
    let from = r.all().len();
    let t = mono_ms();
    r.cmd(&format!("cb test.bcall call {}", json!(["enable", {"id": "test.m"}, 17])));
    let first = wait_msgs(&r, "test.bcall", "reply", from, 1, 3000).remove(0);
    let replies = wait_msgs(&r, "test.bcall", "reply", from, 17, 8000);
    r.note(&format!("RESULT 第一个回包 {:.1} ms 到：{}", first.0 - t, first.1));
    assert_eq!(first.1["id"], 17, "第一个回来的该是第 17 个");
    assert_eq!(first.1["err"], "busy");
    assert!(first.0 - t < 500.0, "busy 不够快");
    let rest: Vec<&Value> = replies.iter().map(|x| &x.1).filter(|v| v["id"] != 17).collect();
    assert_eq!(rest.len(), 16);
    for v in &rest {
        assert_eq!(v["err"], "failed", "{v}");
    }
    let last = replies.iter().map(|x| x.0).fold(0.0, f64::max);
    r.note(&format!("RESULT 另外 16 个在握手超时后都回了 failed，最晚 {:.1} ms", last - t));
    assert_eq!(r.count("GEN_END test.bcall "), 0, "调用方这一代被结束了");
    assert_eq!(r.count("SPAWNED test.bcall "), 1);
    r.note("RESULT test.bcall 还是第一代，没被结束");
    r.finish();
}

/// `logs` 要 10 万行：回包不超过 64 KiB 且带 truncated，不超时；201 个插件时 `list` 回 `too_many`。
#[test]
#[ignore]
fn reply_limits() {
    let mut r = callers("replies", &[]);
    put(&r, &user(&r), "sp", &proc_toml("test.sp", "spam", false));
    wait_state(&r, "u/sp", "discovered", 0, 3000);
    r.cmd("enable test.sp");
    wait_state(&r, "u/sp", "running", 0, 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let from = r.all().len();
    let t = mono_ms();
    r.cmd(&format!("cb test.bcall call {}", json!(["logs", {"id": "test.sp", "lines": 100000}, 1])));
    let (at, v) = wait_msgs(&r, "test.bcall", "reply", from, 1, 6000).remove(0);
    r.note(&format!(
        "RESULT logs 10 万行：{:.1} ms 回，回包 {} 字节，{} 行，truncated={}",
        at - t,
        v["bytes"],
        v["n"],
        v["truncated"]
    ));
    assert!(v["bytes"].as_u64().unwrap() <= 64 * 1024, "{v}");
    assert_eq!(v["truncated"], true);
    assert_eq!(v["err"], Value::Null);
    assert!(at - t < 5000.0);
    // 201 个插件
    let from = r.all().len();
    for i in 0..197 {
        let d = user(&r).join(format!("many{i}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("theme.toml"), LIGHT).unwrap();
        std::fs::write(d.join("plugin.toml"), theme_toml(&format!("test.many{i}"))).unwrap();
    }
    wait_state(&r, "u/many196", "discovered", from, 5000);
    std::thread::sleep(Duration::from_millis(1500));
    let n = list(&mut r).len();
    assert_eq!(n, 202, "要 202 个（再加 1 个就是 201，这里 5+197）");
    // 删掉一个：201 个
    std::fs::remove_dir_all(user(&r).join("many196")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let n = list(&mut r).len();
    assert_eq!(n, 201);
    let v = call(&mut r, "test.bcall", "list", json!({}));
    assert_eq!(v["err"], "too_many", "{v}");
    r.note(&format!("RESULT {n} 个插件：list 回 too_many"));
    std::fs::remove_dir_all(user(&r).join("many195")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let v = call(&mut r, "test.bcall", "list", json!({}));
    assert_eq!((v["err"].clone(), v["n"].clone()), (Value::Null, json!(200)), "{v}");
    r.note(&format!("RESULT 200 个插件：list 成功，回包 {} 字节", v["bytes"]));
    r.finish();
}

/// 参数不是已启用的主题插件：失败，设置没变。是：settings.json 改了，每个在跑的插件收到 `theme`。
#[test]
#[ignore]
fn set_theme() {
    let mut r = new_prepared("theme", &[]);
    put(&r, &builtin(&r), "bcall", &proc_toml("test.bcall", "caller", true));
    for (dir, id, vals) in [("light", "finyard.light", LIGHT), ("dark", "finyard.dark", DARK)] {
        let d = put(&r, &builtin(&r), dir, &theme_toml(id));
        std::fs::write(d.join("theme.toml"), vals).unwrap();
    }
    put(&r, &user(&r), "uc", &proc_toml("test.uc", "caller", false));
    put(&r, &user(&r), "ut", &theme_toml("test.ut"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.uc":{"enabled":true,"dir":"uc"}}}"#).unwrap();
    r.launch();
    wait_state(&r, "b/bcall", "running", 0, 5000);
    wait_state(&r, "u/uc", "running", 0, 5000);
    wait_state(&r, "u/ut", "discovered", 0, 3000);
    let before = r.file("settings.json");
    for id in ["test.ut", "test.uc", "finyard.nope"] {
        let v = call(&mut r, "test.bcall", "set_theme", json!({"id": id}));
        assert!(v["err"].is_string(), "{id}：{v}");
        assert_eq!(r.file("settings.json"), before);
        r.note(&format!("RESULT set_theme {id}：{}，settings.json 没变", v["err"]));
    }
    assert_eq!(r.count(" THEME "), 0);
    let from = r.all().len();
    let v = call(&mut r, "test.bcall", "set_theme", json!({"id": "finyard.dark"}));
    assert_eq!(v["err"], Value::Null, "{v}");
    let s: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(s["theme"], "finyard.dark");
    assert_eq!(s["plugins"]["test.uc"]["enabled"], true, "别的字段要留着");
    for c in ["test.bcall", "test.uc"] {
        let t = wait_msgs(&r, c, "theme", from, 1, 3000);
        assert_eq!(t[0].1, true, "{c} 收到的不是深色");
    }
    r.wait_from(" THEME finyard.dark", from, 1000);
    r.note("RESULT set_theme finyard.dark：settings.json 改了，test.bcall、test.uc 都收到 theme（dark=true），界面那边收到 THEME");
    // 用户目录里的主题插件：启用、换上，关了再开还是它
    r.cmd("enable test.ut");
    wait_state(&r, "u/ut", "enabled", from, 3000);
    std::fs::write(user(&r).join("ut/theme.toml"), DARK).unwrap();
    let v = call(&mut r, "test.bcall", "set_theme", json!({"id": "test.ut"}));
    assert_eq!(v["err"], Value::Null, "{v}");
    r.quit(8000);
    let from = r.launch();
    r.wait_from(" THEME test.ut", from, 3000);
    wait_state(&r, "u/uc", "running", from, 5000);
    let end = Instant::now() + Duration::from_secs(3);
    while caller_msgs(&r, "test.uc", "theme", from).last().is_none_or(|t| t.1 != true) {
        assert!(Instant::now() < end, "test.uc 没拿到深色：{:?}", caller_msgs(&r, "test.uc", "theme", from));
        std::thread::sleep(Duration::from_millis(20));
    }
    r.note(&format!(
        "RESULT 换成用户目录里的主题 test.ut，关了再开：第一次扫完换上它；test.uc 拿到的主题 dark 依次是 {:?}",
        caller_msgs(&r, "test.uc", "theme", from).iter().map(|t| t.1.clone()).collect::<Vec<_>>()
    ));
    r.finish();
}

/// 正在用的那套主题的插件不能停用。它的文件夹被删了：已经读进来的值照旧用着；
/// 下次启动找不到，用内置浅色，记日志，发一个事件。
#[test]
#[ignore]
fn theme_in_use() {
    let mut r = new_prepared("theme-in-use", &[]);
    put(&r, &builtin(&r), "bcall", &proc_toml("test.bcall", "caller", true));
    let d = put(&r, &builtin(&r), "light", &theme_toml("finyard.light"));
    std::fs::write(d.join("theme.toml"), LIGHT).unwrap();
    let d = put(&r, &user(&r), "ut", &theme_toml("test.ut"));
    std::fs::write(d.join("theme.toml"), DARK).unwrap();
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.ut":{"enabled":true,"dir":"ut"}}}"#).unwrap();
    r.launch();
    wait_state(&r, "b/bcall", "running", 0, 5000);
    wait_state(&r, "u/ut", "enabled", 0, 3000);
    let v = call(&mut r, "test.bcall", "set_theme", json!({"id": "test.ut"}));
    assert_eq!(v["err"], Value::Null, "{v}");
    // 停用正在用的：call 和人点都被拒，记录、状态没变
    let before = r.file("settings.json");
    let v = call(&mut r, "test.bcall", "disable", json!({"id": "test.ut"}));
    assert_eq!(v["err"], "not_allowed", "{v}");
    assert_eq!(v["full"]["err"]["text"], "这套主题正在用，先换成别的再停");
    let from = r.all().len();
    r.cmd("disable test.ut");
    r.wait_from("REFUSED disable test.ut 这套主题正在用，先换成别的再停", from, 3000);
    assert_eq!(r.file("settings.json"), before);
    assert_eq!(last_state(&r, "u/ut").as_deref(), Some("enabled"));
    r.note(&format!(
        "RESULT 停用正在用的主题 test.ut：{}，「{}」；settings.json 没变，还是「已启用」",
        v["err"], v["full"]["err"]["text"]
    ));
    // 没在用的那套能停
    let v = call(&mut r, "test.bcall", "disable", json!({"id": "finyard.light"}));
    assert_eq!(v["full"]["ok"]["state"], "stopped", "{v}");
    r.note("RESULT 没在用的 finyard.light：能停用");
    // 文件夹被删：值照旧用着（没有再发 theme，没有交给界面的主题事件）
    let from = r.all().len();
    std::fs::remove_dir_all(user(&r).join("ut")).unwrap();
    wait_state(&r, "u/ut", "gone", from, 3000);
    std::thread::sleep(Duration::from_millis(1000));
    let themes = caller_msgs(&r, "test.bcall", "theme", from);
    assert!(themes.is_empty(), "删了以后又发了主题：{themes:?}");
    assert_eq!(r.all().iter().skip(from).filter(|l| l.contains(" THEME")).count(), 0);
    r.note("RESULT 删掉 test.ut 的文件夹：「不在了」，1 秒内没有给插件发 theme，没有换主题的事件");
    // 下次启动找不到：内置浅色、日志、事件
    r.quit(8000);
    let from = r.launch();
    let ev = r.wait_from(" THEME_MISSING test.ut", from, 3000);
    wait_state(&r, "b/bcall", "running", from, 5000);
    let t = wait_msgs(&r, "test.bcall", "theme", from, 1, 3000);
    std::thread::sleep(Duration::from_millis(500));
    let all: Vec<Value> = caller_msgs(&r, "test.bcall", "theme", from).into_iter().map(|t| t.1).collect();
    assert_eq!(t[0].1, false, "该是内置浅色");
    assert_eq!(all, [json!(false)], "{all:?}");
    assert!(r.file("logs/host.log").contains("设置里的主题 test.ut 不是已启用的主题插件，用内置浅色"));
    r.note(&format!("RESULT 再开：{ev}；插件 hello 里的主题 dark={all:?}；host.log 有记录"));
    r.finish();
}

/// settings.json 是半截的 JSON：坏文件被改了名、主程序在跑、用户插件都回到「已发现」、内置的照默认启用。
#[test]
#[ignore]
fn settings_broken() {
    let mut r = new_prepared("settings-bad", &[]);
    put(&r, &builtin(&r), "bk", &proc_toml("test.bk", "kit", false));
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    put(&r, &user(&r), "b", &proc_toml("test.b", "kit", false));
    let good = r#"{"theme":"finyard.light","plugins":{"test.a":{"enabled":true,"dir":"a"},"test.b":{"enabled":false,"dir":"b"},"test.bk":{"enabled":false,"dir":"bk"}}}"#;
    let broken = &good[..good.len() / 2];
    std::fs::write(r.home.join("settings.json"), broken).unwrap();
    r.launch();
    let ev = r.wait("SETTINGS_BAD ", 3000);
    let bad = PathBuf::from(ev.split_once("SETTINGS_BAD ").unwrap().1);
    assert!(bad.file_name().unwrap().to_str().unwrap().starts_with("settings.json.bad-"), "{ev}");
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), broken, "坏文件的内容变了");
    assert!(!r.home.join("settings.json").exists(), "坏文件还在原处");
    r.note(&format!("RESULT {ev}；内容和原来一样（{} 字节）", broken.len()));
    wait_state(&r, "u/a", "discovered", 0, 3000);
    wait_state(&r, "u/b", "discovered", 0, 3000);
    wait_state(&r, "b/bk", "running", 0, 5000);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(r.count(" SPAWNED test.a ") + r.count(" SPAWNED test.b "), 0);
    assert!(r.file("logs/host.log").contains("settings.json 坏了，原文件改名为"));
    let l = list(&mut r);
    let states: Vec<String> = l
        .iter()
        .map(|e| format!("{} {}", e["key"].as_str().unwrap(), e["state"].as_str().unwrap()))
        .collect();
    assert_eq!(states, ["b/bk running", "u/a discovered", "u/b discovered"]);
    r.note(&format!("RESULT 主程序在跑：{states:?}；用户插件 2 秒内没有进程；host.log 有记录"));
    // 之后写设置：新文件是好的，坏文件还留着
    r.cmd("enable test.a");
    wait_state(&r, "u/a", "running", 0, 5000);
    let s: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(s["plugins"]["test.a"], json!({"enabled": true, "dir": "a", "uses": []}));
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), broken);
    r.note("RESULT 之后启用 test.a：新的 settings.json 是好的，改了名的坏文件原样留着");
    r.finish();
}

// ---- 任务 21：审查后的第三轮（发现插件、设置） ----

/// 改权限的小工具。测完一定要改回来，Run 收尾才删得掉。
fn chmod(p: &Path, m: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

/// 检查中途失败也把目录权限改回来（比 `Run` 先放下，`Run` 收尾才删得掉目录）。
struct Restore(PathBuf);
impl Drop for Restore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        // 收尾已经删了目录的话就没什么可改的
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

fn mkfifo(p: &Path) {
    let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
    // SAFETY: c 是以 0 结尾的路径
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo 失败");
}

/// 主程序的 footprint 和这次运行里的最高值（`ri_lifetime_max_phys_footprint`），字节。查不到算失败。
fn mem(pid: i32) -> (u64, u64) {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: 按 RUSAGE_INFO_V4 的大小给缓冲。
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut info as *mut _ as *mut libc::rusage_info_t) };
    assert_eq!(r, 0, "查不到主程序的内存");
    (info.ri_phys_footprint, info.ri_lifetime_max_phys_footprint)
}

/// 审查 2-1：清单是没人写的管道。3 秒内标「清单有错」；状态表线程不卡（`list` 照常回，不是 LIST_TIMEOUT）；
/// 别的插件照常启停；正常退出照常。
#[test]
#[ignore]
fn manifest_pipe() {
    let mut r = new_prepared("manifest-pipe", &[]);
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    r.launch();
    wait_state(&r, "u/a", "discovered", 0, 3000);
    let from = r.all().len();
    let d = user(&r).join("pipe");
    std::fs::create_dir(&d).unwrap();
    mkfifo(&d.join("plugin.toml"));
    let t0 = Instant::now();
    let l = wait_state(&r, "u/pipe", "manifest_error", from, 3000);
    let ms = t0.elapsed().as_millis();
    let why = plugin_json(&l)["reason"].clone();
    r.note(&format!("RESULT 管道清单 {ms} ms 标「清单有错」：{why}"));
    let t = Instant::now();
    let l = list(&mut r);
    assert!(r.count("LIST_TIMEOUT") == 0, "状态表没回 list");
    r.note(&format!("RESULT list 照常回（{} ms，{} 项）", t.elapsed().as_millis(), l.len()));
    r.cmd("enable test.a");
    wait_state(&r, "u/a", "running", from, 5000);
    r.cmd("disable test.a");
    wait_state(&r, "u/a", "stopped", from, 5000);
    r.note("RESULT 别的插件 test.a 照常启用到「在跑」、停用到「已停」");
    r.quit(8000);
    r.note("RESULT 正常退出照常");
    r.finish();
}

/// 审查 2-1：清单是指向 /dev/zero 的软链接、100 MB 的普通文件：都标「清单有错」，主程序内存（现在的和这次运行的最高值）涨不超过 1 MB。
/// 每 5 毫秒看一次内存，涨过 64 MB 就马上算不过（不让坏的读法把机器吃满）。
#[test]
#[ignore]
fn manifest_endless() {
    const MB: u64 = 1 << 20;
    let mut r = new_prepared("manifest-endless", &[]);
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    r.launch();
    wait_state(&r, "u/a", "discovered", 0, 3000);
    std::thread::sleep(Duration::from_millis(1500));
    let pid = r.host_pid;
    for (dir, make) in [("zero", 0), ("big", 1)] {
        let (now0, max0) = mem(pid);
        let from = r.all().len();
        let d = user(&r).join(dir);
        std::fs::create_dir(&d).unwrap();
        let p = d.join("plugin.toml");
        if make == 0 {
            std::os::unix::fs::symlink("/dev/zero", &p).unwrap();
        } else {
            std::fs::File::create(&p).unwrap().set_len(100 * MB).unwrap();
        }
        let key = format!("u/{dir}");
        let end = Instant::now() + Duration::from_secs(3);
        let mut peak = now0;
        let l = loop {
            let (now, _) = mem(pid);
            peak = peak.max(now);
            if now >= now0 + 64 * MB {
                // 自己起的测试用主程序（进程号是 spawn 时记下的）：马上强杀，不让它接着吃内存
                unsafe { libc::kill(pid, libc::SIGKILL) };
                panic!("{dir}：主程序内存涨到 {} MB，已强杀", now / MB);
            }
            if let Some(l) = r
                .all()
                .iter()
                .skip(from)
                .find(|l| l.contains(&format!("PLUGIN {key} ")) && plugin_state(l) == "manifest_error")
            {
                break l.clone();
            }
            assert!(Instant::now() < end, "{dir}：3 秒内没标「清单有错」，最后：{:?}", last_state(&r, &key));
            std::thread::sleep(Duration::from_millis(5));
        };
        std::thread::sleep(Duration::from_millis(500));
        let (now1, max1) = mem(pid);
        r.note(&format!(
            "RESULT {dir}：{}；footprint {now0} → {now1} 字节（看到的最高 {peak}），这次运行的最高值 {max0} → {max1}",
            plugin_json(&l)["reason"]
        ));
        assert!(now1 <= now0 + MB && peak <= now0 + MB, "{dir}：footprint 涨了超过 1 MB");
        assert!(max1 <= max0 + MB, "{dir}：这次运行的最高值涨了 {} 字节", max1 - max0);
    }
    list(&mut r);
    r.finish();
}

/// 审查 2-4：settings.json 不可读（chmod 000）。启动时改名留底、有事件（界面照它弹通知）、host.log 有记录；
/// 换一次主题以后，留底的那份还在、内容和原来一样。
#[test]
#[ignore]
fn settings_unreadable() {
    let mut r = new_prepared("settings-unreadable", &[]);
    put(&r, &builtin(&r), "light", &theme_toml("finyard.light"));
    let d = put(&r, &builtin(&r), "dark", &theme_toml("finyard.dark"));
    std::fs::write(d.join("theme.toml"), DARK).unwrap();
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    let good = r#"{"theme":"finyard.light","plugins":{"test.a":{"enabled":false,"dir":"a"}}}"#;
    let path = r.home.join("settings.json");
    std::fs::write(&path, good).unwrap();
    chmod(&path, 0o000);
    r.launch();
    let ev = r.wait("SETTINGS_BAD ", 3000);
    let bad = PathBuf::from(ev.split_once("SETTINGS_BAD ").unwrap().1);
    assert!(bad.file_name().unwrap().to_str().unwrap().starts_with("settings.json.bad-"), "{ev}");
    assert!(!path.exists(), "原文件还在原处");
    wait_state(&r, "u/a", "discovered", 0, 3000);
    assert!(r.file("logs/host.log").contains("settings.json 坏了，原文件改名为"));
    r.note(&format!("RESULT 启动：{ev}；原处没有了；host.log 有记录；u/a 回到「已发现」"));
    r.cmd("theme finyard.dark");
    r.wait("THEME finyard.dark", 3000);
    let s: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(s["theme"], "finyard.dark");
    chmod(&bad, 0o600);
    let kept = std::fs::read_to_string(&bad).unwrap();
    assert_eq!(kept, good, "留底那份的内容变了");
    r.note(&format!(
        "RESULT 换主题以后：新的 settings.json 是深色；留底那份还在，内容和原来一样（{} 字节）",
        kept.len()
    ));
    r.finish();
}

/// 任务 23（R3-1）：settings.json 是没人写的管道、指向 /dev/zero 的软链接、比 1 MiB 多 1 字节的普通文件：
/// 启动不卡、不吃内存，3 秒内改名留底、有事件（界面照它弹通知），插件回到「已发现」。
#[test]
#[ignore]
fn settings_odd_files() {
    for what in ["pipe", "zero", "big"] {
        let mut r = new_prepared(&format!("settings-{what}"), &[]);
        put(&r, &builtin(&r), "light", &theme_toml("finyard.light"));
        put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
        let path = r.home.join("settings.json");
        match what {
            "pipe" => {
                let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
                // SAFETY: c 是以 0 结尾的路径
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
            "zero" => std::os::unix::fs::symlink("/dev/zero", &path).unwrap(),
            _ => std::fs::File::create(&path).unwrap().set_len((1 << 20) + 1).unwrap(),
        }
        let t0 = mono_ms();
        r.launch();
        let ev = r.wait("SETTINGS_BAD ", 3000);
        let bad = PathBuf::from(ev.split_once("SETTINGS_BAD ").unwrap().1);
        assert!(bad.file_name().unwrap().to_str().unwrap().starts_with("settings.json.bad-"), "{ev}");
        assert!(std::fs::symlink_metadata(&bad).is_ok() && std::fs::symlink_metadata(&path).is_err(), "没改名");
        wait_state(&r, "u/a", "discovered", 0, 3000);
        let log = r.file("logs/host.log");
        let why = log.lines().find(|l| l.contains("settings.json 坏了")).unwrap_or_default().to_string();
        r.note(&format!("RESULT {what}：启动到改名留底 {:.0} ms；{why}", t_of(&ev) - t0));
        assert!(why.contains("不是普通文件") || why.contains("超过 1 MiB"), "{why}");
        r.finish();
    }
}

/// 审查 2-4：读不出来、目录又不可写（改不了名）：有事件（SETTINGS_STUCK）。之后目录又能写了，这次运行也不写它：
/// 换主题回失败，原文件不变。
#[test]
#[ignore]
fn settings_rename_fails() {
    let mut r = new_prepared("settings-stuck", &[]);
    put(&r, &builtin(&r), "light", &theme_toml("finyard.light"));
    let d = put(&r, &builtin(&r), "dark", &theme_toml("finyard.dark"));
    std::fs::write(d.join("theme.toml"), DARK).unwrap();
    // 目录不可写以后主程序自己建不了这两样：先建好
    std::fs::create_dir_all(r.home.join("logs")).unwrap();
    std::fs::write(r.home.join("finyard.lock"), "").unwrap();
    let good = r#"{"theme":"finyard.light","plugins":{"x.y":{"enabled":true,"dir":"y"}}}"#;
    let path = r.home.join("settings.json");
    std::fs::write(&path, good).unwrap();
    chmod(&path, 0o000);
    let _back = Restore(r.home.clone());
    chmod(&r.home, 0o500);
    r.launch();
    let ev = r.wait("SETTINGS_STUCK ", 3000);
    r.note(&format!("RESULT 启动：{ev}"));
    // 目录又能写了：这次运行还是不能写它（不然一换主题就把读不出来的原文件盖掉）
    chmod(&r.home, 0o700);
    let from = r.all().len();
    r.cmd("theme finyard.dark");
    let refused = r.wait_from("REFUSED set_theme finyard.dark", from, 3000);
    std::thread::sleep(Duration::from_millis(300));
    let themed = r.all().iter().skip(from).any(|l| l.contains(" THEME finyard.dark"));
    chmod(&r.home, 0o700);
    chmod(&path, 0o600);
    assert!(!themed, "换主题没回失败");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), good, "原文件被改了");
    let left: Vec<String> = std::fs::read_dir(&r.home)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("settings.json") || n.starts_with(".settings.json"))
        .collect();
    assert_eq!(left, ["settings.json"], "多了文件");
    r.note(&format!("RESULT 换主题：{refused}；原文件内容没变，目录里没有别的设置文件"));
    r.finish();
}

/// 审查 2-5：存盘失败（数据目录只读）时启用回失败；之后下一次扫描、重开，都还是「已发现」，没有进程，设置文件没变。
#[test]
#[ignore]
fn settings_save_fails() {
    let mut r = new_prepared("settings-save-fails", &[]);
    put(&r, &user(&r), "a", &proc_toml("test.a", "kit", false));
    let good = r#"{"theme":"finyard.light"}"#;
    let path = r.home.join("settings.json");
    std::fs::write(&path, good).unwrap();
    r.launch();
    wait_state(&r, "u/a", "discovered", 0, 3000);
    let from = r.all().len();
    let _back = Restore(r.home.clone());
    chmod(&r.home, 0o500);
    r.cmd("enable test.a");
    let refused = r.wait_from("REFUSED enable test.a", from, 3000);
    // 插件目录还能写：放一个新文件夹，等它被扫到
    put(&r, &user(&r), "c", &proc_toml("test.c", "kit", false));
    wait_state(&r, "u/c", "discovered", from, 3000);
    std::thread::sleep(Duration::from_millis(1000));
    let st = last_state(&r, "u/a");
    let spawned = r.count("SPAWNED test.a ");
    chmod(&r.home, 0o700);
    assert_eq!(st.as_deref(), Some("discovered"), "存盘失败以后扫描照内存里的启用记录办了");
    assert_eq!(spawned, 0, "起了 test.a");
    r.note(&format!("RESULT {refused}；下一次扫描后 u/a 还是「已发现」，没有进程"));
    r.quit(8000);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), good);
    let from = r.launch();
    wait_state(&r, "u/a", "discovered", from, 3000);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(r.count("SPAWNED test.a "), 0);
    r.note("RESULT 重开：settings.json 没变，u/a 还是「已发现」，1 秒内没有进程");
    r.finish();
}

/// 审查 2-9：设置里的主题找不到、回退到内置浅色时，内置浅色不能停用。
#[test]
#[ignore]
fn theme_fallback_in_use() {
    let mut r = new_prepared("theme-fallback", &[]);
    put(&r, &builtin(&r), "light", &theme_toml("finyard.light"));
    let path = r.home.join("settings.json");
    std::fs::write(&path, r#"{"theme":"test.missing"}"#).unwrap();
    r.launch();
    r.wait(" THEME_MISSING test.missing", 3000);
    wait_state(&r, "b/light", "enabled", 0, 3000);
    let before = r.file("settings.json");
    let from = r.all().len();
    r.cmd("disable finyard.light");
    let l = r.wait_from("REFUSED disable finyard.light", from, 3000);
    assert!(l.contains("这套主题正在用"), "{l}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(last_state(&r, "b/light").as_deref(), Some("enabled"));
    assert_eq!(r.file("settings.json"), before);
    r.note(&format!("RESULT 回退到内置浅色时停用它：{l}；还是「已启用」，settings.json 没变"));
    r.finish();
}
