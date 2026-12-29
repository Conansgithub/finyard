//! 工作区总览插件的数据那一半：仓库和工作区、会话落在哪个工作区、5 态总览的行、选中那一行的详情。
//! 都是从状态直接算出来的，不碰管道，单独单测。界面上的字也在这里定。
use finyard_chat::fleet::{Fleet, Id, Prov};
use finyard_chat::place::wt_name;
use finyard_chat::{GROUPS, clock, n, s, span, state_word, usd};
use finyard_plugin::agent::{State5, SummaryExt};
use finyard_plugin::serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub mod agents;
pub mod repos;
pub mod ui;

/// 列表最多放几行。声明式界面一棵树最多 500 个节点，留出右边那一栏（最多 [`MAX_HERE`] 个会话，或者全部仓库）和按钮的。
pub const MAX_ROWS: usize = 400;
/// 详情里最多列几个会话。
pub const MAX_HERE: usize = 50;

/// 没提交的改动。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Changes {
    pub staged: u64,
    pub unstaged: u64,
    pub untracked: u64,
    pub conflicted: u64,
}

impl Changes {
    pub fn total(&self) -> u64 {
        self.staged + self.unstaged + self.untracked + self.conflicted
    }

    /// 「已暂存 1、没暂存 2」，是 0 的不写；全是 0 写「没有改动」。
    pub fn text(&self) -> String {
        let all = [
            (self.conflicted, "冲突"),
            (self.staged, "已暂存"),
            (self.unstaged, "没暂存"),
            (self.untracked, "没跟踪"),
        ];
        let parts: Vec<String> = all.iter().filter(|x| x.0 > 0).map(|(k, w)| format!("{w} {k}")).collect();
        if parts.is_empty() { "没有改动".into() } else { parts.join("、") }
    }
}

/// `host.worktree` 的 `status` 回的。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub upstream: String,
    pub ahead: u64,
    pub behind: u64,
    pub changes: Changes,
}

impl Status {
    pub fn from_value(v: &Value) -> Status {
        Status {
            upstream: s(v, "upstream").into(),
            ahead: n(v, "ahead"),
            behind: n(v, "behind"),
            changes: Changes {
                staged: n(v, "staged"),
                unstaged: n(v, "unstaged"),
                untracked: n(v, "untracked"),
                conflicted: n(v, "conflicted"),
            },
        }
    }

    /// 和上游差几个提交。没有上游、不差是空的。
    fn drift(&self) -> String {
        let all = [(self.ahead, "领先"), (self.behind, "落后")];
        let parts: Vec<String> = all.iter().filter(|x| x.0 > 0).map(|(k, w)| format!("{w} {k}")).collect();
        parts.join(" · ")
    }
}

/// 一个工作区。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wt {
    /// `wt_id`，只用核心给的
    pub id: String,
    pub path: String,
    /// 分支名；游离的写提交号
    pub name: String,
    pub head: String,
    pub main: bool,
    /// 不在任何分支上：只在这里的提交，工作区一删就没有名字能找到它们了
    pub detached: bool,
    pub locked: bool,
    /// 文件夹没了，只剩登记
    pub gone: bool,
    /// 还没问到是 `None`
    pub st: Option<Status>,
    /// 问它的状态出了什么错
    pub err: String,
}

impl Wt {
    fn from_entry(v: &Value) -> Wt {
        let b = |k: &str| v[k] == true;
        Wt {
            id: s(v, "wt_id").into(),
            path: s(v, "path").into(),
            name: wt_name(v),
            head: s(v, "head").into(),
            main: b("main"),
            detached: b("detached"),
            locked: b("locked"),
            gone: b("prunable"),
            st: None,
            err: String::new(),
        }
    }

    pub fn take_status(&mut self, v: &Value) {
        self.name = wt_name(v);
        self.head = s(v, "head").into();
        self.detached = v["detached"] == true;
        self.st = Some(Status::from_value(v));
        self.err.clear();
    }

    /// 列表里那半句：「有改动 3 · 领先 2」「干净」。
    fn brief(&self) -> String {
        if self.gone {
            return "文件夹没了".into();
        }
        let Some(st) = &self.st else {
            return if self.err.is_empty() { "在看…".into() } else { "看不了".into() };
        };
        let mut parts = vec![match st.changes.total() {
            0 => "干净".to_string(),
            k if st.changes.conflicted > 0 => format!("有改动 {k}（冲突 {}）", st.changes.conflicted),
            k => format!("有改动 {k}"),
        }];
        parts.extend(Some(st.drift()).filter(|d| !d.is_empty()));
        parts.join(" · ")
    }
}

/// 一个登记的仓库。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Repo {
    /// 主工作区的路径
    pub root: String,
    /// 给人看的名字；两个仓库的文件夹同名时带上一级（见 [`name_all`]）
    pub name: String,
    /// 不含裸仓库自己那一项
    pub wts: Vec<Wt>,
    pub loaded: bool,
    /// 工作区太多，核心只给了前面的
    pub truncated: bool,
    pub err: String,
}

impl Repo {
    pub fn new(root: &str) -> Repo {
        Repo {
            root: root.into(),
            name: repos::short(root),
            ..Repo::default()
        }
    }

    /// `list` 回的。还在的工作区留着上次问到的状态，等新的来了再换，中间不闪一下。
    pub fn take_list(&mut self, v: &Value) {
        let mut old: HashMap<String, Wt> = self.wts.drain(..).map(|w| (w.id.clone(), w)).collect();
        let list = v["list"].as_array().map_or(&[][..], Vec::as_slice);
        self.wts = list
            .iter()
            .filter(|w| w["bare"] != true)
            .map(|e| {
                let mut w = Wt::from_entry(e);
                if let Some(o) = old.remove(&w.id).filter(|_| !w.gone) {
                    (w.st, w.err) = (o.st, o.err);
                }
                w
            })
            .collect();
        self.loaded = true;
        self.truncated = v["truncated"] == true;
        self.err.clear();
    }
}

/// 定每个仓库给人看的名字：平常是文件夹名，几个重名的带上一级。
pub fn name_all(all: &mut [Repo]) {
    let short: Vec<String> = all.iter().map(|r| repos::short(&r.root)).collect();
    for (i, r) in all.iter_mut().enumerate() {
        let twin = short.iter().enumerate().any(|(j, x)| j != i && *x == short[i]);
        let up = std::path::Path::new(&r.root).parent().map(|p| repos::short(&p.to_string_lossy()));
        r.name = match up.filter(|u| twin && !u.is_empty() && u != "/") {
            Some(u) => format!("{u}/{}", short[i]),
            None => short[i].clone(),
        };
    }
}

/// 每个会话是几点进现在这个状态的。
#[derive(Default)]
pub struct Since(HashMap<Id, (State5, u64)>);

impl Since {
    /// 照现在的样子记一遍。返回刚从「在干活」变成别的那些会话：它们的工作区多半有了新改动。
    /// 头一次见到的用摘要的 `updated_ms`（插件比会话起得晚）；提供方没在跑时不记，回来以后再比。
    pub fn track(&mut self, fleet: &Fleet, now: u64) -> Vec<Id> {
        let mut done = vec![];
        for (prov, p, sm) in fleet.sessions().filter(|(_, p, _)| p.live()) {
            let id = Id::new(prov, s(sm, "conv"));
            let st = Fleet::state5(p, sm);
            match self.0.get_mut(&id) {
                Some(old) if old.0 == st => {}
                Some(old) => {
                    if old.0 == State5::Working {
                        done.push(id);
                    }
                    *old = (st, now);
                }
                None => {
                    self.0.insert(id, (st, n(sm, "updated_ms").min(now)));
                }
            }
        }
        self.0.retain(|id, _| fleet.sum(id).is_some());
        done
    }

    fn at(&self, id: &Id, sm: &Value) -> u64 {
        self.0.get(id).map_or_else(|| n(sm, "updated_ms"), |x| x.1)
    }
}

/// 列表里一行的号：`s:` 会话、`w:` 工作区、`r:` 仓库。
pub enum Key<'a> {
    Sess(Id),
    Wt(&'a str),
    Repo(&'a str),
    None,
}

impl Key<'_> {
    pub fn parse(key: &str) -> Key<'_> {
        match key.split_at_checked(2) {
            // 插件的 id 里没有 `/`，会话号里可以有
            Some(("s:", x)) => x.split_once('/').map_or(Key::None, |(p, c)| Key::Sess(Id::new(p, c))),
            Some(("w:", x)) => Key::Wt(x),
            Some(("r:", x)) => Key::Repo(x),
            _ => Key::None,
        }
    }
}

pub fn sess_key(id: &Id) -> String {
    format!("s:{}/{}", id.prov, id.conv)
}

/// 一个会话，和它落在哪个工作区。
pub struct Sess<'a> {
    pub id: Id,
    pub sm: &'a Value,
    pub p: &'a Prov,
    pub ext: SummaryExt,
    pub st: State5,
    /// 几点进这个状态的
    pub at: u64,
    /// `repos` 里的第几个、它的第几个工作区
    pub wt: Option<(usize, usize)>,
}

/// 这一刻的全部东西，几个视图共用一份。
pub struct Board<'a> {
    fleet: &'a Fleet,
    pub repos: &'a [Repo],
    /// 按 5 态的先后排好了
    pub sess: Vec<Sess<'a>>,
    now: u64,
}

fn rank(st: State5) -> usize {
    GROUPS.iter().position(|g| *g == st).unwrap_or(GROUPS.len())
}

/// 状态记号：0 在干活、1 在起或等别的代理、2 空闲、3 已停（不画）、4 等你、6 出错。和对话插件的会话列表一样。
fn mark(st: Option<State5>) -> i64 {
    match st {
        Some(State5::WaitingHuman) => 4,
        Some(State5::Working) => 0,
        Some(State5::WaitingAgent) => 1,
        Some(State5::Idle) => 2,
        Some(State5::Stopped) | None => 3,
    }
}

struct Row {
    key: String,
    status: i64,
    title: String,
    /// 标题后面的小字
    note: &'static str,
    sub: String,
    /// 第二行最前面加粗带颜色的字：只有 4（等你）、6（出错）两种记号有
    hl: &'static str,
    since: String,
    button: &'static str,
}

impl Row {
    fn json(self, sel: &str) -> Value {
        json!({"key": self.key, "group": false, "gtext": "", "gcount": "", "tone": 0, "status": self.status, "title": self.title,
            "note": self.note, "sub": self.sub, "hl": self.hl, "since": self.since, "button": self.button, "sel": self.key == sel})
    }
}

/// 组名那一行。`tone`：0 平常、1 等你、2 出了问题。
fn group(text: &str, count: &str, tone: i64) -> Value {
    json!({"key": "", "group": true, "gtext": text, "gcount": count, "tone": tone, "status": 3, "title": "", "note": "", "sub": "",
        "hl": "", "since": "", "button": "", "sel": false})
}

/// 超过 [`MAX_ROWS`] 的不放，最后一行说一声。
fn fit(mut rows: Vec<Value>) -> Vec<Value> {
    if rows.len() > MAX_ROWS {
        rows.truncate(MAX_ROWS - 1);
        rows.push(group("后面还有，放不下了", "", 0));
    }
    rows
}

fn act(key: &str, text: &str, kind: i64) -> Value {
    json!({"key": key, "text": text, "kind": kind})
}

fn kv(k: &str, v: impl Into<String>) -> Value {
    json!({"k": k, "v": v.into()})
}

impl<'a> Board<'a> {
    pub fn new(fleet: &'a Fleet, repos: &'a [Repo], since: &Since, now: u64) -> Board<'a> {
        let mut by_id: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut by_path: Vec<(&str, (usize, usize))> = vec![];
        for (i, r) in repos.iter().enumerate() {
            for (j, w) in r.wts.iter().enumerate() {
                by_id.insert(&w.id, (i, j));
                by_path.push((&w.path, (i, j)));
            }
        }
        // 一个工作区套在另一个里面时，取最里面的
        by_path.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        let mut sess: Vec<Sess> = fleet
            .sessions()
            .map(|(prov, p, sm)| {
                let id = Id::new(prov, s(sm, "conv"));
                // v1.1 的摘要带 `wt_id`；没带的（v1）看它的文件夹在哪个工作区里
                let cwd = std::path::Path::new(s(sm, "cwd"));
                let ext = SummaryExt::from_summary(sm);
                let wt = ext
                    .worktree
                    .as_deref()
                    .and_then(|w| by_id.get(w).copied())
                    .or_else(|| by_path.iter().find(|(p, _)| cwd.starts_with(p)).map(|x| x.1));
                Sess {
                    st: Fleet::state5(p, sm),
                    at: since.at(&id, sm),
                    id,
                    ext,
                    sm,
                    p,
                    wt,
                }
            })
            .collect();
        // 等你的：等得最久的在前。别的：刚进这个状态的在前（在干活的一直在动，按 `updated_ms` 排行会跳来跳去）
        sess.sort_by(|a, b| {
            let at = |x: &Sess| if x.st == State5::WaitingHuman { x.at } else { u64::MAX - x.at };
            (rank(a.st), at(a), &a.id).cmp(&(rank(b.st), at(b), &b.id))
        });
        Board { fleet, repos, sess, now }
    }

    pub fn wt(&self, at: (usize, usize)) -> &'a Wt {
        &self.repos[at.0].wts[at.1]
    }

    pub fn find_wt(&self, id: &str) -> Option<(usize, usize)> {
        self.repos
            .iter()
            .enumerate()
            .find_map(|(i, r)| r.wts.iter().position(|w| w.id == id).map(|j| (i, j)))
    }

    pub fn find_sess(&self, id: &Id) -> Option<&Sess<'a>> {
        self.sess.iter().find(|x| x.id == *id)
    }

    /// 开在这个工作区里的会话。
    pub fn here(&self, at: (usize, usize)) -> impl Iterator<Item = &Sess<'a>> {
        self.sess.iter().filter(move |x| x.wt == Some(at))
    }

    /// 「shop/task-a」
    pub fn place(&self, at: (usize, usize)) -> String {
        format!("{}/{}", self.repos[at.0].name, self.wt(at).name)
    }

    fn sess_place(&self, x: &Sess) -> String {
        match x.wt {
            Some(at) => self.place(at),
            None => repos::short(s(x.sm, "cwd")),
        }
    }

    fn label(&self, x: &Sess) -> String {
        self.fleet.label(&x.id.prov, x.ext.backend.as_deref())
    }

    /// 外部代理的进程现在怎么样：常驻、多久以后回收、已回收。
    fn process(&self, x: &Sess) -> String {
        if !x.p.up() {
            return "插件没在跑".into();
        }
        match x.st {
            State5::Stopped if s(x.sm, "state") == "broken" => "接不上".into(),
            State5::Stopped => "已回收".into(),
            _ => match x.ext.idle_deadline_ms {
                Some(t) => format!("{}后回收", span(t.saturating_sub(self.now))),
                None => "常驻".into(),
            },
        }
    }

    /// 用了多少：按美元记的写钱，别的写轮数。
    fn cost(&self, x: &Sess) -> String {
        match x.sm["total_usd"].as_f64().filter(|_| x.p.caps().budget_usd) {
            Some(d) => usd(d),
            None => format!("{} 轮", n(x.sm, "turns")),
        }
    }

    /// 在这个状态多久了。已停的写几点停的。
    fn since(&self, x: &Sess) -> String {
        if x.st == State5::Stopped {
            clock(x.at)
        } else {
            span(self.now.saturating_sub(x.at))
        }
    }

    /// `grouped`：在总览里，组名已经说了是什么状态，行里写它在哪个工作区（放最前，窄的时候先截后面的）；
    /// 不在总览里（工作区的详情）反过来：地方不用说，状态要说。
    fn sess_row(&self, x: &Sess, grouped: bool) -> Row {
        let broken = x.st == State5::Stopped && x.p.up() && s(x.sm, "state") == "broken";
        let ask = x.st == State5::WaitingHuman;
        let bg = n(x.sm, "bg");
        let mut sub = vec![];
        if grouped {
            sub.extend(Some(self.sess_place(x)).filter(|p| !p.is_empty()));
        } else if !broken && !ask {
            sub.push(state_word(x.st).to_string());
        }
        sub.push(self.label(x));
        // 在干活、等着的进程当然在；说它常驻是多话
        if matches!(x.st, State5::Idle | State5::Stopped) && !broken {
            sub.push(self.process(x));
        }
        if bg > 0 && x.st != State5::Stopped {
            sub.push(format!("后台 {bg} 个命令"));
        }
        sub.push(self.cost(x));
        Row {
            key: sess_key(&x.id),
            status: if broken { 6 } else { mark(Some(x.st)) },
            title: if s(x.sm, "title").is_empty() {
                "新对话".into()
            } else {
                s(x.sm, "title").into()
            },
            note: "",
            sub: sub.join(" · "),
            hl: if broken {
                "接不上"
            } else if ask && !grouped {
                "等你"
            } else {
                ""
            },
            since: self.since(x),
            button: "打开",
        }
    }

    fn wt_row(&self, at: (usize, usize), title: String) -> Row {
        let w = self.wt(at);
        let mut count = [0usize; GROUPS.len()];
        self.here(at).for_each(|x| count[rank(x.st)] += 1);
        let total: usize = count.iter().sum();
        // 最要紧的那个会话是什么状态，工作区就是什么状态
        let top = count.iter().position(|k| *k > 0).map(|i| GROUPS[i]);
        let mut sub = vec![w.brief()];
        if total > 0 {
            let live: Vec<String> = GROUPS
                .iter()
                .zip(count)
                .filter(|(g, k)| *k > 0 && **g != State5::Stopped)
                .map(|(g, k)| format!("{k} 个{}", state_word(*g)))
                .collect();
            sub.push(if live.is_empty() {
                format!("{total} 个会话都停了")
            } else {
                live.join("、")
            });
        }
        if w.locked {
            sub.push("锁着".into());
        }
        Row {
            key: format!("w:{}", w.id),
            status: if w.gone { 6 } else { mark(top) },
            title,
            note: if w.main { "主" } else { "" },
            sub: sub.join(" · "),
            hl: "",
            since: String::new(),
            button: "",
        }
    }

    /// 5 态总览：每组会话，最后是没有会话的工作区。空的组不画。
    pub fn overview(&self, sel: &str) -> Vec<Value> {
        let mut rows = vec![];
        for g in GROUPS {
            let all: Vec<&Sess> = self.sess.iter().filter(|x| x.st == g).collect();
            if all.is_empty() {
                continue;
            }
            let room = MAX_ROWS.saturating_sub(rows.len() + 2);
            rows.push(group(state_word(g), &all.len().to_string(), i64::from(g == State5::WaitingHuman)));
            rows.extend(all.iter().take(room).map(|x| self.sess_row(x, true).json(sel)));
            if all.len() > room {
                rows.push(group(&format!("还有 {} 个放不下，去「对话」里往下翻", all.len() - room), "", 0));
                return rows;
            }
        }
        let used: std::collections::HashSet<(usize, usize)> = self.sess.iter().filter_map(|x| x.wt).collect();
        let free: Vec<(usize, usize)> = self
            .repos
            .iter()
            .enumerate()
            .flat_map(|(i, r)| (0..r.wts.len()).map(move |j| (i, j)))
            .filter(|at| !used.contains(at))
            .collect();
        if !free.is_empty() {
            let room = MAX_ROWS.saturating_sub(rows.len() + 1);
            rows.push(group("没有会话的工作区", &free.len().to_string(), 0));
            rows.extend(free.iter().take(room + 1).map(|at| self.wt_row(*at, self.place(*at)).json(sel)));
        }
        fit(rows)
    }

    /// 按仓库列的工作区。
    pub fn spaces(&self, sel: &str) -> Vec<Value> {
        let mut rows = vec![];
        for (i, r) in self.repos.iter().enumerate() {
            let count = if r.truncated { format!("{}+", r.wts.len()) } else { r.wts.len().to_string() };
            rows.push(group(&r.name, if r.loaded { &count } else { "" }, if r.err.is_empty() { 0 } else { 2 }));
            if !r.err.is_empty() || !r.loaded || r.wts.is_empty() {
                let row = Row {
                    key: format!("r:{}", r.root),
                    status: if r.err.is_empty() { 3 } else { 6 },
                    title: repos::short(&r.root),
                    note: "",
                    sub: if !r.err.is_empty() {
                        r.err.clone()
                    } else if r.loaded {
                        "还没有工作区".into()
                    } else {
                        "在读…".into()
                    },
                    hl: if r.err.is_empty() { "" } else { "读不出来" },
                    since: String::new(),
                    button: "",
                };
                rows.push(row.json(sel));
            }
            rows.extend((0..r.wts.len()).map(|j| self.wt_row((i, j), self.wt((i, j)).name.clone()).json(sel)));
        }
        fit(rows)
    }

    /// 顶上那一行数。
    pub fn counts(&self) -> String {
        let mut parts: Vec<String> = GROUPS
            .iter()
            .map(|g| (g, self.sess.iter().filter(|x| x.st == *g).count()))
            .filter(|(_, k)| *k > 0)
            .map(|(g, k)| format!("{} {k}", state_word(*g)))
            .collect();
        if parts.is_empty() {
            parts.push("没有会话".into());
        }
        if self.fleet.more() {
            parts.push("更早的没列".into());
        }
        let wts: usize = self.repos.iter().map(|r| r.wts.len()).sum();
        parts.push(format!("{} 个仓库、{wts} 个工作区", self.repos.len()));
        let today = self.fleet.today_usd();
        if today > 0.0 {
            parts.push(format!("今天 {}", usd(today)));
        }
        parts.join(" · ")
    }

    /// 选中那一行的详情。`kind`（按钮）：0 平常、1 主要的、2 危险的。
    pub fn detail(&self, sel: &str) -> Value {
        let some = |name: &str, meta: String, kvs: Vec<Value>, acts: Vec<Value>, here: Vec<Value>| json!({"has": true, "name": name, "meta": meta, "kvs": kvs, "acts": acts, "here": here});
        match Key::parse(sel) {
            Key::Sess(id) => {
                if let Some(x) = self.find_sess(&id) {
                    let (kvs, acts) = self.sess_detail(x);
                    let title = self.sess_row(x, false).title;
                    let sep = if x.st == State5::Stopped { " · " } else { " " };
                    return some(&title, format!("{}{sep}{}", state_word(x.st), self.since(x)), kvs, acts, vec![]);
                }
            }
            Key::Wt(id) => {
                if let Some(at) = self.find_wt(id) {
                    let (kvs, acts) = self.wt_detail(at);
                    let here: Vec<Value> = self.here(at).take(MAX_HERE).map(|x| self.sess_row(x, false).json("")).collect();
                    let meta = match self.here(at).count() {
                        0 => "没有会话".into(),
                        k => format!("{k} 个会话"),
                    };
                    return some(&self.place(at), meta, kvs, acts, here);
                }
            }
            Key::Repo(root) => {
                if let Some(r) = self.repos.iter().find(|r| r.root == root) {
                    let meta = if !r.err.is_empty() {
                        format!("读不出来：{}", r.err)
                    } else {
                        "仓库".into()
                    };
                    return some(&r.name, meta, vec![kv("文件夹", &r.root)], vec![act("forget", "不再登记", 0)], vec![]);
                }
            }
            Key::None => {}
        }
        json!({"has": false, "name": "", "meta": "", "kvs": [], "acts": [], "here": []})
    }

    fn sess_detail(&self, x: &Sess) -> (Vec<Value>, Vec<Value>) {
        let branch = x.ext.branch.clone();
        let mut kvs = vec![kv("代理", self.label(x))];
        let mut acts = vec![act("open", "打开", 1), act("chat", "新对话", 0)];
        match x.wt {
            Some(at) => {
                let w = self.wt(at);
                kvs.push(kv("工作区", self.place(at)));
                kvs.push(kv("分支", branch.unwrap_or_else(|| w.name.clone())));
                kvs.push(kv("改动", w.brief()));
                acts.push(act("goto", "看工作区", 0));
            }
            None => {
                kvs.extend(branch.map(|b| kv("分支", b)));
                acts.push(act("adopt", "登记仓库", 0));
            }
        }
        kvs.push(kv("进程", self.process(x)));
        let turns = n(x.sm, "turns");
        kvs.push(kv(
            "用量",
            match x.sm["total_usd"].as_f64().filter(|_| x.p.caps().budget_usd) {
                Some(d) => format!("{turns} 轮 · {}", usd(d)),
                None => format!("{turns} 轮"),
            },
        ));
        kvs.push(kv("上次动静", clock(n(x.sm, "updated_ms"))));
        kvs.push(kv("文件夹", s(x.sm, "cwd")));
        (kvs, acts)
    }

    fn wt_detail(&self, at: (usize, usize)) -> (Vec<Value>, Vec<Value>) {
        let w = self.wt(at);
        let mut kvs = vec![kv("分支", &w.name)];
        if w.gone {
            kvs.push(kv("状态", "文件夹没了，只剩登记"));
        } else if !w.err.is_empty() {
            kvs.push(kv("状态", &w.err));
        } else if let Some(st) = &w.st {
            kvs.push(kv("改动", st.changes.text()));
            let up = match (st.upstream.as_str(), st.drift()) {
                ("", _) => "没有上游分支".into(),
                (u, d) if d.is_empty() => format!("{u} · 一样"),
                (u, d) => format!("{u} · {d}"),
            };
            kvs.push(kv("和上游", up));
        }
        kvs.push(kv("提交", w.head.get(..7).unwrap_or(&w.head)));
        if w.locked {
            kvs.push(kv("锁", "git worktree lock 锁着，先解锁才能清理"));
        }
        kvs.push(kv("文件夹", &w.path));
        let mut acts = vec![];
        if !w.gone {
            acts.push(act("chat", "新对话", 1));
        }
        if w.main {
            acts.push(act("forget", "不再登记", 0));
        } else if !w.locked && !w.gone {
            acts.push(act("clean", "清理", 0));
        }
        (kvs, acts)
    }

    /// 专为 264px 固定工作台左侧边栏设计的紧凑「仓库 → 工作区 → 会话」折叠树节点列表。
    ///
    /// 严禁输出旧版宽栏详情占位（「选一行看详情」）；每条会话严格按 `State5` 映射 5 态圆点，
    /// 高亮当前激活的工作区与会话，点击后由插件经壳层定向联动右侧主舞台与同目录终端。
    pub fn sidebar_tree(
        &self,
        collapsed_repos: &HashSet<String>,
        collapsed_wts: &HashSet<String>,
        active_wt: Option<&str>,
        active_conv: Option<&str>,
    ) -> Vec<Value> {
        // 声明式树单树上限 500 节点，树项控制在 120 个内并留足顶部工具栏和表单余量
        const MAX_TREE_ITEMS: usize = 120;
        let mut items: Vec<Value> = Vec::new();

        for (i, r) in self.repos.iter().enumerate() {
            if items.len() >= MAX_TREE_ITEMS {
                break;
            }
            let repo_collapsed = collapsed_repos.contains(&r.root);
            let arrow = if repo_collapsed { "▸" } else { "▾" };
            let sub = if !r.err.is_empty() {
                r.err.clone()
            } else if !r.loaded {
                "正在读取…".into()
            } else if r.wts.is_empty() {
                "暂无工作区".into()
            } else if r.truncated {
                format!("{}+ 个工作区", r.wts.len())
            } else {
                format!("{} 个工作区", r.wts.len())
            };
            let mut repo_row = json!({
                "type": "row",
                "key": format!("sb/r:{}", r.root),
                "label": format!("仓库:{}", r.name),
                "status": if r.err.is_empty() { Value::Null } else { json!("error") },
                "text": format!("{arrow} {}", r.name),
                "sub": sub,
                "hl": if r.err.is_empty() { "" } else { "读不出来" },
                "action": {"name": "sb-toggle-repo", "args": [r.root]},
                "button": {"text": "+ 工作区", "action": {"name": "sb-new-wt", "args": [r.root]}},
            });
            if r.err.is_empty() {
                repo_row["note"] = json!("");
            }
            items.push(repo_row);

            if repo_collapsed {
                continue;
            }

            for j in 0..r.wts.len() {
                if items.len() >= MAX_TREE_ITEMS {
                    break;
                }
                let at = (i, j);
                let w = self.wt(at);
                let here: Vec<&Sess> = self.here(at).collect();
                let wt_collapsed = collapsed_wts.contains(&w.id);
                let is_active_wt = active_wt == Some(w.id.as_str());

                let mut count = [0usize; GROUPS.len()];
                for x in &here {
                    count[rank(x.st)] += 1;
                }
                let top = count.iter().position(|k| *k > 0).map(|idx| GROUPS[idx]);
                let wt_status = if w.gone {
                    json!("error")
                } else {
                    match top {
                        Some(State5::WaitingHuman) => json!("ask"),
                        Some(State5::Working) => json!("run"),
                        Some(State5::WaitingAgent) => json!("start"),
                        Some(State5::Idle) => json!("stopped"),
                        Some(State5::Stopped) | None => Value::Null,
                    }
                };
                let wt_arrow = if here.is_empty() {
                    "·"
                } else if wt_collapsed {
                    "▸"
                } else {
                    "▾"
                };
                let mut sub_parts = vec![w.brief()];
                if !here.is_empty() {
                    sub_parts.push(format!("{} 个会话", here.len()));
                }
                if w.locked {
                    sub_parts.push("已锁定".into());
                }
                let mut wt_row = json!({
                    "type": "row",
                    "key": format!("sb/w:{}", w.id),
                    "label": format!("工作区:{}", w.name),
                    "status": wt_status,
                    "text": format!("  {wt_arrow} {}", w.name),
                    "note": if w.main { "主" } else { "" },
                    "sub": sub_parts.join(" · "),
                    "selected": is_active_wt && active_conv.is_none(),
                    "action": {"name": "sb-select-wt", "args": [w.id]},
                });
                if !w.gone {
                    wt_row["button"] = json!({"text": "+ 对话", "action": {"name": "sb-new-conv", "args": [w.id]}});
                }
                items.push(wt_row);

                // 当前激活工作区的紧凑操作条：一键新对话、折叠会话、删工作区（保留脏工作区二次确认）
                if is_active_wt && items.len() < MAX_TREE_ITEMS {
                    let mut bar_kids = Vec::new();
                    if !w.gone {
                        bar_kids.push(json!({
                            "type": "button",
                            "text": "+ 新对话",
                            "tone": "primary",
                            "action": {"name": "sb-new-conv", "args": [w.id]},
                        }));
                    }
                    if !here.is_empty() {
                        bar_kids.push(json!({
                            "type": "button",
                            "text": if wt_collapsed { "展开会话" } else { "收起会话" },
                            "tone": "plain",
                            "action": {"name": "sb-toggle-wt", "args": [w.id]},
                        }));
                    }
                    if w.main {
                        bar_kids.push(json!({
                            "type": "button",
                            "text": "移除登记",
                            "tone": "plain",
                            "action": {"name": "sb-forget-repo", "args": [r.root]},
                        }));
                    } else if !w.locked && !w.gone {
                        bar_kids.push(json!({
                            "type": "button",
                            "text": "删工作区",
                            "tone": "plain",
                            "action": {"name": "sb-clean-wt", "args": [w.id]},
                        }));
                    }
                    if !bar_kids.is_empty() {
                        items.push(json!({
                            "type": "toolbar",
                            "key": format!("sb/act:{}", w.id),
                            "children": bar_kids,
                        }));
                    }
                }

                if wt_collapsed {
                    continue;
                }

                for x in here {
                    if items.len() >= MAX_TREE_ITEMS {
                        break;
                    }
                    items.push(self.sidebar_sess_row(x, active_conv));
                }
            }
        }

        // 未归属任何已登记仓库的会话集中放到「其他会话」分组，避免丢失入口
        let orphans: Vec<&Sess> = self.sess.iter().filter(|x| x.wt.is_none()).collect();
        if !orphans.is_empty() && items.len() + 2 <= MAX_TREE_ITEMS {
            items.push(json!({
                "type": "group",
                "text": "其他会话",
                "count": orphans.len().to_string(),
                "tone": "plain",
            }));
            for x in orphans {
                if items.len() >= MAX_TREE_ITEMS {
                    break;
                }
                items.push(self.sidebar_sess_row(x, active_conv));
            }
        }

        items
    }

    fn sidebar_sess_row(&self, x: &Sess, active_conv: Option<&str>) -> Value {
        let broken = x.st == State5::Stopped && x.p.up() && s(x.sm, "state") == "broken";
        let status = if broken {
            json!("error")
        } else {
            match x.st {
                State5::WaitingHuman => json!("ask"),
                State5::Working => json!("run"),
                State5::WaitingAgent => json!("start"),
                State5::Idle | State5::Stopped => json!("stopped"),
            }
        };
        let conv_full = format!("{}/{}", x.id.prov, x.id.conv);
        let title = if s(x.sm, "title").is_empty() { "新对话" } else { s(x.sm, "title") };
        let mut sub = vec![self.label(x)];
        match x.st {
            State5::Idle => sub.push(self.process(x)),
            State5::Stopped if broken => {}
            State5::Stopped => sub.push("已停".into()),
            State5::WaitingAgent => sub.push("等协作".into()),
            State5::Working => sub.push("运行中".into()),
            State5::WaitingHuman => {}
        }
        let hl = if broken {
            "异常"
        } else if x.st == State5::WaitingHuman {
            "待拍板"
        } else {
            ""
        };
        json!({
            "type": "row",
            "key": format!("sb/{}", sess_key(&x.id)),
            "label": format!("会话:{title}"),
            "status": status,
            "text": format!("    {title}"),
            "sub": sub.join(" · "),
            "hl": hl,
            "since": self.since(x),
            "selected": active_conv == Some(conv_full.as_str()),
            "action": {"name": "sb-open-conv", "args": [sess_key(&x.id)]},
        })
    }
}

#[cfg(test)]
mod tests;
