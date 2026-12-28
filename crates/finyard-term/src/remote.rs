//! 远程的会话。主循环里管
//! - 每个远程视图连的是哪台、第几次开的（`attempt`）、开的时候 SSH 插件是第几代（`epoch`）。回包、结尾、回车、`peer`
//!   都在这里对账：不是这一次开的回包当场关掉连接；旧的结尾不影响新的会话；结尾晚于 `up` 到的也自动重开。
//! - 换代的记号：SSH 插件从不是 `up` 变成 `up` 一次加一（`stuck → up` 不算，P4）。
//! - 恢复（重开 finyard）：等 SSH 插件、开连接一共 10 秒；`no_host` 才说「主机不在了」并清掉选的那台，别的开本机、选的留着。
//! - 改大小：会话报最新的行列，同一个视图一次只发一个 `resize`，回了 `ok` 才算改好；`busy`、超时 200 毫秒后用最新的再发。
//! - 窄栏换主机：本机这块有前台程序先问（L 节第 4 条），确认绑定这一次的前台，答了以后前台换了再问。
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{Answer, Ctx, Error, Peer};

use crate::St;
use crate::session::{self, Cmd, Start};

pub const SSH: &str = "finyard.ssh";
const CAP: &str = "ssh.shell";
/// 恢复：等 SSH 插件、开连接一共最多这么久
const RESTORE_WAIT: Duration = Duration::from_secs(10);
/// `resize` 回了错（`busy`、超时）以后隔多久再发
const RESIZE_RETRY: Duration = Duration::from_millis(200);

#[derive(Default)]
pub struct Remotes {
    pub views: HashMap<u64, View>,
    up: bool,
    epoch: u64,
    last_state: String,
    attempts: u64,
    /// 主机号 → 名字（点开菜单、SSH 插件 `up` 时查一次）
    names: HashMap<String, String>,
    /// 菜单开着的视图，连着菜单里的主机（查到以前是空的）
    pub(crate) menus: HashMap<u64, Vec<Host>>,
    /// 测试钩子 `FINYARD_TERM_TEST_LATE_EOF`：压住的结尾（到点、视图、第几次开的），造「结尾晚于 `up`」
    late: Vec<(Instant, u64, u64)>,
}

/// 菜单里的一台主机。
#[derive(Clone)]
pub struct Host {
    id: String,
    name: String,
    target: String,
}

#[derive(PartialEq, Eq, Debug)]
enum State {
    /// 等 SSH 插件 `up`
    Waiting,
    Opening,
    Live,
    /// 断着，按回车（或者 SSH 插件回来）重开
    Broken,
}

pub struct View {
    pub host: String,
    attempt: u64,
    epoch: u64,
    state: State,
    sid: String,
    /// 会话报的最新行列；远端回了 `ok` 的；在途的；出错以后的下一次
    size: (u32, u32),
    applied: Option<(u32, u32)>,
    resizing: bool,
    retry_at: Option<Instant>,
    /// 恢复的截止：到点还没连上就开本机的
    restore: Option<Instant>,
}

fn clamp(n: u32) -> u32 {
    n.clamp(1, 1000)
}

/// 起一个远程会话（这个视图上原来的会话已经关了）。`restore`：重开 finyard 时恢复的，有总截止。
pub fn start(st: &mut St, cx: &Ctx<St>, view: u64, host: String, restore: bool) {
    let h = session::start(Start {
        view,
        pane: cx.pane_of(view),
        serial: {
            st.serial += 1;
            st.serial
        },
        sender: (**cx).clone(),
        cwd: Some(PathBuf::new()),
        palette: st.palette.clone(),
        events: st.events_tx.clone(),
        remote: true,
        note: None,
    });
    st.adopt(view, h);
    st.rm.views.insert(
        view,
        View {
            host,
            attempt: 0,
            epoch: 0,
            state: State::Waiting,
            sid: String::new(),
            size: (80, 24),
            applied: None,
            resizing: false,
            retry_at: None,
            restore: restore.then(|| Instant::now() + RESTORE_WAIT),
        },
    );
    if st.rm.up {
        open_now(st, cx, view);
    }
}

/// 调 `open`。同一个视图上一次的回包、结尾之后到的都按 `attempt` 认。
fn open_now(st: &mut St, cx: &Ctx<St>, view: u64) {
    st.rm.attempts += 1;
    let (attempt, epoch) = (st.rm.attempts, st.rm.epoch);
    let Some(v) = st.rm.views.get_mut(&view) else { return };
    v.attempt = attempt;
    v.epoch = epoch;
    v.state = State::Opening;
    v.sid.clear();
    v.applied = None;
    // 上一次在途的 `resize` 回包按号作废，不会来清这个标记：这里清
    v.resizing = false;
    v.retry_at = None;
    let (cols, rows) = (clamp(v.size.0), clamp(v.size.1));
    let args = json!({"host": v.host, "cols": cols, "rows": rows});
    let r = cx.call_to_conn_then(SSH, CAP, "open", &args, move |st, cx, r| {
        opened(st, cx, view, attempt, (cols, rows), r);
        Ok(())
    });
    if let Err(e) = r {
        failed(st, cx, view, &format!("[连不上 SSH 插件（{e}），按回车重连]"));
    }
}

fn opened(st: &mut St, cx: &Ctx<St>, view: u64, attempt: u64, size: (u32, u32), r: Result<(Value, OwnedFd), Error>) {
    let Some(v) = st.rm.views.get_mut(&view).filter(|v| v.attempt == attempt) else {
        // 不是这一次开的（换了主机、关了、又开了一次）：连接当场关掉
        if let Ok((_, fd)) = r {
            eprintln!("视图 {view}：第 {attempt} 次开的连接晚到了，关掉");
            drop(fd);
        }
        return;
    };
    match r {
        Ok((val, fd)) => {
            v.sid = val["session"].as_str().unwrap_or("").to_string();
            v.state = State::Live;
            v.restore = None;
            v.applied = Some(size);
            if let Some(h) = st.sessions.get(&view) {
                h.send(Cmd::Conn(fd, attempt));
            }
            resize_if_needed(st, cx, view);
        }
        Err(Error::Remote(e)) if e.code == "no_host" => {
            if v.restore.is_some() {
                to_local(st, cx, view, "上次连的主机不在了", true);
            } else {
                failed(st, cx, view, "[没有这台主机了，换一台或者换回本机]");
            }
        }
        Err(e) => {
            if v.restore.is_some() {
                // 恢复期间：等 SSH 插件下一次 `up` 或者到截止
                v.state = State::Waiting;
                eprintln!("视图 {view}：恢复时开连接没成（{e:?}），接着等");
            } else {
                let why = match &e {
                    Error::Remote(c) => c.code.clone(),
                    e => format!("{e:?}"),
                };
                failed(st, cx, view, &format!("[连不上（{why}），按回车重连]"));
            }
        }
    }
}

/// 没连上：会话写一行，等回车。
fn failed(st: &mut St, _cx: &Ctx<St>, view: u64, why: &str) {
    if let Some(v) = st.rm.views.get_mut(&view) {
        v.state = State::Broken;
        v.sid.clear();
    }
    if let Some(h) = st.sessions.get(&view) {
        h.send(Cmd::Broken(why.to_string()));
    }
}

/// 换回本机（恢复不成、选了本机）。`clear`：这一块不再记那台主机。
fn to_local(st: &mut St, cx: &Ctx<St>, view: u64, note: &str, clear: bool) {
    st.close(view);
    st.open_local(cx, view, (!note.is_empty()).then(|| note.to_string()));
    if clear && let Some(p) = cx.pane_of(view) {
        st.put_host(&p, None);
    }
    show(st, cx, view);
}

/// 会话读到结尾。
pub fn ended(st: &mut St, cx: &Ctx<St>, view: u64, attempt: u64) {
    if crate::test_hook("FINYARD_TERM_TEST_LATE_EOF") {
        eprintln!("视图 {view}：测试钩子压住第 {attempt} 次的结尾 1.5 秒");
        st.rm.late.push((Instant::now() + Duration::from_millis(1500), view, attempt));
        return;
    }
    ended_now(st, cx, view, attempt);
}

fn ended_now(st: &mut St, cx: &Ctx<St>, view: u64, attempt: u64) {
    let (up, epoch) = (st.rm.up, st.rm.epoch);
    let Some(v) = st.rm.views.get_mut(&view).filter(|v| v.attempt == attempt) else {
        return;
    };
    v.state = State::Broken;
    v.sid.clear();
    // 结尾晚于 SSH 插件的新一代 `up` 到：那时扫不到这块，这里补上重开
    if up && v.epoch < epoch {
        open_now(st, cx, view);
    }
}

/// 断着按了回车。
pub fn reopen(st: &mut St, cx: &Ctx<St>, view: u64) {
    let up = st.rm.up;
    let Some(v) = st.rm.views.get_mut(&view) else { return };
    if v.state != State::Broken {
        return;
    }
    if up {
        open_now(st, cx, view);
    } else {
        v.state = State::Waiting;
        if let Some(h) = st.sessions.get(&view) {
            h.send(Cmd::Broken("[SSH 插件没开，开了以后自动重连]".into()));
        }
    }
}

/// SSH 插件的状态变了。
pub fn peer(st: &mut St, cx: &Ctx<St>, p: &Peer) {
    if p.id != SSH {
        return;
    }
    let up = p.state == "up";
    if up && !st.rm.up && st.rm.last_state != "stuck" {
        st.rm.epoch += 1;
    }
    st.rm.up = up;
    st.rm.last_state = p.state.clone();
    eprintln!("SSH 插件：{}（第 {} 代）", p.state, st.rm.epoch);
    if up {
        fetch_names(cx);
        let views: Vec<u64> = st
            .rm
            .views
            .iter()
            // 等着的、断着的，和上一代开的（连着的马上会读到结尾、在开的会回 `down`，回来的都按号作废）
            .filter(|(_, v)| matches!(v.state, State::Waiting | State::Broken) || v.epoch < st.rm.epoch)
            .map(|(k, _)| *k)
            .collect();
        for v in views {
            open_now(st, cx, v);
        }
    }
    let views: Vec<u64> = st.sessions.keys().copied().collect();
    for v in views {
        show(st, cx, v);
    }
}

/// 查主机的名字（窄栏上显示用）。
fn fetch_names(cx: &Ctx<St>) {
    let _ = cx.call_to_then(SSH, CAP, "hosts", json!({}), |st, cx, r| {
        if let Ok(v) = r {
            st.rm.names = v["hosts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|h| Some((h["id"].as_str()?.to_string(), h["name"].as_str()?.to_string())))
                .collect();
            let views: Vec<u64> = st.sessions.keys().copied().collect();
            for v in views {
                show(st, cx, v);
            }
        }
        Ok(())
    });
}

/// 界面：上面一条窄栏换本机、远程，下面整块是画布。菜单开着时，画布的地方换成主机列表；
/// 选完画布放回来，主程序替它留着画面。
fn page(st: &St, view: u64) -> Value {
    let cur = st.rm.views.get(&view).map(|v| v.host.as_str());
    let name = cur.map_or("本机", |h| st.rm.names.get(h).map_or(h, String::as_str));
    let mut kids = vec![json!({"type": "toolbar", "children": [
        {"type": "button", "key": "bar", "text": format!("{name} ▾"), "action": {"name": "bar"}}
    ]})];
    match st.rm.menus.get(&view) {
        None => kids.push(json!({"type": "canvas", "key": "screen", "label": "终端", "focus": true})),
        Some(hosts) => {
            let row = |id: &str, name: &str, target: &str| {
                json!({"type": "row", "key": format!("host:{id}"), "text": name, "sub": target,
                    "selected": id == cur.unwrap_or(""), "action": {"name": "pick", "args": [id]}})
            };
            let rows: Vec<Value> = std::iter::once(row("", "本机", ""))
                .chain(hosts.iter().map(|h| row(&h.id, &h.name, &h.target)))
                .collect();
            kids.push(json!({"type": "list", "key": "hosts", "label": "换到哪台", "children": rows}));
            if !st.rm.up {
                kids.push(json!({"type": "text", "text": "SSH 插件没开", "style": "small", "shade": "faint"}));
            }
        }
    }
    json!({"type": "page", "flush": true, "children": kids})
}

/// 把一个视图的界面发过去：窄栏上的名字、菜单、SSH 插件开没开变了时。
pub fn show(st: &St, cx: &Ctx<St>, view: u64) {
    let _ = cx.ui(view, page(st, view));
}

/// 点了窄栏：开着就关；关着就查一次主机列表再开。
pub fn menu(st: &mut St, cx: &Ctx<St>, view: u64) {
    if st.rm.menus.remove(&view).is_some() {
        show(st, cx, view);
        return;
    }
    st.rm.menus.insert(view, vec![]);
    show(st, cx, view);
    if st.rm.up {
        let _ = cx.call_to_then(SSH, CAP, "hosts", json!({}), move |st, cx, r| {
            let hosts: Vec<Host> = r
                .ok()
                .and_then(|v| v["hosts"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|h| {
                    Some(Host {
                        id: h["id"].as_str()?.to_string(),
                        name: h["name"].as_str()?.to_string(),
                        target: h["target"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect();
            st.rm.names = hosts.iter().map(|h| (h.id.clone(), h.name.clone())).collect();
            if let Some(m) = st.rm.menus.get_mut(&view) {
                *m = hosts;
            }
            show(st, cx, view);
            Ok(())
        });
    }
}

/// 在菜单里选了一项（空的是本机）。
pub fn pick(st: &mut St, cx: &Ctx<St>, view: u64, id: String) {
    st.rm.menus.remove(&view);
    show(st, cx, view);
    let cur = st.rm.views.get(&view).map(|v| v.host.clone());
    if cur.as_deref().unwrap_or("") == id {
        return;
    }
    if id.is_empty() {
        // 远程换回本机：不问
        to_local(st, cx, view, "", true);
        return;
    }
    // 菜单是 SSH 插件还在时查的，之后它停了：不换（不为一个开不了的远程关掉本机会话，第 19 条）
    if !st.rm.up {
        eprintln!("视图 {view}：SSH 插件没开，不换到 {id}");
        return;
    }
    if cur.is_some() {
        switch(st, cx, view, id);
        return;
    }
    ask_then_switch(st, cx, view, id, None);
}

/// 本机这块有前台程序：先问（L 节第 4 条）。`asked`：上一次问的时候的前台；答了以后前台换了要再问。
fn ask_then_switch(st: &mut St, cx: &Ctx<St>, view: u64, id: String, asked: Option<String>) {
    // 问的是这个本机会话：答的时候视图关了、已经换成别的会话了，就什么都不做
    let Some(serial) = st.sessions.get(&view).filter(|h| !h.remote).map(|h| h.serial) else {
        return;
    };
    let g = st.guard(view);
    if g.text.is_none() && !g.unknown {
        switch(st, cx, view, id);
        return;
    }
    if asked.is_some_and(|a| a == g.state) {
        switch(st, cx, view, id);
        return;
    }
    let text = match &g.text {
        Some(t) => format!("{t}换成远程会关掉这个本机会话。"),
        None => "查不到这个本机会话里有没有在跑的程序。换成远程会关掉它。".to_string(),
    };
    let state = g.state.clone();
    let r = cx.confirm(view, "换成远程", &text, &["换", "不换"], Some(0), Some(1), move |st, cx, a| {
        let same = st.sessions.get(&view).is_some_and(|h| h.serial == serial);
        if matches!(a, Answer::Button(0)) && same {
            // 答的那一刻再核一次：前台换了就再问
            ask_then_switch(st, cx, view, id, Some(state));
        }
        Ok(())
    });
    if let Err(e) = r {
        eprintln!("视图 {view}：问不了（{e}），不换");
    }
}

fn switch(st: &mut St, cx: &Ctx<St>, view: u64, id: String) {
    st.close(view);
    start(st, cx, view, id.clone(), false);
    if let Some(p) = cx.pane_of(view) {
        st.put_host(&p, Some(id));
    }
    show(st, cx, view);
}

/// 会话报了新的行列。
pub fn size(st: &mut St, cx: &Ctx<St>, view: u64, cols: u32, rows: u32) {
    let Some(v) = st.rm.views.get_mut(&view) else { return };
    v.size = (clamp(cols), clamp(rows));
    resize_if_needed(st, cx, view);
}

fn resize_if_needed(st: &mut St, cx: &Ctx<St>, view: u64) {
    let Some(v) = st.rm.views.get_mut(&view) else { return };
    if v.state != State::Live || v.resizing || v.applied == Some(v.size) || v.retry_at.is_some_and(|t| Instant::now() < t) {
        return;
    }
    v.resizing = true;
    v.retry_at = None;
    let (want, attempt) = (v.size, v.attempt);
    let args = json!({"session": v.sid, "cols": want.0, "rows": want.1});
    let r = cx.call_to_then(SSH, CAP, "resize", args, move |st, cx, r| {
        let Some(v) = st.rm.views.get_mut(&view).filter(|v| v.attempt == attempt) else {
            return Ok(());
        };
        v.resizing = false;
        match r {
            Ok(_) => v.applied = Some(want),
            Err(e) => {
                eprintln!("视图 {view}：resize {want:?} 没成（{e:?}），{} 毫秒后再发", RESIZE_RETRY.as_millis());
                v.retry_at = Some(Instant::now() + RESIZE_RETRY);
            }
        }
        resize_if_needed(st, cx, view);
        Ok(())
    });
    if r.is_err()
        && let Some(v) = st.rm.views.get_mut(&view)
    {
        v.resizing = false;
        v.retry_at = Some(Instant::now() + RESIZE_RETRY);
    }
}

/// 主循环每 50 毫秒：恢复的截止、改大小的重发。
pub fn tick(st: &mut St, cx: &Ctx<St>) {
    let now = Instant::now();
    let due: Vec<u64> = st
        .rm
        .views
        .iter()
        .filter(|(_, v)| v.restore.is_some_and(|t| now >= t) && v.state != State::Live)
        .map(|(k, _)| *k)
        .collect();
    for view in due {
        let note = if st.rm.up {
            "连不上上次的主机，先开了本机的"
        } else {
            "SSH 插件没开，先开了本机的"
        };
        // 选的那台留着：下次重开再试
        to_local(st, cx, view, note, false);
    }
    let late: Vec<(Instant, u64, u64)> = st.rm.late.iter().filter(|l| now >= l.0).copied().collect();
    st.rm.late.retain(|l| now < l.0);
    for (_, view, attempt) in late {
        eprintln!("视图 {view}：放开压住的第 {attempt} 次的结尾");
        ended_now(st, cx, view, attempt);
    }
    let retry: Vec<u64> = st
        .rm
        .views
        .iter()
        .filter(|(_, v)| v.retry_at.is_some_and(|t| now >= t))
        .map(|(k, _)| *k)
        .collect();
    for view in retry {
        resize_if_needed(st, cx, view);
    }
}
