//! 工作区总览的界面：把 [`crate::Board`] 算好的行、详情拼成一棵树（声明式界面，见 `docs/decl-ui.md`）。

use finyard_chat::s;
use finyard_plugin::serde_json::{Value, json};

/// 「新建工作区」那张表现在什么样。
pub struct Form<'a> {
    /// 登记了的仓库：（主工作区的路径，名字）
    pub repos: Vec<(&'a str, &'a str)>,
    /// 选了哪个仓库
    pub root: &'a str,
    /// 分支名写了没有
    pub named: bool,
    pub busy: bool,
    /// 会建在哪，还没写分支名是空的
    pub path: String,
    pub err: &'a str,
    /// 开一次表换一个数：输入框清空、拿到焦点
    pub seq: i64,
}

pub struct Page<'a> {
    /// 0 会话、1 工作区
    pub tab: i64,
    pub counts: &'a str,
    /// 提供方不在时的那一行
    pub banner: &'a str,
    /// [`crate::Board::overview`] 或者 [`crate::Board::spaces`] 给的
    pub rows: &'a [Value],
    /// [`crate::Board::detail`] 给的
    pub detail: &'a Value,
    pub form: Option<Form<'a>>,
}

/// 264px 固定工作台左侧边栏专用树视图输入。
pub struct SidebarPage<'a> {
    pub banner: &'a str,
    pub items: &'a [Value],
    pub form: Option<Form<'a>>,
}

/// 渲染专为 264px 固定侧栏设计的「仓库 → 工作区 → 会话」折叠树，不含旧版「选一行看详情」详情栏。
pub fn sidebar_page(p: &SidebarPage) -> Value {
    let mut kids = vec![json!({
        "type": "toolbar",
        "key": "sb/bar",
        "children": [
            button("登记仓库", false, act("add-repo", json!([]))),
            {"type": "spacer"},
            button("刷新", false, act("refresh", json!([]))),
        ]
    })];
    if !p.banner.is_empty() {
        kids.push(json!({"type": "banner", "text": p.banner, "label": "工作区:提醒"}));
    }
    if let Some(f) = &p.form {
        kids.push(json!({"type": "divider"}));
        kids.extend(form(f));
    }
    kids.push(json!({"type": "divider"}));
    kids.push(json!({
        "type": "list",
        "key": "sb/tree",
        "label": "工作区:树",
        "empty": "还没有仓库。点上方「登记仓库」选一个本地 git 仓库，即可创建独立工作区并开启对话。",
        "children": p.items,
    }));
    json!({"type": "page", "children": kids})
}

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

fn button(text: &str, primary: bool, action: Value) -> Value {
    json!({"type": "button", "text": text, "tone": if primary { "primary" } else { "plain" }, "action": action})
}

fn small(text: &str) -> Value {
    json!({"type": "text", "text": text, "style": "small", "shade": "faint"})
}

/// 列表的一行。`on` 是点了发什么；`place` 让两张列表里的同一个会话不撞 key。
fn row(r: &Value, on: &str, place: &str) -> Value {
    if r["group"] == true {
        let tone = match r["tone"].as_i64() {
            Some(1) => "call",
            Some(2) => "alert",
            _ => "plain",
        };
        return json!({"type": "group", "text": r["gtext"], "count": r["gcount"], "tone": tone});
    }
    let key = &r["key"];
    let status = match r["status"].as_i64() {
        Some(0) => json!("run"),
        Some(1) => json!("start"),
        Some(2) => json!("stopped"),
        Some(4) => json!("ask"),
        Some(6) => json!("error"),
        // 已停的、没有会话的不画记号
        _ => Value::Null,
    };
    let mut v = json!({"type": "row", "key": format!("{place}{}", s(r, "key")), "status": status, "text": r["title"], "note": r["note"],
        "sub": r["sub"], "hl": r["hl"], "since": r["since"], "selected": r["sel"], "action": act(on, json!([key]))});
    if !s(r, "button").is_empty() {
        v["button"] = json!({"text": r["button"], "action": act("open", json!([key]))});
    }
    v
}

pub fn page(p: &Page) -> Value {
    let mut kids = vec![
        json!({"type": "toolbar", "key": "bar", "children": [
            button("会话", p.tab == 0, act("show", json!([0]))),
            button("工作区", p.tab == 1, act("show", json!([1]))),
            {"type": "spacer"},
            button("刷新", false, act("refresh", json!([]))),
            button("登记仓库", false, act("add-repo", json!([]))),
            button("新建工作区", false, act("form-open", json!([]))),
        ]}),
        json!({"type": "text", "text": p.counts, "style": "small", "shade": "faint", "lines": 1, "label": "工作区:数"}),
    ];
    if !p.banner.is_empty() {
        kids.push(json!({"type": "banner", "text": p.banner, "label": "工作区:提醒"}));
    }
    kids.push(json!({"type": "divider"}));
    let empty = if p.tab == 0 {
        "还没有会话。登记一个本地仓库，给任务开一个独立的工作区，再在里面开新对话。"
    } else {
        "还没登记仓库。点「登记仓库」选一个本地的 git 仓库。"
    };
    let rows: Vec<Value> = p.rows.iter().map(|r| row(r, "select", "l/")).collect();
    let (label, right) = match &p.form {
        Some(f) => ("工作区:新建", form(f)),
        None => ("工作区:详情", detail(p.detail)),
    };
    kids.push(json!({"type": "split", "key": "body", "label": label,
        "left": [{"type": "list", "key": "rows", "label": "工作区:列表", "empty": empty, "children": rows}], "right": right}));
    json!({"type": "page", "children": kids})
}

fn detail(d: &Value) -> Vec<Value> {
    if d["has"] != true {
        return vec![json!({"type": "text", "text": "选一行看详情", "shade": "faint"})];
    }
    let list = |k: &str| d[k].as_array().map_or(&[][..], Vec::as_slice);
    let acts: Vec<Value> = list("acts")
        .iter()
        .map(|a| button(s(a, "text"), a["kind"] == 1, act("act", json!([a["key"]]))))
        .collect();
    let mut out = vec![
        json!({"type": "text", "key": "d/name", "text": d["name"], "style": "strong", "lines": 1, "label": "详情:名字"}),
        json!({"type": "text", "key": "d/meta", "text": d["meta"], "style": "small", "shade": "faint", "lines": 1, "label": "详情:状态"}),
        json!({"type": "toolbar", "key": "d/acts", "children": acts}),
    ];
    out.extend(
        list("kvs")
            .iter()
            .map(|x| json!({"type": "kv", "text": x["k"], "value": x["v"], "label": format!("详情:{}", s(x, "k"))})),
    );
    let here: Vec<Value> = list("here").iter().map(|r| row(r, "find", "h/")).collect();
    if !here.is_empty() {
        out.push(json!({"type": "group", "text": "这里的会话", "count": here.len().to_string()}));
        out.push(json!({"type": "list", "key": "here", "label": "详情:会话", "children": here}));
    }
    out
}

fn form(f: &Form) -> Vec<Value> {
    let repos: Vec<Value> = f
        .repos
        .iter()
        .map(|(root, name)| {
            json!({"type": "choice", "key": format!("repo/{root}"), "text": name, "selected": *root == f.root, "label": format!("仓库:{name}"),
                "action": act("form-repo", json!([root]))})
        })
        .collect();
    let create = |chat: bool| act("create", json!([{"input": "branch"}, {"input": "base"}, chat]));
    let ready = f.named && !f.busy;
    let make = |text: &str, primary: bool, chat: bool| {
        let mut b = button(text, primary, create(chat));
        b["enabled"] = json!(ready);
        b
    };
    // 平常写会建在哪，出错了写原因
    let note = match (f.err, f.busy, f.path.as_str()) {
        ("", true, _) => "在建…".to_string(),
        ("", _, "") => String::new(),
        ("", _, p) => format!("建在 {p}"),
        (e, ..) => e.to_string(),
    };
    vec![
        json!({"type": "text", "text": "新建工作区", "style": "strong"}),
        json!({"type": "list", "key": "repos", "rows": 4, "label": "新建:仓库", "children": repos}),
        small("分支"),
        json!({"type": "input", "key": "branch", "placeholder": "task/login", "label": "新建:分支", "seq": f.seq, "focus": true, "enabled": !f.busy,
            "change": act("form-edit", json!([{"input": "branch"}])), "submit": create(false)}),
        small("起点（可以不写）"),
        json!({"type": "input", "key": "base", "placeholder": "默认是主工作区现在的提交", "label": "新建:起点", "seq": f.seq, "enabled": !f.busy,
            "submit": create(false)}),
        json!({"type": "text", "key": "form/note", "text": note, "style": "small", "lines": 3, "bold": !f.err.is_empty(),
            "shade": if f.err.is_empty() { "faint" } else { "normal" }, "label": "新建:说明"}),
        json!({"type": "toolbar", "key": "form/acts", "children": [
            make("建好开对话", true, true), make("只建", false, false), button("取消", false, act("form-close", json!([])))]}),
    ]
}
