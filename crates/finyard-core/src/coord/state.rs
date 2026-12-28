//! 从事件流推出来的内存索引：没了结的待处理、交办、见过的会话。
//!
//! 改状态只有 [`State::apply`] 一个口子：平时先写盘再调它，重启时从头到尾再调一遍，两边得到的一样。
//! 这里不发消息、不看时钟，时刻一律取事件里的。

use super::event::{Actor, Event, Kind};
use super::need::{Need, NeedKind, NeedState};
use super::task::{Anomaly, TaskState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// 了结了的交办在内存里留最近多少件（界面看的）。更早的翻记录。
const CLOSED_KEEP: usize = 200;
/// 记住最近多少个会话。
const SESSIONS_KEEP: usize = 1000;

/// 交办的一头。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Party {
    /// 提供方插件
    pub provider: String,
    /// 哪个会话。新开一个来做的，开起来以前没有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv: Option<String>,
    /// 用哪个外部代理（提供方 `backends` 里的）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl Party {
    /// 给人看的代理名。
    pub fn label(&self) -> &str {
        self.backend.as_deref().unwrap_or(&self.provider)
    }

    pub fn is(&self, provider: &str, conv: &str) -> bool {
        self.provider == provider && self.conv.as_deref() == Some(conv)
    }
}

/// `task_sent` 的内容。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sent {
    pub title: String,
    pub body: String,
    /// 谁交办的。没有就是人
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<Party>,
    pub to: Party,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_by_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
}

/// 交回的结果、失败的原因：送到交办的一方以前留着。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Outcome {
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// 发出那条事件的 `seq`，排先后用
    pub seq: u64,
    /// `body` 送到以后清空，不留在内存里
    pub sent: Sent,
    pub state: TaskState,
    pub sent_ms: u64,
    pub changed_ms: u64,
    /// 最晚什么时候交回（Unix 毫秒）
    pub reply_by_ms: Option<u64>,
    /// 接活的会话为它结束过几轮
    pub turns: u64,
    /// 现在最多几轮：人每「再给」一次加一份
    pub turns_max: Option<u64>,
    pub outcome: Option<Outcome>,
    /// 下文不用再送：送到了，或者交办的一方是人、会话已经没了
    pub replied: bool,
}

impl Task {
    /// 轮数用完了。
    pub fn spent(&self) -> bool {
        self.turns_max.is_some_and(|m| self.turns >= m)
    }

    /// 接活的是不是这个会话。
    pub fn done_by(&self, provider: &str, conv: &str) -> bool {
        self.sent.to.is(provider, conv)
    }

    pub fn json(&self, id: &str) -> Value {
        json!({"task_id": id, "title": self.sent.title, "from": self.sent.from, "to": self.sent.to, "agent": self.sent.to.label(),
            "worktree": self.sent.worktree, "state": self.state, "sent_ms": self.sent_ms, "changed_ms": self.changed_ms,
            "reply_by_ms": self.reply_by_ms, "turns": self.turns, "max_turns": self.turns_max})
    }
}

/// 一个见过的会话：在哪个目录、哪个工作区、是哪个外部代理。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sess {
    #[serde(skip)]
    pub seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct State {
    /// 最后一条事件的 `seq`、时刻
    pub seq: u64,
    pub ts_ms: u64,
    pub tasks: BTreeMap<String, Task>,
    /// 还没了结的（等人答的、答了还没送到的）
    pub needs: BTreeMap<String, Need>,
    /// （提供方，会话号）→ 会话
    pub sessions: BTreeMap<(String, String), Sess>,
}

fn take<T: serde::de::DeserializeOwned>(v: &Value) -> Option<T> {
    serde_json::from_value(v.clone()).ok()
}

impl State {
    /// 这个会话手上开了工、还没了结的交办。
    pub fn working(&self, provider: &str, conv: &str) -> impl Iterator<Item = (&String, &Task)> {
        self.tasks
            .iter()
            .filter(move |(_, t)| t.state == TaskState::Working && t.done_by(provider, conv))
    }

    /// 这个会话有理由停着：有话问人还没下文，或者交办出去的还没回来。
    pub fn waiting(&self, provider: &str, conv: &str) -> bool {
        let asked = |n: &&Need| n.kind != NeedKind::Anomaly && n.provider == provider && n.conv == conv;
        let sent = |t: &&Task| !t.state.closed() && t.sent.from.as_ref().is_some_and(|f| f.is(provider, conv));
        self.needs.values().any(|n| asked(&n)) || self.tasks.values().any(|t| sent(&t))
    }

    /// 这个会话还有没完的事：交给它的没了结、在等人答、交办出去的没了结或者下文还没送到。
    pub fn unfinished(&self, provider: &str, conv: &str) -> bool {
        self.waiting(provider, conv)
            || self.tasks.values().any(|t| {
                let from = t.sent.from.as_ref().is_some_and(|f| f.is(provider, conv));
                !t.state.closed() && t.done_by(provider, conv) || from && !t.replied
            })
    }

    /// 这件交办上还没了结的这几种异常。
    pub fn anomalies<'a>(&'a self, task: &'a str, kinds: &'a [Anomaly]) -> impl Iterator<Item = &'a Need> {
        self.needs
            .values()
            .filter(move |n| n.task_id.as_deref() == Some(task) && n.anomaly.is_some_and(|a| kinds.contains(&a)))
    }

    pub fn apply(&mut self, ev: &Event) {
        self.seq = self.seq.max(ev.seq);
        self.ts_ms = self.ts_ms.max(ev.ts_ms);
        let p = &ev.payload;
        match ev.kind {
            Kind::TaskSent => {
                let (Some(id), Some(sent)) = (&ev.task_id, take::<Sent>(p)) else { return };
                let t = Task {
                    seq: ev.seq,
                    state: TaskState::Sent,
                    sent_ms: ev.ts_ms,
                    changed_ms: ev.ts_ms,
                    reply_by_ms: sent.reply_by_secs.map(|s| ev.ts_ms + s * 1000),
                    turns: 0,
                    turns_max: sent.max_turns,
                    outcome: None,
                    replied: sent.from.is_none(),
                    sent,
                };
                self.tasks.insert(id.clone(), t);
            }
            Kind::TaskDelivered | Kind::TaskWorking | Kind::TaskReturned | Kind::TaskFailed => self.task_moves(ev),
            Kind::TaskReplied => {
                if let Some(t) = ev.task_id.as_ref().and_then(|id| self.tasks.get_mut(id)) {
                    (t.replied, t.outcome) = (true, None);
                }
                self.trim();
            }
            Kind::TaskProgress => {}
            Kind::NeedOpened => {
                if let Some(n) = take::<Need>(&p["need"]) {
                    self.needs.insert(n.req_id.clone(), n);
                }
            }
            Kind::NeedAnswered => self.answered(ev),
            Kind::NeedClosed | Kind::NeedWithdrawn => {
                if let Some(id) = &ev.req_id {
                    self.needs.remove(id);
                }
            }
            Kind::SessionOpened => {
                if let (Some(pr), Some(c)) = (p["provider"].as_str(), p["conv"].as_str()) {
                    let new: Sess = take(p).unwrap_or_default();
                    let s = self.sessions.entry((pr.into(), c.into())).or_default();
                    s.seq = ev.seq;
                    s.cwd = new.cwd.or(s.cwd.take());
                    s.worktree = new.worktree.or(s.worktree.take());
                    s.backend = new.backend.or(s.backend.take());
                }
                if self.sessions.len() > SESSIONS_KEEP {
                    let old = self.sessions.iter().min_by_key(|(_, s)| s.seq).map(|(k, _)| k.clone());
                    old.map(|k| self.sessions.remove(&k));
                }
            }
            Kind::SessionClosed => {
                if let (Some(pr), Some(c)) = (p["provider"].as_str(), p["conv"].as_str()) {
                    self.sessions.remove(&(pr.to_string(), c.to_string()));
                    // 它交办出去的：下文没人收了
                    for t in self.tasks.values_mut().filter(|t| t.sent.from.as_ref().is_some_and(|f| f.is(pr, c))) {
                        (t.replied, t.outcome) = (true, None);
                    }
                }
            }
            Kind::TurnEnded => {
                if let (Actor::Plugin { plugin, .. }, Some(c)) = (&ev.actor, p["conv"].as_str()) {
                    for t in self.tasks.values_mut() {
                        if t.state == TaskState::Working && t.done_by(plugin, c) {
                            t.turns += 1;
                        }
                    }
                }
            }
        }
    }

    fn task_moves(&mut self, ev: &Event) {
        let (Some(to), Some(t)) = (TaskState::after(ev.kind), ev.task_id.as_ref().and_then(|id| self.tasks.get_mut(id))) else {
            return;
        };
        if !t.state.can_go(to) {
            return;
        }
        (t.state, t.changed_ms) = (to, ev.ts_ms);
        if let Some(c) = ev.payload["conv"].as_str() {
            t.sent.to.conv = Some(c.into());
        }
        t.sent.body = String::new();
        if to.closed() {
            t.outcome = (!t.replied).then(|| take(&ev.payload).unwrap_or_default());
            self.trim();
        }
    }

    /// 人答了。核心自己报的异常里，有两种的答案直接改交办：再给几轮、再等一会儿。
    fn answered(&mut self, ev: &Event) {
        let choice = ev.payload["choice"].as_u64().map(|c| c as u32);
        let Some(n) = ev.req_id.as_ref().and_then(|id| self.needs.get_mut(id)) else {
            return;
        };
        (n.state, n.choice) = (NeedState::Answered, choice);
        n.note = ev.payload["note"].as_str().map(str::to_string);
        let Some(t) = n.task_id.as_ref().and_then(|id| self.tasks.get_mut(id)) else {
            return;
        };
        match (n.anomaly, choice) {
            (Some(Anomaly::Limit), Some(0)) => t.turns_max = t.sent.max_turns.map(|m| t.turns + m),
            (Some(Anomaly::Timeout), Some(0)) => t.reply_by_ms = t.sent.reply_by_secs.map(|s| ev.ts_ms + s * 1000),
            _ => {}
        }
    }

    /// 了结了、下文也送到了的，只留最近的 [`CLOSED_KEEP`] 件。
    fn trim(&mut self) {
        let done = |t: &Task| t.state.closed() && t.replied;
        while self.tasks.values().filter(|t| done(t)).count() > CLOSED_KEEP {
            let old = self.tasks.iter().filter(|(_, t)| done(t)).min_by_key(|(_, t)| t.seq).map(|(k, _)| k.clone());
            old.map(|k| self.tasks.remove(&k));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64, kind: Kind, id: &str, payload: Value) -> Event {
        Event {
            seq,
            ts_ms: seq * 1000,
            kind,
            actor: Actor::Plugin {
                plugin: "p".into(),
                provider_gen: 1,
            },
            task_id: id.starts_with('t').then(|| id.into()),
            req_id: id.starts_with('n').then(|| id.into()),
            payload,
        }
    }

    fn sent(from: Option<&str>) -> Value {
        json!({"title": "跑测试", "body": "全部背景", "from": from.map(|c| json!({"provider": "p", "conv": c})),
            "to": {"provider": "p", "backend": "agy"}, "max_turns": 2, "reply_by_secs": 60})
    }

    /// 一件交办走完：会话号、轮数、下文都从事件里来；了结以后再来的不改。
    #[test]
    fn a_task_from_events() {
        let mut s = State::default();
        s.apply(&ev(1, Kind::TaskSent, "t1", sent(Some("c0"))));
        assert_eq!((s.tasks["t1"].sent.to.label(), s.tasks["t1"].reply_by_ms), ("agy", Some(61_000)));
        s.apply(&ev(2, Kind::TurnEnded, "", json!({"conv": "c1", "turn_seq": 1})));
        s.apply(&ev(3, Kind::TaskDelivered, "t1", json!({"conv": "c1"})));
        s.apply(&ev(4, Kind::TaskWorking, "t1", json!({"turn_seq": 2})));
        assert!(s.tasks["t1"].sent.body.is_empty() && s.waiting("p", "c0") && !s.waiting("p", "c1"));
        s.apply(&ev(5, Kind::TurnEnded, "", json!({"conv": "c2", "turn_seq": 1})));
        s.apply(&ev(6, Kind::TurnEnded, "", json!({"conv": "c1", "turn_seq": 2})));
        assert_eq!((s.tasks["t1"].turns, s.tasks["t1"].spent()), (1, false));
        s.apply(&ev(7, Kind::TurnEnded, "", json!({"conv": "c1", "turn_seq": 3})));
        assert!(s.tasks["t1"].spent());
        s.apply(&ev(8, Kind::TaskReturned, "t1", json!({"text": "过了", "evidence": ["abc"]})));
        s.apply(&ev(9, Kind::TaskFailed, "t1", json!({"text": "晚到的"})));
        let t = &s.tasks["t1"];
        assert_eq!((t.state, t.outcome.as_ref().unwrap().text.as_str()), (TaskState::Returned, "过了"));
        s.apply(&ev(10, Kind::TaskReplied, "t1", Value::Null));
        assert!(s.tasks["t1"].replied && s.tasks["t1"].outcome.is_none() && !s.waiting("p", "c0"));
        assert_eq!((s.seq, s.ts_ms), (10, 10_000));
    }

    /// 「再给几轮」「再等等」从人的回答里推出来，重放得到一样的数。
    #[test]
    fn grants_come_from_answers() {
        let mut s = State::default();
        let need = |id: &str, a: Anomaly| {
            let n = Need {
                kind: NeedKind::Anomaly,
                anomaly: Some(a),
                agent_gen: None,
                turn_seq: None,
                task_id: Some("t1".into()),
                ..super::super::need::sample(id, 1, "c1")
            };
            json!({ "need": n })
        };
        s.apply(&ev(1, Kind::TaskSent, "t1", sent(None)));
        s.apply(&ev(2, Kind::TaskWorking, "t1", json!({"conv": "c1"})));
        s.apply(&ev(3, Kind::TurnEnded, "", json!({"conv": "c1"})));
        s.apply(&ev(4, Kind::TurnEnded, "", json!({"conv": "c1"})));
        s.apply(&ev(5, Kind::NeedOpened, "n5", need("n5", Anomaly::Limit)));
        assert_eq!(s.anomalies("t1", &[Anomaly::Limit]).count(), 1);
        s.apply(&ev(6, Kind::NeedAnswered, "n5", json!({"choice": 0})));
        assert_eq!((s.tasks["t1"].turns_max, s.tasks["t1"].spent()), (Some(4), false));
        s.apply(&ev(7, Kind::NeedClosed, "n5", Value::Null));
        s.apply(&ev(8, Kind::NeedOpened, "n8", need("n8", Anomaly::Timeout)));
        s.apply(&ev(9, Kind::NeedAnswered, "n8", json!({"choice": 0})));
        assert_eq!(s.tasks["t1"].reply_by_ms, Some(69_000));
        s.apply(&ev(10, Kind::NeedWithdrawn, "n8", Value::Null));
        assert!(s.needs.is_empty());
    }

    /// 了结了的只留最近的；交办的会话没了，下文不再送；会话记住目录，后来不带的不抹掉。
    #[test]
    fn bounded_and_sessions() {
        let mut s = State::default();
        for i in 0..(CLOSED_KEEP as u64 + 50) {
            let id = format!("t{i}");
            s.apply(&ev(i * 2 + 1, Kind::TaskSent, &id, sent(None)));
            s.apply(&ev(i * 2 + 2, Kind::TaskFailed, &id, Value::Null));
        }
        assert!(s.tasks.len() == CLOSED_KEEP && !s.tasks.contains_key("t49") && s.tasks.contains_key("t50"));
        s.apply(&ev(
            1000,
            Kind::SessionOpened,
            "",
            json!({"provider": "p", "conv": "c1", "cwd": "/w", "backend": "agy"}),
        ));
        s.apply(&ev(1001, Kind::SessionOpened, "", json!({"provider": "p", "conv": "c1"})));
        let k = ("p".to_string(), "c1".to_string());
        assert_eq!((s.sessions[&k].cwd.as_deref(), s.sessions[&k].seq), (Some("/w"), 1001));
        s.apply(&ev(1002, Kind::TaskSent, "tx", sent(Some("c1"))));
        s.apply(&ev(1003, Kind::SessionClosed, "", json!({"provider": "p", "conv": "c1"})));
        assert!(s.sessions.is_empty() && s.tasks["tx"].replied);
        for i in 0..(SESSIONS_KEEP as u64 + 5) {
            s.apply(&ev(2000 + i, Kind::SessionOpened, "", json!({"provider": "p", "conv": format!("x{i}")})));
        }
        assert!(s.sessions.len() == SESSIONS_KEEP && !s.sessions.contains_key(&("p".into(), "x0".into())));
    }
}
