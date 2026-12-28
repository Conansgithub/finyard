//! 待处理插件的界面：把 `view` 算好的行拼成一棵树（声明式界面，见 `docs/decl-ui.md`）。

use crate::view::{Rec, s, short};
use finyard_plugin::decl;
use finyard_plugin::serde_json::{Value, json};

/// 卡片一共最多用多少个节点，给标题、按钮那些留一点。放不下的不画，下面写还有几件。
const CARD_NODES: usize = decl::MAX_NODES - 20;
/// [`Rec::status`] 对应的状态记号。
const STATUS: [&str; 7] = ["run", "start", "stopped", "done", "ask", "stopped", "error"];

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

fn button(text: &str, action: Value) -> Value {
    json!({"type": "button", "text": text, "action": action})
}

/// 几个里选一个的按钮：选中的是墨块。
fn tab(text: &str, on: bool, action: Value) -> Value {
    json!({"type": "button", "text": text, "tone": if on { "primary" } else { "plain" }, "action": action})
}

/// 顶上：连不上的原因、标题、几件等着、两页。`count` 是 0 时没有徽标；在记录那一页也看得见。
pub fn head(banner: &str, count: u64, records: bool) -> Vec<Value> {
    let mut out = vec![];
    if !banner.is_empty() {
        out.push(json!({"type": "banner", "text": banner, "label": "待处理:横幅"}));
    }
    out.push(
        json!({"type": "header", "text": "待处理", "badge": if count == 0 { String::new() } else { count.to_string() }, "label": "待处理:件数",
            "children": [tab("等你定", !records, act("tab", json!([0]))), tab("记录", records, act("tab", json!([1])))]}),
    );
    out.push(json!({"type": "divider"}));
    out
}

/// 待处理那一页。`rows` 是 [`crate::view::need_rows`] 给的；`tail` 按还有几件没画出来写下面那一句。
pub fn needs(rows: &[Value], tail: impl FnOnce(u64) -> String) -> Vec<Value> {
    let (mut items, mut used, mut hidden) = (vec![], 0, 0);
    for r in rows {
        let item = if r["group"] == true {
            json!({"type": "group", "key": format!("g/{}", s(r, "gtext")), "text": r["gtext"], "count": r["gcount"], "tone": tone(r)})
        } else {
            card(r)
        };
        used += decl::count(&item);
        if used <= CARD_NODES {
            items.push(item);
        } else if r["group"] != true {
            hidden += 1;
        }
    }
    let mut out = vec![];
    if !items.is_empty() {
        out.push(json!({"type": "list", "key": "needs", "label": "待处理:列表", "children": items}));
    }
    let tail = tail(hidden);
    if !tail.is_empty() {
        out.push(json!({"type": "text", "text": tail, "shade": "faint", "label": "待处理:尾注"}));
    }
    out
}

fn tone(r: &Value) -> &'static str {
    if r["alert"] == true { "alert" } else { "call" }
}

fn card(r: &Value) -> Value {
    let req = s(r, "req");
    let opts = r["opts"].as_array().map_or(&[][..], Vec::as_slice);
    let note = format!("note/{req}");
    let mut kids = vec![json!({"type": "text", "text": r["title"], "style": "read", "bold": true, "label": "待处理:说明"})];
    if !s(r, "text").is_empty() {
        kids.push(json!({"type": "text", "text": r["text"], "shade": "dim", "label": "待处理:详细"}));
    }
    kids.push(json!({"type": "text", "text": r["from"], "style": "small", "shade": "faint", "label": "待处理:来源"}));
    if r["input"] == true {
        kids.push(
            json!({"type": "input", "key": note, "placeholder": "补一句话（可以不写），跟选项一起送过去", "label": "待处理:补充说明",
            "enabled": opts.iter().any(|o| o["on"] == true)}),
        );
    }
    let pick = |o: &Value, text: &str| {
        let mut args = json!([req, o["i"]]);
        if r["input"] == true {
            args.as_array_mut().expect("刚写的数组").push(json!({"input": note}));
        }
        let tone = match o["tone"].as_i64() {
            Some(1) => "call",
            Some(2) => "alert",
            _ => "plain",
        };
        json!({"type": "button", "text": text, "label": o["text"], "tone": tone, "enabled": o["on"], "action": act("answer", args)})
    };
    if r["stack"] == true {
        // 一行放不下：一个选项一行，字写在按钮旁边，能换行
        kids.extend(opts.iter().map(|o| {
            json!({"type": "toolbar", "children": [pick(o, "选这个"),
                {"type": "text", "text": o["text"], "lines": 0, "shade": if o["on"] == true { "normal" } else { "faint" }}]})
        }));
    } else {
        let all: Vec<Value> = opts.iter().map(|o| pick(o, s(o, "text"))).collect();
        kids.push(json!({"type": "toolbar", "children": all}));
    }
    if !s(r, "note").is_empty() {
        let bad = r["bad"] == true;
        kids.push(
            json!({"type": "text", "text": r["note"], "style": "small", "bold": bad, "shade": if bad { "normal" } else { "faint" }, "label": "待处理:进度"}),
        );
    }
    json!({"type": "card", "key": format!("n/{req}"), "text": r["head"], "since": r["since"], "tone": tone(r), "label": "待处理:卡片", "value": req, "children": kids})
}

/// 记录那一页要的东西。
pub struct Records<'a> {
    /// 0 今天、1 近 7 天、2 全部
    pub period: i64,
    pub task: &'a str,
    pub conv: &'a str,
    pub agent: &'a str,
    /// 上面三个由插件改过就换一个数：输入框换成新的
    pub fseq: u64,
    pub recs: &'a [Rec],
    /// 点开的那一条
    pub open: Option<u64>,
    pub note: &'a str,
    pub older: bool,
    /// 0 就是最新的、1 在看以前的、2 看着的时候又有新的了
    pub newest: i32,
    /// 换了一页就换一个数：滚回最上面
    pub page: u64,
}

pub fn records(r: &Records) -> Vec<Value> {
    let mut top: Vec<Value> = ["今天", "近 7 天", "全部"]
        .iter()
        .zip(0i64..)
        .map(|(t, i)| tab(t, r.period == i, act("set-period", json!([i]))))
        .collect();
    if [r.task, r.conv, r.agent].iter().any(|x| !x.is_empty()) {
        top.push(json!({"type": "spacer"}));
        top.push(button("清掉条件", act("clear", json!([]))));
    }
    let go = act("filter", json!([{"input": "f-task"}, {"input": "f-conv"}, {"input": "f-agent"}]));
    let field = |key: &str, name: &str, value: &str| json!({"type": "input", "key": key, "placeholder": name, "label": format!("记录:{name}"), "value": value, "seq": r.fseq, "submit": go});
    let items: Vec<Value> = r.recs.iter().flat_map(|x| rec_items(x, r.open == Some(x.seq))).collect();
    let mut foot = vec![];
    if r.older {
        foot.push(button("更早的", act("load-older", json!([]))));
    }
    if r.newest != 0 {
        let text = if r.newest == 1 { "回到最新" } else { "有新记录，刷新" };
        foot.push(button(text, act("load-newest", json!([]))));
    }
    foot.push(json!({"type": "text", "text": r.note, "style": "small", "shade": "faint", "label": "记录:尾注"}));
    vec![
        json!({"type": "toolbar", "key": "when", "children": top}),
        json!({"type": "toolbar", "key": "filter", "children": [field("f-task", "交办号", r.task), field("f-conv", "会话", r.conv), field("f-agent", "代理", r.agent)]}),
        json!({"type": "list", "key": "recs", "label": "记录:列表", "seq": r.page, "children": items}),
        json!({"type": "toolbar", "key": "foot", "children": foot}),
    ]
}

/// 记录的一行；点开的那一行下面多一段：全文、按它筛。
pub fn rec_items(r: &Rec, open: bool) -> Vec<Value> {
    let mut out = vec![
        json!({"type": "row", "key": format!("r/{}", r.seq), "status": STATUS[r.status.clamp(0, 6) as usize], "since": r.since,
            "text": r.title, "sub": r.sub, "selected": open, "action": act("open", json!([r.seq]))}),
    ];
    if open {
        let full = if r.full.is_empty() { "没有别的内容" } else { &r.full };
        let mut kids = vec![json!({"type": "text", "text": full, "label": "记录:全文"})];
        for (i, what, name) in [(0, "交办", r.task.clone()), (1, "会话", short(&r.conv)), (2, "代理", r.agent.clone())] {
            if !name.is_empty() {
                kids.push(button(&format!("只看{what} {name}"), act("only", json!([i]))));
            }
        }
        out.push(json!({"type": "section", "key": format!("r/{}/full", r.seq), "children": kids}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Act, need_rows};
    use std::collections::HashMap;

    /// 主程序收下的样子；一处问题都不许有。
    fn page(kids: Vec<Value>) -> decl::Node {
        let (n, bad) = decl::parse(&json!({"type": "page", "children": kids})).unwrap();
        assert_eq!(bad, []);
        n
    }

    fn all(n: &decl::Node) -> Vec<&decl::Node> {
        std::iter::once(n).chain(n.kids.iter().flat_map(all)).collect()
    }

    fn labeled<'a>(n: &'a decl::Node, label: &str) -> Vec<&'a decl::Node> {
        all(n).into_iter().filter(|x| x.label == label).collect()
    }

    fn need(i: usize, options: &[&str]) -> Value {
        let kind = ["permit", "question", "approval", "anomaly"][i % 4];
        json!({"req_id": format!("n{i}"), "kind": kind, "provider": "finyard.acp", "conv": "c",
            "title": "要跑 cargo test", "text": "全文", "options": options, "opened_ms": 1, "agent": "agy"})
    }

    /// 点选项送的是哪一件、第几个，连着写的那一句；异常没有补充说明，正在送的都点不了。
    #[test]
    fn options_answer_with_the_note() {
        let list = [need(0, &["允许", "拒绝"]), need(3, &["再送一次", "不管了"])];
        let n = page(needs(&need_rows(&list, &HashMap::new()), |_| String::new()));
        let b: Vec<&decl::Node> = all(&n).into_iter().filter(|x| x.kind == decl::Kind::Button).collect();
        let sent = |b: &decl::Node| json!(b.act.clone().unwrap().resolve(|k| Some(format!("<{k}>"))));
        assert_eq!(sent(b[1]), json!(["answer", ["n0", 1, "<note/n0>"]]));
        assert_eq!(sent(b[2]), json!(["answer", ["n3", 0]]));
        assert_eq!((b[0].tone, b[1].tone, b[2].tone), (decl::Tone::Call, decl::Tone::Plain, decl::Tone::Alert));
        assert_eq!(labeled(&n, "待处理:补充说明").len(), 1);
        let acts = HashMap::from([("n0".to_string(), Act::Sending)]);
        let n = page(needs(&need_rows(&list[..1], &acts), |_| String::new()));
        assert!(all(&n).iter().all(|x| x.kind != decl::Kind::Button || !x.enabled));
        assert_eq!(labeled(&n, "待处理:进度").len(), 1);
    }

    /// 长选项一个一行，全文都在；按钮读出来的是选项的字。
    #[test]
    fn long_options_get_their_own_line() {
        let long = "先把老接口留着，等两边都接上了再删".repeat(3);
        let n = page(needs(&need_rows(&[need(1, &[&long, "直接删"])], &HashMap::new()), |_| String::new()));
        let bars: Vec<&decl::Node> = all(&n).into_iter().filter(|x| x.kind == decl::Kind::Toolbar).collect();
        assert_eq!(bars.len(), 2);
        assert_eq!(
            (bars[0].kids[0].label.as_str(), bars[0].kids[1].text.as_str(), bars[0].kids[1].lines),
            (&*long, &*long, 0)
        );
    }

    /// 件数再多也不超主程序的上限：放不下的不画，说得出还有几件。
    #[test]
    fn too_many_cards_fit_the_limit() {
        let list: Vec<Value> = (0..300).map(|i| need(i, &["甲", "乙", "丙"])).collect();
        let mut hidden = 0;
        let mut kids = head("横幅", 300, false);
        kids.extend(needs(&need_rows(&list, &HashMap::new()), |k| {
            hidden = k;
            format!("还有 {k} 件")
        }));
        let n = page(kids);
        assert_eq!(labeled(&n, "待处理:卡片").len() as u64 + hidden, 300);
        assert!(hidden > 0 && all(&n).len() <= decl::MAX_NODES);
    }

    /// 一整页记录、点开最长的一条：不超上限，全文一个字不少。
    #[test]
    fn a_page_of_records_fits() {
        let recs: Vec<Rec> = (0..50)
            .map(|i| Rec {
                seq: i,
                status: (i % 7) as i32,
                full: "汉".repeat(4000),
                task: "t7".into(),
                conv: "0123456789".into(),
                agent: "agy".into(),
                ..Rec::default()
            })
            .collect();
        let r = Records {
            period: 1,
            task: "t7",
            conv: "",
            agent: "",
            fseq: 3,
            recs: &recs,
            open: Some(4),
            note: "",
            older: true,
            newest: 2,
            page: 9,
        };
        let n = page(records(&r));
        assert_eq!(labeled(&n, "记录:全文")[0].text, recs[4].full);
        let texts: Vec<&str> = all(&n).iter().filter(|x| x.kind == decl::Kind::Button).map(|x| x.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "今天",
                "近 7 天",
                "全部",
                "清掉条件",
                "只看交办 t7",
                "只看会话 01234567…",
                "只看代理 agy",
                "更早的",
                "有新记录，刷新"
            ]
        );
        assert_eq!(labeled(&n, "记录:交办号")[0].value, "t7");
    }
}
