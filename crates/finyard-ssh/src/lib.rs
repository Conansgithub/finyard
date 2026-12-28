//! SSH 插件：提供 `ssh.shell`（给终端借远程 shell），
//! 一块主机列表的界面。小库的主循环一个线程，管主机列表和会话归谁；tokio 在另一个线程上，一台主机一个任务（`link.rs`），
//! 一个会话一个任务（`session.rs`）。两边用通道连：主循环 → tokio 用 tokio 的通道，tokio → 主循环用 [`link::Report`]，
//! 主循环每 100 毫秒收一次。
mod import;
mod known;
mod link;
mod session;
mod ssh;
mod store;
mod ui;

use finyard_plugin::proto::CallError;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Req, Serve};
use link::{LinkCmd, Report};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use store::Store;
use tokio::sync::mpsc;

/// 墙上的钟，毫秒（`last_unix_ms`、坏档改名用）。
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 测试钩子：只在测试构建（`testhooks`）里、设了这个环境变量时为真。
pub(crate) fn test_hook(name: &str) -> bool {
    cfg!(feature = "testhooks") && std::env::var_os(name).is_some()
}

fn test_val(name: &str) -> Option<String> {
    if !cfg!(feature = "testhooks") {
        return None;
    }
    std::env::var(name).ok()
}

/// 家目录：用于读取 `~/.ssh/known_hosts` 与 `~/.ssh/config`。测试构建可通过 `FINYARD_SSH_TEST_HOME` 覆盖。
pub(crate) fn home() -> PathBuf {
    test_val("FINYARD_SSH_TEST_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_default()
}

/// 全插件最多这么多个会话（Z3）。
const MAX_SESSIONS: usize = 32;

/// 主循环交给 tokio 那边的。
enum HubCmd {
    Open {
        host: String,
        sid: String,
        conn: std::os::unix::net::UnixStream,
        cols: u32,
        rows: u32,
        chain: Vec<store::Host>,
    },
    Resize {
        host: String,
        sid: String,
        cols: u32,
        rows: u32,
    },
    Deleted(String),
}

/// 钥匙串的存、删：都由主循环发，排在一个线程上做。
pub(crate) enum SecOp {
    Set(String, store::Kind, ssh::Secret),
    Delete(String),
    /// 读（登录时）：和存、删排在一起，删了以后读不到旧的
    Get(String, store::Kind, tokio::sync::oneshot::Sender<Option<ssh::Secret>>),
}

fn secrets_thread() -> std::sync::mpsc::Sender<SecOp> {
    let (tx, rx) = std::sync::mpsc::channel::<SecOp>();
    std::thread::Builder::new()
        .name("secrets".into())
        .spawn(move || {
            for op in rx {
                match op {
                    SecOp::Set(id, kind, s) => {
                        if let Err(e) = store::secrets::set(&id, kind, s.expose()) {
                            eprintln!("finyard-ssh：{e}");
                        }
                    }
                    SecOp::Delete(id) => store::secrets::delete_all(&id),
                    SecOp::Get(id, kind, reply) => {
                        let _ = reply.send(store::secrets::get(&id, kind).map(ssh::Secret::new));
                    }
                }
            }
        })
        .expect("起钥匙串线程");
    tx
}

/// 一个会话归谁（`resize` 只认开它的那个插件的那一代）。
struct Owner {
    from: String,
    from_gen: u64,
    host: String,
}

pub(crate) struct St {
    pub(crate) store: Store,
    /// 主机列表坏了的那一行（给界面看）
    pub(crate) note: Option<String>,
    hub: mpsc::UnboundedSender<HubCmd>,
    reports: std::sync::mpsc::Receiver<Report>,
    sessions: HashMap<String, Owner>,
    next_sid: u64,
    /// `watch` 的订阅
    watchers: Vec<u64>,
    pub(crate) secrets: std::sync::mpsc::Sender<SecOp>,
    pub(crate) ui: ui::Ui,
}

impl St {
    /// 这台开着几个会话：数主循环自己登记的（开的时候记、`Ended` 时删）。不用各条连接报的数：
    /// 改过的主机新旧两条连接同时开着，报的数会互相盖掉。
    pub(crate) fn shells(&self, id: &str) -> usize {
        self.sessions.values().filter(|o| o.host == id).count()
    }

    /// 删这台会断开几个会话：连它的，加经它跳的。
    pub(crate) fn shells_through(&self, id: &str) -> usize {
        let via = |o: &Owner| o.host == id || self.store.chain(&o.host).is_ok_and(|c| c.iter().any(|h| h.id == id));
        self.sessions.values().filter(|o| via(o)).count()
    }

    /// 主机列表（`hosts` 的回包、`watch` 的事件，Z2）。
    pub(crate) fn hosts_json(&self) -> Value {
        let hosts: Vec<Value> = self
            .store
            .hosts()
            .iter()
            .map(|h| {
                json!({
                    "id": h.id,
                    "name": h.name,
                    "target": h.target(),
                    "last_unix_ms": h.last_unix_ms,
                    "shells": self.shells(&h.id),
                })
            })
            .collect();
        json!({ "hosts": hosts })
    }

    /// 主机列表变了：写盘，发 `watch` 事件，刷界面。写盘失败：不发事件（别的插件看到的和盘上的一样），
    /// 写一行给界面，返回假。
    pub(crate) fn changed(&mut self, cx: &Ctx<St>, save: bool) -> bool {
        if save && let Err(e) = self.store.save() {
            eprintln!("finyard-ssh：{e}");
            self.note = Some(e);
            ui::refresh(self, cx);
            return false;
        }
        let data = self.hosts_json();
        self.watchers.retain(|w| cx.emit(*w, "hosts", &data).is_ok());
        ui::refresh(self, cx);
        true
    }

    /// 删一台：正连着的会话写「[主机删了]」后关掉，删钥匙串里那两项。写盘失败：放回去，什么都不动。
    pub(crate) fn delete(&mut self, cx: &Ctx<St>, id: &str) {
        let Some(h) = self.store.remove(id) else { return };
        if !self.changed(cx, true) {
            self.store.upsert(h);
            ui::refresh(self, cx);
            return;
        }
        let _ = self.hub.send(HubCmd::Deleted(id.into()));
        let _ = self.secrets.send(SecOp::Delete(id.into()));
    }

    /// tokio 那边报来的。
    fn drain(&mut self, cx: &Ctx<St>) {
        let mut changed = (false, false);
        while let Ok(r) = self.reports.try_recv() {
            match r {
                Report::Connected(h) => {
                    self.store.touch(&h, now_ms());
                    changed = (true, true);
                }
                Report::Ended(sid) => {
                    if self.sessions.remove(&sid).is_some() {
                        changed.0 = true;
                    }
                }
                // 人答了「存」：这台还在、连法没改才存（删了、改了以后晚到的不写）
                Report::Save(list) => {
                    for (h, kind, secret) in list {
                        if self.store.host(&h.id).is_some_and(|cur| !cur.login_changed(&h)) {
                            let _ = self.secrets.send(SecOp::Set(h.id, kind, secret));
                        }
                    }
                }
            }
        }
        if changed.0 {
            self.changed(cx, changed.1);
        }
    }

    fn serve(&mut self, cx: &Ctx<St>, req: &Req) -> Serve {
        Serve::Now(match req.method.as_str() {
            "hosts" => Ok(self.hosts_json()),
            "watch" if req.sub => {
                self.watchers.push(req.id);
                Ok(json!({}))
            }
            "open" => self.open(cx, req),
            "resize" => self.resize(req),
            m => Err(err("unknown_method", format!("没有方法 {m}"))),
        })
    }

    /// `open`（带连接，V3、Z3）：马上回会话号，登录的问答、成败都写在连接里。
    fn open(&mut self, cx: &Ctx<St>, req: &Req) -> Result<Value, CallError> {
        let fd = cx.take_fd();
        let host = req.args["host"].as_str().unwrap_or("").to_string();
        let (Some(cols), Some(rows)) = (size(&req.args["cols"]), size(&req.args["rows"])) else {
            return Err(err("bad_args", "要 cols、rows，都是 1 到 1000"));
        };
        let Some(fd) = fd.filter(|_| req.conn) else {
            return Err(err("bad_args", "open 要带连接（conn）"));
        };
        let chain = match self.store.chain(&host) {
            Ok(c) => c,
            // 主机列表这次没读进来（读不了、坏了又没留住）：不说「没有这台」，终端那边会当成删了、清掉它（第 17 条）
            Err(_) if self.store.host(&host).is_none() && !self.store.loaded() => {
                return Err(err("busy", "主机列表读不了，见 SSH 那一块上方"));
            }
            Err(_) if self.store.host(&host).is_none() => return Err(err("no_host", format!("没有主机 {host}"))),
            Err(why) => {
                // 跳板删了、绕回来了：写在连接里，关掉
                use std::io::Write;
                let mut c = std::os::unix::net::UnixStream::from(fd);
                let _ = c.write_all(format!("没连上：{why}\r\n").as_bytes());
                return Ok(json!({ "session": "" }));
            }
        };
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(err("busy", format!("已经开着 {MAX_SESSIONS} 个会话")));
        }
        self.next_sid += 1;
        let sid = format!("s{}", self.next_sid);
        self.sessions.insert(
            sid.clone(),
            Owner {
                from: req.from.clone(),
                from_gen: req.from_gen,
                host: host.clone(),
            },
        );
        let _ = self.hub.send(HubCmd::Open {
            host,
            sid: sid.clone(),
            conn: fd.into(),
            cols,
            rows,
            chain,
        });
        self.changed(cx, false);
        Ok(json!({ "session": sid }))
    }

    fn resize(&mut self, req: &Req) -> Result<Value, CallError> {
        let sid = req.args["session"].as_str().unwrap_or("");
        let (Some(cols), Some(rows)) = (size(&req.args["cols"]), size(&req.args["rows"])) else {
            return Err(err("bad_args", "要 cols、rows，都是 1 到 1000"));
        };
        match self.sessions.get(sid) {
            Some(o) if o.from == req.from && o.from_gen == req.from_gen => {
                let _ = self.hub.send(HubCmd::Resize {
                    host: o.host.clone(),
                    sid: sid.into(),
                    cols,
                    rows,
                });
                Ok(json!({}))
            }
            _ => Err(err("not_found", "没有这个会话，或者不是你开的")),
        }
    }
}

/// 整条链的连法（每一跳的号、地址、端口、用户、登录方式、私钥）：一样的才共用一条连接。名字、上次连的时刻不算。
fn chain_key(chain: &[store::Host]) -> String {
    chain
        .iter()
        .map(|h| format!("{}|{}|{}|{}|{:?}|{}", h.id, h.host, h.port, h.user, h.auth, h.key))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 这条链（`chain_key`）有没有经过 `id` 那台。
fn uses(key: &str, id: &str) -> bool {
    key.lines().any(|l| l.split('|').next() == Some(id))
}

fn size(v: &Value) -> Option<u32> {
    v.as_u64().filter(|n| (1..=1000).contains(n)).map(|n| n as u32)
}

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

/// tokio 那边：一台主机一个任务，按主机把命令分下去。
async fn hub(mut rx: mpsc::UnboundedReceiver<HubCmd>, report: std::sync::mpsc::Sender<Report>, data: PathBuf, secrets: std::sync::mpsc::Sender<SecOp>) {
    let known = ssh::KnownHosts {
        own: data.join("known_hosts"),
        read_only: vec![home().join(".ssh/known_hosts")],
    };
    let idle = test_val("FINYARD_SSH_TEST_IDLE_MS")
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_millis);
    // 每台主机现在用的那条：（整条链的连法，命令）。连法改了开新的，旧的退休
    let mut links: HashMap<String, (String, mpsc::UnboundedSender<LinkCmd>)> = HashMap::new();
    // 退休了、还有会话的：（主机，连法，命令）。结束了的（收的一头关了）顺手清掉
    let mut retired: Vec<(String, String, mpsc::UnboundedSender<LinkCmd>)> = vec![];
    let idles = link::Idle::default();
    let mut no = 0;
    while let Some(c) = rx.recv().await {
        retired.retain(|(_, _, tx)| !tx.is_closed());
        match c {
            HubCmd::Open {
                host,
                sid,
                conn,
                cols,
                rows,
                chain,
            } => {
                let key = chain_key(&chain);
                if let Some((k, old)) = links.get(&host)
                    && *k != key
                {
                    let _ = old.send(LinkCmd::Retire);
                    if let Some((k, old)) = links.remove(&host) {
                        retired.push((host.clone(), k, old));
                    }
                }
                let (_, tx) = links.entry(host.clone()).or_insert_with(|| {
                    let (tx, lrx) = mpsc::unbounded_channel();
                    no += 1;
                    let cx = link::Ctx {
                        host,
                        known: known.clone(),
                        report: report.clone(),
                        idle,
                        no,
                        idles: idles.clone(),
                        secrets: secrets.clone(),
                    };
                    tokio::spawn(link::run(cx, lrx));
                    (key, tx)
                });
                let _ = tx.send(LinkCmd::Add { sid, conn, cols, rows, chain });
            }
            HubCmd::Resize { host, sid, cols, rows } => {
                // 会话可能在退休的那条上：都发，不是它的不理
                if let Some((_, tx)) = links.get(&host) {
                    let _ = tx.send(LinkCmd::Resize { sid: sid.clone(), cols, rows });
                }
                for (_, _, tx) in retired.iter().filter(|(h, ..)| *h == host) {
                    let _ = tx.send(LinkCmd::Resize { sid: sid.clone(), cols, rows });
                }
            }
            // 删了一台：连它的、经它跳的（链里有它的），都关
            HubCmd::Deleted(id) => {
                let gone: Vec<String> = links.iter().filter(|(_, (k, _))| uses(k, &id)).map(|(h, _)| h.clone()).collect();
                for h in gone {
                    if let Some((_, tx)) = links.remove(&h) {
                        let _ = tx.send(LinkCmd::Deleted);
                    }
                }
                for (_, _, tx) in retired.iter().filter(|(_, k, _)| uses(k, &id)) {
                    let _ = tx.send(LinkCmd::Deleted);
                }
            }
        }
    }
}

pub fn run() {
    let data = std::env::var_os("FINYARD_DATA_DIR").map_or_else(|| home().join(".finyard-ssh"), PathBuf::from);
    let (store, note) = Store::open(data.join("hosts.toml"));
    if let Some(n) = &note {
        eprintln!("finyard-ssh：{n}");
    }
    let (hub_tx, hub_rx) = mpsc::unbounded_channel();
    let (rep_tx, reports) = std::sync::mpsc::channel();
    let d = data.clone();
    let secrets = secrets_thread();
    let sec = secrets.clone();
    std::thread::Builder::new()
        .name("ssh".into())
        .spawn(move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt.block_on(hub(hub_rx, rep_tx, d, sec)),
            Err(e) => eprintln!("finyard-ssh：起不了 tokio：{e}"),
        })
        .expect("起 ssh 线程");
    let st = St {
        store,
        note,
        hub: hub_tx,
        reports,
        sessions: HashMap::new(),
        next_sid: 0,
        watchers: vec![],
        secrets,
        ui: ui::Ui::default(),
    };
    let app = App::new(st)
        .serve("ssh.shell", |st, cx, req| st.serve(cx, req))
        .every(Duration::from_millis(100), |st, cx| {
            st.drain(cx);
            Ok(())
        });
    ui::wire(app).run();
}
