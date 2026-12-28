//! 真插件进程发出来的树、消息流，用主程序自己的画法离屏画：合在一起的会话列表、选代理 / 工作区 / 空闲时间的小条。
//! 设了 `UI_SHOTS=<文件夹>` 存图给人看。
mod common;
#[path = "../../finyard-workspaces/tests/screen/mod.rs"]
mod screen;
use common::*;
use finyard_plugin::serde_json::{Value, json};

pub use screen::*;

const BIN: &str = env!("CARGO_BIN_EXE_finyard-chat");
const V1: &str = "finyard.claude";
const ACP: &str = "finyard.acp";

fn main() {
    let mut ui = Screen::new(588, 660);

    let tmp = Tmp::new("chat-ui");
    let root = repo(&tmp, "shop");
    git(&root, &["worktree", "add", "-q", "-b", "task/export", &tmp.path("shop-export")]);
    let mut r = Rig::start(BIN, "finyard.chat", None);
    r.auto = Some(Box::new(|m| match (m["cap"].as_str(), m["method"].as_str()) {
        (Some("host.worktree"), _) => Some((worktree(m), vec![])),
        (_, Some("set_policy")) => Some((
            Ok(json!({"idle_stop_secs": m["args"]["idle_stop_secs"].as_u64().unwrap_or(900), "unload_secs": 300})),
            vec![],
        )),
        _ => None,
    }));
    r.open(1);
    let now = finyard_chat::now_ms();
    let sum = |conv: &str, title: &str, ago: u64, extra: Value| {
        let mut v = json!({"conv": conv, "title": title, "cwd": tmp.path("shop"), "state": "idle", "updated_ms": now - ago * 1000, "rev": 1,
            "bars": [3, 5, 2, 8, 1], "queued": [], "turns": 2, "total_usd": 0.5, "bg": 0});
        extra.as_object().unwrap().iter().for_each(|(k, x)| v[k] = x.clone());
        v
    };
    let caps = json!({"resume": true, "set_model": false, "budget_usd": false, "choices": false, "mcp_inject": true, "idle_stop_cfg": true});
    for (id, name, sums, info) in [
        (
            V1,
            "Claude Code",
            vec![
                sum("a", "支付回调重试", 3, json!({"state": "running"})),
                sum("b", "周报草稿", 4000, json!({"state": "off"})),
            ],
            json!({"today_usd": 4.12, "version": "2", "models": [{"value": "m", "name": "M", "description": "说明"}]}),
        ),
        (
            ACP,
            "ACP",
            vec![
                sum(
                    "c",
                    "订单导出加日期筛选",
                    40,
                    json!({"state_5": "waiting_human", "backend": "agy", "branch": "task/export"}),
                ),
                sum("d", "拆分结算任务", 90, json!({"state_5": "waiting_agent", "backend": "claude"})),
                sum(
                    "e",
                    "首页文案",
                    60,
                    json!({"state_5": "idle", "backend": "agy", "idle_deadline_ms": now + 750_000}),
                ),
            ],
            json!({"provider": "acp", "backends": ["agy", "claude"], "today_usd": 0, "models": [], "capabilities": caps}),
        ),
    ] {
        r.peer(id, name, "up");
        let l = r.call(id, "list");
        r.ok(&l, json!({"list": sums, "rev": 1, "more": false}));
        let s = r.call(id, "sessions");
        r.ok(&s, json!(null));
        r.emit(id, "info", info);
    }
    let mut step = |r: &mut Rig, shot: &str| {
        r.drain(300);
        assert!(ui.set(&r.prop(1, "ui")), "{shot}：什么都没变");
        if r.views[&1].contains_key(FEED) {
            ui.feed("lines", &r.prop(1, FEED));
        }
        ui.shot(shot);
    };
    step(&mut r, "chat-list");
    r.cb(1, "new-conv", json!([]));
    step(&mut r, "chat-folders");
    r.cb(1, "folder", json!([tmp.path("shop")]));
    r.cb(1, "pick", json!([format!("{ACP}/agy")]));
    r.cb(1, "pick-open", json!([1]));
    step(&mut r, "chat-pick-agent");
    r.cb(1, "pick", json!([format!("{ACP}/agy")]));
    step(&mut r, "chat-new");
    assert_eq!(r.prop(1, "bar").as_array().unwrap().len(), 3);
    r.cb(1, "pick-open", json!([3]));
    step(&mut r, "chat-pick-workspace");
    r.cb(1, "pick-open", json!([2]));
    step(&mut r, "chat-pick-idle");
    r.cb(1, "open", json!(["c"]));
    let h = r.call(ACP, "history");
    let user = json!({"n": 1, "rev": 1, "kind": "user", "at_ms": now, "text": "给导出加上日期筛选"});
    let card = json!({"n": 2, "rev": 2, "kind": "permit", "at_ms": now, "req": "r", "state": "waiting", "summary": "跑命令", "input": "cargo test",
        "agent_gen": 1, "turn_seq": 1});
    r.ok(&h, json!({"items": [user, card], "rev": 2, "more": false}));
    let s = r.call(ACP, "conv");
    r.ok(&s, json!(null));
    step(&mut r, "chat-acp");
    // 分区拉到清单里写的最小
    ui.resize(320, 300);
    ui.shot("chat-acp-min");
    // 插件认的事件，画过的界面里都有地方发
    for e in ["pick-open", "pick", "folder", "send", "permit", "rename", "back", "new-conv", "open"] {
        assert!(ui.events.contains(e), "没有地方发 {e}：{:?}", ui.events);
    }
    assert!(r.rejected.is_empty(), "{:?}", r.rejected);
    let mem = finyard_core::procinfo::footprint(r.child.id() as i32).expect("量得到内存") as f64 / 1024.0 / 1024.0;
    println!("对话插件进程内存 {mem:.1} MB");
    assert!(mem <= 12.0, "内存超了");
    println!("ui ... ok");
}
