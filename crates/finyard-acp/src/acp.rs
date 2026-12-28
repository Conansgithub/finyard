//! ACP（Agent Client Protocol）客户端：标准输入输出上一行一条 JSON-RPC 2.0。一个会话一个代理进程。
//!
//! 我们发的：`initialize`、`session/new`、`session/load`、`session/prompt`、`session/set_model`（或 `session/set_config_option`）、
//! 通知 `session/cancel`。代理发的：通知 `session/update`、请求 `session/request_permission`；别的请求回 `-32601`。
//!
//! 协调令牌只出现在 `session/new`、`session/load` 的 `mcpServers` 里。代理说回来的每一行、它的标准错误，先把令牌抹掉再往下走，
//! 所以日志、底账、界面里都不会有，代理自己把它打印出来也一样。
use crate::child::{self, Hooks, Pipe};
use crate::driver::*;
use crate::items::{PERMIT_IN, TOOL_IN, TOOL_OUT, cut_bytes, cut_chars, one_line, shown_json};
use crate::proc;
use finyard_core::procinfo;
use finyard_core::reap::Ident;
use finyard_plugin::agent::{ENV_COORD_ENDPOINT, ENV_COORD_TOKEN};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// 我们讲的 ACP 版本。
const VERSION: u64 = 1;
/// 挂给代理的协调工具桥叫什么。
pub const COORD_NAME: &str = "finyard-coord";
/// 模型列表最多记这么多个（`info` 事件要装得下）。
const MODELS_MAX: usize = 100;

/// ACP 用到的 JSON-RPC 错误码。
const NO_METHOD: i64 = -32601;
const BAD_PARAMS: i64 = -32602;
const NEED_LOGIN: i64 = -32000;
const NOT_FOUND: i64 = -32002;

pub fn open(o: Open) -> Result<Box<dyn Driver>, String> {
    let mut cmd = Command::new(&o.bin);
    cmd.args(&o.args).current_dir(&o.cwd);
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(proc::dropped_env) {
            cmd.env_remove(k);
        }
    }
    cmd.envs(o.env.iter().map(|(k, v)| (k, v)));
    // 每次启动写一行：实际用的可执行文件和全部参数。环境变量不写
    (o.log)(&format!(
        "启动 {}：{} {}",
        o.who,
        o.bin.display(),
        serde_json::to_string(&o.args).unwrap_or_default()
    ));
    let (pipe, inbox) = child::pipe();
    let (who, waits, log) = (o.who.clone(), o.waits, o.log.clone());
    let c = Arc::new(Client {
        o,
        pipe: pipe.clone(),
        st: Mutex::default(),
    });
    let (c1, c2, c3, c4) = (c.clone(), c.clone(), c.clone(), c.clone());
    let uid: Arc<OnceLock<(i32, u64)>> = Arc::default();
    let uid2 = uid.clone();
    let hooks = Hooks {
        line: Box::new(move |l| c1.on_line(l)),
        err: Box::new(move |l| (c2.o.log)(&format!("{} 说：{}", c2.o.who, c2.scrub(l)))),
        dying: Box::new(move |why| (c3.o.emit)(Event::Dying(why.into()), 0)),
        gone: Box::new(move |st| {
            // 自己按快照收过一遍了。跑得比快照还快、又脱离出去的，只有主程序跟得住
            if let (Some(reap), Some((pid, uid))) = (&c4.o.reap, uid2.get()) {
                reap(*pid, *uid);
            }
            (c4.o.emit)(Event::Gone(st), 0)
        }),
    };
    let ident = child::spawn(cmd, pipe, inbox, who, waits, hooks, log)?;
    // 退了以后就查不到了，起了马上记
    if let Some(u) = finyard_plugin::proc_uid(ident.pid as u32) {
        let _ = uid.set((ident.pid, u));
    }
    (c.o.log)(&format!("{} 起来了：进程号 {}，{}", c.o.who, ident.pid, procinfo::nice_note(ident.pid)));
    // 写不进去的话看管线程会停它，这里不用管
    let _ = c.request(
        Pend::Init,
        "initialize",
        json!({
            "protocolVersion": VERSION,
            // 读写文件、开终端都由代理自己做，不经我们
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "finyard", "title": "finyard", "version": env!("CARGO_PKG_VERSION")},
        }),
    );
    Ok(Box::new(Acp { c, ident }))
}

struct Acp {
    c: Arc<Client>,
    ident: Ident,
}

/// 我们发出去、在等回的请求。
enum Pend {
    Init,
    New(How),
    Load,
    /// 起来时换成人选的模型
    FirstModel(How, String),
    Model(String),
    Prompt,
}

/// 怎么换模型。
#[derive(Clone, Default)]
enum Via {
    #[default]
    No,
    /// `session/set_model`
    SetModel,
    /// `session/set_config_option`，选项的号
    Config(String),
}

struct Asked {
    /// 代理编的请求号，数字、字符串都有，原样带回
    id: Value,
    /// （选项号，哪一种）。同一种有几个的，用头一个
    options: Vec<(String, String)>,
}

#[derive(Default)]
struct St {
    next: u64,
    pending: HashMap<u64, Pend>,
    /// 接好了没有。没接好时来的 `session/update` 是代理在重放以前的话，不要
    ready: bool,
    session: String,
    version: String,
    can_load: bool,
    models: Vec<Model>,
    model: String,
    via: Via,
    asks: BTreeMap<u64, Asked>,
    next_ask: u64,
    cost: Option<f64>,
    /// 不认识的消息每种只记一次日志
    odd: HashSet<String>,
}

struct Client {
    o: Open,
    pipe: Pipe,
    /// 引擎线程和读线程都用。拿着它时不发事件：发事件可能要等引擎，引擎可能正在等它
    st: Mutex<St>,
}

/// 一个 JSON-RPC 的错。
struct RpcErr {
    code: i64,
    text: String,
}

impl Client {
    fn st(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, v: Value) -> Result<(), String> {
        self.pipe.push(v.to_string())
    }

    fn request(&self, kind: Pend, method: &str, params: Value) -> Result<(), String> {
        let id = {
            let mut st = self.st();
            st.next += 1;
            let id = st.next;
            st.pending.insert(id, kind);
            id
        };
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
    }

    fn respond(&self, id: &Value, outcome: Value) -> Result<(), String> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}}))
    }

    fn odd(&self, what: &str) {
        let mut st = self.st();
        if st.odd.len() < 64 && st.odd.insert(what.to_string()) {
            drop(st);
            (self.o.log)(&format!("{}：不认识，不用：{what}", self.o.who));
        }
    }

    /// 抹掉协调令牌。
    fn scrub<'a>(&self, l: &'a str) -> Cow<'a, str> {
        match self.o.coord.as_ref().map(|m| m.env.token.as_str()) {
            Some(t) if !t.is_empty() && l.contains(t) => Cow::Owned(l.replace(t, "<redacted>")),
            _ => Cow::Borrowed(l),
        }
    }

    // ───────────── 收

    fn on_line(&self, line: &str) {
        let line = self.scrub(line);
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            return self.odd("读不成 JSON 的行");
        };
        let size = line.len();
        let id = v.get("id").filter(|i| !i.is_null());
        match (v.get("method").and_then(Value::as_str), id) {
            (Some(m), Some(id)) => self.on_request(m, id, &v["params"], size),
            (Some("session/update"), None) => self.on_update(&v["params"], size),
            (Some(m), None) => self.odd(&format!("通知 {}", cut_chars(m, 100))),
            (None, Some(id)) => {
                let kind = id.as_u64().and_then(|id| self.st().pending.remove(&id));
                let Some(kind) = kind else { return self.odd("对不上号的回包") };
                let r = match v.get("error").filter(|e| !e.is_null()) {
                    None => Ok(&v["result"]),
                    Some(e) => Err(rpc_err(e)),
                };
                self.on_response(kind, r, size);
            }
            (None, None) => self.odd("没有 method 也没有 id 的消息"),
        }
    }

    fn on_response(&self, kind: Pend, r: Result<&Value, RpcErr>, size: usize) {
        match (kind, r) {
            (Pend::Init, Err(e)) => self.fail(&e, "握手出错"),
            (Pend::Init, Ok(v)) => {
                if v["protocolVersion"].as_u64() != Some(VERSION) {
                    let e = RpcErr {
                        code: 0,
                        text: format!("它讲的 ACP 版本是 {}，这里只认 {VERSION}", v["protocolVersion"]),
                    };
                    return self.fail(&e, "版本对不上");
                }
                let can_load = v["agentCapabilities"]["loadSession"] == true;
                {
                    let mut st = self.st();
                    st.version = cut_chars(v["agentInfo"]["version"].as_str().unwrap_or(""), 60);
                    st.can_load = can_load;
                }
                match &self.o.session {
                    Some(_) if !can_load => self.new_session(How::Lost("这个代理不支持续接".into())),
                    Some(s) => {
                        let p = json!({"sessionId": s, "cwd": self.o.cwd, "mcpServers": self.mcp()});
                        let _ = self.request(Pend::Load, "session/load", p);
                    }
                    None => self.new_session(How::New),
                }
            }
            (Pend::Load, Ok(v)) => self.opened(self.o.session.clone().unwrap_or_default(), How::Resumed, v),
            (Pend::Load, Err(e)) => {
                // 会话明说没有了、不支持：开新的。别的错（没登录、一时出错）不能就这么丢掉上下文，先报出来
                let lost = matches!(e.code, NOT_FOUND | NO_METHOD | BAD_PARAMS);
                if e.code != NEED_LOGIN && (lost || self.o.give_up) {
                    self.new_session(How::Lost(e.text));
                } else {
                    self.fail(&e, "接不上原来的会话");
                }
            }
            (Pend::New(_), Err(e)) => self.fail(&e, "开不了会话"),
            (Pend::New(how), Ok(v)) => match v["sessionId"].as_str().filter(|s| !s.is_empty() && s.len() <= 1024) {
                Some(s) => self.opened(s.to_string(), how, v),
                None => self.fail(
                    &RpcErr {
                        code: 0,
                        text: "回的会话号是空的或者太长".into(),
                    },
                    "开不了会话",
                ),
            },
            (Pend::FirstModel(how, want), r) => {
                let err = r.err().map(|e| e.text);
                if err.is_none() {
                    self.st().model = want;
                }
                self.ready(how, err);
            }
            (Pend::Model(want), r) => {
                let r = r.map(|_| want.clone()).map_err(|e| e.text);
                if r.is_ok() {
                    self.st().model = want;
                }
                (self.o.emit)(Event::ModelSet(r), size);
            }
            (Pend::Prompt, r) => {
                self.pipe.snap();
                let (stopped, tokens) = match r {
                    Err(e) => (Stopped::Failed(self.human(&e)), None),
                    Ok(v) => {
                        let n = |k: &str| v["usage"][k].as_u64();
                        (stop_reason(&v["stopReason"]), n("inputTokens").zip(n("outputTokens")))
                    }
                };
                let cost_usd = self.st().cost;
                (self.o.emit)(Event::TurnEnd(TurnEnd { stopped, tokens, cost_usd }), size);
            }
        }
    }

    /// 错误给人看的字。没登录的换成怎么办。
    fn human(&self, e: &RpcErr) -> String {
        if e.code == NEED_LOGIN { self.o.login.clone() } else { e.text.clone() }
    }

    fn fail(&self, e: &RpcErr, what: &str) {
        let why = if e.code == NEED_LOGIN {
            self.o.login.clone()
        } else {
            format!("{} {what}：{}", self.o.title, e.text)
        };
        (self.o.emit)(Event::StartFailed(why), 0);
        self.pipe.stop(Halt::Gentle);
    }

    fn new_session(&self, how: How) {
        let _ = self.request(Pend::New(how), "session/new", json!({"cwd": self.o.cwd, "mcpServers": self.mcp()}));
    }

    /// 挂给代理的 MCP 服务：只有协调工具桥。代理自己配的那些由它自己起，不归这里。
    fn mcp(&self) -> Value {
        let Some(m) = &self.o.coord else { return json!([]) };
        json!([{
            "name": COORD_NAME,
            "command": m.bridge,
            "args": [],
            "env": [
                {"name": ENV_COORD_TOKEN, "value": m.env.token},
                {"name": ENV_COORD_ENDPOINT, "value": m.env.endpoint},
            ],
        }])
    }

    /// 会话开好了（`v` 是 `session/new`、`session/load` 的结果）：记下模型，人选过别的就先换。
    fn opened(&self, session: String, how: How, v: &Value) {
        let (models, model, via) = models_of(v);
        let want = {
            let mut st = self.st();
            st.session = session;
            (st.models, st.model, st.via) = (models, model, via);
            self.o.model.clone().filter(|m| *m != st.model && !matches!(st.via, Via::No))
        };
        match want {
            Some(m) => {
                let _ = self.ask_model(Pend::FirstModel(how, m.clone()), &m);
            }
            None => self.ready(how, None),
        }
    }

    fn ready(&self, how: How, model_err: Option<String>) {
        let r = {
            let mut st = self.st();
            st.ready = true;
            Ready {
                session: st.session.clone(),
                how,
                version: st.version.clone(),
                models: st.models.clone(),
                model: st.model.clone(),
                model_err,
            }
        };
        (self.o.emit)(Event::Ready(r), 0);
    }

    fn ask_model(&self, kind: Pend, model: &str) -> Result<(), String> {
        let (session, via) = {
            let st = self.st();
            (st.session.clone(), st.via.clone())
        };
        match via {
            Via::Config(id) => self.request(kind, "session/set_config_option", json!({"sessionId": session, "configId": id, "value": model})),
            _ => self.request(kind, "session/set_model", json!({"sessionId": session, "modelId": model})),
        }
    }

    fn on_request(&self, method: &str, id: &Value, p: &Value, size: usize) {
        if method != "session/request_permission" {
            self.odd(&format!("请求 {}", cut_chars(method, 100)));
            let e = json!({"code": NO_METHOD, "message": "finyard does not implement this method"});
            let _ = self.send(json!({"jsonrpc": "2.0", "id": id, "error": e}));
            return;
        }
        let options: Vec<(String, String)> = p["options"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|o| Some((o["optionId"].as_str()?.to_string(), o["kind"].as_str().unwrap_or("").to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let has = |kind: &str| options.iter().any(|o| o.1 == kind);
        let mut picks = vec![];
        for (kind, p) in [("allow_once", Pick::Once), ("allow_always", Pick::Always)] {
            if has(kind) {
                picks.push(p);
            }
        }
        picks.push(Pick::No);
        let always = p["options"].as_array().into_iter().flatten().find(|o| o["kind"] == "allow_always");
        let always = always.and_then(|o| o["name"].as_str()).map(|n| one_line(n, 200)).filter(|n| !n.is_empty());
        let key = {
            let mut st = self.st();
            if !st.ready || options.is_empty() {
                None
            } else {
                st.next_ask += 1;
                let k = st.next_ask;
                st.asks.insert(k, Asked { id: id.clone(), options });
                Some(k)
            }
        };
        let Some(key) = key else {
            // 重放时问的、没给选项的：没法给人看，按取消回，不让它一直等
            let _ = self.respond(id, json!({"outcome": "cancelled"}));
            return;
        };
        let t = tool_up(&p["toolCall"], PERMIT_IN);
        let ask = Ask {
            key: key.to_string(),
            tool: t.id,
            name: t.name,
            summary: t.summary,
            // 改文件的权限常常不给输入、只给要改成什么样：那就给人看这个
            input: t.input.or(t.output),
            picks,
            always,
        };
        (self.o.emit)(Event::Ask(ask), size);
    }

    fn on_update(&self, p: &Value, size: usize) {
        let u = &p["update"];
        let kind = u["sessionUpdate"].as_str().unwrap_or("");
        let ready = {
            let st = self.st();
            if st.ready && p["sessionId"].as_str() != Some(&st.session) {
                return;
            }
            st.ready
        };
        // 会话没接好时只认说状态的：别的都是在重放以前的话，底账里已经有了
        let ev = match kind {
            "usage_update" => {
                if u["cost"]["currency"] == "USD"
                    && let Some(c) = u["cost"]["amount"].as_f64().filter(|c| c.is_finite() && *c >= 0.0)
                {
                    self.st().cost = Some(c);
                }
                return;
            }
            "session_info_update" => match u["title"].as_str().map(|t| one_line(t, 100)).filter(|t| !t.is_empty()) {
                Some(t) => Event::Title(t),
                None => return,
            },
            "config_option_update" => {
                let mut st = self.st();
                // 只认换模型就是走这个选项的那种
                if !matches!(st.via, Via::Config(_)) {
                    return;
                }
                let (models, model, _) = models_of(u);
                if model.is_empty() || model == st.model {
                    return;
                }
                (st.models, st.model) = (models, model.clone());
                Event::ModelNow(model)
            }
            "available_commands_update" | "current_mode_update" | "user_message_chunk" => return,
            _ if !ready => return,
            "agent_message_chunk" => Event::Text {
                msg: u["messageId"].as_str().map(|m| cut_chars(m, 200)),
                text: match text_of(&u["content"]) {
                    t if t.is_empty() => return,
                    t => t,
                },
            },
            "agent_thought_chunk" | "plan" => Event::Active,
            "tool_call" | "tool_call_update" => {
                let mut t = tool_up(u, TOOL_IN);
                if t.id.is_empty() || t.id.len() > 256 {
                    return self.odd("工具调用的号是空的或者太长");
                }
                t.new = kind == "tool_call";
                // 这时候多半起了、或者刚收了一个进程
                self.pipe.snap();
                Event::Tool(t)
            }
            other => return self.odd(&format!("session/update {}", cut_chars(other, 100))),
        };
        (self.o.emit)(ev, size);
    }
}

impl Driver for Acp {
    fn start_turn(&mut self, text: &str) -> Result<(), String> {
        let session = self.c.st().session.clone();
        self.c.request(
            Pend::Prompt,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
    }

    fn cancel(&mut self) {
        let (session, asks) = {
            let mut st = self.c.st();
            (st.session.clone(), std::mem::take(&mut st.asks))
        };
        let _ = self
            .c
            .send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}));
        // 协议要求：取消以后，还在等的权限都回 cancelled
        for a in asks.into_values() {
            let _ = self.c.respond(&a.id, json!({"outcome": "cancelled"}));
        }
    }

    fn reply_permission(&mut self, key: &str, how: Pick) -> Result<(), Err> {
        let (id, outcome) = {
            let mut st = self.c.st();
            let gone = || err("gone", "这张卡已经撤了");
            let k: u64 = key.parse().map_err(|_| gone())?;
            let a = st.asks.get(&k).ok_or_else(gone)?;
            let pick = |kind: &str| a.options.iter().find(|o| o.1 == kind).map(|o| json!({"outcome": "selected", "optionId": o.0}));
            let outcome = match how {
                // 人点的是「允许」这一次。只有「以后都允许」可选时不替人升级
                Pick::Once => {
                    pick("allow_once").ok_or_else(|| err("unsupported", "代理没给「只允许这一次」的选项，只能拒绝，或者到待处理、终端里的代理里答"))?
                }
                Pick::Always => pick("allow_always").ok_or_else(|| err("unsupported", "代理没给「以后都允许」的选项"))?,
                Pick::No => pick("reject_once")
                    .or_else(|| pick("reject_always"))
                    .unwrap_or_else(|| json!({"outcome": "cancelled"})),
            };
            let id = a.id.clone();
            st.asks.remove(&k);
            (id, outcome)
        };
        self.c.respond(&id, outcome).map_err(|e| err("gone", e))
    }

    fn set_model(&mut self, model: &str) -> Result<(), Err> {
        if matches!(self.c.st().via, Via::No) {
            return Err(err("unsupported", format!("{} 不支持换模型", self.c.o.title)));
        }
        self.c.ask_model(Pend::Model(model.into()), model).map_err(|e| err("broken", e))
    }

    fn shutdown(&mut self, how: Halt) {
        self.c.pipe.stop(how);
    }

    fn working_since(&self, unix_us: u64) -> bool {
        proc::descendants(&self.ident).0.iter().any(|d| d.start_us >= unix_us)
    }
}

impl Drop for Acp {
    fn drop(&mut self) {
        self.c.pipe.stop(Halt::Now);
    }
}

fn rpc_err(e: &Value) -> RpcErr {
    let msg = e["message"].as_str().unwrap_or("").trim();
    // 有的代理 message 只写「Internal error」，原因在 data 里
    let data = match &e["data"] {
        Value::String(s) => s.clone(),
        v => ["message", "details", "error"].iter().find_map(|k| v[*k].as_str()).unwrap_or("").to_string(),
    };
    let text = match (msg, data.trim()) {
        ("", "") => format!("错误码 {}", e["code"]),
        (m, "") => m.to_string(),
        ("", d) => d.to_string(),
        (m, d) => format!("{m}：{d}"),
    };
    RpcErr {
        code: e["code"].as_i64().unwrap_or(0),
        text: cut_chars(&text, 500),
    }
}

fn stop_reason(r: &Value) -> Stopped {
    match r.as_str().unwrap_or("") {
        "end_turn" => Stopped::Done,
        "cancelled" => Stopped::Cancelled,
        "refusal" => Stopped::Failed("代理拒绝了这个请求".into()),
        "max_tokens" => Stopped::Failed("到了一次输出的上限，没说完。说『继续』能接着说".into()),
        "max_turn_requests" => Stopped::Failed("到了一轮能请求模型的次数上限，没做完。说『继续』能接着做".into()),
        other => Stopped::Failed(format!("代理报了一个不认识的结束原因：{}", cut_chars(other, 100))),
    }
}

/// 从 `session/new`、`session/load` 的结果（或者一条选项更新）里取：模型列表、现在用的、怎么换。
fn models_of(v: &Value) -> (Vec<Model>, String, Via) {
    let model = |value: &Value, o: &Value| {
        Some(Model {
            value: value.as_str().filter(|s| !s.is_empty() && s.len() <= 200)?.to_string(),
            name: cut_chars(o["name"].as_str().unwrap_or(""), 100),
            description: cut_chars(o["description"].as_str().unwrap_or(""), 200),
        })
    };
    if let Some(a) = v["models"]["availableModels"].as_array() {
        let list = a.iter().filter_map(|m| model(&m["modelId"], m)).take(MODELS_MAX).collect();
        let now = v["models"]["currentModelId"].as_str().unwrap_or("");
        return (list, now.to_string(), Via::SetModel);
    }
    let opt = v["configOptions"]
        .as_array()
        .and_then(|a| a.iter().find(|o| o["category"] == "model" || o["id"] == "model"));
    let Some((o, id)) = opt.and_then(|o| Some((o, o["id"].as_str()?))) else {
        return (vec![], String::new(), Via::No);
    };
    // 选项可以分组：{group, name, options: […]}
    let flat = o["options"].as_array().into_iter().flatten().flat_map(|x| match x["options"].as_array() {
        Some(inner) => inner.iter().collect::<Vec<_>>(),
        None => vec![x],
    });
    let list = flat.filter_map(|m| model(&m["value"], m)).take(MODELS_MAX).collect();
    (list, o["currentValue"].as_str().unwrap_or("").to_string(), Via::Config(id.to_string()))
}

/// 一块内容里给人看的字。
fn text_of(c: &Value) -> String {
    match c["type"].as_str().unwrap_or("") {
        "text" => c["text"].as_str().unwrap_or("").to_string(),
        "image" => "[图片]".into(),
        "audio" => "[声音]".into(),
        "resource_link" => format!("[{}]", c["uri"].as_str().unwrap_or("链接")),
        "resource" => c["resource"]["text"].as_str().unwrap_or("[附件]").to_string(),
        _ => String::new(),
    }
}

/// MCP 工具在对话里的名字，和 Claude Code 的叫法一样。
pub fn mcp_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// 工具调用的「哪一类」换成界面按它归类的名字（和 Claude Code 的工具同名）。
fn tool_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "read" => "Read",
        "edit" | "delete" | "move" => "Edit",
        "search" => "Grep",
        "execute" => "Bash",
        "fetch" => "WebFetch",
        _ => return None,
    })
}

/// 是 MCP 工具的话，（服务，工具）。Claude Code 的桥写在名字里：`mcp__<服务>__<工具>`；
/// `agy` 的名字一律是 `call_mcp_tool`、归类是 `execute`，服务和工具在输入里。
/// `name` 不是 ACP 规定的，不给它的代理看标题：整个标题就是这样一个名字才算。
fn mcp_tool(u: &Value) -> Option<(&str, &str)> {
    let n = match u["name"].as_str() {
        Some("call_mcp_tool") => return Some((u["rawInput"]["ServerName"].as_str()?, u["rawInput"]["ToolName"].as_str()?)),
        Some(n) => n,
        None => u["title"].as_str().filter(|t| !t.contains(char::is_whitespace))?,
    };
    n.strip_prefix("mcp__")?.split_once("__")
}

/// 一个 `ToolCall`、`ToolCallUpdate`，按 `in_max` 截输入。
fn tool_up(u: &Value, in_max: usize) -> ToolUp {
    let kind = u["kind"].as_str().unwrap_or("");
    let title = u["title"].as_str().map(|t| one_line(t, 190)).filter(|t| !t.is_empty());
    let mcp = mcp_tool(u);
    let mut out = String::new();
    for c in u["content"].as_array().into_iter().flatten() {
        if !out.is_empty() {
            out.push('\n');
        }
        match c["type"].as_str() {
            Some("content") => out.push_str(&text_of(&c["content"])),
            Some("diff") => {
                out.push_str(&format!("改 {}", c["path"].as_str().unwrap_or("")));
                for (sign, k) in [('-', "oldText"), ('+', "newText")] {
                    for l in c[k].as_str().unwrap_or("").lines() {
                        out.push_str(&format!("\n{sign}{l}"));
                    }
                }
            }
            _ => {}
        }
        if out.len() > TOOL_OUT {
            break;
        }
    }
    if out.is_empty() {
        out = match &u["rawOutput"] {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => shown_json(v, TOOL_OUT + 1).0,
        };
    }
    let (o, cut) = cut_bytes(&out, TOOL_OUT);
    ToolUp {
        id: u["toolCallId"].as_str().unwrap_or("").to_string(),
        new: false,
        name: match mcp {
            Some((server, tool)) => Some(cut_chars(&mcp_name(server, tool), 200)),
            None => tool_name(kind).map(str::to_string).or_else(|| u["name"].as_str().map(|n| cut_chars(n, 200))),
        },
        summary: match mcp {
            Some((server, tool)) => Some(one_line(&format!("{server}: {tool}"), 190)),
            None => title.map(|t| if kind == "execute" { format!("跑 {}", t.trim_matches('`')) } else { t }),
        },
        input: match &u["rawInput"] {
            Value::Null => None,
            Value::Object(m) if m.is_empty() => None,
            v => Some(shown_json(v, in_max)),
        },
        output: (!o.is_empty()).then(|| (o.to_string(), cut)),
        state: match u["status"].as_str() {
            Some("completed") => Some(ToolState::Done),
            Some("failed") => Some(ToolState::Failed),
            Some(_) => Some(ToolState::Running),
            None => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真的 `agy` 1.6 和 Claude Code 的桥各一种给法；都没有就是不能换。
    #[test]
    fn models_from_both_shapes() {
        let agy = json!({"sessionId": "s", "models": {"availableModels": [{"modelId": "m:high", "name": "M (High)"}, {"modelId": "m:low", "name": "M (Low)"}],
            "currentModelId": "m:high"}, "configOptions": [{"id": "model", "category": "model", "currentValue": "m", "options": []}]});
        let (l, now, via) = models_of(&agy);
        assert_eq!((l.len(), l[1].value.as_str(), now.as_str()), (2, "m:low", "m:high"));
        assert!(matches!(via, Via::SetModel), "两种都给时用细的那种");
        let bridge = json!({"configOptions": [{"id": "mode", "options": []}, {"id": "mdl", "category": "model", "type": "select", "currentValue": "default",
            "options": [{"value": "default", "name": "Default"}, {"group": "g", "name": "G", "options": [{"value": "x", "name": "X", "description": "d"}]}]}]});
        let (l, now, via) = models_of(&bridge);
        assert_eq!((l.len(), l[1].description.as_str(), now.as_str()), (2, "d", "default"));
        assert!(matches!(via, Via::Config(id) if id == "mdl"));
        assert!(matches!(models_of(&json!({})), (l, m, Via::No) if l.is_empty() && m.is_empty()));
    }

    #[test]
    fn tool_shapes() {
        let run = tool_up(
            &json!({"toolCallId": "c1", "title": "`touch a.txt`\nmore", "kind": "execute", "status": "pending", "rawInput": {"CommandLine": "touch a.txt"}}),
            TOOL_IN,
        );
        assert_eq!((run.name.as_deref(), run.summary.as_deref()), (Some("Bash"), Some("跑 touch a.txt")));
        assert_eq!(run.state, Some(ToolState::Running));
        assert_eq!(run.input.unwrap().0, r#"{"CommandLine":"touch a.txt"}"#);
        let edit = tool_up(
            &json!({"toolCallId": "c2", "kind": "edit", "status": "completed", "rawInput": {}, "content": [
                {"type": "diff", "path": "/w/a", "oldText": "x", "newText": "y\nz"}, {"type": "content", "content": {"type": "text", "text": "ok"}}]}),
            TOOL_IN,
        );
        assert_eq!(edit.output.unwrap(), ("改 /w/a\n-x\n+y\n+z\nok".to_string(), false));
        assert!(edit.input.is_none() && edit.summary.is_none());
        let raw = tool_up(&json!({"toolCallId": "c3", "status": "failed", "rawOutput": {"exit_code": 1}}), TOOL_IN);
        assert_eq!((raw.output.unwrap().0.as_str(), raw.state), (r#"{"exit_code":1}"#, Some(ToolState::Failed)));
        let big = tool_up(&json!({"toolCallId": "c4", "rawOutput": "x".repeat(TOOL_OUT * 2)}), TOOL_IN);
        assert!(matches!(big.output, Some((o, true)) if o.len() == TOOL_OUT));
        // 协调工具：两种代理报得很不一样，记下来的是同一个名字
        let agy = json!({"toolCallId": "c5", "name": "call_mcp_tool", "kind": "execute", "title": "MCP Tool assign", "status": "completed",
            "rawInput": {"Arguments": {"to": "a"}, "ServerName": "finyard-coord", "ToolName": "assign"}});
        let bridge = json!({"toolCallId": "c6", "name": "mcp__finyard-coord__assign", "kind": "other", "title": "finyard-coord: assign", "rawInput": {}});
        for u in [agy, bridge] {
            let t = tool_up(&u, TOOL_IN);
            assert_eq!(
                (t.name.as_deref(), t.summary.as_deref()),
                (Some("mcp__finyard-coord__assign"), Some("finyard-coord: assign"))
            );
        }
        let bare = |title: &str| tool_up(&json!({"toolCallId": "c7", "kind": "execute", "title": title}), TOOL_IN).name;
        assert_eq!(bare("mcp__finyard-coord__assign").as_deref(), Some("mcp__finyard-coord__assign"));
        assert_eq!(bare("mcp__finyard-coord__assign | wc").as_deref(), Some("Bash"));
        // 只补了标题的改动不改名字
        assert!(tool_up(&json!({"toolCallId": "c6", "title": "finyard-coord: assign"}), TOOL_IN).name.is_none());
    }

    #[test]
    fn errors_for_humans() {
        assert_eq!(
            rpc_err(&json!({"code": -32603, "message": "Internal error", "data": {"details": "磁盘满了"}})).text,
            "Internal error：磁盘满了"
        );
        assert_eq!(rpc_err(&json!({"code": -1})).text, "错误码 -1");
        assert_eq!(stop_reason(&json!("end_turn")), Stopped::Done);
        assert!(matches!(stop_reason(&json!(null)), Stopped::Failed(_)), "没写原因不能当做完了");
    }
}
