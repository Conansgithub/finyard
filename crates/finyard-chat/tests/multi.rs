//! 几个 `agent` 提供方一起在时的对话插件：发现、合并、切换，v1 和 v1.1 各按各的能力来。
//! 一个 v1 提供方（`info` 里没有 `capabilities` 的模拟提供方），一个 v1.1 提供方（统一的 ACP，两个后端）。
mod common;
use common::*;
use finyard_chat::fleet::Id;
use finyard_chat::jump::{self, Jump};
use finyard_plugin::serde_json::{Value, json};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_finyard-chat");
const V1: &str = "mock.v1";
const ACP: &str = "finyard.acp";

fn sum(conv: &str, state: &str, updated: u64, rev: u64) -> Value {
    json!({"conv": conv, "title": format!("对话 {conv}"), "cwd": "/tmp", "state": state, "updated_ms": updated,
        "rev": rev, "bars": [], "queued": [], "turns": 2, "total_usd": 0.5, "bg": 0})
}

fn with(mut v: Value, extra: Value) -> Value {
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn v1_info() -> Value {
    json!({"today_usd": 1.25, "version": "2.1", "models": [{"value": "m1", "name": "M1", "description": ""}]})
}

fn acp_info() -> Value {
    json!({"provider": "acp", "backends": ["agy", "freehand"], "default_backend": "agy", "today_usd": 100.0, "models": [],
        "capabilities": {"resume": true, "set_model": false, "budget_usd": false, "choices": false, "mcp_inject": true, "idle_stop_cfg": true}})
}

/// 一个提供方起来：回掉第一页、接了订阅、报 `info`。
fn come_up(r: &mut Rig, id: &str, name: &str, sums: Vec<Value>, info: Value) {
    r.peer(id, name, "up");
    let l = r.call(id, "list");
    let rev = sums.iter().map(|s| s["rev"].as_u64().unwrap()).max().unwrap_or(0);
    r.ok(&l, json!({"list": sums, "rev": rev, "more": false}));
    let s = r.call(id, "sessions");
    assert_eq!(s["args"]["since"], rev);
    r.ok(&s, json!(null));
    r.emit(id, "info", info);
    r.drain(50);
}

fn both(v1: Vec<Value>, acp: Vec<Value>) -> Rig {
    let mut r = Rig::start(BIN, "finyard.chat", None);
    r.open(1);
    come_up(&mut r, V1, "Mock V1", v1, v1_info());
    come_up(&mut r, ACP, "ACP", acp, acp_info());
    r
}

/// 会话列表的样子：组名写成「#名字 几个」，会话写成「号|第二行|带颜色的字」。
fn rows(r: &Rig, view: u64) -> Vec<String> {
    let t = |v: &Value, k: &str| v[k].as_str().unwrap().to_string();
    r.prop(view, "sessions")
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| {
                    if x["group"] == true {
                        format!("#{} {}", t(x, "gtext"), t(x, "gcount"))
                    } else {
                        format!("{}|{}|{}", t(x, "conv"), t(x, "sub"), t(x, "hl"))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 打开一个会话，回掉 `history` 和订阅。返回订阅的号。
fn open(r: &mut Rig, prov: &str, key: &str, conv: &str, items: Vec<Value>) -> u64 {
    r.cb(1, "open", json!([key]));
    let h = r.call(prov, "history");
    assert_eq!(h["args"]["conv"], conv);
    r.ok(&h, json!({"items": items, "rev": 9, "more": false}));
    let s = r.call(prov, "conv");
    r.ok(&s, json!(null));
    r.drain(50);
    s["id"].as_u64().unwrap()
}

/// 两个提供方的会话合在一张列表里，按 5 态分组；v1 的状态换算过来。一个断了只动它自己的。
#[test]
fn merges_sessions_in_five_groups() {
    let mut r = both(
        vec![sum("a-run", "running", 50, 1), sum("a-idle", "idle", 10, 2), sum("a-bad", "broken", 5, 3)],
        vec![
            with(
                sum("b-ask", "idle", 20, 1),
                json!({"state_5": "waiting_human", "backend": "agy", "provider": "acp"}),
            ),
            with(sum("b-sub", "idle", 30, 2), json!({"state_5": "waiting_agent", "backend": "freehand"})),
            with(sum("b-off", "idle", 40, 3), json!({"state_5": "stopped", "backend": "agy"})),
        ],
    );
    let want = [
        "#等你 1",
        "b-ask|agy（ACP）|等你批准",
        "#在干活 1",
        "a-run|Mock V1 · 在干活|",
        "#等别的代理 1",
        "b-sub|freehand（ACP） · 等别的代理|",
        "#空闲 1",
        "a-idle|Mock V1 · 空闲|",
        "#已停 2",
        "b-off|agy（ACP） · 已停|",
        "a-bad|Mock V1|接不上",
    ];
    assert_eq!(rows(&r, 1), want);
    assert_eq!((r.str(1, "count"), r.str(1, "banner")), ("6 个".into(), "".into()));
    assert_eq!(r.str(1, "today"), "今天花了 $1.25", "不按美元记的提供方不算进来");
    // ACP 的进程没了：它名下的全是已停，v1 提供方的照旧，也不重拿
    r.peer(ACP, "ACP", "down");
    r.drain(50);
    let got = rows(&r, 1);
    assert_eq!(&got[..4], ["#在干活 1", "a-run|Mock V1 · 在干活|", "#空闲 1", "a-idle|Mock V1 · 空闲|"]);
    assert_eq!(got[4], "#已停 4");
    assert_eq!(r.str(1, "banner"), "ACP 插件在重启");
    // 回来以后只向它重拿
    r.peer(ACP, "ACP", "up");
    let l = r.call(ACP, "list");
    assert!(l["args"].get("before").is_none());
    r.no_call(V1, "list", 100);
    r.ok(
        &l,
        json!({"list": [with(sum("b-ask", "idle", 20, 1), json!({"state_5": "working"}))], "rev": 1, "more": false}),
    );
    let s = r.call(ACP, "sessions");
    r.ok(&s, json!(null));
    r.drain(50);
    let got = rows(&r, 1);
    assert_eq!(got[0], "#在干活 2");
    assert!(!got.iter().any(|x| x.starts_with("b-off")), "上一代的摘要没换掉：{got:?}");
    assert_eq!(r.str(1, "banner"), "");
}

/// 空闲倒计时：写还有多久停；事件来了跟着换组。
#[test]
fn idle_deadline_and_state_events() {
    let mut r = both(vec![], vec![]);
    let now = finyard_chat::now_ms();
    r.emit(
        ACP,
        "summaries",
        json!({"list": [with(sum("x", "idle", now, 5), json!({"state_5": "idle", "backend": "agy", "idle_deadline_ms": now + 12 * 60_000 + 30_000}))]}),
    );
    r.drain(50);
    assert_eq!(rows(&r, 1), ["#空闲 1", "x|agy（ACP） · 空闲，12 分钟后停|"]);
    for (st, group) in [
        ("working", "#在干活 1"),
        ("waiting_human", "#等你 1"),
        ("waiting_agent", "#等别的代理 1"),
        ("stopped", "#已停 1"),
    ] {
        let rev = 6 + r.log.len() as u64;
        r.emit(
            ACP,
            "summaries",
            json!({"list": [with(sum("x", "idle", now, rev), json!({"state_5": st, "backend": "agy"}))]}),
        );
        r.drain(50);
        assert_eq!(rows(&r, 1)[0], group);
    }
}

/// 每个会话的调用都发给它自己的提供方；两边会话号撞了也不串。
#[test]
fn calls_go_to_the_owner() {
    let mut r = both(vec![sum("same", "idle", 1, 1), sum("only-a", "idle", 3, 2)], vec![sum("same", "idle", 2, 1)]);
    let keys: Vec<String> = rows(&r, 1).iter().map(|x| x.split('|').next().unwrap().to_string()).collect();
    assert_eq!(keys, ["#空闲 3", "only-a", "finyard.acp/same", "mock.v1/same"]);
    // 没带提供方的「same」说不清是谁的：不开，提醒再点
    r.cb(1, "open", json!(["same"]));
    r.no_call(ACP, "history", 100);
    r.no_call(V1, "history", 0);
    assert_eq!(r.prop(1, "mode"), 0);
    assert!(r.notes().iter().any(|t| t.contains("再点一次")));
    for prov in [ACP, V1] {
        let user = json!({"n": 1, "rev": 1, "kind": "user", "at_ms": 1, "text": format!("在 {prov} 里")});
        open(&mut r, prov, &format!("{prov}/same"), "same", vec![user]);
        assert_eq!(r.prop(1, "lines")[0]["text"], format!("在 {prov} 里"));
        r.cb(1, "send", json!(["你好"]));
        let c = r.call(prov, "send");
        assert_eq!(c["args"], json!({"conv": "same", "text": "你好"}));
        r.ok(&c, json!({"queued": true, "qid": 1}));
        r.cb(1, "stop", json!([]));
        assert_eq!(r.call(prov, "interrupt")["args"]["conv"], "same");
        assert!(
            r.calls.iter().filter(|c| !c["to"].is_null()).all(|c| c["to"] == prov),
            "别的提供方也收到了：{:?}",
            r.calls
        );
        // 打开 v1.1 的会话会问一次空闲时间，不留给下一轮
        r.calls.clear();
        r.cb(1, "back", json!([]));
    }
}

/// 只有 v1 提供方时：选择条不出现，`start` 就是 v1 的两个字段，也不问 `set_policy`。
#[test]
fn v1_only_stays_v1_on_the_wire() {
    let mut r = Rig::start(BIN, "finyard.chat", None);
    r.open(1);
    come_up(&mut r, V1, "Mock V1", vec![sum("a", "idle", 1, 1)], v1_info());
    r.cb(1, "new-conv", json!([]));
    r.cb(1, "folder", json!(["/"]));
    r.drain(50);
    assert_eq!((r.prop(1, "bar"), r.prop(1, "no-model")), (json!([]), json!(false)));
    r.cb(1, "send", json!(["第一句"]));
    let st = r.call(V1, "start");
    assert_eq!(st["args"], json!({"cwd": "/", "text": "第一句"}));
    r.ok(&st, json!({"conv": "n", "qid": 1}));
    let h = r.call(V1, "history");
    r.ok(&h, json!({"items": [], "rev": 0, "more": false}));
    r.drain(50);
    assert_eq!(r.prop(1, "bar"), json!([]));
    r.no_call(V1, "set_policy", 1200);
    r.no_call("host.worktree", "list", 0);
}

/// 新对话：选后端、选同一个仓库的另一个工作区、选空闲多久停，第一句带着这几项发给选的那个提供方。
#[test]
fn start_with_backend_workspace_and_idle() {
    let tmp = Tmp::new("start");
    let root = repo(&tmp, "shop");
    git(&root, &["worktree", "add", "-q", "-b", "task/a", &tmp.path("shop-a")]);
    std::fs::create_dir_all(root.join("src")).unwrap();
    let mut r = both(vec![sum("a", "idle", 9, 1)], vec![]);
    r.cb(1, "new-conv", json!([]));
    // 选的是工作区里的一个子文件夹：照样认出是哪个工作区
    r.cb(1, "folder", json!([tmp.path("shop/src")]));
    let l = r.call("host.worktree", "list");
    assert_eq!(l["args"]["repo_root"], tmp.path("shop"));
    let listed = worktree(&l).unwrap();
    r.ok(&l, listed.clone());
    r.drain(50);
    let texts = |r: &Rig| -> Vec<String> {
        r.prop(1, "bar")
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["text"].as_str().unwrap().to_string())
            .collect()
    };
    // 默认用最近动过的会话的那个代理（v1 的）：它没有空闲时间可调
    assert_eq!(texts(&r), ["Mock V1", "工作区 main"]);
    r.cb(1, "pick-open", json!([1]));
    r.drain(50);
    let names: Vec<Value> = r.prop(1, "picks").as_array().unwrap().iter().map(|p| p["name"].clone()).collect();
    assert_eq!(names, ["agy（ACP）", "freehand（ACP）", "Mock V1"]);
    r.cb(1, "pick", json!([format!("{ACP}/agy")]));
    // 换成 ACP：问一次它的默认空闲时间
    let p = r.call(ACP, "set_policy");
    assert_eq!(p["args"], json!({}));
    r.ok(&p, json!({"idle_stop_secs": 900, "unload_secs": 300}));
    r.drain(50);
    assert_eq!(texts(&r), ["agy（ACP）", "工作区 main", "空闲 15 分钟后停"]);
    assert_eq!((r.prop(1, "no-model"), r.prop(1, "picks")), (json!(true), json!([])));
    r.cb(1, "pick-open", json!([2]));
    r.drain(50);
    let mins: Vec<Value> = r.prop(1, "picks").as_array().unwrap().iter().map(|p| json!([p["value"], p["cur"]])).collect();
    assert_eq!(
        mins,
        [json!(["300", false]), json!(["900", true]), json!(["1800", false]), json!(["3600", false])]
    );
    r.cb(1, "pick", json!(["1800"]));
    r.cb(1, "pick-open", json!([3]));
    r.cb(1, "pick", json!([tmp.path("shop-a")]));
    r.drain(50);
    assert_eq!(texts(&r), ["agy（ACP）", "工作区 task/a", "空闲 30 分钟后停"]);
    assert!(r.str(1, "meta").ends_with(&tmp.path("shop-a")), "{}", r.str(1, "meta"));
    r.cb(1, "send", json!(["干活"]));
    let st = r.call(ACP, "start");
    assert_eq!(
        st["args"],
        json!({"cwd": tmp.path("shop-a"), "text": "干活", "backend": "agy", "worktree": listed["list"][1]["wt_id"], "idle_stop_secs": 1800})
    );
    r.ok(&st, json!({"conv": "n", "qid": 1}));
    assert_eq!(r.call(ACP, "history")["args"]["conv"], "n");
}

/// 第一句按得比核心回得快：等到知道是哪个工作区再发；核心一直不回，1 秒多以后不绑工作区照样发，不把人的话吞掉。
#[test]
fn first_words_wait_for_workspace() {
    let tmp = Tmp::new("hold");
    repo(&tmp, "r");
    let mut r = Rig::start(BIN, "finyard.chat", None);
    r.open(1);
    come_up(&mut r, ACP, "ACP", vec![], acp_info());
    for answered in [true, false] {
        r.cb(1, "new-conv", json!([]));
        r.cb(1, "folder", json!([tmp.path("r")]));
        r.cb(1, "send", json!(["快"]));
        let l = r.call("host.worktree", "list");
        r.drain(100);
        assert!(!r.calls.iter().any(|c| c["method"] == "start"), "还不知道是哪个工作区就发了");
        let t = Instant::now();
        if answered {
            r.ok(&l, worktree(&l).unwrap());
        }
        let st = r.call(ACP, "start");
        assert_eq!(st["args"]["worktree"].is_string(), answered, "{}", st["args"]);
        assert!(t.elapsed() < Duration::from_secs(4));
        r.err(&st, "broken", "起不来");
        r.until("话还回来", 3000, |r| r.prop(1, "offer")["text"] == "快");
        r.cb(1, "back", json!([]));
    }
}

/// 当 `finyard.acp` 未设置 `default_backend` 时：不盲猜首项，显示「尚未设置默认代理」引导，
/// 用户在顶栏手动选择任一可用代理（含 `freehand`）后即可正常发起对话。
#[test]
fn no_default_backend_guides_and_allows_manual_pick() {
    let tmp = Tmp::new("nodef");
    repo(&tmp, "r");
    let mut r = Rig::start(BIN, "finyard.chat", None);
    r.open(1);
    let info_no_def = json!({
        "provider": "acp",
        "backends": ["pi-acp", "freehand"],
        "today_usd": 0.0,
        "models": [],
        "capabilities": {"resume": true, "set_model": false, "budget_usd": false, "choices": false, "mcp_inject": true, "idle_stop_cfg": true}
    });
    come_up(&mut r, ACP, "ACP", vec![], info_no_def);
    r.cb(1, "new-conv", json!([]));
    r.cb(1, "folder", json!([tmp.path("r")]));
    let l = r.call("host.worktree", "list");
    r.ok(&l, worktree(&l).unwrap());
    r.drain(50);
    assert!(r.str(1, "banner").contains("尚未设置默认代理"), "{}", r.str(1, "banner"));
    assert_eq!(r.prop(1, "can-send"), json!(false));
    let bar = r.prop(1, "bar").to_string();
    assert!(bar.contains("未设置默认代理"), "{bar}");
    // 手动在顶栏点选 freehand
    r.cb(1, "pick-open", json!([1]));
    r.drain(50);
    r.cb(1, "pick", json!([format!("{ACP}/freehand")]));
    let p = r.call(ACP, "set_policy");
    r.ok(&p, json!({"idle_stop_secs": 900, "unload_secs": 300}));
    r.drain(50);
    assert_eq!(r.str(1, "banner"), "");
    assert_eq!(r.prop(1, "can-send"), json!(true));
    r.cb(1, "send", json!(["手动选用兜底"]));
    let st = r.call(ACP, "start");
    assert_eq!(st["args"]["backend"], "freehand");
    r.ok(&st, json!({"conv": "n1", "qid": 1}));
}

/// 按 `capabilities` 显示：ACP 不能换模型、不按美元记、能调空闲时间；v1 提供方反过来。
/// 空闲时间显示提供方回的实际值；说了支持又回不支持的，这一项拿掉。
#[test]
fn capabilities_and_idle_policy() {
    let end = json!({"n": 1, "rev": 1, "kind": "turn_end", "at_ms": 1, "result": "ok", "turn_usd": 0.04, "ms": 18_000});
    let mut r = both(
        vec![sum("a", "idle", 1, 1)],
        vec![
            with(sum("b", "idle", 2, 1), json!({"backend": "agy", "branch": "task/b", "state_5": "idle"})),
            sum("c", "idle", 3, 2),
        ],
    );
    open(&mut r, V1, "a", "a", vec![end.clone()]);
    assert_eq!((r.prop(1, "no-model"), r.prop(1, "bar")), (json!(false), json!([])));
    assert_eq!(r.str(1, "meta"), "Mock V1 · 第 2 轮 · 已花 $0.50");
    assert_eq!(r.prop(1, "lines")[0]["text"], "这一轮 $0.04 · 18 秒");
    assert!(!r.calls.iter().any(|c| c["method"] == "set_policy"), "v1 的不问");
    r.cb(1, "back", json!([]));

    open(&mut r, ACP, "b", "b", vec![end]);
    assert_eq!(r.prop(1, "no-model"), json!(true));
    assert_eq!(r.str(1, "meta"), "agy（ACP） · task/b · 第 2 轮");
    assert_eq!(r.prop(1, "lines")[0]["text"], "这一轮 18 秒");
    let q = r.call(ACP, "set_policy");
    assert_eq!(q["args"], json!({"conv": "b"}), "先只问不改");
    r.ok(&q, json!({"idle_stop_secs": 900, "unload_secs": 300}));
    r.drain(50);
    assert_eq!(r.prop(1, "bar"), json!([{"kind": 2, "text": "空闲 15 分钟后停", "open": false}]));
    for secs in [300, 900, 1800, 3600] {
        r.cb(1, "pick-open", json!([2]));
        r.cb(1, "pick", json!([secs.to_string()]));
        let q = r.call(ACP, "set_policy");
        assert_eq!(q["args"], json!({"conv": "b", "idle_stop_secs": secs}));
        // 提供方最多只肯 30 分钟：显示它回的
        r.ok(&q, json!({"idle_stop_secs": secs.min(1800), "unload_secs": 300}));
        r.drain(50);
        assert_eq!(r.prop(1, "bar")[0]["text"], format!("空闲 {} 分钟后停", secs.min(1800) / 60));
    }
    r.cb(1, "back", json!([]));

    open(&mut r, ACP, "c", "c", vec![]);
    let q = r.call(ACP, "set_policy");
    r.err(&q, "unsupported", "");
    r.drain(50);
    assert_eq!(r.prop(1, "bar"), json!([]));
}

/// 卡片带了代次、轮次的原样带回；没带的（v1）不添。过期了说清楚。
#[test]
fn answers_are_bound_to_the_card() {
    let card = |n: u64, extra: Value| {
        with(
            json!({"n": n, "rev": n, "kind": "permit", "at_ms": 1, "req": format!("r{n}"), "state": "waiting", "summary": "跑", "input": "ls"}),
            extra,
        )
    };
    let mut r = both(vec![sum("a", "waiting", 1, 1)], vec![sum("b", "waiting", 2, 1)]);
    open(&mut r, V1, "a", "a", vec![card(1, json!({}))]);
    r.cb(1, "permit", json!([1, true]));
    let a = r.call(V1, "answer");
    assert_eq!(a["args"], json!({"conv": "a", "req": "r1", "allow": true}));
    r.ok(&a, json!({}));
    r.cb(1, "back", json!([]));
    let ask = json!({"n": 2, "rev": 2, "kind": "choice", "at_ms": 1, "req": "r2", "state": "waiting", "agent_gen": 4, "turn_seq": 8,
        "questions": [{"question": "几天", "header": "", "multi": false, "options": [{"label": "7", "description": ""}]}]});
    open(&mut r, ACP, "b", "b", vec![card(1, json!({"agent_gen": 3, "turn_seq": 7})), ask]);
    r.cb(1, "permit", json!([1, false]));
    let a = r.call(ACP, "answer");
    assert_eq!(a["args"], json!({"conv": "b", "req": "r1", "allow": false, "agent_gen": 3, "turn_seq": 7}));
    r.err(&a, "stale", "");
    r.until("说过期了", 3000, |r| r.notes().iter().any(|t| t.contains("过期")));
    r.cb(1, "pick-opt", json!([2, 0, 0]));
    let a = r.call(ACP, "answer");
    assert_eq!(
        a["args"],
        json!({"conv": "b", "req": "r2", "answers": [{"pick": [0]}], "agent_gen": 4, "turn_seq": 8})
    );
}

/// 收件箱：没开视图时留着不拿；开了马上照做；之后来的在开着的视图里切换、开新对话。
#[test]
fn inbox_switches_the_open_view() {
    let tmp = Tmp::new("inbox");
    let data = tmp.0.join("finyard.chat");
    let mut r = Rig::start(BIN, "finyard.chat", Some(&data));
    come_up_quiet(&mut r);
    jump::send(&data, &Jump::Open(Id::new(ACP, "b"))).unwrap();
    r.drain(1000);
    assert!(jump::waiting(&data), "没有视图能显示，不该拿走");
    r.open(1);
    assert!(!jump::waiting(&data));
    let h = r.call(ACP, "history");
    assert_eq!((h["args"]["conv"].as_str(), r.prop(1, "mode")), (Some("b"), json!(2)));
    let l = r.call(ACP, "list");
    r.ok(&l, json!({"list": [], "rev": 0, "more": false}));
    jump::send(&data, &Jump::New { cwd: tmp.path("") }).unwrap();
    r.until("换成新对话", 3000, |r| {
        r.str(1, "title") == "新对话" && r.str(1, "meta").contains(&tmp.path(""))
    });
    assert!(!jump::waiting(&data));
}

/// 提供方起来了，但还没有视图：先不拿会话列表也行，拿了就留给测试回。
fn come_up_quiet(r: &mut Rig) {
    r.peer(ACP, "ACP", "up");
    r.drain(50);
}
