//! 对话插件里不靠管道的那一块：提供方的条目（Q4）怎么变成对话的行、摘要怎么变成会话列表的行、钟点。
//! 行都是声明式界面的节点（`docs/decl-ui.md`）：对话的行放进消息流，会话的行放进列表。
//!
//! 工作区总览插件（`finyard-workspaces`）也用这个库：[`fleet`] 管全部 `agent` 提供方，[`jump`] 请对话插件打开一个会话。
use finyard_plugin::Error;
use finyard_plugin::agent::{State5, SummaryExt};
use finyard_plugin::decl;
use finyard_plugin::serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub mod fleet;
pub mod inline;
pub mod jump;
pub mod place;
pub mod ui;

/// 一个对话在一个视图里最多放的行数、字节数（R3）。
pub const MAX_LINES: usize = 1500;
pub const MAX_BYTES: usize = 800 * 1024;
/// 主程序一段消息流最多的行数（C4）。行里嵌着的节点每个也算一行（[`count_rows`]）。
pub const LIST_ROWS: usize = 2000;

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

pub fn n(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}

/// 对方回的 `err.code`。不是对方回的（超时、管道断了）是空的。
pub fn code(e: &Error) -> &str {
    match e {
        Error::Remote(c) => &c.code,
        _ => "",
    }
}

/// 出错的原因，给人看。
pub fn why(e: &Error) -> String {
    match e {
        Error::Remote(c) => c.text.clone().unwrap_or_else(|| c.code.clone()),
        e => e.to_string(),
    }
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

/// 一段时长：「40 秒」「6 分钟」「2 小时」。
pub fn span(ms: u64) -> String {
    let sec = ms / 1000;
    if sec < 60 {
        format!("{sec} 秒")
    } else if sec < 3600 {
        format!("{} 分钟", sec / 60)
    } else {
        format!("{} 小时", sec / 3600)
    }
}

pub fn usd(x: f64) -> String {
    // 一笔都没有时加出来的是 -0
    format!("${:.2}", x + 0.0)
}

/// 能选中、能复制的一段字。`mono` 是代码块、命令、工具的输出。
fn words(label: &str, text: &str, mono: bool) -> Value {
    json!({"type": "text", "style": if mono { "code" } else { "read" }, "label": label, "text": text})
}

fn button(label: &str, text: &str, name: &str, args: Value) -> Value {
    json!({"type": "button", "label": label, "text": text, "action": {"name": name, "args": args}})
}

fn faint(text: &str) -> Value {
    json!({"type": "text", "style": "small", "shade": "faint", "text": text})
}

/// 回答的一段字切成正文和代码块：``` 包着的是代码块（等宽、按字换行）。记号照样留着（第 7 步再按格式显示）。
pub fn blocks(text: &str) -> Vec<Value> {
    blocks_from(text, &mut Fence::default())
}

/// 跨条目接着认代码块用的：上一段停在代码块里没有；上一段最后没换行的那半行，和它是不是已经当成了围栏。
/// 长的代码块会被外部代理按 16 KiB 切成几个 `text` 条目，第二段没有开头的 ```（Q4）。
#[derive(Default, Clone)]
pub struct Fence {
    pub mono: bool,
    half: String,
    half_fence: bool,
}

/// 同 `blocks`，接着 `st` 认：开头接上一段的半行、停在代码块里；认完把这一段结尾的样子写回 `st`。
pub fn blocks_from(text: &str, st: &mut Fence) -> Vec<Value> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut first = true;
    for line in text.split_inclusive('\n') {
        // 第一行是上一段那半行的后一半：合起来认；那半行已经当成围栏了就不再认一次
        let whole = if first { format!("{}{line}", st.half) } else { line.to_string() };
        let counted = first && st.half_fence;
        first = false;
        let fence = !counted && whole.trim_start().starts_with("```");
        if fence && !st.mono {
            push_block(&mut out, &mut cur, false);
            cur.push_str(line);
            st.mono = true;
        } else if fence && st.mono {
            cur.push_str(line);
            push_block(&mut out, &mut cur, true);
            st.mono = false;
        } else {
            cur.push_str(line);
        }
        if line.ends_with('\n') {
            st.half.clear();
            st.half_fence = false;
        } else {
            st.half = whole;
            st.half_fence = fence || counted;
        }
    }
    push_block(&mut out, &mut cur, st.mono);
    out
}

fn push_block(out: &mut Vec<Value>, cur: &mut String, mono: bool) {
    let t = cur.trim_end_matches('\n');
    if !t.trim().is_empty() {
        out.push(words("对话:回答", t, mono));
    }
    cur.clear();
}

/// 对话的一行：消息流的一个节点。`n` 是条目号。
fn line(n: u64, mut node: Value) -> Value {
    node["key"] = json!(format!("n{n}"));
    node
}

/// 你的话。`key`：还没成为条目的没有号。
fn user(key: String, text: &str, at_ms: u64) -> Value {
    json!({"type": "user", "key": key, "badge": "你", "label": "对话:你的话", "text": text, "since": clock(at_ms)})
}

/// 一行灰字：答过了、撤回了的卡片，提供方的一句说明。
fn gray(n: u64, label: &str, text: &str) -> Value {
    line(n, json!({"type": "text", "shade": "faint", "label": label, "text": text}))
}

/// 要人动手的一张卡片。
fn card(n: u64, label: &str, title: &str, since: String, kids: Vec<Value>) -> Value {
    line(n, json!({"type": "card", "label": label, "text": title, "since": since, "children": kids}))
}

/// 一个选择题卡片上，这个对话这边记着的：每道题点了哪几个、自己写的字、正在写第几道。
#[derive(Default, Clone, Debug)]
pub struct ChoiceSel {
    pub picked: Vec<BTreeSet<usize>>,
    pub texts: Vec<Option<String>>,
    pub writing: i32,
}

impl ChoiceSel {
    pub fn new(q: usize) -> ChoiceSel {
        ChoiceSel {
            picked: vec![BTreeSet::new(); q],
            texts: vec![None; q],
            writing: -1,
        }
    }

    /// 每道题都答了：按 Q2 的格式给出 `answers`。
    pub fn answers(&self) -> Option<Vec<Value>> {
        (0..self.picked.len())
            .map(|q| match (&self.texts[q], self.picked[q].is_empty()) {
                (Some(t), _) => Some(json!({"text": t})),
                (None, false) => Some(json!({"pick": self.picked[q].iter().collect::<Vec<_>>()})),
                (None, true) => None,
            })
            .collect()
    }
}

/// 选择题要不要一个「好了」：多选的、或者不止一道题。只有一道单选题时点一个就交。
pub fn needs_done(questions: &Value) -> bool {
    let qs = questions.as_array().map(Vec::as_slice).unwrap_or_default();
    qs.len() != 1 || qs.iter().any(|q| q["multi"] == true)
}

/// 工具名归成一类，给合成的那一行用。
fn tool_kind(name: &str) -> usize {
    match name {
        "Read" | "NotebookRead" => 0,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => 1,
        "Bash" | "BashOutput" => 2,
        "Grep" | "Glob" | "LS" | "WebSearch" | "WebFetch" => 3,
        _ => 4,
    }
}

/// 一轮里的工具合成的一句：「读了 2 个文件 · 改了 1 个 · 12 秒」。
pub fn tools_text(tools: &[&Value]) -> String {
    let mut c = [0usize; 5];
    let mut ms = 0;
    for t in tools {
        c[tool_kind(s(t, "name"))] += 1;
        ms += n(t, "ms");
    }
    let mut parts = vec![];
    let words = ["读了 {} 个文件", "改了 {} 个", "跑了 {} 条命令", "查了 {} 次", "用了 {} 个别的工具"];
    for (i, w) in words.iter().enumerate() {
        if c[i] > 0 {
            parts.push(w.replace("{}", &c[i].to_string()));
        }
    }
    if tools.iter().any(|t| s(t, "state") == "running") {
        parts.push("在跑".into());
    } else if ms > 0 {
        parts.push(format!("{} 秒", ms.div_ceil(1000)));
    }
    parts.join(" · ")
}

/// 一个视图里一个对话的这一屏，按条目算出全部行。
/// `items` 是这个对话收到的条目（按 `n`）；`lo..=hi` 是这一屏放哪些；`open_tools` 是点开了的工具行（按它第一个工具的 `n`）；
/// `choices` 是选择题点到哪了；`pending` 是按了回车、还没成为条目的你的话；`now` 是现在（墙上的钟，毫秒）。
pub struct Screen<'a> {
    /// 哪个对话。「自己写」的输入框带着它：条目号每个对话都从 1 数，换到别的对话不能带着上一个对话打了一半的字
    pub conv: &'a str,
    pub items: &'a BTreeMap<u64, Value>,
    pub lo: u64,
    pub hi: Option<u64>,
    pub open_tools: &'a BTreeSet<u64>,
    pub choices: &'a BTreeMap<u64, ChoiceSel>,
    pub pending: &'a [(String, u64)],
    pub now: u64,
    /// 这个提供方按美元记花费（`capabilities.budget_usd`）。不记的一轮完了只写用时
    pub usd: bool,
    /// 当前会话的 waiting 权限卡已由 `host.needs` 内联审批卡接管时置 `true`，避免同一授权同时渲染两张卡
    pub skip_waiting_permits: bool,
}

impl Screen<'_> {
    pub fn lines(&self) -> Vec<Value> {
        let mut out: Vec<Value> = vec![];
        // 这一轮的工具行在 out 里的位置，和它收着的工具
        let mut tool_line: Option<(usize, u64, Vec<&Value>)> = None;
        let flush = |out: &mut Vec<Value>, tl: &mut Option<(usize, u64, Vec<&Value>)>| {
            if let Some((i, n0, tools)) = tl.take() {
                out[i] = self.tools(n0, &tools);
            }
        };
        let hi = self.hi.unwrap_or(u64::MAX);
        let mut fence = fence_at(self.items, self.lo);
        for (&k, it) in self.items.range(self.lo..=hi) {
            // 只有同一段回答里连着的 text 才接着认围栏；隔了工具、卡片等，后面的是新的一段（q4 第 9 条）
            if s(it, "kind") != "text" {
                fence = Fence::default();
            }
            match s(it, "kind") {
                "user" => {
                    flush(&mut out, &mut tool_line);
                    out.push(user(format!("n{k}"), s(it, "text"), n(it, "at_ms")));
                }
                "text" => {
                    let b = blocks_from(s(it, "text"), &mut fence);
                    if !b.is_empty() {
                        out.push(line(k, json!({"type": "reply", "badge": "C", "children": b})));
                    }
                }
                "tool" => match &mut tool_line {
                    Some((.., tools)) => tools.push(it),
                    None => {
                        out.push(Value::Null);
                        tool_line = Some((out.len() - 1, k, vec![it]));
                    }
                },
                "permit" => {
                    if !(self.skip_waiting_permits && s(it, "state") == "waiting") {
                        out.push(self.permit(k, it));
                    }
                }
                "choice" => out.push(self.choice(k, it)),
                "note" => out.push(gray(k, "对话:灰字", s(it, "text"))),
                "turn_end" => {
                    flush(&mut out, &mut tool_line);
                    if it["local"] != true {
                        out.push(self.turn_end(k, it));
                    }
                }
                _ => {}
            }
        }
        flush(&mut out, &mut tool_line);
        // 按了回车、还没成为条目的你的话（跟着最新时才放）
        if self.hi.is_none() {
            let own = |(i, (t, at)): (usize, &(String, u64))| user(format!("p{i}"), t, *at);
            out.extend(self.pending.iter().enumerate().map(own));
        }
        out
    }

    fn waited(&self, it: &Value) -> String {
        format!("等了 {}", span(self.now.saturating_sub(n(it, "at_ms"))))
    }

    /// 一轮里的工具合成一行，点开看每一个。`n0` 是第一个工具的条目号。
    fn tools(&self, n0: u64, tools: &[&Value]) -> Value {
        let open = self.open_tools.contains(&n0);
        let mut kids = vec![];
        if open {
            let full = full_tools(tools);
            for (j, t) in tools.iter().enumerate() {
                let end = match s(t, "state") {
                    "running" => " · 在跑",
                    "error" => " · 出错了",
                    "interrupted" => " · 打断了",
                    _ => "",
                };
                kids.push(json!({"type": "text", "shade": "dim", "label": "对话:一个工具", "text": format!("{}{end}", s(t, "summary"))}));
                // 一行放不下的工具只放摘要，第一个放不下的说一声
                if j < full {
                    let io = [("对话:输入", s(t, "input")), ("对话:输出", s(t, "output"))];
                    kids.extend(io.iter().filter(|x| !x.1.is_empty()).map(|(l, x)| words(l, x, true)));
                } else if j == full {
                    let rest = tools.len() - full;
                    kids.push(words("对话:输出", &format!("（后面 {rest} 个工具的输出太多，没放）"), true));
                }
            }
        }
        line(
            n0,
            json!({"type": "fold", "label": "对话:工具", "text": tools_text(tools), "open": open,
                "action": {"name": "tools", "args": [n0]}, "children": kids}),
        )
    }

    /// 等你批准。只有「批准」「拒绝」：批准只管这一次。
    fn permit(&self, k: u64, it: &Value) -> Value {
        let what = s(it, "summary");
        let w = match s(it, "state") {
            "waiting" => {
                let mut yes = button("批准", "批准", "permit", json!([k, true]));
                yes["tone"] = json!("call");
                let no = button("拒绝", "拒绝", "permit", json!([k, false]));
                let kids = vec![
                    words("对话:要批准的", &format!("{what}\n{}", s(it, "input")), true),
                    json!({"type": "toolbar", "children": [yes, no, {"type": "spacer"}, faint("只批这一次")]}),
                ];
                return card(k, "对话:批准卡片", "等你批准", self.waited(it), kids);
            }
            "allowed" => "批准了",
            "denied" => "拒绝了",
            _ => "撤回了",
        };
        gray(k, "对话:批准过的", &format!("{w}：{what}"))
    }

    fn turn_end(&self, k: u64, it: &Value) -> Value {
        let took = span(n(it, "ms"));
        let money = if self.usd {
            format!("这一轮 {} · {took}", usd(it["turn_usd"].as_f64().unwrap_or(0.0)))
        } else {
            format!("这一轮 {took}")
        };
        let t = match s(it, "result") {
            "interrupted" => format!("打断了 · {money}"),
            "error" => format!("出错了 · {money}"),
            "budget" => format!("到了花费上限 · {money}"),
            _ => money,
        };
        let copy = button("对话:复制整条", "复制整条", "copy", json!([k, {"clip": true}]));
        line(k, json!({"type": "toolbar", "children": [copy, faint(&t)]}))
    }

    /// 选择题：每道题一组按钮，最后一个「自己写」。
    fn choice(&self, k: u64, it: &Value) -> Value {
        let qs = it["questions"].as_array().map(Vec::as_slice).unwrap_or_default();
        if s(it, "state") != "waiting" {
            let first = qs.first().map_or("", |q| s(q, "question"));
            let w = if s(it, "state") == "answered" { "答了" } else { "撤回了" };
            return gray(k, "对话:答过的", &format!("{w}：{first}"));
        }
        let sel = self.choices.get(&k).cloned().unwrap_or_else(|| ChoiceSel::new(qs.len()));
        let row = |kids: Vec<Value>| json!({"type": "toolbar", "children": kids});
        let mut kids = vec![];
        for (q, qu) in qs.iter().enumerate() {
            let head = s(qu, "header");
            let title = if head.is_empty() {
                s(qu, "question").to_string()
            } else {
                format!("{head} · {}", s(qu, "question"))
            };
            kids.push(json!({"type": "text", "style": "strong", "label": "对话:题目", "text": title}));
            for (i, o) in qu["options"].as_array().map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
                let mut b = button("", s(o, "label"), "pick-opt", json!([k, q, i]));
                if sel.picked.get(q).is_some_and(|p| p.contains(&i)) {
                    b["tone"] = json!("primary");
                }
                let desc = s(o, "description");
                kids.push(row(if desc.is_empty() { vec![b] } else { vec![b, faint(desc)] }));
            }
            if sel.writing == q as i32 {
                let key = format!("own/{}/{k}/{q}", self.conv);
                let done = json!({"name": "write-done", "args": [k, q, {"input": key}]});
                kids.push(json!({"type": "input", "key": key, "label": "对话:自己写", "placeholder": "写你的回答，回车交", "submit": done}));
            } else {
                let own = sel.texts.get(q).cloned().flatten().unwrap_or_default();
                let b = button("", "自己写", "write-opt", json!([k, q]));
                kids.push(row(if own.is_empty() { vec![b] } else { vec![b, faint(&own)] }));
            }
        }
        if needs_done(&it["questions"]) {
            let mut b = button("", "好了", "choice-done", json!([k]));
            b["tone"] = json!("call");
            kids.push(row(vec![b]));
        }
        card(k, "对话:选择题卡片", "等你回答", self.waited(it), kids)
    }
}

/// 一个点开的工具行里，工具的输入、输出合起来最多放多少字节；再多的只放摘要（一行不能大过主程序的上限，插件缓存也要有数）。
pub const TOOL_ROW_BYTES: usize = 256 * 1024;

/// 一个点开的工具行里，前几个工具整段放进去（输入、输出合起来不超过 `TOOL_ROW_BYTES`）。缓存里只留了摘要的按 0 算。
pub fn full_tools(tools: &[&Value]) -> usize {
    let mut acc = 0;
    tools
        .iter()
        .take_while(|t| {
            acc += s(t, "input").len() + s(t, "output").len();
            acc <= TOOL_ROW_BYTES
        })
        .count()
}

/// 这一屏（`lo..=hi`）点开了的工具行里整段放进去的工具（按 `n`）。分组和 `Screen::lines` 一样：一轮里的工具合成一行，按第一个的 `n` 记开没开。
pub fn shown_tools(items: &BTreeMap<u64, Value>, lo: u64, hi: Option<u64>, open: &BTreeSet<u64>) -> BTreeSet<u64> {
    let mut out = BTreeSet::new();
    let mut group: Vec<&Value> = vec![];
    let mut end = |g: &mut Vec<&Value>| {
        if g.first().is_some_and(|t| open.contains(&n(t, "n"))) {
            out.extend(g[..full_tools(g)].iter().map(|t| n(t, "n")));
        }
        g.clear();
    };
    for it in items.range(lo..=hi.unwrap_or(u64::MAX)).map(|x| x.1) {
        match s(it, "kind") {
            "tool" => group.push(it),
            "user" | "turn_end" => end(&mut group),
            _ => {}
        }
    }
    end(&mut group);
    out
}

/// 从 `lo` 起认围栏时的起点：`lo` 前面紧挨着的、同一段回答里的 text 条目手里有就按它们接着认（这一屏从代码块中间开始时不错位，q4 第 8 条）。
/// 前面缺了（放掉了、没拿过）就只能从头认。
fn fence_at(items: &BTreeMap<u64, Value>, lo: u64) -> Fence {
    let mut st = Fence::default();
    if items.get(&lo).is_none_or(|it| s(it, "kind") != "text") {
        return st;
    }
    let mut k = lo;
    while k > 1 && items.get(&(k - 1)).is_some_and(|it| s(it, "kind") == "text") {
        k -= 1;
    }
    for it in items.range(k..lo).map(|x| x.1) {
        blocks_from(s(it, "text"), &mut st);
    }
    st
}

/// 一行里嵌着的块太多（主程序按嵌套数行，q4 第 6 条）：回答的块合成一个正文块，字都在。
pub fn squeeze(l: &mut Value) {
    let kids = l["children"].as_array().map(Vec::as_slice).unwrap_or_default();
    if l["type"] != "reply" || kids.len() <= 64 {
        return;
    }
    let t: Vec<&str> = kids.iter().map(|x| s(x, "text")).collect();
    l["children"] = json!([words("对话:回答", &t.join("\n"), false)]);
}

/// 一组行按主程序的数法有多少行：里面的节点每个也算一行（C4）。
pub fn count_rows(rows: &[Value]) -> usize {
    rows.iter().map(decl::count).sum()
}

/// 一行的字节数（JSON），守 800 KiB 用。
pub fn bytes(l: &Value) -> usize {
    finyard_plugin::serde_json::to_string(l).map_or(0, |s| s.len())
}

/// 行太多、太大了没有：外层 1500 行、800 KiB（R3），按主程序的数法（里面的节点也算）2000 行（C4）。
pub fn too_big(lines: &[Value]) -> bool {
    lines.len() > MAX_LINES || count_rows(lines) > LIST_ROWS || lines.iter().map(bytes).sum::<usize>() > MAX_BYTES
}

/// 「复制整条」：从 `turn_end` 的 `n` 往前，到上一个你的话（或上一轮完了）为止的全部 `text`。
/// 条目号是连着的（Q4 从 1 起）：手里缺了哪一条就停下来说要它，拿到了接着喂。
pub struct TurnCopy {
    /// 下一个要的条目号（往前走）
    want: u64,
    parts: Vec<String>,
    /// 合起来放进属性时的字节数（JSON 转义以后）
    size: usize,
}

pub enum Fed {
    Done(String),
    /// 缺这一条
    Need(u64),
    /// 超了上限，这是到停下时已经数到的字节数
    TooBig(usize),
}

impl TurnCopy {
    pub fn new(end: u64) -> TurnCopy {
        TurnCopy {
            want: end.saturating_sub(1),
            parts: vec![],
            size: 2,
        }
    }

    pub fn feed(&mut self, items: &BTreeMap<u64, Value>, max: usize) -> Fed {
        loop {
            if self.want == 0 {
                return self.done();
            }
            let Some(it) = items.get(&self.want) else { return Fed::Need(self.want) };
            match s(it, "kind") {
                "user" | "turn_end" => return self.done(),
                "text" => {
                    let t = s(it, "text");
                    self.size += bytes(&json!(t)) - 2;
                    if self.size > max {
                        return Fed::TooBig(self.size);
                    }
                    self.parts.push(t.to_string());
                }
                _ => {}
            }
            self.want -= 1;
        }
    }

    fn done(&mut self) -> Fed {
        let mut p = std::mem::take(&mut self.parts);
        p.reverse();
        Fed::Done(p.concat())
    }
}

/// 会话按 5 态分组，照这个先后排：要人动手的在最前面。
pub const GROUPS: [State5; 5] = [State5::WaitingHuman, State5::Working, State5::WaitingAgent, State5::Idle, State5::Stopped];

/// 5 态给人看的字。
pub fn state_word(st: State5) -> &'static str {
    match st {
        State5::WaitingHuman => "等你",
        State5::Working => "在干活",
        State5::WaitingAgent => "等别的代理",
        State5::Idle => "空闲",
        State5::Stopped => "已停",
    }
}

/// 空闲着的外部代理还有多久停（摘要的 `idle_deadline_ms`）。不在倒计时是 `None`。
pub fn idle_left(sm: &Value, now: u64) -> Option<String> {
    SummaryExt::from_summary(sm).idle_deadline_ms.map(|t| span(t.saturating_sub(now)))
}

/// 会话列表的一行。`key` 是点它时回给插件的号，`label` 是代理名，`asks_choice` 是这个对话在等的是选择题。
pub fn sess_row(key: &str, sm: &Value, st: State5, label: &str, now: u64, asks_choice: bool) -> Value {
    let upd = n(sm, "updated_ms");
    let bg = n(sm, "bg");
    // v1 的 `starting`、`broken` 比 5 态细，照样说出来
    let v1 = s(sm, "state");
    let (status, mut sub, hl) = match st {
        State5::WaitingHuman => (Some("ask"), label.to_string(), if asks_choice { "等你回答" } else { "等你批准" }),
        State5::Working if v1 == "starting" => (Some("start"), format!("{label} · 在起"), ""),
        State5::Working => (Some("run"), format!("{label} · 在干活"), ""),
        State5::WaitingAgent => (Some("start"), format!("{label} · 等别的代理"), ""),
        State5::Idle => (
            Some("stopped"),
            match idle_left(sm, now) {
                Some(left) => format!("{label} · 空闲，{left}后停"),
                None => format!("{label} · 空闲"),
            },
            "",
        ),
        State5::Stopped if v1 == "broken" => (Some("error"), label.to_string(), "接不上"),
        // 已停的不画记号
        State5::Stopped => (None, format!("{label} · 已停"), ""),
    };
    if bg > 0 && hl.is_empty() && st != State5::Stopped {
        sub = format!("{label} · 后台有 {bg} 个命令在跑");
    }
    let since = match st {
        State5::WaitingHuman => format!("等了 {}", span(now.saturating_sub(upd))),
        State5::Working | State5::WaitingAgent => format!("{}前", span(now.saturating_sub(upd))),
        _ => clock(upd),
    };
    let title = if s(sm, "title").is_empty() { "新对话" } else { s(sm, "title") };
    json!({"type": "row", "key": format!("s/{key}"), "status": status, "text": title, "sub": sub, "hl": hl, "hl_end": true, "since": since,
        "bars": sm["bars"].as_array().cloned().unwrap_or_default(), "action": {"name": "open", "args": [key]}})
}

pub fn group_row(st: State5, count: usize) -> Value {
    let tone = if st == State5::WaitingHuman { "call" } else { "plain" };
    json!({"type": "group", "key": format!("g/{}", state_word(st)), "text": state_word(st), "count": count.to_string(), "tone": tone})
}

/// 最近动过的先：按（`updated_ms`，`conv`）从大到小（Q3 `list` 的排法）。
pub fn order(list: &mut [&Value]) {
    list.sort_by(|a, b| (n(b, "updated_ms"), s(b, "conv")).cmp(&(n(a, "updated_ms"), s(a, "conv"))));
}

/// 最近用过的文件夹：按最近动过的先后，不同的取前 5 个（R3）。
pub fn recent_folders(sorted: &[&Value]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for sm in sorted {
        let c = s(sm, "cwd");
        if !c.is_empty() && !out.iter().any(|x| x == c) {
            out.push(c.to_string());
            if out.len() == 5 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(kind: &str, extra: Value) -> Value {
        let mut v = json!({"kind": kind, "at_ms": 0, "rev": 1});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn code_blocks_split() {
        let b = blocks("先看这个：\n```rust\nlet a = 1;\n```\n好了");
        assert_eq!(b.len(), 3);
        assert_eq!(b[1]["style"], "code");
        assert_eq!(b[1]["text"], "```rust\nlet a = 1;\n```");
        assert_eq!(b[2]["text"], "好了");
        // 没收尾的代码块（还在出字）也按代码块
        let b = blocks("x\n```\nfn a()");
        assert_eq!(b[1]["style"], "code");
    }

    /// 一个代码块被切成两个条目（第二段没有开头的围栏），连围栏那一行也被切成两半：接着认，不错位。
    #[test]
    fn code_block_across_items() {
        let mut items = BTreeMap::new();
        items.insert(1, it("user", json!({"text": "写段代码"})));
        items.insert(2, it("text", json!({"text": "看这个：\n``"})));
        items.insert(3, it("text", json!({"text": "`rust\nlet a = 1;\nlet b"})));
        items.insert(4, it("text", json!({"text": " = 2;\n```\n说完了"})));
        items.insert(5, it("turn_end", json!({"result": "ok", "turn_usd": 0.0, "ms": 1})));
        let sc = Screen {
            conv: "a",
            items: &items,
            lo: 0,
            hi: None,
            open_tools: &BTreeSet::new(),
            choices: &BTreeMap::new(),
            pending: &[],
            now: 0,
            usd: true,
            skip_waiting_permits: false,
        };
        let l = sc.lines();
        let monos: Vec<Vec<bool>> = l[1..4]
            .iter()
            .map(|x| x["children"].as_array().unwrap().iter().map(|b| b["style"] == "code").collect())
            .collect();
        // 第 2 条：正文、半个围栏（还不认得）；第 3 条：整段代码；第 4 条：代码的后一半、正文
        assert_eq!(monos, vec![vec![false], vec![true], vec![true, false]], "{l:?}");
        assert_eq!(l[3]["children"][1]["text"], "说完了");
        // 单独一段时照旧
        assert_eq!(blocks("x\n```\nfn a()")[1]["style"], "code");
    }

    /// 外层不到 1500 行、里面的块合起来超过 2000 行，也算太多（主程序按嵌套数）。
    #[test]
    fn nested_rows_count() {
        let l: Vec<Value> = (0..1001)
            .map(|_| json!({"type": "reply", "children": [{"type": "text", "text": "a"}]}))
            .collect();
        assert!(too_big(&l));
        assert!(!too_big(&l[..999]));
    }

    #[test]
    fn tools_merge_per_turn() {
        let mut items = BTreeMap::new();
        items.insert(1, it("user", json!({"text": "看看"})));
        items.insert(2, it("tool", json!({"name": "Read", "summary": "读 a", "state": "done", "ms": 3000})));
        items.insert(3, it("text", json!({"text": "嗯"})));
        items.insert(4, it("tool", json!({"name": "Read", "summary": "读 b", "state": "done", "ms": 4000})));
        items.insert(5, it("tool", json!({"name": "Edit", "summary": "改 b", "state": "done", "ms": 5000})));
        items.insert(6, it("turn_end", json!({"result": "ok", "turn_usd": 0.04, "ms": 18000})));
        items.insert(7, it("turn_end", json!({"result": "ok", "local": true})));
        let open: BTreeSet<u64> = [2].into();
        let sc = Screen {
            conv: "a",
            items: &items,
            lo: 0,
            hi: None,
            open_tools: &open,
            choices: &BTreeMap::new(),
            pending: &[],
            now: 0,
            usd: true,
            skip_waiting_permits: false,
        };
        let l = sc.lines();
        let kinds: Vec<&str> = l.iter().map(|x| s(x, "type")).collect();
        assert_eq!(kinds, vec!["user", "fold", "reply", "toolbar"]);
        assert_eq!(l[1]["text"], "读了 2 个文件 · 改了 1 个 · 12 秒");
        assert_eq!(l[1]["children"].as_array().unwrap().len(), 3);
        assert_eq!(l[3]["children"][1]["text"], "这一轮 $0.04 · 18 秒");
        // 不按美元记花费的提供方：不写钱
        assert_eq!(Screen { usd: false, ..sc }.lines()[3]["children"][1]["text"], "这一轮 18 秒");
        let mut tc = TurnCopy::new(6);
        assert!(matches!(tc.feed(&items, 1000), Fed::Done(t) if t == "嗯"));
    }

    #[test]
    fn choice_answers() {
        let q = json!([{"question": "几天", "header": "", "options": [{"label": "7"}, {"label": "30"}], "multi": false}]);
        assert!(!needs_done(&q));
        let mut c = ChoiceSel::new(1);
        assert!(c.answers().is_none());
        c.picked[0].insert(1);
        assert_eq!(c.answers().unwrap(), vec![json!({"pick": [1]})]);
        c.texts[0] = Some("15".into());
        assert_eq!(c.answers().unwrap(), vec![json!({"text": "15"})]);
        let q2 = json!([{"question": "a", "options": [], "multi": true}]);
        assert!(needs_done(&q2));
    }

    #[test]
    fn sessions_and_folders() {
        let a = json!({"conv": "a", "state": "waiting", "updated_ms": 5, "cwd": "/x", "bg": 0});
        let b = json!({"conv": "b", "state": "idle", "updated_ms": 5, "cwd": "/y", "bg": 2});
        let c = json!({"conv": "c", "state": "running", "updated_ms": 9, "cwd": "/x", "bg": 0});
        let mut v = vec![&a, &b, &c];
        order(&mut v);
        let ids: Vec<&str> = v.iter().map(|x| s(x, "conv")).collect();
        assert_eq!(ids, vec!["c", "b", "a"]);
        assert_eq!(recent_folders(&v), vec!["/x", "/y"]);
        let row = |sm: &Value, st, now, ch| sess_row("k", sm, st, "Mock Agent", now, ch);
        assert_eq!(row(&b, State5::Idle, 10, false)["sub"], "Mock Agent · 后台有 2 个命令在跑");
        assert_eq!(row(&a, State5::WaitingHuman, 40_005, true)["hl"], "等你回答");
        assert_eq!(row(&a, State5::WaitingHuman, 40_005, true)["since"], "等了 40 秒");
    }

    /// 5 态各自的行：记号、字；v1 的「在起」「接不上」照样看得出来。
    #[test]
    fn five_state_rows() {
        let sm = |state: &str| json!({"conv": "c", "state": state, "updated_ms": 1000, "bg": 0});
        let row = |state: &str, st| {
            let r = sess_row("c", &sm(state), st, "agy（ACP）", 61_000, false);
            (
                r["status"].as_str().unwrap_or("").to_string(),
                r["sub"].as_str().unwrap().to_string(),
                r["hl"].as_str().unwrap().to_string(),
            )
        };
        assert_eq!(row("waiting", State5::WaitingHuman), ("ask".into(), "agy（ACP）".into(), "等你批准".into()));
        assert_eq!(row("running", State5::Working), ("run".into(), "agy（ACP） · 在干活".into(), "".into()));
        assert_eq!(row("starting", State5::Working), ("start".into(), "agy（ACP） · 在起".into(), "".into()));
        assert_eq!(row("idle", State5::WaitingAgent), ("start".into(), "agy（ACP） · 等别的代理".into(), "".into()));
        assert_eq!(row("idle", State5::Idle), ("stopped".into(), "agy（ACP） · 空闲".into(), "".into()));
        assert_eq!(row("off", State5::Stopped), ("".into(), "agy（ACP） · 已停".into(), "".into()));
        assert_eq!(row("broken", State5::Stopped), ("error".into(), "agy（ACP）".into(), "接不上".into()));
        let mut idle = sm("idle");
        idle["idle_deadline_ms"] = json!(61_000 + 12 * 60_000);
        assert_eq!(sess_row("c", &idle, State5::Idle, "X", 61_000, false)["sub"], "X · 空闲，12 分钟后停");
        let g = group_row(State5::WaitingAgent, 3);
        assert_eq!(
            (g["text"].as_str(), g["count"].as_str(), g["tone"].as_str()),
            (Some("等别的代理"), Some("3"), Some("plain"))
        );
        assert_eq!(group_row(GROUPS[0], 1)["tone"], "call", "只有「等你」用颜色");
    }
}
