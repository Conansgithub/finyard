//! 界面和性能：真插件进程发出来的树，用主程序自己的画法离屏画。20 个工作区、100 个会话。
//! 设了 `UI_SHOTS=<文件夹>` 存图给人看。耗时、内存都打出来；上限见下面的断言。
#[path = "../../finyard-chat/tests/common/mod.rs"]
mod common;
mod screen;
use common::*;
use finyard_plugin::serde_json::{Value, json};
use std::time::{Duration, Instant};

pub use screen::*;

const BIN: &str = env!("CARGO_BIN_EXE_finyard-workspaces");
const V1: &str = "finyard.claude";
const ACP: &str = "finyard.acp";
const REPOS: usize = 4;
const WTS: usize = 5;
const SESSIONS: usize = 100;
/// 单次更新的上限（一帧）
const FRAME: Duration = Duration::from_millis(16);
/// 插件进程的内存上限
const MEM: u64 = 12 * 1024 * 1024;
const TITLES: [&str; 5] = ["订单导出加日期筛选", "支付回调重试", "审查登录限流", "周报草稿", "接口文档更新"];
const BRANCHES: [&str; WTS] = ["main", "task/export", "task/retry", "fix/login-limit", "docs/api"];

fn wt_id(r: usize, w: usize) -> String {
    format!("wt-{:016x}", r * WTS + w + 1)
}

fn path(r: usize, w: usize) -> String {
    let name = ["shop", "billing", "gateway", "handbook"][r];
    if w == 0 {
        format!("/work/{name}")
    } else {
        format!("/work/{name}-{}", BRANCHES[w].replace('/', "-"))
    }
}

/// 核心回的话：只要界面，不真的跑 `git`。
fn fake_git(m: &Value) -> Option<Reply> {
    if m["cap"] != "host.worktree" {
        return None;
    }
    let at = |p: &Value| {
        (0..REPOS)
            .flat_map(|r| (0..WTS).map(move |w| (r, w)))
            .find(|(r, w)| path(*r, *w) == p.as_str().unwrap())
            .unwrap()
    };
    let head = "3f2a9c1d00";
    let v = match m["method"].as_str().unwrap() {
        "list" => {
            let (r, _) = at(&m["args"]["repo_root"]);
            let list: Vec<Value> = (0..WTS)
                .map(|w| {
                    json!({"wt_id": wt_id(r, w), "path": path(r, w), "branch": BRANCHES[w], "head": head, "main": w == 0,
                        "bare": false, "detached": false, "locked": w == 4 && r == 1, "prunable": false})
                })
                .collect();
            json!({"list": list, "truncated": false})
        }
        "status" => {
            let (r, w) = at(&m["args"]["worktree_path"]);
            json!({"wt_id": wt_id(r, w), "path": path(r, w), "branch": BRANCHES[w], "head": head, "detached": false,
                "upstream": if w == 3 { json!(null) } else { json!(format!("origin/{}", BRANCHES[w])) }, "ahead": w % 3, "behind": r % 2,
                "staged": w % 2, "unstaged": (w * r) % 3, "untracked": r % 2, "conflicted": 0, "dirty": true})
        }
        x => panic!("没想到会调 {x}"),
    };
    Some((Ok(v), vec![]))
}

/// 第 i 个会话。一半是 v1 的（只有文件夹），一半是 v1.1 的。最后一个工作区不放会话。
fn sess(i: usize, rev: u64, state: usize) -> Value {
    let at = i % (REPOS * WTS - 1);
    let (r, w) = (at / WTS, at % WTS);
    let now = finyard_chat::now_ms();
    let mut v = json!({"conv": format!("c{i}"), "title": format!("{} {i}", TITLES[i % 5]), "cwd": path(r, w), "rev": rev, "queued": [],
        "updated_ms": now - (i as u64 * 37 + 5) * 1000, "turns": i % 9 + 1, "bg": i % 7 / 6, "bars": vec![1; 20], "total_usd": i as f64 / 10.0});
    if i.is_multiple_of(2) {
        v["state"] = json!(["waiting", "running", "idle", "off", "broken"][state % 5]);
    } else {
        v["state_5"] = json!(["waiting_human", "working", "waiting_agent", "idle", "stopped"][state % 5]);
        (v["worktree"], v["branch"], v["backend"]) = (json!(wt_id(r, w)), json!(BRANCHES[w]), json!(["agy", "claude"][i % 4 / 2]));
        if state % 5 == 3 {
            v["idle_deadline_ms"] = json!(now + i as u64 * 9000);
        }
    }
    v
}

fn come_up(r: &mut Rig, id: &str, name: &str, sums: Vec<Value>, info: Value) {
    r.peer(id, name, "up");
    let l = r.call(id, "list");
    r.ok(&l, json!({"list": sums, "rev": 1, "more": false}));
    let s = r.call(id, "sessions");
    r.ok(&s, json!(null));
    r.emit(id, "info", info);
    r.drain(400);
}

/// 提供方发一个事件，到插件把它引起的更新全部发出来，要多久。插件按先后处理，所以看紧跟着的 `ping` 什么时候回。
fn update(r: &mut Rig, to: &str, data: Value) -> Duration {
    let before = r.log.len();
    let t = Instant::now();
    r.emit(to, "summaries", data);
    r.drain(0);
    let took = t.elapsed();
    assert!(r.log[before..].iter().any(|m| m["t"] == "ui"), "这次更新没当场画");
    took
}

/// 打出中间的、第 95 百分位的、最大的，返回中间的：断言看它，机器上别的活抢处理器时才不会误报。
fn stats(what: &str, mut all: Vec<Duration>) -> Duration {
    all.sort();
    let at = |p: usize| all[(all.len() * p / 100).min(all.len() - 1)];
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "{what}：{} 次，中间 {:.2} ms，95% {:.2} ms，最大 {:.2} ms",
        all.len(),
        ms(at(50)),
        ms(at(95)),
        ms(*all.last().unwrap())
    );
    at(50)
}

fn main() {
    let mut ui = Screen::new(588, 660);

    let tmp = Tmp::new("ui");
    let data = tmp.0.join("data/finyard.workspaces");
    std::fs::create_dir_all(&data).unwrap();
    let mut r = Rig::start(BIN, "finyard.workspaces", Some(&data));
    r.auto = Some(Box::new(fake_git));
    r.open(1);
    r.drain(100);
    ui.set(&r.prop(1, "ui"));
    ui.shot("ws-empty");
    drop(r);

    let roots: Vec<String> = (0..REPOS).map(|r| path(r, 0)).collect();
    std::fs::write(data.join("repos.json"), json!({"v": 1, "repos": roots}).to_string()).unwrap();
    let mut r = Rig::start(BIN, "finyard.workspaces", Some(&data));
    r.auto = Some(Box::new(fake_git));
    r.open(1);
    let (a, b): (Vec<_>, Vec<_>) = (0..SESSIONS).map(|i| sess(i, 1, i / 3)).partition(|s| s.get("state").is_some());
    come_up(&mut r, V1, "Claude Code", a, json!({"today_usd": 4.12, "version": "2", "models": []}));
    let caps = json!({"resume": true, "budget_usd": false, "idle_stop_cfg": true});
    come_up(
        &mut r,
        ACP,
        "ACP",
        b,
        json!({"provider": "acp", "backends": ["agy", "claude"], "capabilities": caps}),
    );
    r.drain(1200);
    let rows = r.prop(1, "rows");
    let count = |g: bool| rows.as_array().unwrap().iter().filter(|x| (x["group"] == true) == g).count();
    assert_eq!((count(false), count(true)), (SESSIONS + 1, 6), "100 个会话加 1 个空着的工作区，5 态加最后一组");

    // 每种样子都设得进去、画得出来
    ui.set(&r.prop(1, "ui"));
    ui.shot("ws-overview");
    let step = |r: &mut Rig, ui: &mut Screen, name: &str, args: Value, shot: &str| {
        r.cb(1, name, args);
        r.drain(150);
        ui.set(&r.prop(1, "ui"));
        ui.shot(shot);
    };
    let first = r.prop(1, "rows")[1]["key"].clone();
    step(&mut r, &mut ui, "select", json!([first]), "ws-session");
    step(&mut r, &mut ui, "show", json!([1]), "ws-spaces");
    step(&mut r, &mut ui, "select", json!([format!("w:{}", wt_id(0, 1))]), "ws-worktree");
    step(&mut r, &mut ui, "form-open", json!([]), "ws-form-blank");
    step(&mut r, &mut ui, "form-edit", json!(["task/new-login"]), "ws-form");
    step(&mut r, &mut ui, "create", json!(["/", "", false]), "ws-form-error");
    ui.resize(480, 380);
    ui.shot("ws-form-min");
    step(&mut r, &mut ui, "form-close", json!([]), "ws-worktree-min");
    step(&mut r, &mut ui, "show", json!([0]), "ws-overview-min");
    let some = r.prop(1, "rows")[1]["key"].clone();
    step(&mut r, &mut ui, "select", json!([some]), "ws-session-min");
    r.peer(ACP, "ACP", "down");
    r.drain(300);
    ui.set(&r.prop(1, "ui"));
    ui.shot("ws-down-min");
    let caps = json!({"resume": true, "budget_usd": false, "idle_stop_cfg": true});
    let b: Vec<Value> = (0..SESSIONS).filter(|i| i % 2 == 1).map(|i| sess(i, 1, i / 3)).collect();
    come_up(
        &mut r,
        ACP,
        "ACP",
        b,
        json!({"provider": "acp", "backends": ["agy", "claude"], "capabilities": caps}),
    );
    ui.resize(588, 660);
    ui.set(&r.prop(1, "ui"));
    ui.draw();

    // 插件认的每个事件，画过的界面里都有地方发
    let all = [
        "act",
        "add-repo",
        "create",
        "find",
        "form-close",
        "form-edit",
        "form-open",
        "form-repo",
        "open",
        "refresh",
        "select",
        "show",
    ];
    assert_eq!(ui.events.iter().map(String::as_str).collect::<Vec<_>>(), all);
    let nodes = finyard_plugin::decl::count(&r.prop(1, "ui"));
    println!("一棵树 {nodes} 个节点、{} 字节", finyard_plugin::proto::json_len(&r.prop(1, "ui")));

    // ---- 一条会话的状态变了：从提供方发事件，到界面收到新的列表 ----
    let (mut plug, mut set, mut draw) = (vec![], vec![], vec![]);
    for k in 0..60u64 {
        // 隔开合并重画的那 100 毫秒，量的是单次
        r.drain(130);
        ui.set(&r.prop(1, "ui"));
        ui.draw();
        let i = (k as usize * 7) % SESSIONS;
        let to = if i.is_multiple_of(2) { V1 } else { ACP };
        let changed = json!({"list": [sess(i, 10 + k, i / 3 + 1 + k as usize % 4)]});
        plug.push(update(&mut r, to, changed));
        let t = Instant::now();
        assert!(ui.set(&r.prop(1, "ui")));
        set.push(t.elapsed());
        draw.push(ui.draw());
    }
    // ---- 一个提供方的全部会话一起变 ----
    let mut all = vec![];
    for k in 0..20u64 {
        r.drain(130);
        let list: Vec<Value> = (0..SESSIONS).filter(|i| i % 2 == 1).map(|i| sess(i, 1000 + k, i + k as usize)).collect();
        all.push(update(&mut r, ACP, json!({"list": list})));
    }
    let kind = if cfg!(debug_assertions) { "调试构建" } else { "发布构建" };
    println!("{REPOS} 个仓库、{} 个工作区、{SESSIONS} 个会话，{kind}", REPOS * WTS);
    let one = stats("一条会话变了，插件算好发完（含管道来回）", plug);
    let many = stats("50 条会话一起变，插件算好发完", all);
    let set = stats("主程序收树（核对、比对、设进界面）", set);
    let draw = stats("画一帧（588×660，2 倍缩放）", draw);
    let mem = finyard_core::procinfo::footprint(r.child.id() as i32).expect("量得到内存");
    println!("插件进程内存 {:.1} MB（上限 12 MB）", mem as f64 / 1024.0 / 1024.0);
    assert!(r.rejected.is_empty(), "{:?}", r.rejected);
    assert!(mem <= MEM, "内存超了");
    // 一帧的上限按发布构建卡。没优化的构建慢好几倍，又常和别的编译抢处理器，只防慢出一个数量级
    let max = if cfg!(debug_assertions) { FRAME * 6 } else { FRAME };
    assert!(one < max && many < max, "插件算得太慢");
    assert!(one + set + draw < max, "从事件到画完超过一帧");
    println!("ui ... ok");
}
