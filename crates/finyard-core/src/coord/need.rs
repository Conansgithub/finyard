//! 待处理（Needs you）：4 类事项，和人答它时必须对上的 `(provider_gen, agent_gen, conv, req_id)`。
//!
//! 两个代次是两回事，名字分开，整条链路上都用这两个名字，没有光叫 `gen` 的：
//!
//! - `provider_gen`：**提供方插件**的进程是第几代。核心数的，按管道填；
//! - `agent_gen`：提供方里面那个**外部代理子进程**是第几次起的。提供方数的，发卡时报；核心只比是不是同一个数。
//!   提供方没重启、子进程崩了重起或者空闲退了再拉起来，变的只有它（和 `finyard_plugin::agent::AnswerBind` 的是同一个）。

use super::task::Anomaly;
use finyard_plugin::agent::AnswerBind;
use finyard_plugin::proto::CallError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一件待处理最多几个选项。人只在给定的选项里选，核心不猜自由文字。
pub const OPTIONS_MAX: usize = 3;
/// 标题、正文、每个选项、补充说明最多多少个字。
pub const TITLE_CHARS: usize = 200;
pub const TEXT_CHARS: usize = 2000;
pub const OPTION_CHARS: usize = 40;

/// 待处理 4 类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedKind {
    /// 权限请求：代理要用一个工具
    Permit,
    /// 提问（`ask`）
    Question,
    /// 请求批准（`request_approval`）
    Approval,
    /// 异常，见 [`Anomaly`]
    Anomaly,
}

/// 一件待处理走到哪了。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedState {
    /// 等人答
    Open,
    /// 人答了，回答还没送到发起的一方。留在队列里，可以重试
    Answered,
    /// 回答送到了
    Closed,
    /// 发起的一方撤了
    Withdrawn,
}

/// 一件待处理。`provider`、`provider_gen` 是核心按管道填的。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Need {
    /// 核心编的号
    pub req_id: String,
    pub kind: NeedKind,
    /// 发起的会话在哪个提供方插件、它的第几代、哪个会话
    pub provider: String,
    pub provider_gen: u64,
    pub conv: String,
    /// 发卡时外部代理子进程是第几次起的。`permit` 必须有：卡片只对发它的那个子进程有意义。
    /// 代理经工具问的（`question`、`approval`）、核心自己报的（`anomaly`）没有，回答不靠那个子进程还在
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_gen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anomaly: Option<Anomaly>,
    /// 一句话说清要人定什么
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// 1 到 [`OPTIONS_MAX`] 个固定选项
    pub options: Vec<String>,
    pub state: NeedState,
    /// 人选的第几个（从 0 数）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<u32>,
    /// 人答的时候另外写的一句（[`Answer::note`]），送到以前留着
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub opened_ms: u64,
}

/// `host.needs` 的 `answer` 的参数。`agent_gen` 照这件待处理里的原样带回（它没有就不写），`note` 随意，别的都必须给。
/// 哪一项对不上都不算数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub provider_gen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_gen: Option<u64>,
    pub conv: String,
    pub req_id: String,
    /// 选第几个，从 0 数
    pub choice: u32,
    /// 人另外写的一句补充。原样转给发起的一方，核心不拿它判断允许还是拒绝
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

impl Answer {
    pub fn from_args(args: &Value) -> Result<Answer, CallError> {
        let a: Answer = serde_json::from_value(args.clone()).map_err(|e| err("bad_args", format!("answer 要 provider_gen、conv、req_id、choice：{e}")))?;
        if a.note.as_deref().is_some_and(|n| n.chars().count() > TEXT_CHARS) {
            return Err(err("bad_args", format!("note 最多 {TEXT_CHARS} 个字")));
        }
        Ok(a)
    }
}

impl Need {
    /// 这个回答能不能算在这件事上。
    ///
    /// - 已经了结、已经撤了：`gone`；
    /// - `provider_gen`、`agent_gen`、`conv` 有一样对不上（提供方换了一代、代理子进程换过、不是这个会话的卡）：`stale`。
    ///   卡上有 `agent_gen`、回答里没带，也算对不上；
    /// - `choice` 不在选项里：`bad_args`；
    /// - 已经答过、回答还没送到：只收同一个选项（重试），换选项回 `answered`。
    pub fn check_answer(&self, a: &Answer) -> Result<(), CallError> {
        if a.req_id != self.req_id {
            return Err(err("gone", "没有这件待处理"));
        }
        if matches!(self.state, NeedState::Closed | NeedState::Withdrawn) {
            return Err(err("gone", "这件事已经了结了"));
        }
        if (a.provider_gen, a.agent_gen, &a.conv) != (self.provider_gen, self.agent_gen, &self.conv) {
            return Err(err("stale", "这件事不是这一代、这个会话的，刷新以后再答"));
        }
        if a.choice as usize >= self.options.len() {
            return Err(err("bad_args", format!("choice 要小于 {}", self.options.len())));
        }
        if self.state == NeedState::Answered && self.choice != Some(a.choice) {
            return Err(err("answered", "已经答过了，回答还在送，不能改"));
        }
        Ok(())
    }

    /// 把回答送回提供方时一起带上的绑定：发卡时的子进程代次和轮次，取自登记的这一件，不取回答里写的。
    /// 提供方拿它和现在的比（[`AnswerBind::matches`]）：核心不知道子进程现在是第几次起的，最后这一道只有提供方能查。
    pub fn bind(&self) -> AnswerBind {
        AnswerBind {
            agent_gen: self.agent_gen,
            turn_seq: self.turn_seq,
        }
    }

    /// 字数、选项个数合不合上限，该带的带了没有（核心在登记一件待处理之前查）。
    pub fn check_shape(&self) -> Result<(), CallError> {
        if self.title.is_empty() || self.title.chars().count() > TITLE_CHARS {
            return Err(err("bad_args", format!("title 要 1 到 {TITLE_CHARS} 个字")));
        }
        if self.text.chars().count() > TEXT_CHARS {
            return Err(err("bad_args", format!("text 最多 {TEXT_CHARS} 个字")));
        }
        if self.options.is_empty() || self.options.len() > OPTIONS_MAX {
            return Err(err("bad_args", format!("options 要 1 到 {OPTIONS_MAX} 个")));
        }
        if self.options.iter().any(|o| o.is_empty() || o.chars().count() > OPTION_CHARS) {
            return Err(err("bad_args", format!("每个选项要 1 到 {OPTION_CHARS} 个字")));
        }
        if (self.kind == NeedKind::Anomaly) != self.anomaly.is_some() {
            return Err(err("bad_args", "anomaly 这一类才带、也必须带异常种类"));
        }
        if self.kind == NeedKind::Permit && self.agent_gen.is_none() {
            return Err(err("bad_args", "permit 必须带 agent_gen（发卡的代理子进程是第几次起的）"));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn sample(req_id: &str, provider_gen: u64, conv: &str) -> Need {
    Need {
        req_id: req_id.into(),
        kind: NeedKind::Permit,
        provider: "finyard.acp".into(),
        provider_gen,
        conv: conv.into(),
        agent_gen: Some(1),
        turn_seq: Some(2),
        task_id: None,
        anomaly: None,
        title: "要跑 cargo test".into(),
        text: String::new(),
        options: vec!["允许".into(), "拒绝".into()],
        state: NeedState::Open,
        choice: None,
        note: None,
        opened_ms: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn four_kinds() {
        let v = serde_json::to_value([NeedKind::Permit, NeedKind::Question, NeedKind::Approval, NeedKind::Anomaly]).unwrap();
        assert_eq!(v, json!(["permit", "question", "approval", "anomaly"]));
    }

    /// 回答必须给全 `(provider_gen, conv, req_id, choice)`；自由文字不能当回答。光写 `gen` 的（分不清是哪个代次）不收。
    #[test]
    fn answer_must_be_structured() {
        let ok = json!({"provider_gen": 3, "conv": "c1", "req_id": "n1", "choice": 0});
        assert_eq!(Answer::from_args(&ok).unwrap().agent_gen, None);
        let ok = json!({"provider_gen": 3, "agent_gen": 1, "conv": "c1", "req_id": "n1", "choice": 0});
        assert_eq!(Answer::from_args(&ok).unwrap().agent_gen, Some(1));
        for bad in [
            json!({"conv": "c1", "req_id": "n1", "choice": 0}),
            json!({"provider_gen": 3, "req_id": "n1", "choice": 0}),
            json!({"provider_gen": 3, "conv": "c1", "choice": 0}),
            json!({"provider_gen": 3, "conv": "c1", "req_id": "n1"}),
            json!({"provider_gen": 3, "conv": "c1", "req_id": "n1", "choice": "允许吗？先说明"}),
            json!({"provider_gen": 3, "conv": "c1", "req_id": "n1", "choice": 0, "allow": true}),
            json!({"provider_gen": "3", "conv": "c1", "req_id": "n1", "choice": 0}),
            json!({"provider_gen": 3, "agent_gen": "1", "conv": "c1", "req_id": "n1", "choice": 0}),
            json!({"gen": 3, "conv": "c1", "req_id": "n1", "choice": 0}),
            json!({"provider_gen": 3, "gen": 1, "conv": "c1", "req_id": "n1", "choice": 0}),
        ] {
            assert_eq!(Answer::from_args(&bad).unwrap_err().code, "bad_args", "{bad}");
        }
    }

    #[test]
    fn answer_binding() {
        let mut n = sample("n1", 3, "c1");
        let a = |provider_gen: u64, conv: &str, req: &str, choice: u32| Answer {
            provider_gen,
            agent_gen: Some(1),
            conv: conv.into(),
            req_id: req.into(),
            choice,
            note: None,
        };
        assert!(n.check_answer(&a(3, "c1", "n1", 1)).is_ok());
        assert_eq!(n.check_answer(&a(4, "c1", "n1", 1)).unwrap_err().code, "stale");
        assert_eq!(n.check_answer(&a(3, "c2", "n1", 1)).unwrap_err().code, "stale");
        assert_eq!(n.check_answer(&a(3, "c1", "n2", 1)).unwrap_err().code, "gone");
        assert_eq!(n.check_answer(&a(3, "c1", "n1", 2)).unwrap_err().code, "bad_args");
        // 答过、还没送到：同一个选项可以重试，换一个不行
        (n.state, n.choice) = (NeedState::Answered, Some(1));
        assert!(n.check_answer(&a(3, "c1", "n1", 1)).is_ok());
        assert_eq!(n.check_answer(&a(3, "c1", "n1", 0)).unwrap_err().code, "answered");
        for st in [NeedState::Closed, NeedState::Withdrawn] {
            n.state = st;
            assert_eq!(n.check_answer(&a(3, "c1", "n1", 1)).unwrap_err().code, "gone");
        }
    }

    /// 提供方插件一直没重启（`provider_gen` 不变），里面的代理子进程空闲退了又拉起来：旧卡放不过去。
    #[test]
    fn agent_restart_inside_one_provider_gen() {
        let old = sample("n1", 3, "c1");
        let fresh = Need {
            agent_gen: Some(2),
            ..sample("n2", 3, "c1")
        };
        let a = |req: &str, agent_gen: Option<u64>| Answer {
            provider_gen: 3,
            agent_gen,
            conv: "c1".into(),
            req_id: req.into(),
            choice: 0,
            note: None,
        };
        // 核心：带的不是这张卡上的子进程代次（新的、没带），一律 stale
        for wrong in [Some(2), None] {
            assert_eq!(old.check_answer(&a("n1", wrong)).unwrap_err().code, "stale", "{wrong:?}");
        }
        assert!(fresh.check_answer(&a("n2", Some(2))).is_ok());
        // 旧卡照它自己的代次答，核心这边对得上；送到提供方时带着发卡时的绑定，和现在的子进程（第 2 次起的）对不上
        assert!(old.check_answer(&a("n1", Some(1))).is_ok());
        assert!(old.bind().matches(1, 2) && !old.bind().matches(2, 2));
        assert!(fresh.bind().matches(2, 2));
        // 不靠子进程的（提问、请求批准）没有 agent_gen：回答也不许带
        let q = Need {
            kind: NeedKind::Question,
            agent_gen: None,
            ..sample("n3", 3, "c1")
        };
        assert!(q.check_shape().is_ok() && q.check_answer(&a("n3", None)).is_ok());
        assert_eq!(q.check_answer(&a("n3", Some(1))).unwrap_err().code, "stale");
        assert!(serde_json::to_value(&q).unwrap().get("agent_gen").is_none());
    }

    #[test]
    fn shape_limits() {
        let ok = sample("n1", 3, "c1");
        assert!(ok.check_shape().is_ok());
        let v = serde_json::to_value(&ok).unwrap();
        assert_eq!(
            (&v["provider_gen"], &v["agent_gen"], &v["kind"], &v["state"]),
            (&json!(3), &json!(1), &json!("permit"), &json!("open"))
        );
        assert!(v.get("gen").is_none());
        let bad = [
            Need {
                title: String::new(),
                ..ok.clone()
            },
            Need {
                title: "字".repeat(TITLE_CHARS + 1),
                ..ok.clone()
            },
            Need { options: vec![], ..ok.clone() },
            Need {
                options: vec!["a".into(); OPTIONS_MAX + 1],
                ..ok.clone()
            },
            Need {
                options: vec!["字".repeat(OPTION_CHARS + 1)],
                ..ok.clone()
            },
            Need {
                kind: NeedKind::Anomaly,
                ..ok.clone()
            },
            Need {
                anomaly: Some(Anomaly::Undelivered),
                ..ok.clone()
            },
            Need { agent_gen: None, ..ok.clone() },
        ];
        for b in bad {
            assert_eq!(b.check_shape().unwrap_err().code, "bad_args", "{b:?}");
        }
    }
}
