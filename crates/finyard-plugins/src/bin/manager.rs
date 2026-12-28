//! 插件管理（`finyard.manager`，设计说明 E10）：列出全部插件、启用、停用、重启、换主题。
//! 走的是和别的插件一样的机制：清单里写了 `uses = ["host.plugins"]`，能力由核心给（C9）。
//!
//! 状态跟着 `changed` 事件走；内存和选中那个插件的日志每 5 秒问一次，只在有视图开着时问。
//! 动作一律用不等回包的 `call_then`：点了开关，那一行马上显示成新状态，别的行照常能点。
//! 界面是一棵声明式的树（`docs/decl-ui.md`），清单在 `plugins/manager/`。每个视图记着上次发出去的那棵，没变就不再发。

use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{Answer, App, Ctx, Error};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

const CAP: &str = "host.plugins";
const POLL: Duration = Duration::from_secs(5);
const LOG_LINES: u64 = 200;

/// 一个视图：选中了谁、上次发出去的那棵树。
#[derive(Default)]
struct View {
    sel: Option<String>,
    sent: Value,
    /// 选中那个插件的日志：哪个插件、行、第一行是第几行
    log_of: Option<String>,
    log: Vec<String>,
    log_first: i64,
}

#[derive(Default)]
struct Mgr {
    /// `list` 的记录，键是 `key`
    recs: BTreeMap<String, Value>,
    health: Vec<Value>,
    too_many: bool,
    /// 点了还没有结论的：显示成什么状态。`asking` 是确认框开着
    opt: HashMap<String, &'static str>,
    views: BTreeMap<u64, View>,
    started: bool,
}

/// `keep` 的插件在详情里多写的一行。
const KEEP_LINE: &str = "退出后，它起的、自己脱离出去的后台进程会留下。";

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// 本地钟点：今天的「10:41」，不是今天的「11-13 10:41」。
fn clock(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let (t, today) = (local((ms / 1000) as i64), local(now));
    match t {
        Some(t) if today.is_some_and(|d| (d.tm_year, d.tm_yday) == (t.tm_year, t.tm_yday)) => {
            format!("{:02}:{:02}", t.tm_hour, t.tm_min)
        }
        Some(t) => format!("{:02}-{:02} {:02}:{:02}", t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min),
        None => String::new(),
    }
}

fn local(secs: i64) -> Option<libc::tm> {
    // SAFETY: localtime_r 只写我们给的 tm。
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t: libc::time_t = secs;
        (!libc::localtime_r(&t, &mut tm).is_null()).then_some(tm)
    }
}

/// 日志行开头的 `2026-11-14T08:30:00.123Z` 换成本地的「08:30:00」；认不出就原样。
fn log_line(l: &str) -> Value {
    let (stamp, text) = l.split_once(' ').unwrap_or(("", l));
    let n = |a: usize, b: usize| stamp.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let t = (|| {
        let (y, m, d, h, mi, sec) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?, n(17, 19)?);
        // Howard Hinnant 的 days_from_civil
        let y2 = if m <= 2 { y - 1 } else { y };
        let era = y2.div_euclid(400);
        let yoe = y2 - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        let tm = local(days * 86400 + h * 3600 + mi * 60 + sec)?;
        Some(format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec))
    })();
    match t {
        Some(t) => json!({"time": t, "text": text}),
        None => json!({"time": "", "text": l}),
    }
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / 1048576.0)
}

fn name_of(r: &Value) -> String {
    let n = s(r, "name");
    if n.is_empty() { s(r, "dir").to_string() } else { n.to_string() }
}

/// 状态的字（给人看）。
fn state_word(st: &str) -> &'static str {
    match st {
        "error" => "出错",
        "unresponsive" => "没响应",
        "manifest_error" => "清单有错",
        "duplicate" => "重名",
        "gone" => "不在了",
        "starting" => "启动中",
        "running" => "在跑",
        "stopped" => "已停",
        "discovered" => "等你启用",
        _ => "",
    }
}

/// 五组：0 等你、1 出了问题、2 在跑、3 已停、4 主题（E10）。
fn group_of(st: &str) -> Option<usize> {
    Some(match st {
        "discovered" => 0,
        "error" | "unresponsive" | "manifest_error" | "duplicate" | "gone" => 1,
        "running" | "starting" => 2,
        "stopped" => 3,
        "enabled" => 4,
        _ => return None,
    })
}

const GROUPS: [(&str, &str); 5] = [("等你", "call"), ("出了问题", "alert"), ("在跑", "plain"), ("已停", "plain"), ("主题", "plain")];

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

impl Mgr {
    /// 显示的状态：点了还没结论的按点的算。
    fn st<'a>(&'a self, key: &str, r: &'a Value) -> &'a str {
        match self.opt.get(key) {
            Some(&"asking") | None => s(r, "state"),
            Some(o) => o,
        }
    }

    fn rows(&self, sel: Option<&str>) -> Vec<Value> {
        let mut groups: [Vec<(&String, &Value)>; 5] = Default::default();
        for (k, r) in &self.recs {
            if let Some(g) = group_of(self.st(k, r)) {
                groups[g].push((k, r));
            }
        }
        let mut out = vec![];
        for (g, items) in groups.iter_mut().enumerate() {
            if items.is_empty() {
                continue;
            }
            items.sort_by_key(|(k, r)| (name_of(r), (*k).clone()));
            let (gt, tone) = GROUPS[g];
            out.push(json!({"type": "group", "key": gt, "text": gt, "count": items.len().to_string(), "tone": tone}));
            for (k, r) in items.iter() {
                out.push(self.row(k, r, sel == Some(k.as_str())));
            }
        }
        out
    }

    fn row(&self, key: &str, r: &Value, sel: bool) -> Value {
        let st = self.st(key, r);
        // 固定的插件（插件管理自己，B3）：不画开关，谁也停不了它
        let fixed = r["fixed"] == true;
        let builtin = s(r, "source") == "builtin";
        let src = if builtin { "内置" } else { "你放进来的" };
        let since = r["state_since_unix_ms"].as_u64().map(clock).unwrap_or_default();
        let status;
        let sub: String;
        let (mut hl, mut hlend) = (String::new(), false);
        // 开关画不画、是不是开着；按钮只给没在用的主题
        let (mut sw, mut on, mut button) = (false, false, Value::Null);
        match st {
            "discovered" => {
                status = "ask";
                sub = "新放进来的".into();
                hl = "等你启用".into();
                hlend = true;
                sw = true;
                on = self.opt.get(key) == Some(&"asking");
            }
            "error" | "unresponsive" | "manifest_error" | "duplicate" | "gone" => {
                status = match st {
                    "error" => "error",
                    "unresponsive" => "hang",
                    _ => "unusable",
                };
                hl = state_word(st).into();
                let reason = s(r, "reason").lines().next().unwrap_or("").to_string();
                sub = if reason.is_empty() && st == "gone" {
                    "文件夹不在了".into()
                } else {
                    reason
                };
                sw = matches!(st, "error" | "unresponsive") && !fixed;
                on = true;
            }
            "running" | "starting" => {
                status = if st == "running" { "run" } else { "start" };
                let tail = match r["mem"].as_u64() {
                    Some(m) if st == "running" => mb(m),
                    _ => state_word(st).into(),
                };
                sub = match (fixed, st) {
                    (true, "running") => format!("{src} · 一直开着 · {tail}"),
                    _ => format!("{src} · {tail}"),
                };
                sw = !fixed;
                on = true;
            }
            "stopped" => {
                status = "stopped";
                sub = "你停用的".into();
                sw = true;
            }
            _ => {
                // 主题：正在用的那一套画对勾，没有按钮
                let used = r["in_use"] == true;
                status = if used { "done" } else { "stopped" };
                sub = if used { format!("{src} · 正在用") } else { src.into() };
                if !used {
                    button = json!({"text": "用这套", "action": act("use-theme", json!([key]))});
                }
            }
        }
        // P6：清单多写了没同意过的 uses，那几项下一代被拒，要重新启用
        if r["uses_changed"] == true && hl.is_empty() {
            hl = "清单改过，要重新启用".into();
        }
        // 主题那一行右边是按钮，不写钟点
        let since = if st == "enabled" { String::new() } else { since };
        // 开关的事件里写着点了要变成什么：没有结论以前画的还是现在这样
        let switch = if sw {
            json!({"on": on, "action": act("toggle", json!([key, !on]))})
        } else {
            Value::Null
        };
        json!({"type": "row", "key": key, "text": name_of(r), "note": s(r, "version"), "status": status, "since": since,
            "sub": sub, "hl": hl, "hl_end": hlend, "selected": sel, "action": act("select", json!([key])),
            "switch": switch, "button": button})
    }

    fn counts(&self) -> String {
        if self.too_many {
            return "插件超过 200 个，列不出来".into();
        }
        let mut n = [0usize; 5];
        for (k, r) in &self.recs {
            if let Some(g) = group_of(self.st(k, r)) {
                n[g] += 1;
            }
        }
        let mut parts = vec![format!("{} 个", self.recs.len())];
        for (i, w) in [(2, "在跑"), (0, "等你启用"), (1, "出了问题")] {
            if n[i] > 0 {
                parts.push(format!("{} 个{w}", n[i]));
            }
        }
        parts.join(" · ")
    }

    /// 右边：选中那个插件的详情。说明、原因写的是「最多几行」：地方不够时主程序先压它们，按钮留在看得见的地方。
    fn detail(&self, view: &View) -> Vec<Value> {
        let Some((key, r)) = view.sel.as_deref().and_then(|k| self.recs.get_key_value(k)) else {
            return vec![json!({"type": "text", "text": "选一个插件看它的详情", "shade": "faint"})];
        };
        let st = self.st(key, r);
        let fixed = r["fixed"] == true;
        let mut meta = vec![s(r, "version").to_string()];
        if !s(r, "author").is_empty() {
            meta.push(s(r, "author").into());
        }
        meta.push(s(r, "dir").into());
        let meta: Vec<String> = meta.into_iter().filter(|m| !m.is_empty()).collect();
        let mut out = vec![
            json!({"type": "text", "text": name_of(r), "style": "strong", "lines": 1, "label": "详情:名字"}),
            json!({"type": "text", "text": meta.join(" · "), "style": "small", "shade": "faint", "lines": 1, "label": "详情:版本"}),
        ];
        // 清单写了 detached = "keep" 的：先写这一行，说明再长也挤不掉它
        let desc = match (r["keep"].as_bool() == Some(true), s(r, "description")) {
            (true, "") => KEEP_LINE.to_string(),
            (true, d) => format!("{KEEP_LINE}\n{d}"),
            (false, d) => d.to_string(),
        };
        if !desc.is_empty() {
            out.push(json!({"type": "text", "text": desc, "shade": "dim", "max_lines": 2, "label": "详情:说明"}));
        }
        let button = |text: &str, tone: &str| json!({"type": "button", "text": text, "tone": tone, "action": act("act", json!([text]))});
        // 固定的插件停不了：出错、没响应时只留「重启」
        let stop = || (!fixed).then(|| button("停用", "plain"));
        let why = |or: &str| if s(r, "reason").is_empty() { or } else { s(r, "reason") }.to_string();
        // 要人管的画一张卡片：标题、原因、该怎么办、按钮
        let card = match st {
            "discovered" => Some(("新放进来的，还没有运行过。".into(), "", vec![button("启用", "call")])),
            "error" => Some((why(""), "", vec![button("重启", "alert")].into_iter().chain(stop()).collect())),
            "unresponsive" => {
                let b = vec![button("重启", "alert")].into_iter().chain(stop()).collect();
                Some((why("插件 3 秒没有回应，可能在忙。"), "", b))
            }
            "manifest_error" => Some((why(""), "改好清单它会自己再认", vec![])),
            "duplicate" => Some((why(""), "删掉多余的那一份", vec![])),
            "gone" => Some((why("这个插件的文件夹不在了。"), "把文件夹放回来，或者停用它", stop().into_iter().collect())),
            _ => None,
        };
        if let Some((why, fix, buttons)) = card {
            // 原因、该怎么办一共最多 6 行
            let lines = if fix.is_empty() { 6 } else { 5 };
            let mut kids = vec![json!({"type": "text", "text": why, "max_lines": lines, "label": "详情:原因"})];
            if !fix.is_empty() {
                kids.push(json!({"type": "text", "text": fix, "label": "详情:该怎么办"}));
            }
            if !buttons.is_empty() {
                kids.push(json!({"type": "toolbar", "children": buttons}));
            }
            let (tone, since) = (if st == "discovered" { "call" } else { "alert" }, r["state_since_unix_ms"].as_u64().map(clock));
            out.push(
                json!({"type": "card", "key": "card", "text": state_word(st), "tone": tone, "since": since.unwrap_or_default(),
                "label": "详情:卡片", "children": kids}),
            );
        } else if matches!(st, "running" | "starting") && !fixed {
            // 固定的插件在跑时不能重启，也不画这个按钮
            out.push(button("重启", "plain"));
        }
        let pid = r["pid"].as_i64();
        let mem = match (pid, r["mem"].as_u64()) {
            (Some(_), Some(m)) => mb(m),
            _ => "没在跑".into(),
        };
        let proc = match pid {
            Some(p) => format!("进程号 {p} · 第 {} 代", r["generation"]),
            None => "没在跑".into(),
        };
        for (k, v) in [("文件夹", s(r, "path")), ("内存", &mem), ("进程", &proc)] {
            out.push(json!({"type": "kv", "text": k, "value": v}));
        }
        // 一行日志都没有（没运行过、刚选中还没问回来）时不画这一块
        if matches!(s(r, "kind"), "ui" | "process") && !view.log.is_empty() {
            let lines: Vec<Value> = view.log.iter().map(|l| log_line(l)).collect();
            out.push(json!({"type": "group", "text": "日志"}));
            out.push(json!({"type": "log", "key": "log", "first": view.log_first, "lines": lines, "label": "详情:日志"}));
        }
        out
    }

    fn page(&self, view: &View) -> Value {
        let mut kids = vec![
            json!({"type": "header", "text": "插件"}),
            json!({"type": "text", "text": self.counts(), "style": "small", "shade": "faint", "lines": 1, "label": "插件管理:数"}),
            json!({"type": "divider"}),
        ];
        // 主程序自己的毛病，一样一行
        kids.extend(self.health.iter().map(|h| {
            let since = h["since_unix_ms"].as_u64().map(|t| format!("{} 起　", clock(t))).unwrap_or_default();
            json!({"type": "banner", "text": format!("{since}{}", s(h, "text")), "tone": "alert", "label": "插件管理:毛病"})
        }));
        kids.push(json!({"type": "split", "label": "插件管理:详情",
            "left": [{"type": "list", "key": "rows", "label": "插件列表", "children": self.rows(view.sel.as_deref())}],
            "right": self.detail(view)}));
        json!({"type": "page", "children": kids})
    }

    /// 把一个视图该显示的发出去，没变就不发。
    fn render(&mut self, cx: &Ctx<Mgr>, view: u64) -> Result<(), Error> {
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        let page = self.page(v);
        if v.sent != page {
            cx.ui(view, &page)?;
            self.views.get_mut(&view).expect("刚找到").sent = page;
        }
        Ok(())
    }

    fn render_all(&mut self, cx: &Ctx<Mgr>) -> Result<(), Error> {
        let views: Vec<u64> = self.views.keys().copied().collect();
        views.into_iter().try_for_each(|v| self.render(cx, v))
    }

    /// 握手后、自己重启后：重新要一遍（C9：`watch` 订阅随旧一代作废）。
    fn start(&mut self, cx: &Ctx<Mgr>) -> Result<(), Error> {
        self.started = true;
        cx.call_then(CAP, "watch", json!({}), |_, _, r| r.map(|_| ()))?;
        cx.call_then(CAP, "health", json!({}), |m, cx, r| {
            m.health = r?["items"].as_array().cloned().unwrap_or_default();
            m.render_all(cx)
        })?;
        self.list(cx)
    }

    fn list(&mut self, cx: &Ctx<Mgr>) -> Result<(), Error> {
        cx.call_then(CAP, "list", json!({}), |m, cx, r| {
            match r {
                Ok(Value::Array(a)) => {
                    m.too_many = false;
                    m.recs = a.into_iter().map(|r| (s(&r, "key").to_string(), r)).collect();
                }
                Err(Error::Remote(e)) if e.code == "too_many" => {
                    m.too_many = true;
                    m.recs.clear();
                }
                Ok(_) => {}
                Err(e) => return Err(e),
            }
            m.drop_lost();
            m.render_all(cx)
        })?;
        Ok(())
    }

    /// 选中的、点了还没结论的，从列表里没了就忘掉。
    fn drop_lost(&mut self) {
        let recs = &self.recs;
        self.opt.retain(|k, _| recs.contains_key(k));
        for v in self.views.values_mut() {
            if v.sel.as_ref().is_some_and(|k| !recs.contains_key(k)) {
                v.sel = None;
            }
        }
    }

    /// 每 5 秒：内存（`list` 带着）和每个视图选中那个插件的日志。没有视图开着就什么都不问。
    fn poll(&mut self, cx: &Ctx<Mgr>) -> Result<(), Error> {
        if self.views.is_empty() {
            return Ok(());
        }
        self.list(cx)?;
        let mut asked: Vec<String> = vec![];
        for key in self.views.values().filter_map(|v| v.sel.clone()) {
            let Some(r) = self.recs.get(&key) else { continue };
            if !matches!(s(r, "kind"), "ui" | "process") || asked.contains(&key) {
                continue;
            }
            asked.push(key.clone());
            cx.call_then(CAP, "logs", json!({"id": s(r, "id"), "lines": LOG_LINES}), move |m, cx, r| {
                let lines: Vec<String> = r?["lines"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                for v in m.views.values_mut().filter(|v| v.sel.as_deref() == Some(key.as_str())) {
                    set_log(v, &key, lines.clone());
                }
                m.render_all(cx)
            })?;
        }
        Ok(())
    }

    /// 选中一个插件：清掉旧日志，马上要一次它的日志。
    fn select(&mut self, cx: &Ctx<Mgr>, view: u64, key: String) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        if v.sel.as_deref() == Some(key.as_str()) {
            return Ok(());
        }
        v.sel = Some(key.clone());
        v.log.clear();
        v.log_of = None;
        self.render(cx, view)?;
        let Some(r) = self.recs.get(&key) else { return Ok(()) };
        if matches!(s(r, "kind"), "ui" | "process") {
            let id = s(r, "id").to_string();
            cx.call_then(CAP, "logs", json!({"id": id, "lines": LOG_LINES}), move |m, cx, r| {
                let lines: Vec<String> = r?["lines"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                if let Some(v) = m.views.get_mut(&view).filter(|v| v.sel.as_deref() == Some(key.as_str())) {
                    set_log(v, &key, lines);
                }
                m.render(cx, view)
            })?;
        }
        Ok(())
    }

    /// 启用：你放进来的插件第一次启用先问一声（E10）。要不要问、框上写什么，看记录里核心给的 `ask`；
    /// 答了「启用」时把框上那一份的 `copy` 带上，核心核对过还是那一份才启用。
    fn enable(&mut self, cx: &Ctx<Mgr>, view: u64, key: &str) -> Result<(), Error> {
        let Some(r) = self.recs.get(key) else { return Ok(()) };
        let (id, name) = (s(r, "id").to_string(), name_of(r));
        if let (Some(title), Some(text)) = (r["ask"]["title"].as_str(), r["ask"]["text"].as_str()) {
            let (title, text, copy) = (title.to_string(), text.to_string(), s(r, "copy").to_string());
            let key2 = key.to_string();
            self.opt.insert(key.into(), "asking");
            let asked = cx.confirm(view, &title, &text, &["启用", "取消"], None, Some(1), move |m, cx, a| {
                if m.opt.get(&key2) == Some(&"asking") {
                    m.opt.remove(&key2);
                }
                match a {
                    Answer::Button(0) => m.act_with(cx, "enable", &key2, &id, &name, Some(&copy)),
                    _ => m.render_all(cx),
                }
            });
            if let Err(e) = asked {
                self.opt.remove(key);
                return Err(e);
            }
            return self.render_all(cx);
        }
        self.act(cx, "enable", key, &id, &name)
    }

    /// 停用：有已启用的插件在用它提供的能力（`used_by` 不空），先问一声（P6）。
    /// 谁在用按现在记着的列表算，不靠这一项上次发来的 `used_by`：别的插件启用、停用时它不会重发。
    fn disable(&mut self, cx: &Ctx<Mgr>, view: u64, key: &str) -> Result<(), Error> {
        let Some(r) = self.recs.get(key) else { return Ok(()) };
        let (id, name) = (s(r, "id").to_string(), name_of(r));
        let provides: Vec<&str> = r["provides"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let users: Vec<String> = self
            .recs
            .values()
            .filter(|u| matches!(s(u, "state"), "running" | "starting" | "unresponsive" | "error" | "enabled"))
            .filter(|u| {
                u["uses"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x.as_str().is_some_and(|x| provides.contains(&x))))
            })
            .map(name_of)
            .collect();
        if users.is_empty() {
            return self.act(cx, "disable", key, &id, &name);
        }
        let text = format!("{}正在用它。停了以后，{}里会显示「{name} 插件停着」。", users.join("、"), users.join("、"));
        let key2 = key.to_string();
        self.opt.insert(key.into(), "asking");
        let asked = cx.confirm(
            view,
            &format!("停用「{name}」？"),
            &text,
            &["停用", "取消"],
            Some(0),
            Some(1),
            move |m, cx, a| {
                if m.opt.get(&key2) == Some(&"asking") {
                    m.opt.remove(&key2);
                }
                match a {
                    Answer::Button(0) => m.act(cx, "disable", &key2, &id, &name),
                    _ => m.render_all(cx),
                }
            },
        );
        if let Err(e) = asked {
            self.opt.remove(key);
            return Err(e);
        }
        self.render_all(cx)
    }

    /// 动作发出去就显示成新状态，不等结论；没成弹一条 error 通知（E10）。
    fn act(&mut self, cx: &Ctx<Mgr>, method: &'static str, key: &str, id: &str, name: &str) -> Result<(), Error> {
        self.act_with(cx, method, key, id, name, None)
    }

    /// 同 `act`；`copy` 是确认框上那一份的记号，带上它核心会核对（`host.plugins` 的 `enable`）。
    fn act_with(&mut self, cx: &Ctx<Mgr>, method: &'static str, key: &str, id: &str, name: &str, copy: Option<&str>) -> Result<(), Error> {
        let show = if method == "disable" { "stopped" } else { "starting" };
        if !(method == "disable" && self.recs.get(key).is_some_and(|r| s(r, "state") == "gone")) {
            self.opt.insert(key.into(), show);
        }
        let (key, name, rid) = (key.to_string(), name.to_string(), id.to_string());
        let args = match copy {
            Some(c) => json!({"id": id, "copy": c}),
            None => json!({"id": id}),
        };
        cx.call_then(CAP, method, args, move |m, cx, r| {
            // 写进日志：出了问题好查，检查也看它（m_action_failed）
            let code = match &r {
                Ok(_) => "ok".to_string(),
                Err(Error::Remote(c)) => c.code.clone(),
                Err(e) => e.to_string(),
            };
            eprintln!("{method} {rid} 的回包：{code}");
            if m.opt.get(&key) == Some(&show) {
                m.opt.remove(&key);
            }
            // 回包是 failed 并且它现在是「出错」：主程序已经弹了那条「出错」的通知，这里不重复（E5）。
            // failed 也可能是清单变坏、文件夹没了，那时主程序不弹，这里要弹。
            // 核心先发「状态变了」再回包，所以这时记着的状态已经是最后的
            let errored = m.recs.get(&key).is_some_and(|r| s(r, "state") == "error");
            if let Err(e) = r
                && !(errored && matches!(&e, Error::Remote(c) if c.code == "failed"))
            {
                let what = match method {
                    "enable" => "启用",
                    "disable" => "停用",
                    _ => "重启",
                };
                // failed 时核心给的原因是「不在列表里了」这类；记着的现状（和列表那一行写的一样）说得更清楚
                let now = m
                    .recs
                    .get(&key)
                    .map(|r| (state_word(s(r, "state")), s(r, "reason").lines().next().unwrap_or("").to_string()));
                let why = match (&e, now) {
                    (Error::Remote(c), Some((w, why))) if c.code == "failed" && !w.is_empty() => {
                        if why.is_empty() {
                            format!("现在是「{w}」")
                        } else {
                            format!("{w}：{why}")
                        }
                    }
                    (Error::Remote(c), _) => c.text.clone().unwrap_or_else(|| c.code.clone()),
                    (e, _) => e.to_string(),
                };
                cx.notify(Level::Error, &format!("{name}：{what}没成。{why}"))?;
            }
            m.render_all(cx)
        })?;
        self.render_all(cx)
    }

    fn event(&mut self, cx: &Ctx<Mgr>, data: &Value) -> Result<(), Error> {
        if let Some(h) = data.get("health") {
            self.health = h["items"].as_array().cloned().unwrap_or_default();
        } else if data["removed"] == true {
            self.recs.remove(s(data, "key"));
            self.drop_lost();
        } else {
            let key = s(data, "key").to_string();
            let mut r = data.clone();
            // `changed` 不带内存：沿用上次问到的，进程换了就没有
            if let Some(old) = self.recs.get(&key)
                && old["pid"] == r["pid"]
            {
                r["mem"] = old["mem"].clone();
            }
            self.recs.insert(key, r);
        }
        self.render_all(cx)
    }
}

/// 日志换成新的一批。新的开头接着旧的哪一行，`first` 就往后挪几行：人往上翻着看时，看的那几行不动。
fn set_log(v: &mut View, key: &str, lines: Vec<String>) {
    if v.log_of.as_deref() != Some(key) {
        v.log_of = Some(key.into());
        v.log_first = 0;
        v.log = lines;
        return;
    }
    if v.log == lines {
        return;
    }
    let shift = (0..v.log.len())
        .find(|&k| {
            let rest = &v.log[k..];
            lines.len() >= rest.len() && lines[..rest.len()] == *rest
        })
        .unwrap_or(v.log.len());
    v.log_first += shift as i64;
    v.log = lines;
}

fn main() {
    App::new(Mgr::default())
        .on_theme(|m, cx, _| if m.started { Ok(()) } else { m.start(cx) })
        .on_open(|m, cx, view, _, _| {
            m.views.insert(view, View::default());
            m.render(cx, view)
        })
        .on_close(|m, _, view| {
            m.views.remove(&view);
            Ok(())
        })
        .on_event(|m, cx, cap, name, data| if cap == CAP && name == "changed" { m.event(cx, data) } else { Ok(()) })
        .on("select", |m, cx, view, args| {
            let key = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            m.select(cx, view, key)
        })
        .on("toggle", |m, cx, view, args| {
            let key = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            let on = args.get(1).and_then(Value::as_bool).unwrap_or(false);
            let Some(r) = m.recs.get(&key) else { return m.render(cx, view) };
            if r["fixed"] == true {
                // 固定的插件不画开关；万一点到了也不发 call
                return m.render(cx, view);
            }
            let st = m.st(&key, r).to_string();
            match (on, st.as_str()) {
                (true, "discovered" | "stopped") => m.enable(cx, view, &key),
                (false, "running" | "starting" | "unresponsive" | "error") => m.disable(cx, view, &key),
                _ => m.render(cx, view),
            }
        })
        // 卡片、详情里的按钮：参数是按钮上的字
        .on("act", |m, cx, view, args| {
            let what = args.first().and_then(Value::as_str).unwrap_or("");
            let Some(key) = m.views.get(&view).and_then(|v| v.sel.clone()) else {
                return Ok(());
            };
            let Some(r) = m.recs.get(&key) else { return Ok(()) };
            let (id, name) = (s(r, "id").to_string(), name_of(r));
            match what {
                "启用" => m.enable(cx, view, &key),
                // 固定的插件只在出错、没响应时有「重启」
                "重启" if r["fixed"] != true || matches!(s(r, "state"), "error" | "unresponsive") => m.act(cx, "restart", &key, &id, &name),
                "停用" if r["fixed"] != true => m.disable(cx, view, &key),
                _ => Ok(()),
            }
        })
        .on("use-theme", |m, cx, _, args| {
            let key = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            let Some(r) = m.recs.get(&key) else { return Ok(()) };
            let (id, name) = (s(r, "id").to_string(), name_of(r));
            cx.call_then(CAP, "set_theme", json!({"id": id}), move |m, cx, r| {
                if let Err(e) = r {
                    let why = match &e {
                        Error::Remote(c) => c.text.clone().unwrap_or_else(|| c.code.clone()),
                        e => e.to_string(),
                    };
                    cx.notify(Level::Error, &format!("{name}：换主题没成。{why}"))?;
                }
                m.render_all(cx)
            })?;
            Ok(())
        })
        .every(POLL, |m, cx| m.poll(cx))
        .run();
}
