//! 任务 18：testkit 的 `slowgone`、`slowbad` 会删掉、改写「自己的可执行文件往上两级」的文件夹。
//! 那个文件夹里有 `plugin.toml`、并且在 `FINYARD_HOME` 下面才动；不然打一行说明、退出码非 0，什么都不删。
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp(tag: &str) -> Temp {
    let p = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fy-guard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    Temp(p)
}

/// 在 `dir/bin/testkit` 放一份 testkit，带 `role` 跑起来。
fn spawn(dir: &Path, home: &Path, role: &str) -> Child {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let exe = dir.join("bin/testkit");
    // 原地盖掉刚执行过的文件，macOS 会因为签名对不上直接杀掉新进程：先删再拷
    let _ = std::fs::remove_file(&exe);
    std::fs::copy(env!("CARGO_BIN_EXE_testkit"), &exe).unwrap();
    // 和主程序起插件时一样带 FINYARD_DATA_DIR（<根>/data/<id>）
    Command::new(&exe)
        .arg(role)
        .env("FINYARD_HOME", home)
        .env("FINYARD_DATA_DIR", home.join("data/test.x"))
        .spawn()
        .unwrap()
}

/// 等它自己退出，最多 5 秒；到点杀掉它（只杀自己起的这一个）。
fn wait(mut c: Child) -> Option<ExitStatus> {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if let Some(st) = c.try_wait().unwrap() {
            return Some(st);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = c.kill();
    let _ = c.wait();
    None
}

#[test]
fn slow_roles_refuse_folders_they_should_not_touch() {
    for role in ["slowgone", "slowbad"] {
        // 没有 plugin.toml（像直接在 target/release/ 下跑）
        let t = temp(&format!("{role}-noman"));
        let dir = t.0.join("plugins/x");
        std::fs::write(t.0.join("keep.txt"), "别删").unwrap();
        let st = wait(spawn(&dir, &t.0, role)).expect("5 秒内没退出");
        assert_eq!(st.code(), Some(3), "{role}：没有 plugin.toml 也没报错（{st}）");
        assert!(dir.join("bin/testkit").exists() && t.0.join("keep.txt").exists(), "{role}：删了东西");
        assert!(!dir.join("plugin.toml").exists(), "{role}：写了清单");
        println!("{role} 没有 plugin.toml：退出码 {st}，什么都没动");
        // 有 plugin.toml，但不在 FINYARD_HOME 下面
        let home = temp(&format!("{role}-home"));
        std::fs::write(dir.join("plugin.toml"), "id = \"test.x\"\n").unwrap();
        let st = wait(spawn(&dir, &home.0, role)).expect("5 秒内没退出");
        assert_eq!(st.code(), Some(3), "{role}：不在 FINYARD_HOME 下面也没报错（{st}）");
        assert_eq!(
            std::fs::read_to_string(dir.join("plugin.toml")).unwrap(),
            "id = \"test.x\"\n",
            "{role}：动了清单"
        );
        println!("{role} 不在 FINYARD_HOME 下面：退出码 {st}，什么都没动");
    }
}

/// 任务 23（R1-1）：`plugin.toml` 是指向文件夹外面一个普通文件的软链接。两个角色都不动：退出码 3、打一行说明，
/// 外面那个文件内容不变，软链接还在。
#[test]
fn slow_roles_refuse_symlinked_manifest() {
    for role in ["slowgone", "slowbad"] {
        let t = temp(&format!("{role}-link"));
        let out = temp(&format!("{role}-outside"));
        let target = out.0.join("victim.toml");
        std::fs::write(&target, "别动我\n").unwrap();
        let dir = t.0.join("plugins/x");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("plugin.toml")).unwrap();
        let c = spawn(&dir, &t.0, role);
        let st = wait(c).expect("5 秒内没退出");
        assert_eq!(st.code(), Some(3), "{role}：清单是软链接也没报错（{st}）");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "别动我\n", "{role}：写到文件夹外面去了");
        assert!(dir.join("bin/testkit").exists() && std::fs::symlink_metadata(dir.join("plugin.toml")).unwrap().file_type().is_symlink());
        println!("{role} 清单是软链接：退出码 {st}，外面的文件没动");
    }
}

/// 任务 25（T2）：看过 `plugin.toml` 是普通文件以后、打开以前（测试入口 `FINYARD_TEST_SLOW_GATE` 停住），
/// 把它换成指向文件夹外面的软链接。`slowbad` 打开时不跟（`O_NOFOLLOW`）：打开失败，外面那个文件不变。
#[test]
fn slowbad_refuses_symlink_swapped_after_check() {
    use std::io::BufRead;
    let t = temp("swap");
    let out = temp("swap-outside");
    let gate = temp("swap-gate");
    let target = out.0.join("victim.toml");
    std::fs::write(&target, "别动我\n").unwrap();
    let dir = t.0.join("plugins/x");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("plugin.toml"), "id = \"test.x\"\n").unwrap();
    let exe = dir.join("bin/testkit");
    std::fs::copy(env!("CARGO_BIN_EXE_testkit"), &exe).unwrap();
    let mut c = Command::new(&exe)
        .arg("slowbad")
        .env("FINYARD_HOME", &t.0)
        .env("FINYARD_DATA_DIR", t.0.join("data/test.x"))
        .env("FINYARD_TEST_SLOW_GATE", &gate.0)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // 读它的标准错误，等「动了」那一行，最多 5 秒
    let (tx, rx) = std::sync::mpsc::channel();
    let err = c.stderr.take().unwrap();
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(l);
        }
    });
    let end = Instant::now() + Duration::from_secs(5);
    while !gate.0.join("checked").exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let checked = gate.0.join("checked").exists();
    if checked {
        std::fs::remove_file(dir.join("plugin.toml")).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("plugin.toml")).unwrap();
    }
    std::fs::write(gate.0.join("go"), "").unwrap();
    let mut line = None;
    while let Ok(l) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        if l.contains("动了") {
            line = Some(l);
            break;
        }
    }
    // 动完以后它一直等着被结束：杀掉自己起的这一个
    let _ = c.kill();
    let _ = c.wait();
    assert!(checked, "5 秒内没停到看过以后");
    let line = line.expect("5 秒内没打出「动了」");
    println!("看过以后换成软链接：{line}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "别动我\n", "跟着软链接写到文件夹外面去了");
    assert!(line.contains("Err"), "打开竟然成功了：{line}");
}

/// 正常的用法（FINYARD_HOME 下面、带 plugin.toml 的插件文件夹）照旧会动。
#[test]
fn slow_roles_still_work_inside_home() {
    let t = temp("ok");
    let dir = t.0.join("plugins/x");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), "id = \"test.x\"\n").unwrap();
    let c = spawn(&dir, &t.0, "slowgone");
    let end = Instant::now() + Duration::from_secs(5);
    while dir.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let gone = !dir.exists();
    // 动完以后它一直等着被结束：杀掉自己起的这一个
    let mut c = c;
    let _ = c.kill();
    let _ = c.wait();
    assert!(gone, "slowgone 没删插件文件夹");
}

/// slowbad 正常的用法照旧把清单写坏（任务 23 换了写法，不跟软链接）。
#[test]
fn slowbad_still_writes_inside_home() {
    let t = temp("okbad");
    let dir = t.0.join("plugins/x");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), "id = \"test.x\"\n").unwrap();
    let mut c = spawn(&dir, &t.0, "slowbad");
    let end = Instant::now() + Duration::from_secs(5);
    let want = "id = \"test.slow\"\nname = \"慢的\"\n";
    while std::fs::read_to_string(dir.join("plugin.toml")).unwrap() != want && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = c.kill();
    let _ = c.wait();
    assert_eq!(std::fs::read_to_string(dir.join("plugin.toml")).unwrap(), want, "slowbad 没写清单");
}
