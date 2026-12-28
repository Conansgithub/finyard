//! 待送清单：核心要交给提供方、由它转给代理的东西。三种：交办、下文（结果或失败的原因）、人的回答。
//!
//! 清单不另存，从状态里推（[`Coord::settle`]）：交办还在 `sent`、下文还没送到、待处理答了还没送到的，各有一份在这里。
//! 所以主程序重启、提供方重启以后，没送到的自己又回到清单里。
//!
//! 送的办法：给调过 `host.coord` 的 `watch` 的那个提供方发一条 `deliver` 事件；它做完了调 `delivered`，做不到调 `undelivered`。
//! 同一份东西的 `id` 永远一样，提供方按它去重。提供方换了一代，没确认的再发一次。
//!
//! 送之前先看轮数：接活的会话轮数用完了，会叫醒它再开一轮的东西先扣着，报一件 `limit` 给人。

use super::event::Kind;
use super::need::{Need, NeedKind, NeedState};
use super::state::{Outcome, Task};
use super::task::{Anomaly, TaskState};
use super::{Batch, CAP_COORD, Coord, Effect, Inbound, cut};
use crate::memory::{self, Hook, Scope};
use finyard_plugin::agent::CoordEnv;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    /// 交办给接活的一方
    Task,
    /// 下文给交办的一方
    Reply,
    /// 人的回答给发起的一方
    Answer,
}

/// 外部记忆的短摘要（默认没有这一步）。
pub(super) enum Context {
    None,
    /// 问了，还没回
    Asking,
    Ready(String),
}

pub(super) struct Mail {
    pub what: What,
    /// 交办号或者待处理号
    pub key: String,
    pub provider: String,
    /// 从什么时候算「多久没送到」
    pub since: Instant,
    /// 已经发给提供方的哪一代，等它确认
    pub sent_gen: Option<u64>,
    /// 没送到的原因（提供方说的，或者等太久）
    pub error: Option<String>,
    /// 轮数用完了，扣着
    pub held: bool,
    pub context: Context,
    /// 这一次一起给的待定令牌的号
    pub token: Option<String>,
}

/// 草稿里正文、全部证据各最多多少字节（写成 JSON 以后算）。加上来源、范围，整行不超过 [`memory::DRAFT_MAX`]。
const DRAFT_TEXT: usize = 6800;
const DRAFT_EVIDENCE: usize = 6600;

/// 写成 JSON 以后最多 `max` 字节，不截坏一个字；截了的最后写「…」。
fn cut_json(s: &str, max: usize) -> String {
    let size = |c: char| match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    };
    if s.chars().map(size).sum::<usize>() <= max {
        return s.into();
    }
    let mut left = max.saturating_sub('…'.len_utf8());
    let fits = |c: &char| left.checked_sub(size(*c)).inspect(|l| left = *l).is_some();
    s.chars().take_while(fits).chain(['…']).collect()
}

/// 交给代理看的字里，会叫醒接活的会话再开一轮的那些：除了权限卡（它在这一轮中间）都是。
fn wakes(n: &Need) -> bool {
    n.kind != NeedKind::Permit
}

fn task_text(id: &str, t: &Task, context: &Context) -> String {
    let from = t
        .sent
        .from
        .as_ref()
        .map_or("人".into(), |f| format!("{} 的会话 {}", f.label(), f.conv.as_deref().unwrap_or("?")));
    let mut s = format!("【交办 {id}】{}\n{from}交给你的。\n\n{}\n", t.sent.title, t.sent.body);
    if let Context::Ready(c) = context {
        s += &format!("\n（外部记忆里和它有关的，只供参考）\n{c}\n");
    }
    s += &format!("\n做完调 report_result 交回（task_id 写 {id}）；做不了调 escalate 上报；有事要人定调 ask。只回一句话不算交回。");
    s
}

fn reply_text(id: &str, t: &Task) -> String {
    let empty = Outcome::default();
    let o = t.outcome.as_ref().unwrap_or(&empty);
    let how = if t.state == TaskState::Returned { "交回了" } else { "没做成" };
    let mut s = format!("【交办 {id} {how}】{}\n{}：\n\n{}\n", t.sent.title, t.sent.to.label(), o.text);
    if !o.evidence.is_empty() {
        s += "\n证据：\n";
        o.evidence.iter().for_each(|e| s += &format!("- {e}\n"));
    }
    s
}

fn answer_text(n: &Need) -> String {
    let picked = n.choice.and_then(|c| n.options.get(c as usize)).map_or("", String::as_str);
    let task = n.task_id.as_deref().unwrap_or("");
    let mut s = match n.anomaly {
        None => format!("【人的回答】你问的：{}\n选了：{picked}", n.title),
        Some(Anomaly::Limit) => format!("【交办 {task}】轮数到过上限，人又给了几轮。接着做，做完调 report_result 交回。"),
        Some(_) => format!("【交办 {task}】还没有下文。做完了调 report_result 交回；没做完接着做；做不了调 escalate 上报。"),
    };
    if let Some(note) = &n.note {
        s += &format!("\n另外说：{note}");
    }
    s
}

impl Coord {
    /// 提供方现在这一代（调过 `watch` 的最新一代）。
    pub(super) fn provider_gen(&self, provider: &str) -> Option<u64> {
        let me = |(cap, id, _): &&(&'static str, String, u64)| *cap == CAP_COORD && id == provider;
        self.watchers.iter().filter(|(k, w)| me(k) && w.provider).map(|(k, _)| k.2).max()
    }

    /// 状态变过、提供方上下线、到点了以后调：清单照状态对一遍，该送的送出去，该报的异常报出来。
    pub(super) fn settle(&mut self, now: Instant) {
        // 报一件异常会改状态，再对一遍；最多几遍就稳了
        for _ in 0..4 {
            self.sync_mails(now);
            let mut b = self.batch();
            self.late_tasks(now, &mut b);
            self.pump(now, &mut b);
            if b.is_empty() {
                self.retry_at = None;
                return;
            }
            if self.commit(b).is_err() {
                // 写不进去（日志在 commit 里记了）：过一会儿再来，不空转
                self.retry_at = Some(now + Duration::from_secs(5));
                return;
            }
        }
    }

    fn sync_mails(&mut self, now: Instant) {
        let mut want: Vec<(String, What, String, String)> = vec![];
        for (id, t) in &self.state.tasks {
            if t.state == TaskState::Sent {
                want.push((format!("{id}:task"), What::Task, id.clone(), t.sent.to.provider.clone()));
            } else if let (true, false, Some(f)) = (t.state.closed(), t.replied, &t.sent.from) {
                want.push((format!("{id}:reply"), What::Reply, id.clone(), f.provider.clone()));
            }
        }
        for (id, n) in self.state.needs.iter().filter(|(_, n)| n.state == NeedState::Answered) {
            want.push((format!("{id}:answer"), What::Answer, id.clone(), n.provider.clone()));
        }
        let gone: Vec<String> = self.mails.keys().filter(|k| !want.iter().any(|w| w.0 == **k)).cloned().collect();
        for k in gone {
            if let Some(t) = self.mails.remove(&k).and_then(|m| m.token) {
                self.tokens.discard(&t);
            }
        }
        for (id, what, key, provider) in want {
            if self.mails.contains_key(&id) {
                continue;
            }
            let context = if what == What::Task { self.ask_context(&id, &key) } else { Context::None };
            let m = Mail {
                what,
                key,
                provider,
                since: now,
                sent_gen: None,
                error: None,
                held: false,
                context,
                token: None,
            };
            self.mails.insert(id, m);
        }
    }

    /// 过了约定的时间还没交回的：报 `timeout`。
    fn late_tasks(&self, now: Instant, b: &mut Batch) {
        for (id, t) in &self.state.tasks {
            if t.state.closed() || !t.reply_by_ms.is_some_and(|ms| now >= self.at(ms)) || self.state.anomalies(id, &[Anomaly::Timeout]).next().is_some() {
                continue;
            }
            let title = format!("「{}」过了约定的时间还没交回", t.sent.title);
            self.anomaly(b, id, t, Anomaly::Timeout, &title, "");
        }
    }

    fn pump(&mut self, now: Instant, b: &mut Batch) {
        for id in self.mails.keys().cloned().collect::<Vec<_>>() {
            let (what, key, provider) = {
                let m = &self.mails[&id];
                (m.what, m.key.clone(), m.provider.clone())
            };
            let held = what == What::Answer && self.hold(&key, b);
            let late = now >= self.mails[&id].since + self.deliver;
            let m = self.mails.get_mut(&id).expect("刚取的");
            if m.held != held {
                m.held = held;
                self.changed.0 = true;
            }
            if held {
                m.since = now;
                continue;
            }
            match what {
                What::Answer => {
                    if late && m.error.is_none() {
                        m.error = Some(format!("{} 秒没确认收到", self.deliver.as_secs().max(1)));
                        self.changed.0 = true;
                    }
                }
                What::Task | What::Reply => {
                    let why = m.error.clone();
                    let known = self.state.anomalies(&key, &[Anomaly::Undelivered]).next().is_some();
                    if (late || why.is_some()) && !known {
                        self.undelivered_card(&key, what, why, b);
                    }
                }
            }
            let Some(generation) = self.provider_gen(&provider) else { continue };
            let m = &self.mails[&id];
            if m.sent_gen != Some(generation) && !matches!(m.context, Context::Asking) {
                self.emit(&id, generation, now);
            }
        }
    }

    /// 这件待处理的回答会不会叫醒一个轮数用完了的会话：会就扣着，还没报过 `limit` 的报一件。
    fn hold(&self, need: &str, b: &mut Batch) -> bool {
        let Some(n) = self.state.needs.get(need).filter(|n| wakes(n)) else {
            return false;
        };
        let mut held = false;
        for (id, t) in self.state.working(&n.provider, &n.conv).filter(|(_, t)| t.spent()) {
            held = true;
            self.limit_card(id, t, b);
        }
        held
    }

    /// 轮数用完了：报一件 `limit`（报过还没了结的不重复报；同一批里报过的也不重复）。
    pub(super) fn limit_card(&self, id: &str, t: &Task, b: &mut Batch) {
        if self.state.anomalies(id, &[Anomaly::Limit]).next().is_some() || b.has_anomaly(id, Anomaly::Limit) {
            return;
        }
        // 上一轮报的「没交回」还没人答：换成这一件，同一件事不摆两张卡
        for n in self.state.anomalies(id, &[Anomaly::UnclosedTurn]).filter(|n| n.state == NeedState::Open) {
            b.core(Kind::NeedWithdrawn, Some(id), Some(&n.req_id), json!({"reason": "到轮数上限了"}));
        }
        let title = format!("「{}」做了 {} 轮还没交回，到上限了", t.sent.title, t.turns);
        self.anomaly(b, id, t, Anomaly::Limit, &title, "下一轮没有开始，等你定。");
    }

    fn undelivered_card(&self, task: &str, what: What, why: Option<String>, b: &mut Batch) {
        let Some(t) = self.state.tasks.get(task) else { return };
        let to = if what == What::Task { Some(&t.sent.to) } else { t.sent.from.as_ref() };
        let Some(to) = to else { return };
        let why = why.unwrap_or_else(|| match self.provider_gen(&to.provider) {
            Some(_) => format!("{} 秒没确认收到。", self.deliver.as_secs().max(1)),
            None => format!("{} 没在跑，或者没接协调通道。", to.provider),
        });
        let title = match what {
            What::Task => format!("「{}」没送到 {}", t.sent.title, to.label()),
            _ => format!("「{}」有下文了，没送到交办它的 {}", t.sent.title, to.label()),
        };
        self.anomaly(b, task, t, Anomaly::Undelivered, &title, &why);
    }

    /// 发给提供方。
    fn emit(&mut self, id: &str, generation: u64, now: Instant) {
        let m = &self.mails[id];
        let mut d = Map::new();
        let mut put = |k: &str, v: Value| {
            if !v.is_null() {
                d.insert(k.into(), v);
            }
        };
        put("id", id.into());
        let conv;
        match m.what {
            What::Task => {
                let Some(t) = self.state.tasks.get(&m.key) else { return };
                put("what", "task".into());
                put("task_id", m.key.as_str().into());
                put("text", task_text(&m.key, t, &m.context).into());
                conv = t.sent.to.conv.clone();
                if t.sent.to.conv.is_none() {
                    // 新开一个会话来做：一次性的，交回就停进程
                    let (cwd, worktree) = self.workplace(t);
                    put("backend", json!(t.sent.to.backend));
                    put("cwd", json!(cwd));
                    put("worktree", json!(worktree));
                    put("from_cwd", json!(self.cwd_of(t.sent.from.as_ref())));
                    put("ephemeral", true.into());
                }
            }
            What::Reply => {
                let Some(t) = self.state.tasks.get(&m.key) else { return };
                put("what", "reply".into());
                put("task_id", m.key.as_str().into());
                put("text", reply_text(&m.key, t).into());
                conv = t.sent.from.as_ref().and_then(|f| f.conv.clone());
            }
            What::Answer => {
                let Some(n) = self.state.needs.get(&m.key) else { return };
                put("req_id", m.key.as_str().into());
                put("task_id", json!(n.task_id));
                conv = Some(n.conv.clone());
                if n.kind == NeedKind::Permit {
                    // 权限卡：不是一句新的话，提供方拿选项去答它自己那张卡。绑定取登记时的，由它和现在的子进程再比一遍
                    let bind = n.bind();
                    put("what", "permit".into());
                    put("choice", json!(n.choice));
                    put("note", json!(n.note));
                    put("agent_gen", json!(bind.agent_gen));
                    put("turn_seq", json!(bind.turn_seq));
                } else {
                    put("what", "answer".into());
                    put("text", answer_text(n).into());
                }
            }
        }
        let permit = d.get("what").is_some_and(|w| w == "permit");
        if let (false, Some(endpoint)) = (permit, self.endpoint.clone())
            && let Some(t) = self.tokens.issue(&m.provider, generation, conv.as_deref(), now)
        {
            d.insert("coord_env".into(), json!(CoordEnv { token: t.token, endpoint }));
            if t.pending {
                self.mails.get_mut(id).expect("在").token = Some(t.id);
            }
        }
        d.insert("conv".into(), json!(conv));
        let m = self.mails.get_mut(id).expect("在");
        m.sent_gen = Some(generation);
        crate::log::log(&format!("协调：{id} 交给 {}（第 {generation} 代）去送", m.provider));
        self.effects.push(Effect::Event {
            to: m.provider.clone(),
            generation,
            cap: CAP_COORD,
            name: "deliver".into(),
            data: Value::Object(d),
        });
    }

    /// 重新送：从现在起重新算时间。
    pub(super) fn resend(&mut self, id: &str, now: Instant) {
        if let Some(m) = self.mails.get_mut(id) {
            (m.since, m.sent_gen, m.error) = (now, None, None);
            self.changed.0 = true;
        }
    }

    fn cwd_of(&self, p: Option<&super::state::Party>) -> Option<String> {
        let p = p?;
        self.state.sessions.get(&(p.provider.clone(), p.conv.clone()?))?.cwd.clone()
    }

    /// 新开的会话在哪个目录、哪个工作区做：没指定工作区就和交办的一方同一个；指定了的，见过的会话里有在那儿的就知道目录。
    pub(super) fn workplace(&self, t: &Task) -> (Option<String>, Option<String>) {
        let from = t.sent.from.as_ref();
        let mine = from.and_then(|p| self.state.sessions.get(&(p.provider.clone(), p.conv.clone()?)));
        let Some(wt) = &t.sent.worktree else {
            return (mine.and_then(|s| s.cwd.clone()), mine.and_then(|s| s.worktree.clone()));
        };
        let there = self.state.sessions.values().find(|s| s.worktree.as_ref() == Some(wt) && s.cwd.is_some());
        let here = mine.and_then(|s| s.cwd.clone()).filter(|c| crate::worktree::wt_id(Path::new(c)) == *wt);
        (there.and_then(|s| s.cwd.clone()).or(here), Some(wt.clone()))
    }

    /// 下一个要醒的时刻。
    pub(super) fn wake_at(&self) -> Option<Instant> {
        if let Some(t) = self.retry_at {
            return Some(t);
        }
        let mails = self.mails.values().filter(|m| {
            let told = match m.what {
                What::Answer => m.error.is_some(),
                _ => self.state.anomalies(&m.key, &[Anomaly::Undelivered]).next().is_some(),
            };
            !m.held && !told
        });
        let late = self
            .state
            .tasks
            .iter()
            .filter(|(id, t)| !t.state.closed() && self.state.anomalies(id, &[Anomaly::Timeout]).next().is_none());
        mails
            .map(|m| m.since + self.deliver)
            .chain(late.filter_map(|(_, t)| t.reply_by_ms).map(|ms| self.at(ms)))
            .min()
    }

    // ───────────── 外部记忆（默认关着）

    fn scope(&self, id: &str, t: &Task) -> Scope {
        let (cwd, worktree) = self.workplace(t);
        Scope {
            repo: cwd,
            worktree,
            task_id: Some(id.into()),
        }
    }

    /// 送交办之前问一份短摘要。钩子最多等 5 秒，另开线程；没设钩子就什么都不做。
    fn ask_context(&self, mail: &str, task: &str) -> Context {
        let (Some(hook), Some(t)) = (self.hook.clone(), self.state.tasks.get(task)) else {
            return Context::None;
        };
        let (scope, post, mail) = (self.scope(task, t), self.post.clone(), mail.to_string());
        let run = move |h: Hook| {
            let text = h.summary(&scope).unwrap_or_else(|e| {
                crate::log::log(&format!("外部记忆：读摘要没成（{}）：{}", e.code, e.text));
                String::new()
            });
            post(Inbound::Summary { mail, text });
        };
        match std::thread::Builder::new().name("finyard-memory".into()).spawn(move || run(hook)) {
            Ok(_) => Context::Asking,
            Err(_) => Context::None,
        }
    }

    pub(super) fn summary_came(&mut self, mail: &str, text: String) {
        if let Some(m) = self.mails.get_mut(mail) {
            m.context = if text.trim().is_empty() { Context::None } else { Context::Ready(text) };
        }
    }

    /// 交回了、带着证据的：投一份草稿到外面的待审区。没设钩子、没证据就不投；没投成只记日志。
    pub(super) fn propose(&self, id: &str, text: &str, evidence: &[String]) {
        let (Some(hook), Some(t), false) = (self.hook.clone(), self.state.tasks.get(id), evidence.is_empty()) else {
            return;
        };
        let draft = memory::Draft {
            text: cut_json(&format!("{}：{text}", t.sent.title), DRAFT_TEXT),
            evidence: evidence.iter().map(|e| cut_json(&cut(e, 200), DRAFT_EVIDENCE / evidence.len())).collect(),
            source: format!("agent:{}", t.sent.to.label()),
            scope: self.scope(id, t),
        };
        let _ = std::thread::Builder::new().name("finyard-memory".into()).spawn(move || {
            if let Err(e) = hook.propose(&draft) {
                crate::log::log(&format!("外部记忆：草稿没投成（{}）：{}", e.code, e.text));
            }
        });
    }

    /// 给 [`super::event::Event::ts_ms`] 那种时刻换成单调钟的。
    fn at(&self, ms: u64) -> Instant {
        self.base.0 + Duration::from_millis(ms.saturating_sub(self.base.1))
    }

    /// 一件核心自己报的异常，挂在交办上。
    pub(super) fn anomaly(&self, b: &mut Batch, id: &str, t: &Task, a: Anomaly, title: &str, text: &str) {
        let open = !t.state.closed();
        let options: Vec<String> = match a {
            Anomaly::Undelivered if open => vec!["再送一次".into(), "不做了".into()],
            Anomaly::Undelivered => vec!["再送一次".into(), "不用送了".into()],
            Anomaly::Limit => vec![format!("再给 {} 轮", t.sent.max_turns.unwrap_or(1)), "不做了".into()],
            Anomaly::UnclosedTurn => vec!["提醒它交回".into(), "不做了".into()],
            Anomaly::Exited if open => vec!["让它接着做".into(), "不做了".into()],
            Anomaly::Timeout | Anomaly::Stuck if open => vec!["再等等".into(), "不做了".into()],
            _ => vec!["知道了".into()],
        };
        let n = Need {
            req_id: b.id("n"),
            kind: NeedKind::Anomaly,
            provider: t.sent.to.provider.clone(),
            provider_gen: self.provider_gen(&t.sent.to.provider).unwrap_or(0),
            conv: t.sent.to.conv.clone().unwrap_or_default(),
            agent_gen: None,
            turn_seq: None,
            task_id: Some(id.into()),
            anomaly: Some(a),
            title: cut(title, super::need::TITLE_CHARS),
            text: cut(text, super::need::TEXT_CHARS),
            options,
            state: NeedState::Open,
            choice: None,
            note: None,
            opened_ms: b.ts_ms,
        };
        b.core(Kind::NeedOpened, Some(id), Some(&n.req_id.clone()), json!({ "need": n }));
    }
}
