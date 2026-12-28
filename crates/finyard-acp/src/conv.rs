//! 一个会话：条目、排队、卡片、现在接着的代理，和从这些推出来的摘要。
//! 只管自己的数据；起代理、停代理、存盘、发事件在 `engine.rs`。
use crate::driver::{Driver, Err, Pick, ToolState, ToolUp, err};
use crate::items::*;
use crate::store::Store;
use finyard_plugin::agent::{CoordEnv, IDLE_STOP_DEFAULT_SECS, Policy, State5, SummaryExt, UNLOAD_DEFAULT_SECS};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `info`、摘要里的 `provider`。
pub const PROVIDER: &str = "acp";
/// 人的话排队最多几条。
pub const QUEUE_MAX: usize = 5;
/// 核心交来的话排队最多几条。
pub const MAIL_MAX: usize = 64;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn s(v: &Value, k: &str) -> String {
    gs(v.as_object(), k).to_string()
}

fn gs<'a>(m: Option<&'a Map<String, Value>>, k: &str) -> &'a str {
    m.and_then(|m| m.get(k)).and_then(Value::as_str).unwrap_or("")
}

/// 为什么停这个代理。
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Stop {
    /// 空闲到点
    Idle,
    /// 一次性交办，这一轮交回了
    Done,
    /// 要重新挂协调工具
    Remount,
    /// 打断不停
    Interrupt,
    /// 驱动说它用不了了
    Dying,
    /// 接不上
    Broken,
    /// 到点没起来
    InitLate,
    Bye,
}

/// 现在接着的代理。
pub struct Live {
    pub driver: Box<dyn Driver>,
    pub ready: bool,
    pub stop: Option<Stop>,
    /// 起它的时候会话的协调通道。和会话现在的不一样，就要重新挂
    pub coord: Option<CoordEnv>,
    /// 协调工具真的挂上了
    pub mounted: bool,
    pub since: Instant,
}

pub struct Tool {
    pub n: u64,
    pub t0: Instant,
    /// 开始的时刻，Unix 微秒
    pub t0_us: u64,
    pub running: bool,
    /// 那一轮结束了它还没收尾：算后台任务
    pub bg: bool,
}

/// 要说给代理的一句话。
#[derive(Clone, Debug, Default)]
pub struct Say {
    pub qid: u64,
    pub text: String,
    /// 核心交来的：它的 `id`。这种人撤不掉
    pub mail: Option<String>,
    /// 核心还没记下「送到了」：先不说
    pub held: bool,
    /// 报「送到了」时说的是在排队：轮到它了要再报一声
    pub waited: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub n: u64,
    /// 回驱动时用的号
    pub key: String,
    /// 能选哪几样，先后和报给核心的一样
    pub picks: Vec<Pick>,
    pub agent_gen: u64,
    pub turn_seq: u64,
}

pub struct Conv {
    pub id: String,
    /// session、resumable、backend、cwd、worktree、title、title_set、model（选的）、seen_model（代理报的）、
    /// idle_stop_secs、unload_secs、ephemeral
    pub meta: Map<String, Value>,
    /// 变了还没写进底账的
    pub meta_new: Map<String, Value>,
    /// 读进内存的条目，`n` 从 1 起，下标是 n-1。`None`：没读进来
    pub items: Option<Vec<Map<String, Value>>>,
    pub rev: u64,
    /// 改过、还没编修订号的条目
    pub dirty: BTreeSet<u64>,
    /// 还没写进底账的条目（写盘失败了，留着重试）
    pub unsaved: BTreeSet<u64>,
    /// 上一次写盘失败的原因；写成了就清掉
    pub save_err: Option<String>,
    /// 出了、还没以 delta 发出去的字
    pub pending: BTreeMap<u64, String>,
    pub turns: u64,
    pub total_usd: f64,
    /// 代理报的这个会话累计花了多少，上一轮结束时的。下一轮减去它就是那一轮的
    pub session_usd: f64,
    pub last: String,
    pub updated_ms: u64,
    act: VecDeque<(u64, u32)>,
    pub sum: Value,
    pub upto: u64,

    /// 正在出字的那一条：（代理给的段号，条目）
    pub open: Option<(Option<String>, u64)>,
    pub tools: HashMap<String, Tool>,
    /// 还在等人答的卡片，键是条目里的 `req`
    pub cards: BTreeMap<String, Card>,
    pub busy: bool,
    /// 这一轮的话已经交给代理了
    pub written: bool,
    pub interrupted: bool,
    /// 第几轮，从 1 数
    pub turn_seq: u64,
    pub turn_t0: Instant,
    /// 交给代理的这一句
    pub current: Option<Say>,
    /// 正在起的时候换的模型：起来以后再换
    pub model_pending: Option<String>,
    pub queue: VecDeque<Say>,
    pub next_qid: u64,

    pub live: Option<Live>,
    /// 代理第几次起。插件活着期间只增不减
    pub agent_gen: u64,
    /// 代理在停：话先排着
    pub closing: bool,
    pub broken: Option<String>,
    /// 上一个代理是怎么停的，唤醒时照它说
    pub stopped: Option<Stop>,
    /// 连着几次接不上原来的会话
    pub load_fails: u32,
    /// 协调通道。只在内存里，不存、不发
    pub coord: Option<CoordEnv>,
    /// 协调工具断了：下一句话之前重新挂
    pub remount: bool,
    /// 交办出去了，还没有下文
    pub handed_off: bool,
    /// 核心交给它做的那一件，交回、上报以后清掉。代理做着做着没了，要告诉核心
    pub task: Option<String>,
    pub branch: Option<String>,
    /// 从什么时候闲下来的：单调时钟和墙上的钟各记一份
    quiet: (Instant, u64),
    pub last_used: Instant,
}

impl Conv {
    pub fn new(id: String) -> Conv {
        let now = Instant::now();
        Conv {
            id,
            meta: Map::new(),
            meta_new: Map::new(),
            items: None,
            rev: 1,
            dirty: BTreeSet::new(),
            unsaved: BTreeSet::new(),
            save_err: None,
            pending: BTreeMap::new(),
            turns: 0,
            total_usd: 0.0,
            session_usd: 0.0,
            last: String::new(),
            updated_ms: 0,
            act: VecDeque::new(),
            sum: Value::Null,
            upto: 0,
            open: None,
            tools: HashMap::new(),
            cards: BTreeMap::new(),
            busy: false,
            written: false,
            interrupted: false,
            turn_seq: 0,
            turn_t0: now,
            current: None,
            model_pending: None,
            queue: VecDeque::new(),
            next_qid: 1,
            live: None,
            agent_gen: 0,
            closing: false,
            broken: None,
            stopped: None,
            load_fails: 0,
            coord: None,
            remount: false,
            handed_off: false,
            task: None,
            branch: None,
            quiet: (now, now_ms()),
            last_used: now,
        }
    }

    // ───────────── 元信息

    pub fn m(&self, k: &str) -> String {
        gs(Some(&self.meta), k).to_string()
    }

    pub fn flag(&self, k: &str) -> bool {
        self.meta.get(k) == Some(&Value::Bool(true))
    }

    pub fn set_meta(&mut self, k: &str, v: Value) {
        if self.meta.get(k) != Some(&v) {
            self.meta.insert(k.into(), v.clone());
            self.meta_new.insert(k.into(), v);
        }
    }

    pub fn policy(&self) -> Policy {
        let n = |k: &str, d: u64| self.meta.get(k).and_then(Value::as_u64).unwrap_or(d);
        Policy {
            idle_stop_secs: n("idle_stop_secs", IDLE_STOP_DEFAULT_SECS),
            unload_secs: n("unload_secs", UNLOAD_DEFAULT_SECS),
        }
    }

    pub fn set_policy(&mut self, p: Policy) {
        self.set_meta("idle_stop_secs", p.idle_stop_secs.into());
        self.set_meta("unload_secs", p.unload_secs.into());
    }

    // ───────────── 空闲

    /// 从现在起重新数空闲。
    pub fn stir(&mut self) {
        self.quiet = (Instant::now(), now_ms());
    }

    pub fn quiet_for(&self, d: Duration) -> bool {
        self.quiet.0.elapsed() >= d
    }

    /// 没收尾、那一轮又已经结束了的工具调用有几个。
    pub fn bg(&self) -> u64 {
        self.tools.values().filter(|t| t.bg && t.running).count() as u64
    }

    /// 没有拦着不让停的事（后台任务除外）：代理接好了、不在停、没在忙、没有等人的卡片、没有排着的话。
    pub fn at_rest(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.ready && l.stop.is_none()) && !self.closing && !self.busy && self.cards.is_empty() && self.queue.is_empty()
    }

    /// 闲够了没有。一次性交办不等。两个钟有一个到了就算：单调时钟在机器睡着时不走，合上盖子过了一夜也该停。
    pub fn quiet_enough(&self) -> bool {
        let idle = self.policy().idle_stop_secs;
        self.flag("ephemeral") || self.quiet.0.elapsed() >= Duration::from_secs(idle) || now_ms() >= self.deadline_ms(idle)
    }

    fn deadline_ms(&self, idle: u64) -> u64 {
        self.quiet.1.saturating_add(idle * 1000)
    }

    // ───────────── 条目

    fn bump(&mut self, k: u32) {
        let min = now_ms() / 60_000;
        match self.act.back_mut() {
            Some((m, c)) if *m == min => *c += k,
            _ => self.act.push_back((min, k)),
        }
        self.trim_act();
    }

    /// 二十分钟以前的动静不要了。返回还有没有。
    pub fn trim_act(&mut self) -> bool {
        let min = now_ms() / 60_000;
        while self.act.front().is_some_and(|(m, _)| *m + 20 <= min) {
            self.act.pop_front();
        }
        !self.act.is_empty()
    }

    fn bars(&self) -> Vec<u32> {
        let min = now_ms() / 60_000;
        (0..20)
            .map(|i| {
                let m = min + i - 19;
                bar_level(self.act.iter().find(|(x, _)| *x == m).map_or(0, |(_, c)| *c))
            })
            .collect()
    }

    fn touch(&mut self) {
        self.stir();
        self.last_used = Instant::now();
        self.updated_ms = now_ms();
        self.bump(1);
    }

    pub fn add(&mut self, kind: &str, fields: Value) -> u64 {
        let items = self.items.as_mut().expect("条目要先读进来");
        let n = items.len() as u64 + 1;
        let mut m = Map::new();
        m.insert("n".into(), n.into());
        m.insert("rev".into(), 0.into());
        m.insert("kind".into(), kind.into());
        m.insert("at_ms".into(), now_ms().into());
        if let Value::Object(f) = fields {
            m.extend(f);
        }
        items.push(m);
        self.dirty.insert(n);
        self.touch();
        n
    }

    /// 改一条。
    pub fn edit(&mut self, n: u64) -> &mut Map<String, Value> {
        self.touch();
        self.mark(n)
    }

    /// 改一条，不算「动过」（读进来时收尾用）。
    pub fn mark(&mut self, n: u64) -> &mut Map<String, Value> {
        self.dirty.insert(n);
        &mut self.items.as_mut().expect("条目要先读进来")[n as usize - 1]
    }

    pub fn item(&self, n: u64) -> &Map<String, Value> {
        &self.items.as_ref().expect("条目要先读进来")[n as usize - 1]
    }

    /// 给出去的样子：还没以 delta 发出去的那段字先去掉。条目的 rev 没算那段字，之后的 delta 带更大的 rev 接上，不重。
    pub fn snap(&self, it: &Map<String, Value>) -> Value {
        let mut v = Value::Object(it.clone());
        if let Some(p) = it.get("n").and_then(Value::as_u64).and_then(|n| self.pending.get(&n))
            && let Some(head) = gs(Some(it), "text").strip_suffix(p.as_str())
        {
            v["text"] = head.into();
        }
        v
    }

    /// 一行要让人看到的字，长的切成几条。
    pub fn note(&mut self, what: &str, text: &str) {
        self.close_text();
        for seg in split_segs(text) {
            self.add("note", json!({"what": what, "text": seg}));
        }
    }

    /// 收住正在出字的那一条。
    pub fn close_text(&mut self) {
        if let Some((_, n)) = self.open.take() {
            self.edit(n).insert("open".into(), false.into());
        }
    }

    /// 接一段字：段号没变就接在后面，变了另起一条；一条到 16 KiB 收住，接着写下一条。
    pub fn append_text(&mut self, msg: Option<String>, text: &str) {
        if self.open.as_ref().is_some_and(|(m, _)| *m != msg) {
            self.close_text();
        }
        let mut rest = text;
        while !rest.is_empty() {
            let n = match &self.open {
                Some((_, n)) => *n,
                None => {
                    let n = self.add("text", json!({"text": "", "open": true}));
                    self.open = Some((msg.clone(), n));
                    n
                }
            };
            let it = &mut self.items.as_mut().unwrap()[n as usize - 1];
            let Some(Value::String(t)) = it.get_mut("text") else { return };
            let (head, cut) = cut_bytes(rest, SEG - t.len());
            t.push_str(head);
            self.pending.entry(n).or_default().push_str(head);
            self.stir();
            rest = &rest[head.len()..];
            if cut {
                self.close_text();
            }
        }
    }

    /// 攒着的字编上修订号，返回要发的 delta。
    pub fn take_deltas(&mut self) -> Vec<Value> {
        let mut out = vec![];
        for (n, text) in std::mem::take(&mut self.pending) {
            self.rev += 1;
            self.items.as_mut().unwrap()[n as usize - 1].insert("rev".into(), self.rev.into());
            out.push(json!({"n": n, "text": text, "rev": self.rev}));
        }
        self.bump(out.len() as u32);
        out
    }

    /// 一个工具调用新开了、有了变化。返回它的条目，不用记的是 `None`。
    pub fn tool(&mut self, up: ToolUp) -> Option<u64> {
        let state = up.state.unwrap_or(ToolState::Running);
        if !self.tools.contains_key(&up.id) {
            // 改一个没见过的：在忙时有的代理不先报新开，照样记；不在忙时是上一轮已经收尾的，不要
            if !up.new && (!self.busy || up.summary.is_none()) {
                return None;
            }
            self.close_text();
            let name = up.name.clone().or_else(|| up.summary.clone()).unwrap_or_else(|| "工具".into());
            let summary = up.summary.clone().unwrap_or_else(|| name.clone());
            let n = self.add(
                "tool",
                json!({"id": up.id, "name": name, "summary": summary, "input": "", "state": "running", "output": "", "ms": 0}),
            );
            let t = Tool {
                n,
                t0: Instant::now(),
                t0_us: now_ms() * 1000,
                running: true,
                bg: !self.busy,
            };
            self.tools.insert(up.id.clone(), t);
        }
        let t = self.tools.get_mut(&up.id).unwrap();
        let (n, ms) = (t.n, t.t0.elapsed().as_millis() as u64);
        t.running = state == ToolState::Running && (t.running || up.state.is_some());
        let it = self.edit(n);
        for (k, v) in [("name", up.name), ("summary", up.summary)] {
            if let Some(v) = v {
                it.insert(k.into(), v.into());
            }
        }
        for (k, v) in [("input", up.input), ("output", up.output)] {
            if let Some((v, cut)) = v {
                it.insert(k.into(), v.into());
                if cut {
                    it.insert("cut".into(), true.into());
                }
            }
        }
        if let Some(st) = up.state {
            let w = match st {
                ToolState::Running => "running",
                ToolState::Done => "done",
                ToolState::Failed => "error",
            };
            it.insert("state".into(), w.into());
            if st != ToolState::Running {
                it.insert("ms".into(), ms.into());
            }
        }
        Some(n)
    }

    /// 撤掉全部还在等的卡片，返回它们的 `req`。
    pub fn withdraw_cards(&mut self) -> Vec<String> {
        let cards = std::mem::take(&mut self.cards);
        for c in cards.values() {
            self.edit(c.n).insert("state".into(), "withdrawn".into());
        }
        cards.into_keys().collect()
    }

    /// 还在跑的工具都改成「断了」。
    pub fn cut_tools(&mut self) {
        for t in std::mem::take(&mut self.tools).into_values().filter(|t| t.running) {
            self.edit(t.n).insert("state".into(), "interrupted".into());
        }
    }

    /// 一轮好好地结束了：做完的工具不用再记着，没收尾的转成后台任务。
    pub fn tools_to_bg(&mut self) {
        self.tools.retain(|_, t| {
            t.bg = true;
            t.running
        });
    }

    // ───────────── 摘要

    fn state(&self) -> &'static str {
        match &self.live {
            l if self.broken.is_some() && l.as_ref().is_none_or(|l| l.stop.is_some()) => "broken",
            // 在等登录 shell 的 PATH，还没起
            None if self.busy => "starting",
            None => "off",
            Some(l) if !l.ready => "starting",
            Some(_) if !self.cards.is_empty() => "waiting",
            Some(_) if self.busy && self.written => "running",
            Some(_) if self.busy => "starting",
            Some(_) => "idle",
        }
    }

    pub fn summary(&self) -> Value {
        let state = self.state();
        let state_5 = match State5::from_v1(state) {
            // 自己这一轮完了，等别的代理交回
            State5::Idle if self.handed_off => State5::WaitingAgent,
            s => s,
        };
        let reason = match &self.broken {
            Some(why) => why.as_str(),
            None if state == "starting" && self.flag("resumable") => "正在唤醒：代理在重新启动，接着上次的对话",
            None => "",
        };
        let opt = |k: &str| Some(self.m(k)).filter(|v| !v.is_empty());
        let ext = SummaryExt {
            provider: Some(PROVIDER.into()),
            backend: opt("backend"),
            worktree: opt("worktree"),
            branch: self.branch.clone(),
            state_5: Some(state_5),
            // 一次性交办不倒计时：交回就停
            idle_deadline_ms: (self.at_rest() && self.bg() == 0 && !self.flag("ephemeral")).then(|| self.deadline_ms(self.policy().idle_stop_secs)),
        };
        let queued: Vec<Value> = self.queue.iter().map(|q| json!({"qid": q.qid, "preview": cut_chars(&q.text, 80)})).collect();
        let mut v = json!({
            "conv": self.id,
            "title": cut_chars(&self.m("title"), 100),
            "cwd": cut_bytes(&self.m("cwd"), 1024).0,
            "state": state,
            "reason": cut_chars(reason, 200),
            "model": cut_chars(&self.m("seen_model"), 200),
            "queued": queued,
            "bg": self.bg(),
            "turns": self.turns,
            "total_usd": self.total_usd,
            "updated_ms": self.updated_ms,
            "last": self.last,
            "bars": self.bars(),
        });
        if let (Value::Object(v), Ok(Value::Object(e))) = (&mut v, serde_json::to_value(ext)) {
            v.extend(e);
        }
        v
    }

    /// 从索引里的摘要恢复（底账没变过，不用读）。
    pub fn from_index(&mut self, sum: &Value) {
        for k in ["title", "cwd", "backend", "worktree"] {
            if let Some(v) = sum.get(k).filter(|v| v.is_string()) {
                self.meta.insert(k.into(), v.clone());
            }
        }
        self.meta.insert("seen_model".into(), sum["model"].clone());
        self.turns = sum["turns"].as_u64().unwrap_or(0);
        self.total_usd = sum["total_usd"].as_f64().unwrap_or(0.0);
        self.last = s(sum, "last");
        self.updated_ms = sum["updated_ms"].as_u64().unwrap_or(0);
        self.branch = sum["branch"].as_str().map(str::to_string);
    }

    /// 从底账的条目里算摘要用的数。
    pub fn absorb_stats(&mut self, items: &BTreeMap<u64, Map<String, Value>>) {
        self.turns = 0;
        self.total_usd = 0.0;
        self.last.clear();
        let mut act: BTreeMap<u64, u32> = BTreeMap::new();
        for it in items.values() {
            let at = it.get("at_ms").and_then(Value::as_u64).unwrap_or(0);
            self.updated_ms = self.updated_ms.max(at);
            match gs(Some(it), "kind") {
                "turn_end" => {
                    self.turns += 1;
                    self.total_usd = it.get("total_usd").and_then(Value::as_f64).unwrap_or(self.total_usd);
                    self.session_usd = it.get("session_usd").and_then(Value::as_f64).unwrap_or(self.session_usd);
                }
                "text" if !gs(Some(it), "text").is_empty() => self.last = cut_chars(gs(Some(it), "text"), 80),
                _ => {}
            }
            *act.entry(at / 60_000).or_default() += 1;
        }
        self.act = act.into_iter().collect();
        self.trim_act();
    }

    // ───────────── 读进来、放掉、存盘

    /// 把读出来的条目放进内存。返回有没有没收尾的（插件上次断在半路）；没收尾的这里收掉。
    pub fn load_items(&mut self, ledger: BTreeMap<u64, Map<String, Value>>) -> bool {
        self.absorb_stats(&ledger);
        let mut items: Vec<Map<String, Value>> = vec![];
        let blank = |n: u64| json!({"n": n, "kind": "note", "at_ms": 0, "what": "resumed", "text": ""});
        for (n, it) in ledger {
            // 底账里 n 是连着的；万一有缺，补空的，保证下标就是 n-1
            while (items.len() as u64) + 1 < n {
                let k = items.len() as u64 + 1;
                items.push(blank(k).as_object().unwrap().clone());
            }
            items.push(it);
        }
        let mut fix = vec![];
        for (i, it) in items.iter_mut().enumerate() {
            it.insert("rev".into(), self.rev.into());
            let to: Option<(&str, Value)> = match (gs(Some(it), "kind"), gs(Some(it), "state")) {
                ("text", _) if it.get("open") == Some(&Value::Bool(true)) => Some(("open", false.into())),
                ("tool", "running") => Some(("state", "interrupted".into())),
                ("permit", "waiting") => Some(("state", "withdrawn".into())),
                _ => None,
            };
            if let Some(to) = to {
                fix.push((i as u64 + 1, to));
            }
        }
        self.items = Some(items);
        let broken_off = !fix.is_empty();
        for (n, (k, v)) in fix {
            self.mark(n).insert(k.into(), v);
        }
        broken_off
    }

    pub fn all_saved(&self) -> bool {
        self.dirty.is_empty() && self.unsaved.is_empty() && self.meta_new.is_empty() && self.save_err.is_none()
    }

    /// 从内存里放掉条目（都存了盘才许调）。
    pub fn unload(&mut self) {
        self.items = None;
        self.open = None;
        self.tools.clear();
        self.cards.clear();
        self.pending.clear();
    }

    /// 写底账：先元信息，再按 n 从小到大写没存上的条目；失败就停，留到下一次接着写。
    /// 元信息在前：断在中间时宁可有会话号没有话（续不上会说出来），不能有话没有会话号（会悄悄开一个新会话）。
    pub fn save(&mut self, store: &mut Store) {
        let r = (|| {
            if !self.meta_new.is_empty() {
                self.upto = store.append(&self.id, &json!({"meta": Value::Object(self.meta_new.clone())}))?;
                self.meta_new.clear();
            }
            while let Some(&n) = self.unsaved.first() {
                self.upto = store.append(&self.id, &json!({"item": Value::Object(self.item(n).clone())}))?;
                self.unsaved.remove(&n);
            }
            Ok::<(), std::io::Error>(())
        })();
        self.save_err = r.err().map(|e| e.to_string());
    }
}

/// 这句话装不装得进一个条目。
pub fn too_long(text: &str) -> Result<(), Err> {
    let probe = json!({"n": u64::MAX, "rev": u64::MAX, "kind": "user", "at_ms": u64::MAX, "text": text});
    if json_len(&probe) > ITEM_MAX {
        return Err(err("too_long", "这句话太长了，超过 128 KiB"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Halt;

    fn conv() -> Conv {
        let mut c = Conv::new("c1".into());
        c.items = Some(vec![]);
        c
    }

    /// 什么都不做的代理。
    struct Still;

    impl Driver for Still {
        fn start_turn(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn cancel(&mut self) {}
        fn reply_permission(&mut self, _: &str, _: Pick) -> Result<(), Err> {
            Ok(())
        }
        fn set_model(&mut self, _: &str) -> Result<(), Err> {
            Ok(())
        }
        fn shutdown(&mut self, _: Halt) {}
    }

    /// 拦着不让停的几样，单独有一样就不停。
    #[test]
    fn each_reason_alone_blocks_the_stop() {
        let mut c = conv();
        assert!(!c.at_rest(), "没有代理，没什么可停的");
        c.live = Some(Live {
            driver: Box::new(Still),
            ready: true,
            stop: None,
            coord: None,
            mounted: false,
            since: Instant::now(),
        });
        assert!(c.at_rest());
        c.busy = true;
        assert!(!c.at_rest(), "在忙");
        c.busy = false;
        let card = Card {
            n: 1,
            key: "1".into(),
            picks: vec![Pick::Once, Pick::No],
            agent_gen: 1,
            turn_seq: 1,
        };
        c.cards.insert("r".into(), card);
        assert!(!c.at_rest(), "有卡片等人答");
        c.cards.clear();
        c.queue.push_back(Say::default());
        assert!(!c.at_rest(), "有排着的话");
        c.queue.clear();
        c.live.as_mut().unwrap().ready = false;
        assert!(!c.at_rest(), "还在起");
        c.live.as_mut().unwrap().ready = true;
        c.live.as_mut().unwrap().stop = Some(Stop::Idle);
        assert!(!c.at_rest(), "已经在停");
        c.live.as_mut().unwrap().stop = None;
        assert!(c.at_rest());
    }

    /// 机器睡着时单调时钟不走：墙上的钟到了也算闲够。钟往回拨，单调时钟到了照样算。
    #[test]
    fn idle_counts_both_clocks() {
        let mut c = conv();
        c.set_policy(Policy {
            idle_stop_secs: 900,
            unload_secs: 300,
        });
        c.stir();
        assert!(!c.quiet_enough());
        c.quiet.1 -= 901 * 1000;
        assert!(c.quiet_enough(), "墙上的钟过了 15 分钟");
        c.stir();
        c.quiet.0 -= Duration::from_secs(901);
        c.quiet.1 += 3_600_000;
        assert!(c.quiet_enough(), "单调时钟过了 15 分钟");
        c.stir();
        c.set_meta("ephemeral", true.into());
        assert!(c.quiet_enough(), "一次性交办不等");
    }

    /// 段号变了另起一条；长的切开；切开的地方不断字。
    #[test]
    fn text_is_split_by_message_and_size() {
        let mut c = conv();
        c.append_text(Some("a".into()), "一");
        c.append_text(Some("a".into()), "二");
        c.append_text(Some("b".into()), &"汉".repeat(6000));
        let t: Vec<&str> = c.items.as_ref().unwrap().iter().map(|i| gs(Some(i), "text")).collect();
        assert_eq!((t.len(), t[0]), (3, "一二"));
        assert_eq!([t[1], t[2]].concat(), "汉".repeat(6000));
        assert!(t[1].len() <= SEG);
        assert_eq!(c.item(1)["open"], false);
        assert_eq!(c.item(3)["open"], true);
        // 还没发的字不在给出去的样子里
        assert_eq!(c.snap(c.item(1))["text"], "");
        assert_eq!(c.take_deltas().len(), 3);
        assert_eq!(c.snap(c.item(1))["text"], "一二");
    }

    /// 一轮结束时没收尾的工具转成后台任务，收尾了才不算。上一轮的迟到更新不另起一条。
    #[test]
    fn unfinished_tools_become_background() {
        let mut c = conv();
        c.busy = true;
        let up = |id: &str, new, state| ToolUp {
            id: id.into(),
            new,
            summary: Some("跑 x".into()),
            state,
            ..Default::default()
        };
        c.tool(up("a", true, Some(ToolState::Running)));
        c.tool(up("b", true, Some(ToolState::Running)));
        c.tool(up("a", false, Some(ToolState::Done)));
        assert_eq!(c.bg(), 0, "还在这一轮里，不算后台");
        c.busy = false;
        c.tools_to_bg();
        assert_eq!((c.bg(), c.tools.len()), (1, 1));
        assert_eq!(c.tool(up("a", false, Some(ToolState::Done))), None);
        c.tool(up("b", false, None));
        assert_eq!(c.bg(), 1, "没说状态的更新不改状态");
        c.tool(up("b", false, Some(ToolState::Failed)));
        assert_eq!((c.bg(), &c.item(2)["state"]), (0, &json!("error")));
        assert_eq!(c.items.as_ref().unwrap().len(), 2);
    }
}
