//! 主对话流内联审批（`inline-all`）与 6 工具多代理协作进展/结果卡。
//!
//! 严守底座三通道防自批边界：`finyard.chat` 通过人通道 `host.needs/answer`
//! 携带 `(provider_gen, agent_gen, conv, req_id)` 精确审批，审批结果由核心 `Coord`
//! 权威仲裁并同步驱动全局「待你拍板」红点与 `finyard.needs` 队列扣减。

use std::collections::{BTreeMap, HashMap, HashSet};

use finyard_plugin::serde_json::{Value, json};

use crate::{clock, s};

/// 单张内联待处理卡片的本地提交态（核心列表刷新前过渡显示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineAct {
    Sending,
    Sent,
    Failed(String),
}

const NEED_GROUPS: [(&str, &str); 4] = [("permit", "要权限"), ("question", "问你"), ("approval", "请你批准"), ("anomaly", "异常")];

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// 构造 `host.needs/answer` 参数，严格带回 `(provider_gen, agent_gen, conv, req_id)` 绑定。
pub fn answer_args(need: &Value, choice: u64, note: &str) -> Value {
    let mut a = json!({
        "provider_gen": need["provider_gen"],
        "conv": need["conv"],
        "req_id": need["req_id"],
        "choice": choice,
    });
    if !need["agent_gen"].is_null() {
        a["agent_gen"] = need["agent_gen"].clone();
    }
    let trimmed = note.trim();
    if !trimmed.is_empty() {
        a["note"] = json!(trimmed);
    }
    a
}

/// 判断一条 `host.needs` 待处理是否归属当前会话 `(prov, conv)`。
pub fn matches_conv(need: &Value, prov: &str, conv: &str) -> bool {
    if conv.is_empty() || s(need, "conv") != conv {
        return false;
    }
    let p = s(need, "provider");
    p.is_empty() || p == prov
}

/// 判断当前会话是否已存在由 `host.needs` 接管的活跃权限请求（用于抑制重复的原生 waiting `permit` 卡）。
pub fn has_managed_permit(needs: &[Value], prov: &str, conv: &str) -> bool {
    needs.iter().any(|n| matches_conv(n, prov, conv) && s(n, "kind") == "permit")
}

/// 收集当前会话已被 `host.needs` 接管的待处理 `req_id` 集合，用于与原生 `permit` 卡片去重。
pub fn managed_req_ids(needs: &[Value], prov: &str, conv: &str) -> HashSet<String> {
    needs
        .iter()
        .filter(|n| matches_conv(n, prov, conv))
        .map(|n| s(n, "req_id").to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

fn card_title(n: &Value) -> &'static str {
    match (s(n, "kind"), s(n, "anomaly")) {
        ("permit", _) => "要权限 · 代理要用一个工具",
        ("question", _) => "问你 · 代理有事问你",
        ("approval", _) => "请你批准 · 代理请求批准",
        (_, "undelivered") => "异常 · 没送达",
        (_, "unclosed_turn") => "异常 · 没有下文",
        (_, "timeout") => "异常 · 到点了还没交回",
        (_, "stuck") => "异常 · 很久没动静",
        (_, "exited") => "异常 · 代理自己退了",
        (_, "limit") => "异常 · 到上限了，停在这里",
        (_, "escalated") => "异常 · 代理说做不了",
        _ => "异常 · 需要你处理",
    }
}

fn card_label(kind: &str) -> &'static str {
    match kind {
        "permit" => "对话:内联要权限",
        "question" => "对话:内联问你",
        "approval" => "对话:内联请批准",
        _ => "对话:内联异常",
    }
}

fn from_line(n: &Value) -> String {
    let who = match s(n, "agent") {
        "" => s(n, "provider"),
        a => a,
    };
    match (s(n, "task_id"), s(n, "task_title")) {
        ("", _) => format!("{who} · 当前会话"),
        (id, "") => format!("{who} · 协作交办 {id}"),
        (id, t) => format!("{who} · 协作交办 {id}「{}」", cut(t, 36)),
    }
}

fn only(len: usize, idx: usize) -> Vec<bool> {
    (0..len).map(|i| i == idx).collect()
}

fn status_state(n: &Value, act: Option<&InlineAct>) -> (String, bool, Vec<bool>, Option<usize>) {
    let opts = n["options"].as_array().map_or(0, Vec::len);
    let (all, none) = (vec![true; opts], vec![false; opts]);
    let picked = n["choice"].as_u64().map(|c| c as usize).filter(|c| *c < opts);
    match act {
        Some(InlineAct::Sending | InlineAct::Sent) => return ("记下了，正在送过去…".into(), false, none, None),
        Some(InlineAct::Failed(why)) if picked.is_none() => return (format!("没答成：{why}。请重试"), true, all, None),
        _ => {}
    }
    let Some(c) = picked else {
        return (String::new(), false, all, None);
    };
    let name = n["options"][c].as_str().unwrap_or("");
    match (n["held"] == true, s(n, "error"), act) {
        (true, why, _) => (format!("选了「{name}」，先压着没送：{why}"), false, none, None),
        (_, _, Some(InlineAct::Failed(why))) => (format!("选了「{name}」，重送没成：{why}。请再试一次"), true, only(opts, c), Some(c)),
        (_, "", _) => (format!("选了「{name}」，正在送过去…"), false, none, None),
        (_, why, _) => (format!("选了「{name}」，还没送到：{why}。点下方重试"), true, only(opts, c), Some(c)),
    }
}

/// 将归属当前会话的 4 类 `host.needs` 待处理转为可内联进主对话流 `Feed` 的声明式卡片列表。
pub fn inline_need_cards(needs: &[Value], acts: &HashMap<String, InlineAct>, prov: &str, conv: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for (kind, _group_name) in NEED_GROUPS {
        for n in needs.iter().filter(|n| matches_conv(n, prov, conv) && s(n, "kind") == kind) {
            let req = s(n, "req_id");
            if req.is_empty() {
                continue;
            }
            let bad = kind == "anomaly";
            let (note_text, failed, enabled_vec, retry_idx) = status_state(n, acts.get(req));
            let names: Vec<&str> = n["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let allow_note = !bad && n["choice"].is_null();
            let note_key = format!("in-note/{req}");

            let mut kids = Vec::new();
            let title = s(n, "title");
            if !title.is_empty() {
                kids.push(json!({"type": "text", "style": "strong", "label": "对话:内联卡标题", "text": title}));
            }
            kids.push(json!({"type": "text", "style": "small", "shade": "faint", "text": from_line(n)}));
            let body = s(n, "text");
            if !body.is_empty() {
                kids.push(json!({
                    "type": "text",
                    "style": if kind == "permit" { "code" } else { "read" },
                    "label": "对话:内联卡正文",
                    "text": cut(body, 2000),
                }));
            }
            if allow_note {
                kids.push(json!({
                    "type": "input",
                    "key": note_key,
                    "label": "对话:内联附言",
                    "placeholder": "可补充说明（选填），点下方选项一并送出",
                }));
            }

            let mut btns = Vec::new();
            for (i, label) in names.iter().enumerate() {
                let text = if retry_idx == Some(i) { "再送一次" } else { *label };
                let tone = if i == 0 && kind != "question" {
                    if bad { "danger" } else { "call" }
                } else {
                    "plain"
                };
                let args = if allow_note {
                    json!([req, i as u64, {"input": note_key}])
                } else {
                    json!([req, i as u64, ""])
                };
                btns.push(json!({
                    "type": "button",
                    "key": format!("in-btn/{req}/{i}"),
                    "label": format!("内联选项:{text}"),
                    "text": text,
                    "tone": tone,
                    "enabled": enabled_vec.get(i).copied().unwrap_or(false),
                    "action": {"name": "inline-need-answer", "args": args},
                }));
            }
            if !btns.is_empty() {
                kids.push(json!({"type": "toolbar", "key": format!("in-bar/{req}"), "children": btns}));
            }
            if !note_text.is_empty() {
                kids.push(json!({
                    "type": "text",
                    "style": "small",
                    "shade": if failed { "normal" } else { "faint" },
                    "bold": failed,
                    "label": "对话:内联状态",
                    "text": note_text,
                }));
            }

            out.push(json!({
                "type": "card",
                "key": format!("in-need/{req}"),
                "label": card_label(kind),
                "text": card_title(n),
                "alert": bad,
                "since": n["opened_ms"].as_u64().map(clock).unwrap_or_default(),
                "children": kids,
            }));
        }
    }
    out
}

fn party_name(p: &Value) -> String {
    match (s(p, "backend"), s(p, "provider")) {
        ("", "") => "协作代理".into(),
        ("", prov) => prov.into(),
        (b, _) => b.into(),
    }
}

#[derive(Default)]
struct TaskDigest {
    title: String,
    from: String,
    to: String,
    stage: &'static str,
    alert: bool,
    detail: String,
    evidence: Vec<String>,
    last_ts: u64,
    last_seq: u64,
}

/// 将 `host.coord/records` 中与当前会话关联的 6 工具协作事件聚合为简洁的内联协作卡（最多 6 张）。
pub fn inline_coord_cards(records: &[Value], conv: &str) -> Vec<Value> {
    if conv.is_empty() || records.is_empty() {
        return Vec::new();
    }
    let mut by_task: BTreeMap<String, TaskDigest> = BTreeMap::new();
    // records 一般按 seq 倒序或正序，按 seq 升序回放以拿到最新状态
    let mut sorted: Vec<&Value> = records.iter().collect();
    sorted.sort_by_key(|e| e["seq"].as_u64().unwrap_or(0));

    // 先找出与当前会话直接关联的全部交办 task_id（无论是派活方还是接活方）
    let mut relevant_tasks: HashSet<String> = HashSet::new();
    for e in &sorted {
        let p = &e["payload"];
        let a = &e["actor"];
        let hits = s(p, "conv") == conv || s(&p["from"], "conv") == conv || s(&p["to"], "conv") == conv || s(a, "conv") == conv;
        if hits {
            let tid = s(e, "task_id");
            if !tid.is_empty() {
                relevant_tasks.insert(tid.to_string());
            }
        }
    }
    if relevant_tasks.is_empty() {
        return Vec::new();
    }

    for e in sorted {
        let kind = s(e, "kind");
        if !matches!(
            kind,
            "task_sent" | "task_delivered" | "task_working" | "task_progress" | "task_returned" | "task_failed"
        ) {
            continue;
        }
        let task_id = s(e, "task_id");
        if task_id.is_empty() || !relevant_tasks.contains(task_id) {
            continue;
        }
        let p = &e["payload"];
        let d = by_task.entry(task_id.to_string()).or_default();
        d.last_ts = e["ts_ms"].as_u64().unwrap_or(d.last_ts);
        d.last_seq = e["seq"].as_u64().unwrap_or(d.last_seq);
        match kind {
            "task_sent" => {
                if !s(p, "title").is_empty() {
                    d.title = cut(s(p, "title"), 80);
                }
                d.from = party_name(&p["from"]);
                d.to = party_name(&p["to"]);
                d.stage = "已派活";
                d.alert = false;
                if !s(p, "body").is_empty() && d.detail.is_empty() {
                    d.detail = cut(s(p, "body"), 240);
                }
            }
            "task_delivered" => {
                d.stage = if p["queued"] == true { "已送达（排队中）" } else { "已送达" };
            }
            "task_working" => {
                d.stage = "协作开工中";
            }
            "task_progress" => {
                d.stage = "协作进展";
                if !s(p, "text").is_empty() {
                    d.detail = cut(s(p, "text"), 360);
                }
            }
            "task_returned" => {
                d.stage = "已交回结果";
                d.alert = false;
                if !s(p, "text").is_empty() {
                    d.detail = cut(s(p, "text"), 480);
                }
                d.evidence = p["evidence"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(4)
                    .map(|x| cut(x, 120))
                    .collect();
            }
            "task_failed" => {
                d.stage = match s(p, "why") {
                    "escalated" => "协作上报做不了",
                    "session_closed" => "协作会话已关闭",
                    "human" => "已放弃协作",
                    _ => "协作未完成",
                };
                d.alert = true;
                if !s(p, "text").is_empty() {
                    d.detail = cut(s(p, "text"), 360);
                }
            }
            _ => {}
        }
    }

    let mut ordered: Vec<(String, TaskDigest)> = by_task.into_iter().collect();
    ordered.sort_by_key(|(_, d)| d.last_seq);
    if ordered.len() > 6 {
        let keep = ordered.len() - 6;
        ordered.drain(..keep);
    }

    ordered
        .into_iter()
        .map(|(task_id, d)| {
            let mut kids = Vec::new();
            let route = match (d.from.is_empty(), d.to.is_empty()) {
                (false, false) => format!("{} → {} · {}", d.from, d.to, d.stage),
                _ => d.stage.to_string(),
            };
            kids.push(json!({"type": "text", "style": "small", "shade": "faint", "text": format!("交办 {task_id} · {route}")}));
            if !d.title.is_empty() {
                kids.push(json!({"type": "text", "style": "strong", "text": d.title}));
            }
            if !d.detail.is_empty() {
                kids.push(json!({"type": "text", "style": "read", "text": d.detail}));
            }
            for ev in d.evidence {
                kids.push(json!({"type": "text", "style": "code", "text": format!("依据：{ev}")}));
            }
            json!({
                "type": "card",
                "key": format!("in-coord/{task_id}"),
                "label": "对话:协作进展",
                "text": format!("多代理协作 · {}", d.stage),
                "alert": d.alert,
                "since": if d.last_ts > 0 { clock(d.last_ts) } else { String::new() },
                "children": kids,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_need(req: &str, kind: &str, conv: &str) -> Value {
        json!({
            "req_id": req,
            "kind": kind,
            "provider": "finyard.acp",
            "provider_gen": 5,
            "agent_gen": 2,
            "conv": conv,
            "title": format!("标题-{req}"),
            "text": format!("正文-{req}"),
            "options": ["允许", "拒绝"],
            "state": "open",
            "opened_ms": 1_700_000_000_000u64,
            "agent": "pi-acp",
            "task_id": "t1",
            "task_title": "修复单测"
        })
    }

    #[test]
    fn inline_need_cards_cover_all_four_kinds_and_filter_by_conv() {
        let mut anomaly = mk_need("n4", "anomaly", "c1");
        anomaly["anomaly"] = json!("undelivered");
        let needs = vec![
            mk_need("n-other", "permit", "c2"),
            mk_need("n2", "question", "c1"),
            anomaly,
            mk_need("n3", "approval", "c1"),
            mk_need("n1", "permit", "c1"),
        ];
        let cards = inline_need_cards(&needs, &HashMap::new(), "finyard.acp", "c1");
        let keys: Vec<&str> = cards.iter().map(|c| s(c, "key")).collect();
        assert_eq!(keys, ["in-need/n1", "in-need/n2", "in-need/n3", "in-need/n4"]);
        assert_eq!(cards[0]["label"], "对话:内联要权限");
        assert_eq!(cards[1]["label"], "对话:内联问你");
        assert_eq!(cards[2]["label"], "对话:内联请批准");
        assert_eq!(cards[3]["label"], "对话:内联异常");
        assert_eq!(cards[3]["alert"], true);
        assert!(has_managed_permit(&needs, "finyard.acp", "c1"));
        assert!(!has_managed_permit(&needs, "finyard.acp", "c3"));
    }

    #[test]
    fn failed_delivery_preserves_card_with_chinese_retry_hint_and_exact_binding() {
        let mut need = mk_need("n1", "permit", "c1");
        let args = answer_args(&need, 0, "请只跑单元测试");
        assert_eq!(
            args,
            json!({
                "provider_gen": 5,
                "agent_gen": 2,
                "conv": "c1",
                "req_id": "n1",
                "choice": 0,
                "note": "请只跑单元测试"
            })
        );

        // 初次答复失败 -> 保留卡片、全部选项仍可重试并带中文错误提示
        let mut acts = HashMap::new();
        acts.insert("n1".to_string(), InlineAct::Failed("提供方超时".into()));
        let cards = inline_need_cards(std::slice::from_ref(&need), &acts, "finyard.acp", "c1");
        let dump = serde_json::to_string(&cards[0]).unwrap();
        assert!(dump.contains("提供方超时") && dump.contains("重试"));

        // 已记录答案但未送达 -> 原选项变为「再送一次」且保持可点
        need["choice"] = json!(1);
        need["error"] = json!("提供方重启中");
        let cards2 = inline_need_cards(&[need], &HashMap::new(), "finyard.acp", "c1");
        let dump2 = serde_json::to_string(&cards2[0]).unwrap();
        assert!(dump2.contains("再送一次") && dump2.contains("提供方重启中"));
    }

    #[test]
    fn inline_coord_cards_aggregate_six_tool_collaboration_progress() {
        let records = vec![
            json!({
                "seq": 1,
                "ts_ms": 1_700_000_000_000u64,
                "kind": "task_sent",
                "task_id": "t9",
                "actor": {"kind": "agent", "plugin": "finyard.acp", "conv": "c1"},
                "payload": {
                    "title": "重构侧栏树",
                    "body": "去掉旧详情栏",
                    "from": {"provider": "finyard.acp", "backend": "pi-acp", "conv": "c1"},
                    "to": {"provider": "finyard.acp", "backend": "codex-acp", "conv": "c2"}
                }
            }),
            json!({
                "seq": 2,
                "ts_ms": 1_700_000_005_000u64,
                "kind": "task_progress",
                "task_id": "t9",
                "actor": {"kind": "agent", "plugin": "finyard.acp", "conv": "c2"},
                "payload": {"conv": "c2", "text": "已完成 5 态圆点映射"}
            }),
            json!({
                "seq": 3,
                "ts_ms": 1_700_000_010_000u64,
                "kind": "task_returned",
                "task_id": "t9",
                "actor": {"kind": "agent", "plugin": "finyard.acp", "conv": "c2"},
                "payload": {"conv": "c2", "text": "全部测试通过", "evidence": ["cargo test 44/44"]}
            }),
        ];
        // 对发起方会话 c1 也能关联展示该交办卡
        let cards = inline_coord_cards(&records, "c1");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["key"], "in-coord/t9");
        let dump = serde_json::to_string(&cards[0]).unwrap();
        assert!(dump.contains("pi-acp → codex-acp"));
        assert!(dump.contains("重构侧栏树"));
        assert!(dump.contains("全部测试通过"));
        assert!(dump.contains("cargo test 44/44"));
    }
}
