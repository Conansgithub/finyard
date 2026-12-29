//! 本机终端插件：小库的主循环、视图和会话的对应、存「这一块上次在哪」。
//! 上方一条窄栏换本机、远程；远程的会话经 SSH 插件的 `ssh.shell` 借连接，见 `remote.rs`。
mod pty;
mod remote;
mod session;
mod store;
pub mod term;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use finyard_plugin::serde_json::{Map, Value};
use finyard_plugin::surface::{Ack, CanvasReply};
use finyard_plugin::{App, Ctx, Error, Guard, Peer};

use session::{Cmd, Ev, Handle, Start};
use store::{Entry, Store, Table};
use term::Palette;

/// 退出时一共等多久（主程序给 `bye` 1 秒）。
const EXIT_WAIT: Duration = Duration::from_millis(800);
/// 退出时等各会话报最后的目录多久。
const EXIT_CWD_WAIT: Duration = Duration::from_millis(100);
/// 存盘最多每秒一次。
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// 测试钩子：只有测试构建（`--features testhooks`）认。
pub(crate) fn test_hook(name: &str) -> bool {
    cfg!(feature = "testhooks") && std::env::var_os(name).is_some()
}

struct St {
    sessions: HashMap<u64, Handle>,
    /// 在关的会话：会话号 → 分区（本机的、最后的目录还没到才有分区；同一块分区上新开的会话只等这种）。
    /// 按会话号记：同一个视图上本机、远程换来换去时，后关的不盖掉先关的
    closing: HashMap<u64, Option<String>>,
    /// 等旧会话最后目录的新会话：分区 → 视图
    waiting: HashMap<String, Vec<u64>>,
    table: Table,
    store: Option<Store>,
    dirty: bool,
    last_save: Instant,
    palette: Arc<Palette>,
    events: Receiver<Ev>,
    events_tx: std::sync::mpsc::Sender<Ev>,
    serial: u64,
    /// 远程的那些视图、SSH 插件的状态（`remote.rs`）
    rm: remote::Remotes,
    /// 每个视图画布最后报的大小：同一个视图换会话（本机、远程互换）时交给新会话，主程序不会再报一次
    geoms: HashMap<u64, (u32, u32, f64)>,
}

fn color(m: &Map<String, Value>, k: &str) -> Option<u32> {
    let s = m.get(k)?.as_str()?.strip_prefix('#')?;
    u32::from_str_radix(s, 16).ok()
}

impl St {
    fn handle(&self, view: u64) -> Option<&Handle> {
        self.sessions.get(&view)
    }

    /// 收会话报来的事。返回这一轮收到的「关完了」的视图。
    fn drain(&mut self, cx: &Ctx<St>) -> Vec<u64> {
        let mut closed = vec![];
        while let Ok(e) = self.events.try_recv() {
            match e {
                Ev::Cwd { pane, serial, cwd, last } => {
                    self.put_cwd(&pane, serial, cwd);
                    if last {
                        self.last_in(serial, &pane);
                        // 关掉一个会话：收到它最后一份马上存
                        self.save(true);
                    }
                }
                Ev::LastUnknown { pane, serial } => self.last_in(serial, &pane),
                Ev::Closed { view, serial, report } => {
                    eprintln!("视图 {view}：会话关完了（会话 {serial}）：{report}");
                    if let Some(Some(p)) = self.closing.remove(&serial) {
                        self.release(&p);
                    }
                    closed.push(view);
                }
                Ev::Size { view, cols, rows } => remote::size(self, cx, view, cols, rows),
                Ev::ConnEnded { view, attempt } => remote::ended(self, cx, view, attempt),
                Ev::Reopen { view } => remote::reopen(self, cx, view),
            }
        }
        closed
    }

    /// 本机会话报的目录：只改 `cwd`，不动这一块选的主机。
    fn put_cwd(&mut self, pane: &str, serial: u64, cwd: PathBuf) {
        let newer = self.table.get(pane).is_none_or(|old| serial >= old.serial);
        if newer {
            let host = self.table.get(pane).and_then(|e| e.host.clone());
            self.table.insert(
                pane.to_string(),
                Entry {
                    cwd,
                    used: store::now_secs(),
                    serial,
                    host,
                },
            );
            self.dirty = true;
        }
    }

    /// 这一块选的主机（`None` 是本机），存进表。
    fn put_host(&mut self, pane: &str, host: Option<String>) {
        let e = self.table.entry(pane.to_string()).or_insert_with(|| Entry {
            cwd: PathBuf::new(),
            used: 0,
            serial: 0,
            host: None,
        });
        if e.host != host {
            e.host = host;
            e.used = store::now_secs();
            self.dirty = true;
            self.save(true);
        }
    }

    /// 在关的会话最后的目录到了：这块分区不再算忙，等着的新会话起 shell。
    fn last_in(&mut self, serial: u64, pane: &str) {
        if let Some(c) = self.closing.get_mut(&serial) {
            *c = None;
        }
        self.release(pane);
    }

    /// 同一块分区上等着的新会话：用这块最新的目录起 shell。
    fn release(&mut self, pane: &str) {
        let cwd = self.table.get(pane).map(|e| e.cwd.clone());
        for v in self.waiting.remove(pane).unwrap_or_default() {
            if let Some(h) = self.sessions.get(&v) {
                h.send(Cmd::Cwd(cwd.clone()));
            }
        }
    }

    fn save(&mut self, now: bool) -> Option<u64> {
        if !self.dirty || (!now && self.last_save.elapsed() < SAVE_EVERY) {
            return None;
        }
        let s = self.store.as_mut()?;
        self.dirty = false;
        self.last_save = Instant::now();
        Some(s.save(&self.table))
    }

    /// 视图开了：这一块上次选了主机的，接着连那台；不然开本机的。
    fn open(&mut self, cx: &Ctx<St>, view: u64) {
        let host = cx.pane_of(view).and_then(|p| self.table.get(&p)).and_then(|e| e.host.clone());
        match host {
            Some(h) => remote::start(self, cx, view, h, true),
            None => self.open_local(cx, view, None),
        }
        remote::show(self, cx, view);
    }

    /// 起一个本机会话（`note`：开头先写的一行）。
    fn open_local(&mut self, cx: &Ctx<St>, view: u64, note: Option<String>) {
        let pane = cx.pane_of(view);
        let ctx = cx.view_context(view);
        let ctx_cwd = context_dir(ctx.as_ref());
        self.serial += 1;
        // 壳层通过 ViewOpen.context 单向注入有效工作区目录时直接落地该目录；
        // 否则按既有逻辑从 panes.json 恢复（同分区旧会话仍在关时最多等 100ms）。
        let (busy, cwd) = if let Some(dir) = ctx_cwd {
            if let Some(p) = &pane {
                self.put_cwd(p, self.serial, dir.clone());
            }
            (false, Some(dir))
        } else {
            let busy = pane.as_ref().is_some_and(|p| self.closing.values().any(|c| c.as_ref() == Some(p)));
            let cwd = if busy {
                None
            } else {
                Some(pane.as_ref().and_then(|p| self.table.get(p)).map_or_else(PathBuf::new, |e| e.cwd.clone()))
            };
            (busy, cwd)
        };
        if busy && let Some(p) = &pane {
            self.waiting.entry(p.clone()).or_default().push(view);
        }
        let h = session::start(Start {
            view,
            pane,
            serial: self.serial,
            sender: (*cx).clone(),
            cwd,
            palette: self.palette.clone(),
            events: self.events_tx.clone(),
            remote: false,
            note,
        });
        self.adopt(view, h);
    }

    /// 新会话接手这个视图：画布的大小交给它。
    fn adopt(&mut self, view: u64, h: Handle) {
        if let Some(&(w, hh, scale)) = self.geoms.get(&view) {
            h.send(Cmd::Geom { w, h: hh, scale });
        }
        self.sessions.insert(view, h);
    }

    fn close(&mut self, view: u64) {
        self.rm.views.remove(&view);
        if let Some(h) = self.sessions.remove(&view) {
            h.send(Cmd::Close);
            // 远程的不报最后的目录：不让同一块分区上的新会话等它
            self.closing.insert(h.serial, h.pane.clone().filter(|_| !h.remote));
        }
    }

    /// 关之前问一声（Z1）：前台不是 shell 的组就要问。远程的不问。
    fn guard(&self, view: u64) -> Guard {
        let Some(h) = self.handle(view) else { return Guard::default() };
        let p = h.probe.lock().unwrap();
        let Some(p) = p.as_ref() else { return Guard::default() };
        use std::os::fd::AsRawFd;
        match pty::foreground(p.master.as_raw_fd()) {
            None => Guard {
                unknown: true,
                ..Guard::default()
            },
            Some(g) if g == p.shell => Guard::default(),
            Some(g) => {
                let name = pty::name_of(g).unwrap_or_else(|| format!("进程 {g}"));
                Guard {
                    text: Some(format!("里面还在跑 {name}，关掉会结束它。")),
                    state: format!("s{}-{g}", p.serial),
                    unknown: false,
                }
            }
        }
    }

    /// 退出（Z1「一个视图一个会话」）：全部会话同时关；最后的目录齐了（或者到 100 毫秒）存一次；
    /// 再等全部关完、存完，总共到 0.8 秒。
    fn exit(&mut self) {
        let t0 = Instant::now();
        let views: Vec<u64> = self.sessions.keys().copied().collect();
        for v in &views {
            self.close(*v);
        }
        let mut waiting_cwd: HashSet<String> = self.closing.values().flatten().cloned().collect();
        let mut left: HashSet<u64> = self.closing.keys().copied().collect();
        while !waiting_cwd.is_empty() && t0.elapsed() < EXIT_CWD_WAIT {
            while let Ok(e) = self.events.recv_timeout(EXIT_CWD_WAIT.saturating_sub(t0.elapsed())) {
                match e {
                    Ev::Cwd { pane, serial, cwd, last } => {
                        self.put_cwd(&pane, serial, cwd);
                        if last {
                            waiting_cwd.remove(&pane);
                        }
                    }
                    Ev::LastUnknown { pane, .. } => {
                        waiting_cwd.remove(&pane);
                    }
                    Ev::Closed { view, serial, report } => {
                        eprintln!("视图 {view}：会话关完了（会话 {serial}）：{report}");
                        left.remove(&serial);
                    }
                    Ev::Size { .. } | Ev::ConnEnded { .. } | Ev::Reopen { .. } => {}
                }
                if waiting_cwd.is_empty() {
                    break;
                }
            }
        }
        self.dirty = true;
        let saved = self.save(true);
        let end = t0 + EXIT_WAIT;
        while !left.is_empty() && Instant::now() < end {
            match self.events.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(Ev::Closed { view, serial, report }) => {
                    eprintln!("视图 {view}：会话关完了（会话 {serial}）：{report}");
                    left.remove(&serial);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if let (Some(n), Some(s)) = (saved, self.store.as_ref()) {
            if !s.wait(n, end) {
                eprintln!("退出：panes.json 0.8 秒内没写完");
            }
            s.stop();
        }
        for v in &left {
            eprintln!("退出：会话 {v} 0.8 秒内没关完，系统关主端时照「插件崩了」处理");
        }
        eprintln!("退出：用了 {} ms", t0.elapsed().as_millis());
    }
}

/// 从 `HostMsg::ViewOpen.context` 中提取单向注入的工作区目录；
/// 目录不存在或未提供时返回 `None`，由调用方安全回退到原有默认目录逻辑。
pub fn context_dir(ctx: Option<&Value>) -> Option<PathBuf> {
    let raw = ctx?.get("cwd")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_dir().then_some(path)
}

fn arg_str(a: &[Value], i: usize) -> String {
    a.get(i).and_then(Value::as_str).unwrap_or("").to_string()
}

fn arg_bool(a: &[Value], i: usize) -> bool {
    a.get(i).and_then(Value::as_bool).unwrap_or(false)
}

fn arg_f(a: &[Value], i: usize) -> f64 {
    a.get(i).and_then(Value::as_f64).unwrap_or(0.0)
}

/// 交给视图的会话。
fn to(st: &mut St, view: u64, c: Cmd) -> Result<(), Error> {
    if let Some(h) = st.handle(view) {
        h.send(c);
    }
    Ok(())
}

pub fn run() {
    let dir = std::env::var_os("FINYARD_DATA_DIR").map(PathBuf::from);
    let table = dir.as_deref().map(store::load).unwrap_or_default();
    let (events_tx, events) = channel();
    let st = St {
        sessions: HashMap::new(),
        closing: HashMap::new(),
        waiting: HashMap::new(),
        table,
        store: dir.map(Store::start),
        dirty: false,
        last_save: Instant::now(),
        palette: Arc::new(Palette::light()),
        events,
        events_tx,
        serial: 0,
        rm: remote::Remotes::default(),
        geoms: HashMap::new(),
    };
    App::new(st)
        .on_open(|st, cx, view, _, _| {
            st.open(cx, view);
            Ok(())
        })
        .on_close(|st, _, view| {
            st.close(view);
            st.geoms.remove(&view);
            st.rm.menus.remove(&view);
            Ok(())
        })
        .on_theme(|st, _, theme| {
            let dark = theme.get("dark").and_then(Value::as_bool).unwrap_or(false);
            let p = Arc::new(Palette::themed(dark, color(theme, "desk"), color(theme, "text")));
            st.palette = p.clone();
            for h in st.sessions.values() {
                h.send(Cmd::Palette(p.clone()));
            }
            Ok(())
        })
        .on_canvas_geom(|st, _, view, name, w, h, scale| {
            if name != "screen" {
                return Ok(());
            }
            st.geoms.insert(view, (w, h, scale));
            to(st, view, Cmd::Geom { w, h, scale })
        })
        .on_canvas_buf(|st, _, r: CanvasReply| {
            let v = r.view;
            to(st, v, Cmd::Buf(r))
        })
        .on_canvas_ack(|st, _, a: Ack| {
            let v = a.view;
            to(st, v, Cmd::Ack(a))
        })
        .on_close_check(|st, _, view| st.guard(view))
        .on("key", |st, _, view, a| {
            to(
                st,
                view,
                Cmd::Key {
                    name: arg_str(a, 0),
                    ctrl: arg_bool(a, 1),
                    alt: arg_bool(a, 2),
                    shift: arg_bool(a, 3),
                },
            )
        })
        .on("text", |st, _, view, a| to(st, view, Cmd::Text(arg_str(a, 0))))
        .on("paste", |st, _, view, a| to(st, view, Cmd::Paste(arg_str(a, 0))))
        .on("mouse", |st, _, view, a| {
            let button = a.get(1).and_then(Value::as_i64).unwrap_or(-1);
            to(
                st,
                view,
                Cmd::Mouse {
                    kind: arg_str(a, 0),
                    button,
                    x: arg_f(a, 2),
                    y: arg_f(a, 3),
                    shift: arg_bool(a, 4),
                    ctrl: arg_bool(a, 5),
                    alt: arg_bool(a, 6),
                },
            )
        })
        .on("wheel", |st, _, view, a| {
            to(
                st,
                view,
                Cmd::Wheel {
                    dy: arg_f(a, 1),
                    x: arg_f(a, 2),
                    y: arg_f(a, 3),
                    shift: arg_bool(a, 4),
                },
            )
        })
        .on("focus", |st, _, view, a| to(st, view, Cmd::Focus(arg_bool(a, 0))))
        .on("copy", |st, _, view, a| {
            let token = a.first().and_then(Value::as_u64).unwrap_or(0);
            to(st, view, Cmd::Copy(token))
        })
        .every(Duration::from_millis(50), |st, cx| {
            st.drain(cx);
            remote::tick(st, cx);
            st.save(false);
            Ok(())
        })
        .on_peer(|st, cx, p: &Peer| {
            remote::peer(st, cx, p);
            Ok(())
        })
        .on("bar", |st, cx, view, _| {
            remote::menu(st, cx, view);
            Ok(())
        })
        .on("pick", |st, cx, view, a| {
            remote::pick(st, cx, view, arg_str(a, 0));
            Ok(())
        })
        .on_exit(|st, _| st.exit())
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use finyard_plugin::serde_json::json;

    #[test]
    fn view_open_context_cwd_lands_on_existing_dir_and_falls_back_safely() {
        let dir = std::env::temp_dir().join(format!("fy-term-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ctx_ok = json!({ "wt_id": "wt-1", "cwd": dir.to_string_lossy() });
        assert_eq!(context_dir(Some(&ctx_ok)), Some(dir.clone()));

        // 不存在的目录安全回退为 None
        let missing = dir.join("definitely-missing-subdir");
        let ctx_missing = json!({ "wt_id": "wt-1", "cwd": missing.to_string_lossy() });
        assert_eq!(context_dir(Some(&ctx_missing)), None);

        // 空值与无 context 安全回退为 None
        assert_eq!(context_dir(Some(&json!({ "cwd": "   " }))), None);
        assert_eq!(context_dir(None), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 静态人机隔离安全断言：`plugins/term/plugin.toml` 绝对不得声明 `provides`，
    /// 也不得声明 `agent` / `host.coord` / `host.needs`。
    #[test]
    fn term_manifest_forbids_provides_and_agent_or_coord_caps() {
        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("plugins")
            .join("term")
            .join("plugin.toml");
        let text = std::fs::read_to_string(&manifest_path).expect("读取 plugins/term/plugin.toml");
        for line in text.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            assert!(
                !trimmed.starts_with("provides"),
                "安全铁律被破坏：plugins/term/plugin.toml 绝不允许声明 provides：{trimmed}"
            );
            for forbidden in ["\"agent\"", "\"host.coord\"", "\"host.needs\""] {
                assert!(
                    !trimmed.contains(forbidden),
                    "安全铁律被破坏：plugins/term/plugin.toml 绝不允许声明 {forbidden}：{trimmed}"
                );
            }
        }
    }
}
