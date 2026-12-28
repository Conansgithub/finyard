//! 用户放进来的插件不能带 `.slint` 界面，内置的照常；声明式 JSON 界面谁都能用。真的核心、真的看门进程；插件是只会握手的小 `sh`。默认就跑。
use finyard_core::host::{Event as H, Request};
use finyard_core::manifest::{self, Ui};
use finyard_core::plugins::{Action, Config, Event, Plugins, USER_SLINT};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const UI: &str = "[ui]\nfile = \"ui/main.slint\"\n";
const DECL: &str = "[ui]\nmode = \"declarative\"\nmin_width = 200\n";
/// 回 `hello`、`pong`，收到 `bye` 或者输入没了就退
const RUN: &str = r#"#!/bin/sh
while read -r l; do
  case "$l" in
    *'"t":"hello"'*) echo '{"t":"hello","protocol":1,"sdk":"sh"}' ;;
    *'"t":"ping"'*) n=${l##*\"n\":}; echo "{\"t\":\"pong\",\"n\":${n%%[!0-9]*}}" ;;
    *'"t":"bye"'*) exit 0 ;;
  esac
done
"#;

fn toml(id: &str, ui: &str) -> String {
    format!("id = \"{id}\"\nname = \"n\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"run.sh\"\n{ui}")
}

fn put(base: &Path, dir: &str, ui: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let d = base.join(dir);
    std::fs::create_dir_all(d.join("ui")).unwrap();
    std::fs::write(d.join("run.sh"), RUN).unwrap();
    std::fs::set_permissions(d.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(d.join("ui/main.slint"), "").unwrap();
    std::fs::write(d.join("plugin.toml"), toml(&format!("test.{dir}"), ui)).unwrap();
    d
}

/// 测试自己当界面线程。
struct Core {
    plugs: Plugins,
    events: Receiver<Event>,
    root: PathBuf,
    /// 核心请界面编的
    need_ui: Vec<String>,
    refused: Vec<(String, String)>,
    down: bool,
}

impl Core {
    fn pump(&mut self) {
        self.plugs.host().tick();
        while let Ok(e) = self.events.try_recv() {
            match e {
                Event::NeedUi { id, dir, ask } => {
                    let decl = matches!(manifest::ui_part(&dir), Ok(Some(u)) if u.ui == Ui::Decl);
                    assert!(decl || self.plugs.slint_allowed(&dir), "{id}");
                    self.need_ui.push(id.clone());
                    self.plugs.ui_result(&id, ask, Ok(()));
                }
                Event::Host(H::Handshake { id, generation, .. }) => self.plugs.host().request(Request::Arrived {
                    id,
                    generation,
                    at: Instant::now(),
                }),
                Event::Host(H::ShutdownDone) => self.down = true,
                Event::Refused { id, why, .. } => self.refused.push((id, why)),
                _ => {}
            }
        }
        while self.plugs.pop_msg().is_some() {}
    }

    fn until(&mut self, what: &str, mut f: impl FnMut(&mut Core) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f(self) {
            assert!(Instant::now() < end, "没等到：{what}\n{:#?}", self.plugs.list());
            self.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn rec(&self, key: &str) -> Value {
        let l = self.plugs.list().unwrap();
        l.into_iter().find(|r| r["key"] == key).unwrap_or_default()
    }

    fn wait(&mut self, key: &str, state: &str) -> Value {
        self.until(&format!("{key} 到 {state}"), |c| c.rec(key)["state"] == state);
        self.rec(key)
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.plugs.shutdown();
        let end = Instant::now() + Duration::from_secs(10);
        while !self.down && Instant::now() < end {
            self.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!("fy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn start(root: PathBuf, builtin: &Path) -> Core {
    let (plugs, events) = Plugins::start(Config {
        root: root.clone(),
        watcher: env!("CARGO_BIN_EXE_finyard-watcher").into(),
        builtin: Some(builtin.into()),
        ui_gate: true,
        user_slint: false,
        count_calls: false,
    })
    .unwrap();
    Core {
        plugs,
        events,
        root,
        need_ui: vec![],
        refused: vec![],
        down: false,
    }
}

/// 同一个用户目录里：声明式界面的能启用、跑起来；改成 `.slint` 马上收掉，改回来又跑。
/// 两种都写的也不收：不能拿「声明式」当幌子带 `.slint` 进来。
#[test]
fn user_plugins_can_bring_declarative_ui() {
    let root = fresh("user-decl");
    let (builtin, user) = (root.join("builtin"), root.join("plugins"));
    std::fs::create_dir_all(&builtin).unwrap();
    let decl = put(&user, "decl", DECL);
    put(&user, "slint", UI);
    put(&user, "both", &format!("{DECL}file = \"ui/main.slint\"\n"));
    let mut c = start(root, &builtin);
    assert_eq!(c.wait("u/slint", "manifest_error")["reason"], USER_SLINT);
    let r = c.wait("u/both", "manifest_error");
    assert!(r["reason"].as_str().unwrap().contains("把 file 那一行删掉"), "{r}");
    c.wait("u/decl", "discovered");
    c.plugs.act(Action::Enable, "test.decl");
    let r = c.wait("u/decl", "running");
    assert_eq!((&r["kind"], &r["source"]), (&"ui".into(), &"user".into()), "{r}");
    assert!(!c.plugs.slint_allowed(&decl), "声明式的也不许编 .slint");

    std::fs::write(decl.join("plugin.toml"), toml("test.decl", UI)).unwrap();
    let r = c.wait("u/decl", "manifest_error");
    assert_eq!((&r["reason"], &r["pid"]), (&USER_SLINT.into(), &Value::Null), "{r}");
    std::fs::write(decl.join("plugin.toml"), toml("test.decl", DECL)).unwrap();
    c.wait("u/decl", "running");
    assert!(c.need_ui.iter().all(|i| i == "test.decl"), "{:?}", c.need_ui);
}

#[test]
fn user_plugins_cannot_bring_slint() {
    let root = fresh("user-slint");
    let (builtin, user) = (root.join("builtin"), root.join("plugins"));
    put(&builtin, "own", UI);
    // 以前启用过的、刚放进来的，都带界面；还有一个不带的
    let old = put(&user, "old", UI);
    put(&user, "new", UI);
    let plain = put(&user, "plain", "");
    std::fs::write(
        root.join("settings.json"),
        r#"{"plugins":{"test.own":{"enabled":false,"dir":"own"},"test.old":{"enabled":true,"dir":"old","uses":[]}}}"#,
    )
    .unwrap();
    let mut c = start(root, &builtin);

    // 带界面的两个都不收，说得出为什么；启用不了，进程没起
    for (key, id) in [("u/old", Value::from("test.old")), ("u/new", Value::Null)] {
        let r = c.wait(key, "manifest_error");
        assert_eq!((&r["reason"], &r["id"], &r["pid"]), (&USER_SLINT.into(), &id, &Value::Null), "{r}");
    }
    c.plugs.act(Action::Enable, "test.old");
    c.plugs.act(Action::Enable, "test.new");
    c.until("两个启用都被拒", |c| c.refused.len() == 2);
    assert!(!c.plugs.slint_allowed(&old) && !c.plugs.slint_allowed(&plain));

    // 内置的带界面照常：启用时先请界面编，编过就跑
    c.wait("b/own", "stopped");
    c.plugs.act(Action::Enable, "test.own");
    let r = c.wait("b/own", "running");
    assert_eq!(r["kind"], "ui", "{r}");
    assert!(c.plugs.slint_allowed(&builtin.join("own")));

    // 用户的不带界面照常；跑着的时候给自己加上 [ui]，收掉
    c.wait("u/plain", "discovered");
    c.plugs.act(Action::Enable, "test.plain");
    c.wait("u/plain", "running");
    std::fs::write(plain.join("plugin.toml"), toml("test.plain", UI)).unwrap();
    let r = c.wait("u/plain", "manifest_error");
    assert_eq!((&r["reason"], &r["pid"]), (&USER_SLINT.into(), &Value::Null), "{r}");

    // 照提示删掉 [ui]：以前启用过的那个按没有界面的跑起来
    std::fs::write(old.join("plugin.toml"), toml("test.old", "")).unwrap();
    let r = c.wait("u/old", "running");
    assert_eq!(r["kind"], "process", "{r}");
    assert_eq!(c.need_ui, ["test.own"], "只有内置的那个请界面编过");
}
