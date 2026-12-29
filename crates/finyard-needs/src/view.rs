//! 待处理卡片和记录行长什么样：核心给的 JSON 进，界面要的 JSON 出。

use finyard_plugin::serde_json::{Value, json};
use std::collections::HashMap;

/// 按钮排成一行最多多宽（逻辑像素），超了就一个选项一行。分区最窄 360，去掉两边留白剩这么多。
const ROW_WIDTH: usize = 300;
/// 记录一行里的字、点开以后的字最多多少个。
const SUB_CHARS: usize = 120;
const FULL_CHARS: usize = 4000;

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn local(secs: i64) -> Option<libc::tm> {
    // SAFETY: localtime_r 只写我们给的 tm。
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t: libc::time_t = secs;
        (!libc::localtime_r(&t, &mut tm).is_null()).then_some(tm)
    }
}

/// 本地钟点：今天的「10:41」，别的日子「11-13 10:41」。
pub fn clock(ms: u64) -> String {
    let (t, today) = (local((ms / 1000) as i64), local((now_ms() / 1000) as i64));
    match t {
        Some(t) if today.is_some_and(|d| (d.tm_year, d.tm_yday) == (t.tm_year, t.tm_yday)) => {
            format!("{:02}:{:02}", t.tm_hour, t.tm_min)
        }
        Some(t) => format!("{:02}-{:02} {:02}:{:02}", t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min),
        None => String::new(),
    }
}

/// 记录从什么时候看起：0 今天零点（本地）、1 往前 7 天、别的不限。
pub fn since(period: i64) -> Option<u64> {
    let now = now_ms();
    match period {
        0 => {
            let t = local((now / 1000) as i64)?;
            let into = (t.tm_hour as u64 * 3600 + t.tm_min as u64 * 60 + t.tm_sec as u64) * 1000 + now % 1000;
            Some(now - into)
        }
        1 => Some(now.saturating_sub(7 * 86_400_000)),
        _ => None,
    }
}

/// 截到 `max` 个字，截了的加「…」。
fn cut(t: &str, max: usize) -> String {
    match t.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &t[..i]),
        None => t.to_string(),
    }
}

/// 会话号一般是一长串，给人看头 8 个字。
pub fn short(conv: &str) -> String {
    cut(conv, 8)
}

// ───────────────────────────── 待处理

/// 点了一个选项以后、核心的列表还没跟上以前，这一件显示成什么。
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// 发给核心了，还没回
    Sending,
    /// 核心收下了，等新的列表
    Sent,
    /// 核心没收，原因
    Failed(String),
}

/// 四组的先后、组名。
const GROUPS: [(&str, &str); 4] = [("permit", "要权限"), ("question", "问你"), ("approval", "请你批准"), ("anomaly", "异常")];

/// 卡片头上那几个字。
fn card_title(n: &Value) -> &'static str {
    match (s(n, "kind"), s(n, "anomaly")) {
        ("permit", _) => "代理要用一个工具",
        ("question", _) => "代理有事问你",
        ("approval", _) => "代理请求批准",
        (_, "undelivered") => "没送达",
        (_, "unclosed_turn") => "没有下文",
        (_, "timeout") => "到点了还没交回",
        (_, "stuck") => "很久没动静",
        (_, "exited") => "代理自己退了",
        (_, "limit") => "到上限了，停在这里",
        (_, "escalated") => "代理说做不了",
        _ => "异常",
    }
}

/// 从哪来的：代理名，加上哪件交办（没有交办的写哪个会话）。
fn from_line(n: &Value) -> String {
    let who = match s(n, "agent") {
        "" => s(n, "provider"),
        a => a,
    };
    match (s(n, "task_id"), s(n, "task_title")) {
        ("", _) => format!("{who} · 会话 {}", short(s(n, "conv"))),
        (id, "") => format!("{who} · 交办 {id}"),
        (id, t) => format!("{who} · 交办 {id}「{}」", cut(t, 40)),
    }
}

/// 卡片下面那一句（`bad` 是出了问题）、哪些选项能点、哪一个的字换成「再送一次」。
fn status(n: &Value, act: Option<&Act>) -> (String, bool, Vec<bool>, Option<usize>) {
    let opts = n["options"].as_array().map_or(0, Vec::len);
    let (all, none) = (vec![true; opts], vec![false; opts]);
    let picked = n["choice"].as_u64().map(|c| c as usize).filter(|c| *c < opts);
    match act {
        Some(Act::Sending | Act::Sent) => return ("记下了，正在送过去".into(), false, none, None),
        Some(Act::Failed(why)) if picked.is_none() => return (format!("没答成：{why}。可以再点一次"), true, all, None),
        _ => {}
    }
    let Some(c) = picked else {
        return (String::new(), false, all, None);
    };
    let name = n["options"][c].as_str().unwrap_or("");
    // 答过了：选项不能改，没送到的只能把同一个再送一次
    match (n["held"] == true, s(n, "error"), act) {
        (true, why, _) => (format!("选了「{name}」，先压着没送：{why}"), false, none, None),
        // 这一次重送的失败比单子里记着的旧原因新
        (_, _, Some(Act::Failed(why))) => (format!("选了「{name}」，重送没成：{why}"), true, only(opts, c), Some(c)),
        (_, "", _) => (format!("选了「{name}」，正在送过去"), false, none, None),
        (_, why, _) => (format!("选了「{name}」，还没送到：{why}"), true, only(opts, c), Some(c)),
    }
}

fn only(n: usize, i: usize) -> Vec<bool> {
    (0..n).map(|k| k == i).collect()
}

/// 按钮大概多宽：汉字 13、别的 8，加两边的留白和间距。
fn width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 8 } else { 13 }).sum::<usize>() + 34
}

/// 待处理页的行：四组，每组一行组名，下面一件一张卡片。没有的组不画。
pub fn need_rows(list: &[Value], acts: &HashMap<String, Act>) -> Vec<Value> {
    let mut out = vec![];
    for (kind, gtext) in GROUPS {
        let items: Vec<&Value> = list.iter().filter(|n| s(n, "kind") == kind).collect();
        if items.is_empty() {
            continue;
        }
        let bad = kind == "anomaly";
        out.push(
            json!({"group": true, "gtext": gtext, "gcount": items.len().to_string(), "alert": bad, "req": "", "head": "", "title": "",
            "text": "", "from": "", "since": "", "opts": [], "stack": false, "input": false, "note": "", "bad": false}),
        );
        for n in items {
            let req = s(n, "req_id");
            let (note, failed, on, again) = status(n, acts.get(req));
            let names: Vec<&str> = n["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let opts: Vec<Value> = names
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    // 提问的几个选项不分轻重，都是普通按钮；别的头一个上颜色
                    let tone = if i > 0 || kind == "question" { 0 } else { 1 + i32::from(bad) };
                    let text = if again == Some(i) { "再送一次" } else { t };
                    json!({"i": i, "text": text, "tone": tone, "on": on.get(i) == Some(&true)})
                })
                .collect();
            out.push(json!({"group": false, "gtext": "", "gcount": "", "alert": bad, "req": req,
                "head": card_title(n), "title": s(n, "title"), "text": s(n, "text"), "from": from_line(n),
                "since": n["opened_ms"].as_u64().map(clock).unwrap_or_default(),
                "opts": opts, "stack": names.iter().map(|t| width(t)).sum::<usize>() > ROW_WIDTH,
                // 能不能另外写一句：核心原样转给代理。异常是核心自己办的，答过的不能再改
                "input": !bad && n["choice"].is_null(), "note": note, "bad": failed}));
        }
    }
    out
}

/// 回答一件待处理的参数：`(provider_gen, agent_gen, conv, req_id)` 照这一件里的原样带回。
pub fn answer_args(n: &Value, choice: u64) -> Value {
    let mut a = json!({"provider_gen": n["provider_gen"], "conv": n["conv"], "req_id": n["req_id"], "choice": choice});
    if !n["agent_gen"].is_null() {
        a["agent_gen"] = n["agent_gen"].clone();
    }
    a
}

/// 没答就撤了的、答了没用上的：告诉人一声。返回（要不要紧，正文）。
pub fn dropped_text(d: &[Value]) -> Option<(bool, String)> {
    let first = d.iter().find(|x| x["answered"] == true).or(d.first())?;
    let answered = first["answered"] == true;
    let what = if answered { "你答过，但没能送到" } else { "不用答了" };
    let more = if d.len() > 1 {
        format!("（一共 {} 件）", d.len())
    } else {
        String::new()
    };
    Some((answered, format!("「{}」{what}：{}{more}", cut(s(first, "title"), 60), s(first, "reason"))))
}

// ───────────────────────────── 记录

/// 记录页的一行。只留界面用得上的，不把整条事件留在内存里。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rec {
    pub seq: u64,
    pub since: String,
    /// 0 在跑、1 刚发出、2 平常、3 做完、4 等人、6 出错（和元件库的状态记号一样）
    pub status: i32,
    pub title: String,
    pub sub: String,
    pub full: String,
    pub task: String,
    pub conv: String,
    pub agent: String,
}

/// 一头叫什么：外部代理的名字，没有就写提供方。
fn party(p: &Value) -> String {
    match (s(p, "backend"), s(p, "provider")) {
        ("", "") => "人".into(),
        ("", p) => p.into(),
        (b, _) => b.into(),
    }
}

/// 一条事件变成一行。
pub fn rec(e: &Value) -> Rec {
    let (p, a) = (&e["payload"], &e["actor"]);
    let need = &p["need"];
    let mut full = s(p, "text").to_string();
    let (status, title) = match s(e, "kind") {
        "task_sent" => {
            full = s(p, "body").to_string();
            (1, format!("{} 交办给 {}：{}", party(&p["from"]), party(&p["to"]), s(p, "title")))
        }
        "task_delivered" => (2, if p["queued"] == true { "交办送达，排着队" } else { "交办送达" }.into()),
        "task_working" => (0, "开工".into()),
        "task_returned" => {
            for ev in p["evidence"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                full += &format!("\n依据：{ev}");
            }
            (3, "交回结果".into())
        }
        "task_failed" => {
            let title = match s(p, "why") {
                "escalated" => "没做成：上报做不了",
                "session_closed" => "没做成：会话没了",
                "human" => "不做了",
                _ => "没做成",
            };
            (6, title.into())
        }
        "task_progress" => (2, "进展".into()),
        "task_replied" => (2, "下文送到交办的一方".into()),
        "need_opened" => {
            full = s(need, "text").to_string();
            (
                if s(need, "kind") == "anomaly" { 6 } else { 4 },
                format!("{}：{}", card_title(need), s(need, "title")),
            )
        }
        "need_answered" => {
            full = s(p, "note").to_string();
            (3, format!("人选了「{}」：{}", s(p, "option"), s(p, "title")))
        }
        // 异常由核心当场办完，没有送这一步
        "need_closed" => (2, if s(a, "kind") == "core" { "了结了" } else { "回答送到了" }.into()),
        "need_withdrawn" => {
            full = s(p, "reason").to_string();
            (2, "待处理撤了".into())
        }
        "session_opened" => {
            full = s(p, "cwd").to_string();
            (2, "会话接上协调".into())
        }
        "session_closed" => (2, "会话没了".into()),
        "turn_ended" => {
            full = s(p, "result").to_string();
            (2, "一轮结束".into())
        }
        k => (2, k.to_string()),
    };
    let first = |k: &str, list: &[&Value]| list.iter().map(|v| s(v, k)).find(|x| !x.is_empty()).unwrap_or("").to_string();
    // 哪个会话、哪个代理：交办看接活的一方，别的看内容里写的，再看是谁干的
    let conv = first("conv", &[p, need, &p["to"], a]);
    let agent = match first("backend", &[p, &p["to"]]) {
        b if b.is_empty() => first("provider", &[p, need, &p["to"], &json!({"provider": a["plugin"]})]),
        b => b,
    };
    let task = s(e, "task_id").to_string();
    let who = match s(a, "kind") {
        "core" => "主程序",
        "human" => "人",
        _ => agent.as_str(),
    };
    let line = full.split_whitespace().collect::<Vec<_>>().join(" ");
    let sub = [task.as_str(), who, &line]
        .iter()
        .filter(|x| !x.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ");
    Rec {
        seq: e["seq"].as_u64().unwrap_or(0),
        since: e["ts_ms"].as_u64().map(clock).unwrap_or_default(),
        status,
        title: cut(&title.split_whitespace().collect::<Vec<_>>().join(" "), SUB_CHARS),
        sub: cut(&sub, SUB_CHARS),
        full: cut(&full, FULL_CHARS),
        task,
        conv,
        agent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(req: &str, kind: &str) -> Value {
        json!({"req_id": req, "kind": kind, "provider": "finyard.acp", "provider_gen": 3, "conv": "0123456789ab", "title": "要跑 cargo test",
            "text": "全文", "options": ["允许", "拒绝"], "state": "open", "opened_ms": 1, "agent": "agy", "task_id": "t7", "task_title": "跑测试"})
    }

    fn row<'a>(rows: &'a [Value], req: &str) -> &'a Value {
        rows.iter().find(|r| r["req"] == req).unwrap()
    }

    fn on(r: &Value) -> Vec<bool> {
        r["opts"].as_array().unwrap().iter().map(|o| o["on"].as_bool().unwrap()).collect()
    }

    /// 四组按「要权限、问你、请你批准、异常」排，组里按来的先后；没有的组不画；来源写清代理和交办。
    #[test]
    fn groups_in_order() {
        let mut a = need("n4", "anomaly");
        a["anomaly"] = json!("undelivered");
        let mut q = need("n1", "question");
        (q["task_id"], q["task_title"]) = (Value::Null, Value::Null);
        let rows = need_rows(&[q, a, need("n2", "permit"), need("n3", "permit")], &HashMap::new());
        let seen: Vec<&str> = rows.iter().map(|r| if r["group"] == true { s(r, "gtext") } else { s(r, "req") }).collect();
        assert_eq!(seen, ["要权限", "n2", "n3", "问你", "n1", "异常", "n4"]);
        assert_eq!(rows[0]["gcount"], "2");
        assert_eq!(row(&rows, "n2")["from"], "agy · 交办 t7「跑测试」");
        assert_eq!(row(&rows, "n1")["from"], "agy · 会话 01234567…");
        assert_eq!((&row(&rows, "n4")["alert"], &row(&rows, "n4")["head"]), (&json!(true), &json!("没送达")));
        let tones = |r: &Value| r["opts"].as_array().unwrap().iter().map(|o| o["tone"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            [tones(row(&rows, "n2")), tones(row(&rows, "n1")), tones(row(&rows, "n4"))],
            [[1, 0], [0, 0], [2, 0]]
        );
        assert!(need_rows(&[], &HashMap::new()).is_empty());
    }

    /// 点了以后：发着的都不能点；没答成的能重来；答过没送到的只剩同一个选项、变成「再送一次」；被上限压着的不能点。
    #[test]
    fn answer_states() {
        let show = |n: &Value, act: Option<Act>| {
            let acts = act.into_iter().map(|a| ("n1".to_string(), a)).collect();
            row(&need_rows(std::slice::from_ref(n), &acts), "n1").clone()
        };
        let open = need("n1", "permit");
        assert_eq!((on(&show(&open, None)), &show(&open, None)["note"]), (vec![true, true], &json!("")));
        assert_eq!(on(&show(&open, Some(Act::Sending))), [false, false]);
        let r = show(&open, Some(Act::Failed("写不进事件流".into())));
        assert_eq!((on(&r), &r["bad"]), (vec![true, true], &json!(true)));
        assert!(s(&r, "note").contains("写不进事件流"));

        let mut done = open.clone();
        done["state"] = json!("answered");
        done["choice"] = json!(1);
        done["sending"] = json!(true);
        let r = show(&done, None);
        assert_eq!((on(&r), &r["bad"]), (vec![false, false], &json!(false)));
        done["error"] = json!("提供方没在跑");
        let r = show(&done, None);
        assert_eq!(
            (on(&r), &r["bad"], &r["opts"][1]["text"]),
            (vec![false, true], &json!(true), &json!("再送一次"))
        );
        assert!(s(&r, "note").contains("拒绝") && s(&r, "note").contains("提供方没在跑"));
        assert_eq!(r["opts"][0]["text"], "允许");
        assert_eq!(on(&show(&done, Some(Act::Sending))), [false, false]);
        // 重送自己又没成：说的是这一次的原因，不是单子里记着的旧的
        let r = show(&done, Some(Act::Failed("主程序没回话".into())));
        assert!(s(&r, "note").contains("主程序没回话") && !s(&r, "note").contains("提供方没在跑"));
        assert_eq!(on(&r), [false, true]);
        done["held"] = json!(true);
        assert_eq!(on(&show(&done, None)), [false, false]);
    }

    /// 选项放不进一行就一个一行。
    #[test]
    fn long_options_stack() {
        let mut n = need("n1", "question");
        assert_eq!(row(&need_rows(&[n.clone()], &HashMap::new()), "n1")["stack"], false);
        n["options"] = json!(["先把老接口留着，等两边都接上了再删", "直接删"]);
        assert_eq!(row(&need_rows(&[n], &HashMap::new()), "n1")["stack"], true);
    }

    /// 回答带回的绑定和这一件上的一样；没有 `agent_gen` 的不写。
    #[test]
    fn answers_carry_the_binding() {
        let mut n = need("n1", "permit");
        n["agent_gen"] = json!(2);
        let a = answer_args(&n, 1);
        assert_eq!(
            a,
            json!({"provider_gen": 3, "agent_gen": 2, "conv": "0123456789ab", "req_id": "n1", "choice": 1})
        );
        let ok = finyard_core::coord::need::Answer::from_args(&a).unwrap();
        assert_eq!((ok.agent_gen, ok.choice), (Some(2), 1));
        assert!(answer_args(&need("n1", "question"), 0).get("agent_gen").is_none());
    }

    #[test]
    fn dropped_notices() {
        let d = |t: &str, answered: bool| json!({"req_id": "n1", "title": t, "answered": answered, "reason": "代理重启了"});
        assert_eq!(dropped_text(&[]), None);
        assert_eq!(dropped_text(&[d("甲", false)]), Some((false, "「甲」不用答了：代理重启了".into())));
        // 答过的先说
        assert_eq!(
            dropped_text(&[d("甲", false), d("乙", true)]),
            Some((true, "「乙」你答过，但没能送到：代理重启了（一共 2 件）".into()))
        );
    }

    /// 核心的每一种事件都有自己的中文名；筛选要用的交办号、会话、代理都取得到。
    #[test]
    fn every_event_kind_reads_well() {
        let ev = |kind: &str, payload: Value| json!({"seq": 9, "ts_ms": 1, "kind": kind, "task_id": "t7", "actor": {"kind": "agent", "plugin": "finyard.acp", "provider_gen": 3, "conv": "c1"}, "payload": payload});
        for k in [
            "task_sent",
            "task_delivered",
            "task_working",
            "task_returned",
            "task_failed",
            "task_progress",
            "task_replied",
            "need_opened",
            "need_answered",
            "need_closed",
            "need_withdrawn",
            "session_opened",
            "session_closed",
            "turn_ended",
        ] {
            // 名字和核心的对得上
            assert!(serde_json::from_value::<finyard_core::coord::event::Kind>(json!(k)).is_ok(), "{k}");
            let r = rec(&ev(k, json!({})));
            assert!(!r.title.contains('_') && !r.title.is_empty(), "{k} {r:?}");
            assert_eq!(
                (r.seq, r.task.as_str(), r.conv.as_str(), r.agent.as_str()),
                (9, "t7", "c1", "finyard.acp"),
                "{k}"
            );
        }
        let r = rec(&ev(
            "task_sent",
            json!({"title": "跑\n测试", "body": "背景", "from": {"provider": "finyard.acp", "backend": "freehand"},
            "to": {"provider": "finyard.acp", "conv": "c2", "backend": "agy"}}),
        ));
        assert_eq!(
            (r.title.as_str(), r.conv.as_str(), r.agent.as_str()),
            ("freehand 交办给 agy：跑 测试", "c2", "agy")
        );
        assert_eq!(r.sub, "t7 · agy · 背景");
        let r = rec(&ev("task_returned", json!({"text": "过了", "evidence": ["日志第 3 行"]})));
        assert_eq!((r.status, r.full.as_str()), (3, "过了\n依据：日志第 3 行"));
        // 只有点开的那一行带全文
        let (shut, open) = (crate::ui::rec_items(&r, false), crate::ui::rec_items(&r, true));
        assert_eq!((shut.len(), &open[1]["children"][0]["text"]), (1, &json!(r.full)));
        let r = rec(&ev("task_progress", json!({"text": "字".repeat(20_000)})));
        assert!(r.full.chars().count() == FULL_CHARS + 1 && r.sub.chars().count() == SUB_CHARS + 1);
    }

    #[test]
    fn periods() {
        let now = now_ms();
        let today = since(0).unwrap();
        assert!(today <= now && now - today < 25 * 3_600_000);
        assert!(clock(today).ends_with("00:00") || clock(today).ends_with("01:00"), "{}", clock(today));
        assert!(since(1).unwrap() < today && since(2).is_none());
    }
}
