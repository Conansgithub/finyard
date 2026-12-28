//! 交办和待处理怎么走：代理的 6 个工具、提供方报的事实、人在异常上选了什么、重启和提供方没了以后怎么接。
//!
//! 每个动作拼一批事件交给 [`Coord::commit`]。谁干的由调用方按令牌、按管道填好传进来，不取参数里的任何字段。

use super::event::{Actor, Kind};
use super::need::{Need, NeedKind, NeedState, TEXT_CHARS, TITLE_CHARS};
use super::state::{Party, Sent, Sess, Task};
use super::task::{Anomaly, TaskState};
use super::token::Session;
use super::{Batch, Caller, Coord, cut, err, session_opened};
use finyard_plugin::agent::wt_id_ok;
use finyard_plugin::proto::CallError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// 一个会话同时最多有几件没了结的交办在外面、几件待处理等人答。再多回 `busy`：代理打转时不把人和磁盘淹了。
const TASKS_PER_CONV: usize = 20;
const NEEDS_PER_CONV: usize = 20;

type R = Result<Value, CallError>;

fn text<'a>(args: &'a Value, k: &str) -> &'a str {
    args[k].as_str().unwrap_or("")
}

fn texts(args: &Value, k: &str) -> Vec<String> {
    args[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn parse<T: DeserializeOwned>(method: &str, args: &Value) -> Result<T, CallError> {
    serde_json::from_value(args.clone()).map_err(|e| err("bad_args", format!("{method} 的参数不对：{e}")))
}

fn agent(who: &Session) -> Actor {
    Actor::Agent {
        plugin: who.provider.clone(),
        provider_gen: who.generation,
        conv: who.conv.clone(),
    }
}

fn plugin(c: &Caller) -> Actor {
    Actor::Plugin {
        plugin: c.id.into(),
        provider_gen: c.generation,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NeedOpen {
    conv: String,
    #[serde(default = "permit")]
    kind: NeedKind,
    agent_gen: Option<u64>,
    turn_seq: Option<u64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    options: Vec<String>,
    task_id: Option<String>,
    anomaly: Option<Anomaly>,
}

fn permit() -> NeedKind {
    NeedKind::Permit
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NeedClose {
    req_id: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnEnd {
    conv: String,
    turn_seq: Option<u64>,
    agent_gen: Option<u64>,
    result: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivered {
    id: String,
    conv: Option<String>,
    #[serde(default)]
    queued: bool,
    turn_seq: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Undelivered {
    id: String,
    code: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Working {
    id: String,
    turn_seq: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionEnd {
    conv: String,
    /// 会话还在，只是一次性的这一轮完了、进程停了
    #[serde(default)]
    stopped: bool,
}

impl Coord {
    // ───────────── 代理的 6 个工具（参数已经过 `tools::check`）

    pub(super) fn tool_call(&mut self, who: &Session, tool: &str, args: &Value) -> R {
        match tool {
            "assign" => self.assign(Some(who), agent(who), args),
            "report_result" => self.report_result(who, args),
            "report_progress" => {
                let (id, _) = self.my_task(who, args)?;
                let mut b = self.batch();
                b.push(agent(who), Kind::TaskProgress, Some(&id), None, json!({"text": text(args, "text")}));
                self.commit(b)?;
                Ok(json!({"text": "记下了。没有打断任何人"}))
            }
            "ask" => {
                let q = text(args, "question");
                let title = cut(q.lines().find(|l| !l.trim().is_empty()).unwrap_or(q), TITLE_CHARS);
                let more = if title == q { "" } else { q };
                self.agent_asks(who, NeedKind::Question, &title, more, &["知道了"], args)
            }
            "request_approval" => {
                let (t, d) = (text(args, "title"), text(args, "detail"));
                self.agent_asks(who, NeedKind::Approval, t, d, &["批准", "不批准"], args)
            }
            "escalate" => self.escalate(who, args),
            _ => Err(err("unknown_tool", format!("没有工具 {tool}"))),
        }
    }

    /// 交办。`who` 是空的：人经界面发的。
    pub(super) fn assign(&mut self, who: Option<&Session>, actor: Actor, args: &Value) -> R {
        if args["worktree"].as_str().is_some_and(|w| !wt_id_ok(w)) {
            return Err(err("bad_args", "worktree 要是工作区号（wt- 加 16 位十六进制）"));
        }
        let to = self.find_party(text(args, "to"))?;
        let from = who.map(|w| Party {
            provider: w.provider.clone(),
            conv: Some(w.conv.clone()),
            backend: self.state.sessions.get(&(w.provider.clone(), w.conv.clone())).and_then(|s| s.backend.clone()),
        });
        if let (Some(f), Some(c)) = (&from, &to.conv)
            && f.is(&to.provider, c)
        {
            return Err(err("bad_args", "不能交办给自己"));
        }
        let open = self.state.tasks.values().filter(|t| !t.state.closed() && t.sent.from == from).count();
        if open >= TASKS_PER_CONV {
            return Err(err("busy", format!("交出去还没了结的已经 {open} 件，等有下文再交")));
        }
        let sent = Sent {
            title: text(args, "title").into(),
            body: text(args, "body").into(),
            from,
            to,
            worktree: args["worktree"].as_str().map(str::to_string),
            reply_by_secs: args["reply_by_secs"].as_u64(),
            max_turns: args["max_turns"].as_u64(),
        };
        let mut b = self.batch();
        let id = b.id("t");
        b.push(actor, Kind::TaskSent, Some(&id), None, json!(sent));
        self.commit(b)?;
        Ok(json!({"task_id": id, "text": "发出去了。对方交回或者做不成，你会收到一条消息；不用等着，可以先结束这一轮"}))
    }

    /// `to` 说的是谁：一个见过的会话号、一个能起的代理名、一个提供方插件。前面可以加 `<提供方>/` 说清是哪家的。
    fn find_party(&self, to: &str) -> Result<Party, CallError> {
        let (only, name) = to.split_once('/').map_or((None, to), |(p, n)| (Some(p), n));
        let ok = |p: &str| only.is_none_or(|o| o == p);
        let mut hits: Vec<Party> = self
            .state
            .sessions
            .iter()
            .filter(|((p, c), _)| c == name && ok(p))
            .map(|((p, c), s)| Party {
                provider: p.clone(),
                conv: Some(c.clone()),
                backend: s.backend.clone(),
            })
            .collect();
        if hits.is_empty() {
            let new = |p: &String, b: Option<&String>| Party {
                provider: p.clone(),
                conv: None,
                backend: b.cloned(),
            };
            hits = self.backends.iter().filter(|(b, p)| b == name && ok(p)).map(|(b, p)| new(p, Some(b))).collect();
            if hits.is_empty() && only.is_none() {
                // 整个 id，或者最后一段：`finyard.claude` 写 `claude` 也认
                let named = |p: &&String| *p == name || p.rsplit('.').next() == Some(name);
                hits = self.providers().iter().filter(named).map(|p| new(p, None)).collect();
            }
            // 几家都有的，只有一家在跑就是它
            let live: Vec<Party> = hits.iter().filter(|h| self.provider_gen(&h.provider).is_some()).cloned().collect();
            if live.len() == 1 {
                hits = live;
            }
        }
        match hits.len() {
            1 => Ok(hits.remove(0)),
            0 => {
                let mut names: Vec<&str> = self.backends.iter().map(|(b, _)| b.as_str()).collect();
                names.dedup();
                Err(err(
                    "not_found",
                    format!(
                        "没有 {to} 这个代理或会话。现在能交给：{}",
                        if names.is_empty() { "（没有）".into() } else { names.join("、") }
                    ),
                ))
            }
            _ => {
                let l: Vec<String> = hits.iter().map(|h| format!("{}/{name}", h.provider)).collect();
                Err(err("ambiguous", format!("{to} 有几家：{}。写全再来", l.join("、"))))
            }
        }
    }

    /// 见过的提供方：在跑的、有过会话的、报过能起什么的。
    fn providers(&self) -> BTreeSet<String> {
        let live = self.watchers.iter().filter(|(_, w)| w.provider).map(|((_, id, _), _)| id);
        live.chain(self.state.sessions.keys().map(|(p, _)| p))
            .chain(self.backends.iter().map(|(_, p)| p))
            .cloned()
            .collect()
    }

    /// 参数里的交办，并且接活的就是这个会话、还没了结。
    fn my_task(&self, who: &Session, args: &Value) -> Result<(String, &Task), CallError> {
        let id = text(args, "task_id");
        let t = self.state.tasks.get(id).ok_or_else(|| err("no_task", format!("没有交办 {id}")))?;
        if !t.done_by(&who.provider, &who.conv) {
            return Err(err("denied", format!("交办 {id} 不是交给你的")));
        }
        if t.state.closed() {
            return Err(err("gone", format!("交办 {id} 已经了结了")));
        }
        Ok((id.into(), t))
    }

    /// 提问、请求批准带的交办：接活的、交办的一方都可以带，别人的不行。
    fn related_task(&self, who: &Session, args: &Value) -> Result<Option<String>, CallError> {
        let Some(id) = args["task_id"].as_str() else {
            // 没写：手上正好只有一件，就是它
            let mut mine = self.state.working(&who.provider, &who.conv);
            return Ok(mine.next().map(|(id, _)| id.clone()).filter(|_| mine.next().is_none()));
        };
        let t = self.state.tasks.get(id).ok_or_else(|| err("no_task", format!("没有交办 {id}")))?;
        let from = t.sent.from.as_ref().is_some_and(|f| f.is(&who.provider, &who.conv));
        if !from && !t.done_by(&who.provider, &who.conv) {
            return Err(err("denied", format!("交办 {id} 和你没有关系")));
        }
        Ok(Some(id.into()))
    }

    fn report_result(&mut self, who: &Session, args: &Value) -> R {
        let (id, _) = self.my_task(who, args)?;
        let (summary, evidence) = (text(args, "summary"), texts(args, "evidence"));
        let done = args["status"] != "failed";
        let mut b = self.batch();
        let kind = if done { Kind::TaskReturned } else { Kind::TaskFailed };
        b.push(
            agent(who),
            kind,
            Some(&id),
            None,
            json!({"text": summary, "evidence": evidence, "why": "reported"}),
        );
        self.drop_cards(&mut b, &id, "这件交办了结了");
        self.commit(b)?;
        if done {
            self.propose(&id, summary, &evidence);
        }
        Ok(json!({"task_id": id, "text": "交回了，这件交办了结"}))
    }

    /// 上报：进待处理；带了交办号的，那件算失败了结。
    fn escalate(&mut self, who: &Session, args: &Value) -> R {
        let task = match args["task_id"].as_str() {
            Some(_) => Some(self.my_task(who, args)?.0),
            None => None,
        };
        self.room_for_need(&who.provider, &who.conv)?;
        let reason = text(args, "reason");
        let mut b = self.batch();
        let title = task
            .as_ref()
            .and_then(|id| self.state.tasks.get(id))
            .map(|t| format!("「{}」上报：", t.sent.title))
            .unwrap_or_default();
        let need = Need {
            kind: NeedKind::Anomaly,
            anomaly: Some(Anomaly::Escalated),
            title: cut(&format!("{title}{}", reason.lines().next().unwrap_or("")), TITLE_CHARS),
            text: cut(reason, TEXT_CHARS),
            options: vec!["知道了".into()],
            task_id: task.clone(),
            ..self.blank(b.id("n"), &who.provider, who.generation, &who.conv, b.ts_ms)
        };
        let req = need.req_id.clone();
        // 待处理在前：万一只写进去半批，人那边一定看得到
        b.push(agent(who), Kind::NeedOpened, task.as_deref(), Some(&req), json!({ "need": need }));
        if let Some(id) = &task {
            b.push(agent(who), Kind::TaskFailed, Some(id), None, json!({"text": reason, "why": "escalated"}));
            self.drop_cards(&mut b, id, "这件交办上报了");
        }
        self.commit(b)?;
        Ok(json!({"req_id": req, "text": "报给人了"}))
    }

    /// `ask`、`request_approval`：进待处理，人答了送回这个会话。
    fn agent_asks(&mut self, who: &Session, kind: NeedKind, title: &str, body: &str, default: &[&str], args: &Value) -> R {
        let task = self.related_task(who, args)?;
        self.room_for_need(&who.provider, &who.conv)?;
        let options = Some(texts(args, "options")).filter(|o| !o.is_empty());
        let mut b = self.batch();
        let need = Need {
            kind,
            title: title.into(),
            text: body.into(),
            options: options.unwrap_or_else(|| default.iter().map(|s| s.to_string()).collect()),
            task_id: task.clone(),
            ..self.blank(b.id("n"), &who.provider, who.generation, &who.conv, b.ts_ms)
        };
        need.check_shape()?;
        let req = need.req_id.clone();
        b.push(agent(who), Kind::NeedOpened, task.as_deref(), Some(&req), json!({ "need": need }));
        self.commit(b)?;
        Ok(json!({"req_id": req, "text": "进待处理了。人答了你会收到一条消息；不用等着，可以先结束这一轮"}))
    }

    fn room_for_need(&self, provider: &str, conv: &str) -> Result<(), CallError> {
        let n = self.state.needs.values().filter(|n| n.provider == provider && n.conv == conv).count();
        if n >= NEEDS_PER_CONV {
            return Err(err("busy", format!("等人答的已经 {n} 件，先等答了再问")));
        }
        Ok(())
    }

    fn blank(&self, req_id: String, provider: &str, provider_gen: u64, conv: &str, opened_ms: u64) -> Need {
        Need {
            req_id,
            kind: NeedKind::Question,
            provider: provider.into(),
            provider_gen,
            conv: conv.into(),
            agent_gen: None,
            turn_seq: None,
            task_id: None,
            anomaly: None,
            title: String::new(),
            text: String::new(),
            options: vec![],
            state: NeedState::Open,
            choice: None,
            note: None,
            opened_ms,
        }
    }

    /// 交办了结了：它名下的异常、接活的一方为它提的问题都不用人管了。上报那一件留着给人看。
    fn drop_cards(&self, b: &mut Batch, task: &str, reason: &str) {
        for n in self.state.needs.values() {
            let keep = n.kind == NeedKind::Permit || n.anomaly == Some(Anomaly::Escalated);
            if n.task_id.as_deref() == Some(task) && !keep && !b.list.iter().any(|e| e.req_id.as_ref() == Some(&n.req_id)) {
                b.core(Kind::NeedWithdrawn, Some(task), Some(&n.req_id), json!({"reason": reason}));
            }
        }
    }

    // ───────────── 人在一件异常上选了什么

    /// 核心自己报的异常，答案由核心办：能当场办完的当场了结；要叫接活的会话接着做的，留着等送到。
    /// 第二个选项（有的话）都是「不做了」。返回要重新送的那一份。
    pub(super) fn settle_anomaly(&self, n: &Need, choice: u32, b: &mut Batch) -> Option<String> {
        let task = n.task_id.as_deref();
        let t = task.and_then(|id| self.state.tasks.get_key_value(id));
        let close = |b: &mut Batch| b.core(Kind::NeedClosed, task, Some(&n.req_id), Value::Null);
        let Some((id, t)) = t.filter(|_| n.options.len() > 1) else {
            close(b);
            return None;
        };
        let open = !t.state.closed();
        match (n.anomaly, choice) {
            (Some(Anomaly::Undelivered), 0) => {
                close(b);
                return Some(format!("{id}:{}", if open { "task" } else { "reply" }));
            }
            (Some(Anomaly::Undelivered), _) if !open => {
                close(b);
                b.core(Kind::TaskReplied, task, None, json!({"why": "human"}));
            }
            (_, 0) if open => {
                // 要叫醒它接着做的，等送到了再了结。轮数上限扣着东西的，放行就够了，不用再说一句
                let held = self
                    .mails
                    .values()
                    .any(|m| m.held && m.provider == n.provider && self.state.needs.get(&m.key).is_some_and(|h| h.conv == n.conv));
                let nudge = match n.anomaly {
                    Some(Anomaly::UnclosedTurn | Anomaly::Exited) => true,
                    Some(Anomaly::Limit) => !held,
                    _ => false,
                };
                if !nudge {
                    close(b);
                }
            }
            (_, _) => {
                close(b);
                if open && choice > 0 {
                    b.core(Kind::TaskFailed, task, None, json!({"text": "人定的：不做了", "why": "human"}));
                    self.drop_cards(b, id, "这件交办不做了");
                }
            }
        }
        None
    }

    // ───────────── 提供方报的事实

    pub(super) fn provider_call(&mut self, c: &Caller, method: &str, args: &Value) -> R {
        match method {
            "need_open" => self.need_open(c, parse(method, args)?),
            "need_close" => {
                let a: NeedClose = parse(method, args)?;
                let n = self.state.needs.get(&a.req_id);
                let Some(n) = n.filter(|n| n.provider == c.id && n.provider_gen == c.generation && n.kind == NeedKind::Permit) else {
                    return Err(err("gone", "没有这张卡，或者不是你这一代发的"));
                };
                let mut b = self.batch();
                let reason = cut(a.reason.as_deref().unwrap_or("提供方撤了"), TITLE_CHARS);
                b.push(
                    plugin(c),
                    Kind::NeedWithdrawn,
                    n.task_id.as_deref(),
                    Some(&a.req_id),
                    json!({"conv": n.conv, "reason": reason}),
                );
                self.commit(b)?;
                Ok(json!({}))
            }
            "turn_end" => self.turn_end(c, &parse(method, args)?),
            "session_end" => self.session_end(c, &parse(method, args)?),
            "delivered" => self.delivered(c, &parse(method, args)?),
            "undelivered" => self.undelivered(c, &parse(method, args)?),
            "working" => {
                let a: Working = parse(method, args)?;
                let id = a.id.strip_suffix(":task").unwrap_or("");
                if self
                    .state
                    .tasks
                    .get(id)
                    .is_some_and(|t| t.state == TaskState::Delivered && t.sent.to.provider == c.id)
                {
                    let mut b = self.batch();
                    b.push(plugin(c), Kind::TaskWorking, Some(id), None, json!({"turn_seq": a.turn_seq}));
                    self.commit(b)?;
                }
                Ok(json!({}))
            }
            _ => Err(err("unknown_method", format!("没有方法 {method}"))),
        }
    }

    fn need_open(&mut self, c: &Caller, a: NeedOpen) -> R {
        if a.conv.is_empty() || a.conv.len() > 200 {
            return Err(err("bad_args", "conv 不对"));
        }
        let who = Session {
            provider: c.id.into(),
            generation: c.generation,
            conv: a.conv.clone(),
        };
        let task = self.related_task(&who, &json!({"task_id": a.task_id}))?;
        self.room_for_need(c.id, &a.conv)?;
        let mut b = self.batch();
        match (a.kind, a.anomaly) {
            (NeedKind::Permit, None) => {
                let need = Need {
                    kind: NeedKind::Permit,
                    agent_gen: a.agent_gen,
                    turn_seq: a.turn_seq,
                    title: cut(&a.title, TITLE_CHARS),
                    text: cut(&a.text, TEXT_CHARS),
                    options: a.options,
                    task_id: task.clone(),
                    ..self.blank(b.id("n"), c.id, c.generation, &a.conv, b.ts_ms)
                };
                need.check_shape()?;
                b.push(
                    plugin(c),
                    Kind::NeedOpened,
                    task.as_deref(),
                    Some(&need.req_id.clone()),
                    json!({ "need": need }),
                );
            }
            (NeedKind::Anomaly, Some(kind @ (Anomaly::Stuck | Anomaly::Exited))) => {
                let what = if kind == Anomaly::Stuck {
                    "很久没动静，可能卡住了"
                } else {
                    "的代理进程自己退了"
                };
                match task.as_deref().and_then(|id| self.state.tasks.get_key_value(id)) {
                    // 挂着交办的：同一种已经报过的不重复报
                    Some((id, t)) => {
                        if let Some(n) = self.state.anomalies(id, &[kind]).next() {
                            return Ok(json!({"req_id": n.req_id}));
                        }
                        self.anomaly(&mut b, id, t, kind, &format!("「{}」{what}", t.sent.title), &a.text);
                    }
                    None => {
                        let need = Need {
                            kind: NeedKind::Anomaly,
                            anomaly: Some(kind),
                            title: cut(&format!("会话 {} {what}", a.conv), TITLE_CHARS),
                            text: cut(&a.text, TEXT_CHARS),
                            options: vec!["知道了".into()],
                            ..self.blank(b.id("n"), c.id, c.generation, &a.conv, b.ts_ms)
                        };
                        b.push(plugin(c), Kind::NeedOpened, None, Some(&need.req_id.clone()), json!({ "need": need }));
                    }
                }
            }
            _ => return Err(err("bad_args", "提供方只能报 permit，和 anomaly 里的 stuck、exited")),
        }
        let req = b.list[0].req_id.clone();
        self.commit(b)?;
        Ok(json!({"req_id": req}))
    }

    /// 一轮结束。手上开了工的交办：轮数到了报 `limit`；没到、又没有理由停着，就是「结束了却没有下文」，报 `unclosed_turn`。
    fn turn_end(&mut self, c: &Caller, a: &TurnEnd) -> R {
        let mut b = self.batch();
        let payload = json!({"conv": a.conv, "turn_seq": a.turn_seq, "agent_gen": a.agent_gen, "result": a.result.as_deref().map(|r| cut(r, 40))});
        b.push(plugin(c), Kind::TurnEnded, None, None, payload);
        self.commit(b)?;
        if self.state.waiting(c.id, &a.conv) {
            // 问了人、交办出去了，在等。轮数到了的，等有东西要叫醒它时再拦（`Coord::hold`）
            return Ok(json!({}));
        }
        let mut b = self.batch();
        for (id, t) in self.state.working(c.id, &a.conv) {
            if t.spent() {
                self.limit_card(id, t, &mut b);
            } else if self.state.anomalies(id, &[Anomaly::UnclosedTurn, Anomaly::Exited]).next().is_none() {
                let title = format!("「{}」那一轮结束了，没交回也没上报", t.sent.title);
                self.anomaly(&mut b, id, t, Anomaly::UnclosedTurn, &title, "");
            }
        }
        self.commit(b)?;
        Ok(json!({}))
    }

    /// 送到了。
    fn delivered(&mut self, c: &Caller, a: &Delivered) -> R {
        let (key, what) = a.id.split_once(':').unwrap_or((&a.id, ""));
        let Some(m) = self.mails.get(&a.id) else {
            // 重复确认的照样回好；交办已经不做了的，告诉它别开始
            let dead = what == "task" && self.state.tasks.get(key).is_none_or(|t| t.state.closed());
            return if dead {
                Err(err("gone", "这件交办已经了结了"))
            } else {
                Ok(json!({}))
            };
        };
        if m.provider != c.id || m.sent_gen != Some(c.generation) {
            return Err(err("gone", "这一份不是交给你这一代送的"));
        }
        let token = m.token.clone();
        let mut b = self.batch();
        let mut opened = None;
        match what {
            "task" => {
                let t = &self.state.tasks[key];
                let conv = match (&t.sent.to.conv, &a.conv) {
                    (Some(have), Some(got)) if have != got => return Err(err("bad_args", format!("这件要送进会话 {have}"))),
                    (Some(c), _) | (None, Some(c)) if !c.is_empty() && c.len() <= 200 => c.clone(),
                    _ => return Err(err("bad_args", "新开的会话要给 conv")),
                };
                if t.sent.to.conv.is_none() {
                    let to = self.mail_place(key);
                    session_opened(&mut b, c.id, c.generation, &conv, &to);
                }
                b.push(plugin(c), Kind::TaskDelivered, Some(key), None, json!({"conv": conv, "queued": a.queued}));
                if !a.queued {
                    b.push(plugin(c), Kind::TaskWorking, Some(key), None, json!({"conv": conv, "turn_seq": a.turn_seq}));
                }
                opened = Some(conv);
            }
            "reply" => b.push(plugin(c), Kind::TaskReplied, Some(key), None, Value::Null),
            _ => {
                let n = &self.state.needs[key];
                b.push(plugin(c), Kind::NeedClosed, n.task_id.as_deref(), Some(key), json!({"conv": n.conv}));
            }
        }
        for n in self.state.anomalies(key, &[Anomaly::Undelivered]) {
            b.core(Kind::NeedWithdrawn, Some(key), Some(&n.req_id), json!({"reason": "后来送到了"}));
        }
        self.commit(b)?;
        if let Some(t) = token {
            self.tokens.confirm(&t, opened.as_deref());
        }
        Ok(json!({}))
    }

    /// 新开来做这件交办的会话：在哪个目录、是哪个代理。
    fn mail_place(&self, task: &str) -> Sess {
        let t = &self.state.tasks[task];
        let (cwd, worktree) = self.workplace(t);
        Sess {
            seq: 0,
            cwd,
            worktree,
            backend: t.sent.to.backend.clone(),
        }
    }

    /// 送不到。权限卡过期了、会话没了的，再送也没用：撤掉，告诉人。别的留着，等人重试。
    fn undelivered(&mut self, c: &Caller, a: &Undelivered) -> R {
        let Some(m) = self.mails.get_mut(&a.id).filter(|m| m.provider == c.id && m.sent_gen == Some(c.generation)) else {
            return Err(err("gone", "这一份不是交给你这一代送的"));
        };
        let (key, what) = (m.key.clone(), m.what);
        let why = cut(if a.text.is_empty() { &a.code } else { &a.text }, TITLE_CHARS);
        m.error = Some(why.clone());
        self.changed.0 = true;
        if let Some(t) = m.token.take() {
            self.tokens.discard(&t);
        }
        crate::log::log(&format!("协调：{} 没送到（{}）", a.id, a.code));
        if what == super::outbox::What::Answer && matches!(a.code.as_str(), "stale" | "gone" | "no_conv") {
            self.withdraw(&[key], &why, plugin(c));
        }
        Ok(json!({}))
    }

    /// 撤掉几件待处理，并且告诉界面为什么没了。
    fn withdraw(&mut self, ids: &[String], reason: &str, who: Actor) {
        let mut b = self.batch();
        let mut told = vec![];
        for n in ids.iter().filter_map(|id| self.state.needs.get(id)) {
            b.push(
                who.clone(),
                Kind::NeedWithdrawn,
                n.task_id.as_deref(),
                Some(&n.req_id),
                json!({"conv": n.conv, "reason": reason}),
            );
            told.push(json!({"req_id": n.req_id, "title": n.title, "answered": n.state == NeedState::Answered, "reason": reason}));
        }
        if self.commit(b).is_ok() {
            self.dropped.extend(told);
        }
    }

    /// 会话没了：令牌当场作废；它的卡、它问的问题没人收回答了；交给它的算失败。
    /// 只是进程停了（`stopped`）、手上的事还没完的不算没了：有回答、有下文还要叫醒它。
    fn session_end(&mut self, c: &Caller, a: &SessionEnd) -> R {
        let conv = a.conv.as_str();
        if a.stopped && self.state.unfinished(c.id, conv) {
            return Ok(json!({}));
        }
        self.tokens.revoke_conv(c.id, c.generation, conv);
        let mine = |n: &&Need| n.kind != NeedKind::Anomaly && n.provider == c.id && n.conv == conv;
        let ids: Vec<String> = self.state.needs.values().filter(mine).map(|n| n.req_id.clone()).collect();
        self.withdraw(&ids, "会话没了", plugin(c));
        let mut b = self.batch();
        if self.state.sessions.contains_key(&(c.id.to_string(), conv.to_string())) {
            b.push(plugin(c), Kind::SessionClosed, None, None, json!({"provider": c.id, "conv": conv}));
        }
        for (id, t) in self.state.tasks.iter().filter(|(_, t)| !t.state.closed() && t.done_by(c.id, conv)) {
            // 先算成了结的再拼卡：上面只剩「知道了」
            let closed = Task {
                state: TaskState::Failed,
                ..t.clone()
            };
            self.anomaly(&mut b, id, &closed, Anomaly::Exited, &format!("「{}」没做完，做它的会话没了", t.sent.title), "");
            b.push(
                plugin(c),
                Kind::TaskFailed,
                Some(id),
                None,
                json!({"text": "做它的会话没了", "why": "session_closed"}),
            );
            self.drop_cards(&mut b, id, "做它的会话没了");
        }
        self.commit(b)?;
        Ok(json!({}))
    }

    // ───────────── 提供方没了、主程序重启过

    /// 提供方的一代结束：它起的代理子进程都没了。权限卡撤掉；发给它还没确认的，等下一代再发；开了工的交办没人在做了，报给人。
    /// 问人的问题留着：会话还在，答了以后叫醒它。
    pub(super) fn provider_gone(&mut self, id: &str, generation: u64, was_provider: bool) {
        for m in self.mails.values_mut().filter(|m| m.provider == id && m.sent_gen == Some(generation)) {
            (m.sent_gen, m.token) = (None, None);
        }
        let dead = |n: &&Need| n.kind == NeedKind::Permit && n.provider == id && n.provider_gen == generation;
        let ids: Vec<String> = self.state.needs.values().filter(dead).map(|n| n.req_id.clone()).collect();
        self.withdraw(&ids, "提供方重启了，这张卡作废", Actor::Core);
        if was_provider {
            self.stalled(|t| t.sent.to.provider == id, "提供方重启了");
        }
    }

    /// 启动时：上次在跑的代理子进程都没了。
    pub(super) fn recover(&mut self) {
        let dead: Vec<String> = self
            .state
            .needs
            .values()
            .filter(|n| n.kind == NeedKind::Permit)
            .map(|n| n.req_id.clone())
            .collect();
        self.withdraw(&dead, "主程序重启过，这张卡作废", Actor::Core);
        // 答了就该当场了结的异常，写到一半被杀才会留在「答了」：补上
        let mut b = self.batch();
        for n in self.state.needs.values().filter(|n| n.state == NeedState::Answered) {
            if n.kind == NeedKind::Anomaly && !matches!(n.anomaly, Some(Anomaly::UnclosedTurn | Anomaly::Exited | Anomaly::Limit)) {
                b.core(Kind::NeedClosed, n.task_id.as_deref(), Some(&n.req_id), Value::Null);
            }
        }
        self.commit_or_log(b, "补了结的异常");
        self.stalled(|_| true, "主程序重启过");
    }

    /// 交到了、还没了结、现在没有代理在做的：没在等人、也没报过别的异常的，报一件 `exited`。
    fn stalled(&mut self, which: impl Fn(&Task) -> bool, why: &str) {
        let mut b = self.batch();
        for (id, t) in &self.state.tasks {
            let begun = matches!(t.state, TaskState::Delivered | TaskState::Working);
            let known = [Anomaly::Exited, Anomaly::UnclosedTurn, Anomaly::Limit];
            let conv = t.sent.to.conv.as_deref().unwrap_or("");
            if begun && which(t) && !self.state.waiting(&t.sent.to.provider, conv) && self.state.anomalies(id, &known).next().is_none() {
                self.anomaly(&mut b, id, t, Anomaly::Exited, &format!("「{}」做到一半停了", t.sent.title), why);
            }
        }
        self.commit_or_log(b, "停在一半的交办");
    }

    /// 测试用：过了送达时限的时刻。
    #[cfg(test)]
    pub(super) fn past_deliver(&self) -> std::time::Instant {
        std::time::Instant::now() + self.deliver + std::time::Duration::from_millis(1)
    }

    #[cfg(test)]
    pub(super) fn find_party_for_test(&self, to: &str) -> Result<(String, Option<String>, Option<String>), CallError> {
        self.find_party(to).map(|p| (p.provider, p.conv, p.backend))
    }
}
