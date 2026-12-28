//! 声明式界面的树换算成原来那几个属性的样子：测试照旧按「第几行、标题、说明」看插件画了什么。
//! 每一样都是从发出来的树里读的，树里没有的就是没有。
use finyard_plugin::decl::{self, Kind, Node, Status, Tone};
use finyard_plugin::serde_json::{Value, json};
use std::collections::BTreeMap;

/// 主程序收下的样子。有一处降级了就算没过。
pub fn accept(root: &Value) -> Result<Node, String> {
    let (n, bad) = decl::parse(root)?;
    if bad.is_empty() { Ok(n) } else { Err(format!("{bad:?}")) }
}

pub fn all(n: &Node) -> Vec<&Node> {
    std::iter::once(n).chain(n.kids.iter().flat_map(all)).collect()
}

/// 事件的第几个参数，写死在树里的那种。
fn arg(a: &Option<decl::Action>, i: usize) -> Value {
    match a.as_ref().and_then(|a| a.args.get(i)) {
        Some(decl::Arg::Fixed(v)) => v.clone(),
        _ => Value::Null,
    }
}

fn status(s: Option<Status>) -> i64 {
    match s {
        Some(Status::Run) => 0,
        Some(Status::Start) => 1,
        Some(Status::Stopped) => 2,
        Some(Status::Ask) => 4,
        Some(Status::Error) => 6,
        _ => 3,
    }
}

/// 列表里的组名和行。
fn rows(list: &Node) -> Value {
    let one = |n: &Node| match n.kind {
        Kind::Group => {
            let tone = [Tone::Plain, Tone::Call, Tone::Alert].iter().position(|t| *t == n.tone);
            json!({"group": true, "gtext": n.text, "gcount": n.note, "tone": tone, "key": "", "title": "", "sel": false})
        }
        _ => json!({"group": false, "gtext": "", "key": arg(&n.act, 0), "status": status(n.status), "title": n.text, "note": n.note,
            "sub": n.sub, "hl": n.hl, "since": n.since, "button": n.button, "sel": n.on}),
    };
    list.kids.iter().map(one).collect()
}

/// 待处理的一张卡片。
fn card(n: &Node) -> Value {
    let nodes = all(n);
    let text = |label: &str| nodes.iter().find(|x| x.label == label).map_or("", |x| x.text.as_str());
    let opts: Vec<Value> = nodes
        .iter()
        .filter(|x| x.kind == Kind::Button)
        .map(|b| {
            // 一个选项一行时，字在按钮的读屏名里
            let t = if b.text == "选这个" { &b.label } else { &b.text };
            json!({"i": arg(&b.act, 1), "text": t, "on": b.enabled})
        })
        .collect();
    json!({"group": false, "req": n.value, "head": n.text, "title": text("待处理:说明"), "text": text("待处理:详细"),
        "from": text("待处理:来源"), "note": text("待处理:进度"), "since": n.since, "opts": opts, "alert": n.tone == Tone::Alert})
}

/// 一棵树 → 属性。`ui` 是整棵树自己。
pub fn props(root: &Value) -> Result<BTreeMap<String, Value>, String> {
    let page = accept(root)?;
    let nodes = all(&page);
    let by_label = |l: &str| nodes.iter().find(|n| n.label == l).copied();
    let text = |l: &str| by_label(l).map_or("", |n| n.text.as_str());
    let mut out = BTreeMap::from([("ui".to_string(), root.clone())]);
    let mut put = |k: &str, v: Value| out.insert(k.into(), v);
    let head = nodes.iter().find(|n| n.kind == Kind::Header && n.text == "待处理");
    if let Some(head) = head {
        put("badge", json!(head.note));
        put("banner", json!(text("待处理:横幅")));
        put("tail", json!(text("待处理:尾注")));
        let items = by_label("待处理:列表").map_or(&[][..], |l| &l.kids);
        let needs = items.iter().map(|n| match n.kind {
            Kind::Group => json!({"group": true, "gtext": n.text, "gcount": n.note}),
            _ => card(n),
        });
        put("needs", needs.collect());
        put("recs", by_label("记录:列表").map_or(json!([]), rows));
    }
    if let Some(list) = by_label("工作区:列表") {
        put("rows", rows(list));
        put("counts", json!(text("工作区:数")));
        put("banner", json!(text("工作区:提醒")));
        let on = |t: &str| nodes.iter().any(|n| n.kind == Kind::Button && n.text == t && n.tone == Tone::Primary);
        put("tab", json!(i32::from(on("工作区"))));
        let acts: Vec<Value> = nodes
            .iter()
            .filter(|n| n.act.as_ref().is_some_and(|a| a.name == "act"))
            .map(|n| json!({"key": arg(&n.act, 0), "text": n.text, "kind": i32::from(n.tone == Tone::Primary)}))
            .collect();
        let kvs: Vec<Value> = nodes
            .iter()
            .filter(|n| n.kind == Kind::Kv)
            .map(|n| json!({"k": n.text, "v": n.value}))
            .collect();
        put(
            "d",
            json!({"has": by_label("详情:名字").is_some(), "name": text("详情:名字"), "meta": text("详情:状态"), "kvs": kvs, "acts": acts,
                "here": by_label("详情:会话").map_or(json!([]), rows)}),
        );
        let note = by_label("新建:说明");
        let (said, bad) = note.map_or(("", false), |n| (n.text.as_str(), n.bold));
        put(
            "form",
            json!({"open": note.is_some(), "busy": said == "在建…" && !bad, "err": if bad { said } else { "" },
                "path": if bad { "" } else { said.strip_prefix("建在 ").unwrap_or("") },
                "repos": by_label("新建:仓库").map_or(json!([]), |l| l.kids.iter().map(|n| json!({"key": arg(&n.act, 0), "text": n.text, "on": n.on})).collect())}),
        );
    }
    out.extend(super::chat::props(&page));
    Ok(out)
}
