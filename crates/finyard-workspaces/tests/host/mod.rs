//! 真的核心，和按发行时的样子摆好的内置插件：主程序旁边是 `finyard-watcher`、`finyard-mcp`，插件在 `plugins/`。
//! 测试自己当主程序的界面线程：收 `set`、`list`、`ui`，发 `cb`。插件、看门进程、协调工具桥都是编好的真程序。
#![allow(dead_code)]
use crate::common::apply;
use finyard_core::host::Event as H;
use finyard_core::plugins::{Config, Event, Plugins};
use finyard_plugin::proto::HostMsg;
use finyard_plugin::serde_json::{self, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

pub const WS: &str = "finyard.workspaces";
pub const CHAT: &str = "finyard.chat";
pub const ACP: &str = "finyard.acp";
pub const NEEDS: &str = "finyard.needs";

/// 编好的程序都在这里。
pub fn bins() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_finyard-workspaces")).parent().unwrap().into()
}

/// 一个编好的程序。单独测这个 crate 时 cargo 不会顺手编别的 crate 的，缺哪个就在这里编一次；
/// 已经有的不重编，改过它们的代码要先 `cargo build --workspace`。
pub fn bin(name: &str) -> PathBuf {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let all = [
            ("finyard-watcher", "finyard-core"),
            ("finyard-chat", "finyard-chat"),
            ("finyard-acp", "finyard-acp"),
            ("finyard-needs", "finyard-needs"),
            ("finyard-mcp", "finyard-needs"),
            ("fake-acp", "finyard-fake-acp"),
        ];
        let miss: Vec<&str> = all.iter().filter(|(b, _)| !bins().join(b).is_file()).map(|x| x.1).collect();
        if !miss.is_empty() {
            let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            c.args(["build", "--offline", "-j", "4"]);
            for p in &miss {
                c.args(["-p", p]);
            }
            if !cfg!(debug_assertions) {
                c.arg("--release");
            }
            assert!(c.status().expect("起不了 cargo").success(), "编不了 {miss:?}");
        }
        // 刚编好的程序头一次跑，系统要先查一遍，机器忙时能拖过握手的时限：先各跑一次。标准输入是空的，它们马上退
        let data = std::env::temp_dir().join(format!("fye-warm-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        for name in all.iter().map(|x| x.0).chain(["finyard-workspaces"]) {
            let mut c = Command::new(bins().join(name));
            c.env("FINYARD_DATA_DIR", &data).current_dir(&data);
            let _ = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        let _ = std::fs::remove_dir_all(&data);
    });
    bins().join(name)
}

/// 摆一个程序过去。硬链接还是同一个文件，系统不用再查；做不了（不在一个卷上）才复制。
fn put(name: &str, to: &Path) {
    let from = bin(name);
    if std::fs::hard_link(&from, to).is_err() {
        std::fs::copy(&from, to).unwrap();
    }
}

pub struct Core {
    pub plugs: Plugins,
    events: Receiver<Event>,
    /// 主程序的数据目录
    pub root: PathBuf,
    /// 握过手的是第几代
    pub gens: BTreeMap<String, u64>,
    /// （插件，视图）→ 属性
    props: BTreeMap<(String, u64), BTreeMap<String, Value>>,
    /// 还没答的确认框
    pub asks: Vec<Value>,
    pub notes: Vec<String>,
    down: bool,
    ticked: Instant,
}

impl Core {
    /// 在 `base` 下摆好 `ids` 这几个内置插件，起核心，等它们都握手，有界面的开一个视图。
    pub fn start(base: &Path, ids: &[&str]) -> Core {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let app = base.join("app");
        for id in ids {
            let dir = id.strip_prefix("finyard.").unwrap();
            let (from, to, exe) = (src.join(dir), app.join("plugins").join(dir), format!("finyard-{dir}"));
            std::fs::create_dir_all(to.join("bin")).unwrap();
            std::fs::copy(from.join("plugin.toml"), to.join("plugin.toml")).unwrap();
            put(&exe, &to.join("bin").join(&exe));
        }
        for exe in ["finyard-watcher", "finyard-mcp"] {
            put(exe, &app.join(exe));
        }
        let root = base.join("home");
        let (plugs, events) = Plugins::start(Config {
            root: root.clone(),
            watcher: app.join("finyard-watcher"),
            builtin: Some(app.join("plugins")),
            ui_gate: false,
            user_slint: false,
            count_calls: false,
        })
        .unwrap();
        let mut c = Core {
            plugs,
            events,
            root,
            gens: BTreeMap::new(),
            props: BTreeMap::new(),
            asks: vec![],
            notes: vec![],
            down: false,
            ticked: Instant::now(),
        };
        c.until("插件都起来", |c| c.gens.len() == ids.len());
        for id in ids.iter().filter(|id| **id != ACP) {
            c.open(id, 1);
        }
        c
    }

    pub fn open(&self, id: &str, view: u64) {
        self.send(id, json!({"t": "view_open", "view": view, "w": 588, "h": 660}));
    }

    pub fn send(&self, id: &str, m: Value) {
        let m: HostMsg = serde_json::from_value(m).unwrap();
        self.plugs.host().send(id, self.gens[id], &m);
    }

    pub fn cb(&self, id: &str, name: &str, args: Value) {
        self.cb_in(id, 1, name, args);
    }

    pub fn cb_in(&self, id: &str, view: u64, name: &str, args: Value) {
        self.send(id, json!({"t": "cb", "view": view, "name": name, "args": args}));
    }

    /// 转一圈：收核心的事件、插件的消息。
    pub fn pump(&mut self) {
        // 主程序的界面线程做的那几件事
        if self.ticked.elapsed() >= Duration::from_millis(250) {
            self.ticked = Instant::now();
            self.plugs.host().tick();
        }
        while let Ok(e) = self.events.try_recv() {
            match e {
                Event::Host(H::Handshake { id, generation, .. }) => {
                    self.gens.insert(id, generation);
                }
                Event::Host(H::ShutdownDone) => self.down = true,
                _ => {}
            }
        }
        while let Some((id, _, m)) = self.plugs.pop_msg() {
            let m = serde_json::to_value(&m).unwrap();
            match m["t"].as_str().unwrap() {
                "set" | "list" | "ui" => assert_eq!(apply(self.props.entry((id, m["view"].as_u64().unwrap())).or_default(), &m), None),
                "confirm" => self.asks.push(m),
                "notify" => self.notes.push(format!("{id}：{}", m["text"].as_str().unwrap())),
                _ => {}
            }
        }
    }

    pub fn until(&mut self, what: &str, mut f: impl FnMut(&Core) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f(self) {
            if Instant::now() >= end {
                let show = |(id, name): &(&str, &str)| format!("{id} {name}：{}\n", self.prop(id, name));
                let props: String = [(WS, "rows"), (NEEDS, "needs"), (CHAT, "lines")].iter().map(show).collect();
                panic!("没等到：{what}。\n{:?}\n{props}{}", self.notes, self.logs());
            }
            self.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 接着转 `ms` 毫秒。
    pub fn run(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            self.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn prop(&self, id: &str, name: &str) -> Value {
        self.prop_in(id, 1, name)
    }

    pub fn prop_in(&self, id: &str, view: u64, name: &str) -> Value {
        self.props.get(&(id.into(), view)).and_then(|p| p.get(name)).cloned().unwrap_or(Value::Null)
    }

    pub fn row(&self, title: &str) -> Option<Value> {
        self.prop(WS, "rows").as_array()?.iter().find(|r| r["title"] == title).cloned()
    }

    pub fn yes(&mut self) -> Value {
        self.until("确认框", |c| !c.asks.is_empty());
        let a = self.asks.remove(0);
        self.send(WS, json!({"t": "confirm_result", "req": a["req"], "answer": 0}));
        a
    }

    /// 插件的日志，没等到时看。
    pub fn logs(&self) -> String {
        files(&self.root)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "log"))
            .map(|p| format!("── {}\n{}", p.display(), std::fs::read_to_string(&p).unwrap_or_default()))
            .collect()
    }

    pub fn stop(mut self) {
        self.plugs.shutdown();
        self.until("收尾", |c| c.down);
    }
}

/// 中途失败的也收掉插件和代理，不留给后面的测试。
impl Drop for Core {
    fn drop(&mut self) {
        if !self.down {
            self.plugs.shutdown();
            let end = Instant::now() + Duration::from_secs(10);
            while !self.down && Instant::now() < end {
                self.pump();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// 一个目录下（一层层往里）的全部普通文件。
pub fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let t = e.file_type().unwrap();
        if t.is_dir() {
            out.extend(files(&e.path()));
        } else if t.is_file() {
            out.push(e.path());
        }
    }
    out
}
