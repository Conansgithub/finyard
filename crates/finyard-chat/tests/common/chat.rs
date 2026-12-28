//! 对话插件的树、消息流的行，换算成原来那几个属性、那几种行的样子：测试照旧按「第几行、哪种、什么字」看它画了什么。
//! 每一样都是从节点里读的，树里没有的就是没有；节点的类型、`json!` 均从上一层传入。
use super::nodes::{Action, Arg, Kind, Node, Status, Style, Tone};
use super::serde_json::{Value, json};
use std::collections::BTreeMap;

fn all(n: &Node) -> Vec<&Node> {
    std::iter::once(n).chain(n.kids.iter().flat_map(all)).collect()
}

/// 事件的第几个参数，写死在树里的那种。
fn arg(a: &Option<Action>, i: usize) -> Value {
    match a.as_ref().and_then(|a| a.args.get(i)) {
        Some(Arg::Fixed(v)) => v.clone(),
        _ => Value::Null,
    }
}

fn does(n: &Node, name: &str) -> bool {
    n.act.as_ref().is_some_and(|a| a.name == name)
}

/// 会话列表的一行。
fn sess(n: &Node) -> Value {
    if n.kind == Kind::Group {
        return json!({"group": true, "gtext": n.text, "gcount": n.note, "tone": i32::from(n.tone == Tone::Call), "conv": "", "title": ""});
    }
    let status = match n.status {
        Some(Status::Run) => 0,
        Some(Status::Start) => 1,
        Some(Status::Stopped) => 2,
        Some(Status::Ask) => 4,
        Some(Status::Error) => 6,
        _ => 3,
    };
    json!({"group": false, "gtext": "", "gcount": "", "conv": arg(&n.act, 0), "status": status, "title": n.text, "sub": n.sub, "hl": n.hl,
        "bars": n.bars, "since": n.since})
}

/// 一张展开的选择卡片。
fn picks(list: Option<&Node>) -> Value {
    let one = |n: &Node| json!({"value": arg(&n.act, 0), "name": n.text, "desc": n.note, "cur": n.on});
    list.map_or(json!([]), |l| l.kids.iter().map(one).collect())
}

/// 一棵树 → 属性。`mode`：0 会话列表、1 选文件夹、2 对话。不是对话插件的树是空的。
pub fn props(page: &Node) -> BTreeMap<String, Value> {
    let nodes = all(page);
    let by = |l: &str| nodes.iter().find(|n| n.label == l).copied();
    let text = |l: &str| json!(by(l).map_or("", |n| n.text.as_str()));
    let no_arrow = |t: &str| t.trim_end_matches(" ▾").trim_end_matches(" ▴").to_string();
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let mut put = |k: &str, v: Value| drop(out.insert(k.into(), v));
    if let Some(list) = by("会话:列表") {
        put("mode", json!(0));
        put("sessions", list.kids.iter().map(sess).collect());
        put("more", json!(does(list, "load-more")));
        put("sess-top", json!(by("会话:回到最前面").is_some()));
        put("count", text("会话:数"));
        put("today", text("会话:今天"));
    } else if by("对话:选文件夹").is_some() {
        put("mode", json!(1));
        let rows = nodes.iter().filter(|n| does(n, "folder"));
        put("folders", rows.map(|n| json!(n.text)).collect());
    } else if let Some(feed) = by("对话:列表") {
        put("mode", json!(2));
        put("bottom-seq", json!(feed.seq));
        put("title", text("对话:标题"));
        put("meta", text("对话:轮次"));
        put("no-model", json!(by("对话:模型").is_none()));
        put("model", json!(by("对话:模型").map_or(String::new(), |n| no_arrow(&n.text))));
        put("models-open", json!(by("对话:模型卡片").is_some()));
        put("models", picks(by("对话:模型卡片")));
        put("picks", picks(by("对话:选择卡片")));
        let bar = nodes.iter().filter(|n| does(n, "pick-open"));
        put(
            "bar",
            bar.map(|n| json!({"kind": arg(&n.act, 0), "text": no_arrow(&n.text), "open": n.text.ends_with('▴')}))
                .collect(),
        );
        put("older", json!(by("对话:更早的消息").is_some()));
        put("newer", json!(by("对话:回到最新").is_some()));
        put("running", json!(by("对话:打断").is_some()));
        put("can-send", json!(by("对话:发送").is_some_and(|n| n.enabled)));
        let rows = nodes.iter().filter(|n| n.kids.iter().any(|k| does(k, "unqueue")));
        put(
            "queued",
            rows.map(|n| {
                let qid = n.kids.iter().find(|k| does(k, "unqueue")).map_or(Value::Null, |k| arg(&k.act, 0));
                json!({"qid": qid, "preview": n.kids[0].text})
            })
            .collect(),
        );
        put("unsent", text("对话:换回没发出去的"));
        let offer = by("对话:输入框").and_then(|n| n.offer.as_ref());
        put("offer", offer.map_or(Value::Null, |o| json!({"seq": o.seq, "text": o.text})));
    } else {
        return out;
    }
    put("banner", text("对话:横幅"));
    out
}

/// 选择题卡片里的一行。`kind`：0 题目、1 选项、2「自己写」、3「好了」。
fn opt(n: &Node) -> Value {
    let b = n.kids.first().unwrap_or(n);
    let (q, i) = (arg(&b.act, 1), arg(&b.act, 2));
    let kind = match () {
        _ if does(b, "pick-opt") => 1,
        _ if does(b, "write-opt") || n.kind == Kind::Input => 2,
        _ if does(b, "choice-done") => 3,
        _ => 0,
    };
    json!({"kind": kind, "q": q, "i": i, "label": b.text, "picked": b.tone == Tone::Primary})
}

/// 消息流的一行。`kind`：0 你的话、1 回答、2 工具、3 批准卡片、4 选择题卡片、5 一行灰字、6 一轮完了。
/// `card`：0 等你、1 答过了或撤回了。还没成为条目的你的话，`n` 是负的。
pub fn line(row: &Node) -> Value {
    let no = |k: &str| k.trim_start_matches('\0').get(1..).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let pending = row.key.trim_start_matches('\0').starts_with('p');
    let mut l = json!({"kind": 5, "n": if pending { -1 - no(&row.key) } else { no(&row.key) }, "text": row.text, "time": row.since, "blocks": [],
        "tools": [], "open": false, "card": 0, "opts": [], "writing": -1});
    let kind = match row.kind {
        Kind::User => 0,
        Kind::Reply => {
            l["blocks"] = row.kids.iter().map(|k| json!({"text": k.text, "mono": k.style == Style::Code})).collect();
            1
        }
        Kind::Fold => {
            l["open"] = json!(row.on);
            let mut tools: Vec<Value> = vec![];
            for k in &row.kids {
                match (k.label.as_str(), tools.last_mut()) {
                    ("对话:输入", Some(t)) => t["input"] = json!(k.text),
                    ("对话:输出", Some(t)) => t["output"] = json!(k.text),
                    _ => tools.push(json!({"summary": k.text, "input": "", "output": ""})),
                }
            }
            l["tools"] = json!(tools);
            2
        }
        Kind::Card if row.label == "对话:批准卡片" => {
            l["text"] = json!(row.kids[0].text);
            3
        }
        Kind::Card => {
            l["text"] = json!("");
            l["opts"] = row.kids.iter().map(opt).collect();
            let own = row.kids.iter().find(|k| k.kind == Kind::Input);
            if let Some(q) = own.and_then(|k| k.key.rsplit('/').next()).and_then(|q| q.parse::<i64>().ok()) {
                l["writing"] = json!(q);
            }
            4
        }
        Kind::Toolbar => {
            l["text"] = json!(row.kids.get(1).map_or("", |k| k.text.as_str()));
            6
        }
        _ if row.label == "对话:批准过的" => 3,
        _ if row.label == "对话:答过的" => 4,
        _ => 5,
    };
    if matches!(kind, 3 | 4) && row.kind != Kind::Card {
        l["card"] = json!(1);
    }
    l["kind"] = json!(kind);
    l
}
