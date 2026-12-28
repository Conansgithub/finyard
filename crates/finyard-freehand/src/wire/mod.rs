//! 三种模型接口：OpenAI Responses、OpenAI 兼容的 Chat Completions、Anthropic Messages。
//!
//! 上下文按所用接口自己的格式存（[`Reply::items`] 原样接在后面），前缀一个字节不变，提示词缓存才有用。
//! 换接口时由 [`pieces`] 转成别家的格式，私有的思考块不带过去。
mod anthropic;
mod chat;
pub mod pieces;
mod responses;

use crate::http::{self, Client, Events, Req, Url};
use crate::meter::Usage;
use crate::stop::Stop;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Responses,
    Chat,
    Anthropic,
}

impl Proto {
    pub fn parse(s: &str) -> Option<Proto> {
        match s {
            "responses" => Some(Proto::Responses),
            "chat" => Some(Proto::Chat),
            "anthropic" => Some(Proto::Anthropic),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Proto::Responses => "responses",
            Proto::Chat => "chat",
            Proto::Anthropic => "anthropic",
        }
    }
}

/// 给模型的一个工具。
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub about: String,
    pub schema: Value,
}

/// 拿什么证明身份。
#[derive(Clone, PartialEq)]
pub enum Key {
    None,
    /// API Key
    Api(String),
    /// ChatGPT 订阅的访问令牌：能用的参数比 API Key 少
    Plan(String),
}

impl std::fmt::Debug for Key {
    /// 只打是哪一种，不打内容。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Key::None => "None",
            Key::Api(_) => "Api(…)",
            Key::Plan(_) => "Plan(…)",
        })
    }
}

/// 问一次模型要的全部。
pub struct Ask<'a> {
    pub proto: Proto,
    pub base: &'a str,
    pub key: &'a Key,
    pub model: &'a str,
    pub system: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [Tool],
    pub effort: Option<&'a str>,
    pub max_out: Option<u64>,
    /// 同一个会话一直用同一个，请求才落到有缓存的那台机器上
    pub session: &'a str,
    /// `anthropic-version`
    pub version: &'a str,
    /// Chat：要不要对方在流的末尾报用量。有的网关不认这个参数
    pub ask_usage: bool,
}

/// 模型要调的一个工具。
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// `Err` 是写坏了的参数：为什么
    pub args: Result<Value, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum End {
    Done,
    /// 没说完：到了输出上限
    Cut,
    /// 模型那边不肯答
    Refused(String),
}

#[derive(Debug)]
pub struct Reply {
    /// 接到上下文后面的，这个接口自己的格式
    pub items: Vec<Value>,
    pub calls: Vec<Call>,
    pub usage: Usage,
    pub end: End,
}

/// 边收边给的。
pub enum Delta<'a> {
    /// 第几段回答的一截字
    Text(usize, &'a str),
    /// 在动，没有给人看的（在想、在写工具的参数）
    Active,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    Stopped,
    /// 等一等再试（限流、对方忙、断线）。对方说了等多久就有第二个
    Again(String, Option<Duration>),
    /// 不认这把钥匙
    Auth(String),
    /// 上下文装不下了
    Overflow(String),
    /// 不收带回去的思考块
    Thinking(String),
    /// 不认「报用量」那个参数
    NoUsage(String),
    /// 这次请求的内容它不收（400）
    Rejected(String),
    /// 再试也没用
    Fatal(String),
}

impl Fail {
    pub fn text(&self) -> &str {
        match self {
            Fail::Stopped => "停下了",
            Fail::Again(s, _) => s,
            Fail::Auth(s) | Fail::Overflow(s) | Fail::Thinking(s) | Fail::NoUsage(s) | Fail::Rejected(s) | Fail::Fatal(s) => s,
        }
    }
}

impl From<http::Fail> for Fail {
    fn from(f: http::Fail) -> Fail {
        match f {
            http::Fail::Stopped => Fail::Stopped,
            http::Fail::Net(s) => Fail::Again(s, None),
            http::Fail::Bad(s) => Fail::Fatal(s),
        }
    }
}

/// 发一次请求，收完整个回答。不重试。
pub fn call(client: &Client, ask: &Ask, stop: &Stop, on: &mut dyn FnMut(Delta)) -> Result<Reply, Fail> {
    let base = ask.base.trim_end_matches('/');
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".into(), "text/event-stream".into()),
    ];
    let (path, body) = match ask.proto {
        Proto::Responses => ("/responses", responses::body(ask)),
        Proto::Chat => ("/chat/completions", chat::body(ask)),
        Proto::Anthropic => ("/v1/messages", anthropic::body(ask)),
    };
    if ask.proto == Proto::Anthropic {
        headers.push(("anthropic-version".into(), ask.version.into()));
    }
    match ask.key {
        Key::None => {}
        Key::Api(k) if ask.proto == Proto::Anthropic => headers.push(("x-api-key".into(), k.clone())),
        Key::Api(k) => headers.push(("Authorization".into(), format!("Bearer {k}"))),
        Key::Plan(t) => {
            headers.push(("Authorization".into(), format!("Bearer {t}")));
            headers.push(("session_id".into(), ask.session.into()));
        }
    }
    // 序列化完就放掉那棵树：正文和它同时占着，长会话里是两份
    let bytes = serde_json::to_vec(&body).map_err(|e| Fail::Fatal(format!("请求拼不出来：{e}")))?;
    drop(body);
    let url = format!("{}{path}", if ask.proto == Proto::Anthropic { base.trim_end_matches("/v1") } else { base });
    let resp = client.send(
        &Req {
            method: "POST",
            url: &url,
            headers: &headers,
            body: &bytes,
        },
        stop,
    )?;
    drop(bytes);
    if resp.status != 200 {
        let (status, after) = (resp.status, resp.header("retry-after").and_then(retry_after));
        let text = resp.text().unwrap_or_default();
        if stop.on() {
            return Err(Fail::Stopped);
        }
        return Err(classify(status, &text, after));
    }
    if resp
        .header("content-type")
        .is_some_and(|t| t.to_ascii_lowercase().starts_with("application/json"))
    {
        let text = resp.text()?;
        return Err(match serde_json::from_str::<Value>(&text) {
            Ok(v) if v["error"].is_object() => of_error(&v["error"], 0, None),
            _ => Fail::Fatal("对方没有按流式回答，这里只认流式的".into()),
        });
    }
    let mut ev = resp.events();
    match ask.proto {
        Proto::Responses => responses::read(&mut ev, on),
        Proto::Chat => chat::read(&mut ev, on),
        Proto::Anthropic => anthropic::read(&mut ev, on),
    }
}

/// 官方接口才认的参数只发给官方。
fn is_host(base: &str, host: &str) -> bool {
    Url::parse(base).is_ok_and(|u| u.host == host)
}

/// 只认「几秒」的写法；写日期的当没说。
fn retry_after(v: &str) -> Option<Duration> {
    v.trim()
        .parse::<f64>()
        .ok()
        .filter(|s| (0.0..=86_400.0).contains(s))
        .map(Duration::from_secs_f64)
}

/// 流里的下一件，已经拆成 JSON。半路关了算断线，能再试。
fn next(ev: &mut Events) -> Result<Value, Fail> {
    match ev.event()? {
        Some(d) => serde_json::from_str(&d).map_err(|_| Fail::Again("对方回了看不懂的数据".into(), None)),
        None => Err(Fail::Again("回答没收完，对方就关了连接".into(), None)),
    }
}

/// 参数写在一个字符串里的工具调用。什么都没写当作没有参数。
fn args_of(s: &str) -> Result<Value, String> {
    if s.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(s) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err("the arguments must be a JSON object".into()),
        Err(e) => Err(format!("the arguments are not valid JSON: {e}")),
    }
}

/// 按 HTTP 状态和正文说清是哪一种错。
fn classify(status: u16, body: &str, after: Option<Duration>) -> Fail {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let e = [&v["error"], &v[0]["error"], &v].into_iter().find(|e| !e.is_null()).cloned();
    match e {
        Some(e) => of_error(&e, status, after),
        // 不是 JSON：代理、网关自己的报错页
        None => of_error(&json!({"message": crate::cut(body.trim(), 300)}), status, after),
    }
}

/// 账号、额度、权限这些事，等也没用。
const NEVER: &[&str] = &[
    "insufficient_quota",
    "billing_error",
    "billing_hard_limit_reached",
    "usage_limit_reached",
    "usage_not_included",
    "permission_error",
    "model_not_found",
    "not_found_error",
];
const BUSY: &[&str] = &[
    "overloaded_error",
    "rate_limit_error",
    "rate_limit_exceeded",
    "api_error",
    "server_error",
    "timeout_error",
    "server_is_overloaded",
    "subscription_sharing_usage_unavailable",
    "subscription_sharing_user_unavailable",
];
const FULL: &[&str] = &[
    "context_length_exceeded",
    "prompt is too long",
    "maximum context length",
    "exceeds the context window",
    "exceed context limit",
    "context window",
    "input is too long",
    "too many tokens",
];

/// `e` 是对方的错误对象（`code`、`type`、`message`，三家大同小异）。`status` 是 0 的从流里来，没有状态码，按 400 算。
fn of_error(e: &Value, status: u16, after: Option<Duration>) -> Fail {
    let get = |k: &str| e[k].as_str().unwrap_or("");
    let (code, kind) = (get("code"), get("type"));
    let msg = [get("message"), get("detail"), e.as_str().unwrap_or(""), code, kind]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("没有说明");
    let is = |set: &[&str]| set.contains(&code) || set.contains(&kind);
    let msg = crate::cut(msg, 500);
    let (text, status) = if status == 0 {
        (msg.to_string(), 400)
    } else {
        (format!("HTTP {status}：{msg}"), status)
    };
    let low = format!("{code} {}", msg.to_ascii_lowercase());
    // 订阅这条路自己的那些：额度用完、不能用，等也没用。一时查不到的（503）照常再试
    let plan = code.starts_with("subscription_sharing_") || code.starts_with("chatpass_");
    if is(NEVER) || plan && !is(BUSY) {
        return Fail::Fatal(text);
    }
    if status == 401 || matches!(code, "invalid_api_key" | "token_expired") || kind == "authentication_error" {
        return Fail::Auth(text);
    }
    if matches!(status, 408 | 409 | 425 | 429 | 500..) || is(BUSY) {
        return Fail::Again(text, after);
    }
    if !matches!(status, 400 | 413 | 422) {
        return Fail::Fatal(text);
    }
    if status == 413 || FULL.iter().any(|p| low.contains(p)) {
        return Fail::Overflow(text);
    }
    if low.contains("stream_options") || low.contains("include_usage") {
        return Fail::NoUsage(text);
    }
    let about = |a: &str, bs: &[&str]| low.contains(a) && bs.iter().any(|b| low.contains(b));
    if about("thinking", &["signature", "block", "modified", "prefix"])
        || about("encrypted", &["content", "reasoning"])
        || about("reasoning_content", &[""])
        || about("reasoning", &["item", "rs_"])
    {
        return Fail::Thinking(text);
    }
    Fail::Rejected(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sorted() {
        let c = |status, body: &str| classify(status, body, None);
        assert!(matches!(
            c(429, r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#),
            Fail::Again(..)
        ));
        assert!(matches!(
            c(529, r#"{"type":"error","error":{"type":"overloaded_error","message":"x"}}"#),
            Fail::Again(..)
        ));
        assert!(matches!(c(502, "<html>bad gateway</html>"), Fail::Again(..)));
        assert!(matches!(
            c(429, r#"{"error":{"message":"no money","code":"insufficient_quota"}}"#),
            Fail::Fatal(_)
        ));
        assert!(matches!(
            c(403, r#"{"error":{"message":"x","code":"subscription_sharing_usage_limit_exceeded"}}"#),
            Fail::Fatal(_)
        ));
        assert!(matches!(
            c(429, r#"{"error":{"message":"x","code":"subscription_sharing_usage_limit_exceeded"}}"#),
            Fail::Fatal(_)
        ));
        assert!(matches!(
            c(503, r#"{"error":{"message":"x","code":"subscription_sharing_usage_unavailable"}}"#),
            Fail::Again(..)
        ));
        assert!(matches!(c(401, "{}"), Fail::Auth(_)));
        assert!(matches!(c(404, r#"{"detail":"no such model"}"#), Fail::Fatal(t) if t.contains("no such model")));
        assert!(matches!(c(400, r#"{"error":{"message":"prompt is too long: 1 > 2"}}"#), Fail::Overflow(_)));
        assert!(matches!(
            c(400, r#"{"error":{"message":"Your input","code":"context_length_exceeded"}}"#),
            Fail::Overflow(_)
        ));
        assert!(matches!(
            c(400, r#"{"error":{"message":"Unknown parameter: 'stream_options'"}}"#),
            Fail::NoUsage(_)
        ));
        assert!(matches!(
            c(400, r#"{"error":{"message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#),
            Fail::Thinking(_)
        ));
        assert!(matches!(
            c(400, r#"{"error":{"message":"The encrypted content could not be verified"}}"#),
            Fail::Thinking(_)
        ));
        assert!(matches!(c(400, r#"[{"error":{"message":"bad role"}}]"#), Fail::Rejected(t) if t == "HTTP 400：bad role"));
        assert_eq!(retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    #[test]
    fn arguments() {
        assert_eq!(args_of(" "), Ok(json!({})));
        assert_eq!(args_of(r#"{"a":1}"#), Ok(json!({"a": 1})));
        assert!(args_of("[1]").is_err() && args_of(r#"{"a":"#).is_err());
    }
}
