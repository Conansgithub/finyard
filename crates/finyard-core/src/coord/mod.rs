//! 核心能力 `host.needs`（待处理，人通道）和 `host.coord`（协调，代理通道与插件通道）的原语。
//!
//! 核心里只放这几样：事件流（[`event`]、存盘在 `store`）、从它推出来的状态（`state`：[`task`]、[`need`]）、认人（[`token`]）、
//! 代理能调的工具表（[`tools`]）、代理通道的端点（[`listen`]）、要送出去的东西（`outbox`）。
//! 怎么排卡片、怎么筛记录，都在插件里。
//!
//! 三条通道，认人的办法各不相同，互相走不通：
//!
//! | 通道 | 谁 | 怎么认 | 能做什么 |
//! |---|---|---|---|
//! | 人通道 `host.needs` | 内置、有界面、不提供能力、清单写了 `uses = ["host.needs"]` 的插件 | 按管道（插件表查清单） | 看待处理、**回答** |
//! | 插件通道 `host.coord` | 内置、清单写了 `uses = ["host.coord"]` 的插件 | 按管道 | 提供方报事实（权限卡、轮次结束、送到了没有）；界面看交办和记录 |
//! | 代理通道 | 外部代理，经协调工具桥 | 按核心签发的令牌 | 只有 [`tools::TOOLS`] 那 6 个工具 |
//!
//! 代理通道和插件通道里都没有回答待处理的入口，所以代理没法自己批准自己，也没法冒充人。
//!
//! # 改状态的规矩
//!
//! 改状态只有 [`Coord::commit`] 一条路：先把事件写进事件流，写成了才改内存。写不进去回 `io`，什么都没变。
//! 启动时把事件流从头放一遍就是原来的状态；上次在跑的代理子进程都没了，`recover` 按这个事实补几条。
//!
//! # 和提供方怎么接（`host.coord` 的插件通道）
//!
//! 提供方握手以后调一次 `watch`，参数 `{"backends":["agy",…]}`（能起的外部代理，和 `info` 事件里的一样）。
//! 没调的收不到东西，交办给它的 60 秒以后进待处理。之后核心发事件 `deliver`，`data`：
//!
//! | 键 | 有没有 | 是什么 |
//! |---|---|---|
//! | `id` | 都有 | 这一份东西的号，重发时不变。做过的 `id` 再来：不要再做一遍，直接再回一次 `delivered` |
//! | `what` | 都有 | `task` 交办、`reply` 下文、`answer` 人的回答、`permit` 权限卡的回答 |
//! | `conv` | 都有 | 送进哪个会话；`null` 是新开一个（只有 `task` 会） |
//! | `text` | `permit` 没有 | 原样当一句话送进去，开一轮；会话在忙就排队 |
//! | `backend`、`cwd`、`worktree`、`ephemeral` | 新开的才有 | 和 `agent` 的 `start` 一样。`worktree` 有、`cwd` 没有：用 `host.worktree` 的 `list`（`repo_root` 取 `from_cwd`）找目录 |
//! | `coord_env` | `permit` 没有 | 和 `start`、`send` 里的一样，只能交给协调工具桥 |
//! | `req_id`、`choice`、`note`、`agent_gen`、`turn_seq` | `permit` | 拿第 `choice` 个选项去答 `req_id` 那张卡。`agent_gen`、`turn_seq` 和现在的对不上：回 `undelivered`，`code` 是 `stale`，不交给代理 |
//! | `task_id` | 有就带 | 交办号 |
//!
//! 提供方报事实的方法（只有提供方能调；多写的键算错）：
//!
//! | 方法 | 参数 | 什么时候 |
//! |---|---|---|
//! | `delivered` | `id`、`conv`（新开的必须给）、`queued`、`turn_seq` | 收下了、写进会话了。新开的先回这一条，再把话交给代理：令牌从这时起才算数。还在排队的 `queued` 写真 |
//! | `working` | `id`、`turn_seq` | 排着的那一条开始了 |
//! | `undelivered` | `id`、`code`、`text` | 做不到。`stale`、`gone`、`no_conv` 是再送也没用；别的留着给人重试 |
//! | `need_open` | `conv`、`agent_gen`、`turn_seq`、`title`、`text`、`options`；`kind` 不写是 `permit` | 代理要权限。回 `{"req_id":…}` |
//! | `need_close` | `req_id`、`reason` | 这张卡不用答了（在别处答了、子进程没了） |
//! | `turn_end` | `conv`、`agent_gen`、`turn_seq`、`result`（`ok`、`interrupted`、`error`） | 一轮结束，不管怎么结束的 |
//! | `session_end` | `conv`、`stopped` | 会话没了。`stopped` 写真的是一次性会话这一轮完了、进程停了：手上还有没完的事（交办没交回、问了人、下文没到）就留着，等它再叫醒；没有就算没了 |
//!
//! `need_open` 的 `kind` 还可以是 `anomaly`，带 `anomaly`：`stuck`（很久没动静）、`exited`（子进程自己退了）。

pub mod event;
mod flow;
pub mod listen;
pub mod need;
mod outbox;
mod state;
mod store;
pub mod task;
pub mod token;
pub mod tools;

use crate::memory::Hook;
use event::{Actor, Event, Kind};
use finyard_plugin::agent::CoordEnv;
use finyard_plugin::proto::{CallError, Outcome};
use listen::Listener;
use need::{Answer, Need, NeedKind, NeedState};
use outbox::Mail;
use serde_json::{Value, json};
use state::{Sess, State};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use store::Store;
use token::{Session, Tokens};

pub const CAP_NEEDS: &str = "host.needs";
pub const CAP_COORD: &str = "host.coord";

/// `host.needs` 的方法。
pub const NEEDS_METHODS: &[&str] = &["list", "watch", "answer"];
/// `host.coord` 插件通道的方法：谁都能看的、只有提供方能报的、只有人通道那个界面能发的。
pub const COORD_READ: &[&str] = &["tasks", "records", "watch"];
pub const COORD_PROVIDER: &[&str] = &["need_open", "need_close", "turn_end", "session_end", "delivered", "undelivered", "working"];
pub const COORD_HUMAN: &[&str] = &["assign"];

/// 同时在翻记录的最多几个。再来的回 `busy`。
const RECORDS_JOBS: usize = 2;
/// `list`、`tasks` 一次回包最多装多少字节（回包上限是 192 KiB，留一点给外面那一层）。
const LIST_BYTES: usize = 184 * 1024;

/// 从头装，装得下多少算多少：`{"list":[…]}`，没装下的有几件写在 `more` 里（都装下了没有这一项）。每一件都是全的，不截短。
fn fit(all: Vec<Value>) -> Value {
    let (n, mut bytes) = (all.len(), 0);
    let list: Vec<Value> = all
        .into_iter()
        .take_while(|v| {
            bytes += finyard_plugin::proto::json_len(v) + 1;
            bytes <= LIST_BYTES
        })
        .collect();
    match n - list.len() {
        0 => json!({ "list": list }),
        more => json!({"list": list, "more": more}),
    }
}

/// 调用的插件是谁。全部由插件表按管道和清单填，不取消息里的任何字段。
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub id: &'a str,
    pub generation: u64,
    /// 过得了人通道的门：内置、有界面、不提供能力、`uses` 里有 `host.needs`
    pub human: bool,
    /// 是提供方（`provides` 不空）
    pub provider: bool,
}

/// 一次调用的结果：当场回，或者之后经 [`Effect::Reply`] 回。
pub enum Reply {
    Now(Result<Value, CallError>),
    Later,
}

/// [`Coord`] 要插件表替它做的事。插件表每调完一个入口就取走、照做。
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// 回一个之前答了 [`Reply::Later`] 的调用
    Reply {
        to: String,
        generation: u64,
        id: u64,
        result: Result<Value, CallError>,
    },
    /// 给一个插件发事件（`{"t":"event","cap":…,"name":…,"data":…}`）
    Event {
        to: String,
        generation: u64,
        cap: &'static str,
        name: String,
        data: Value,
    },
}

/// 别的线程（代理通道的监听线程、翻记录的、问外部记忆的）交进来的事。经 [`Post`] 交给插件表线程，由它调 [`Coord::inbound`]。
pub enum Inbound {
    /// 代理调了一个工具
    Agent {
        token: String,
        tool: String,
        args: Value,
        reply: Box<dyn FnOnce(Result<Value, CallError>) + Send>,
    },
    /// 晚回的调用办完了
    Done {
        to: String,
        generation: u64,
        id: u64,
        result: Result<Value, CallError>,
    },
    /// 外部记忆的短摘要来了（没有、没读成是空的）
    Summary { mail: String, text: String },
    /// 没有内容，只是叫插件表线程转一圈（重新问 [`Coord::next_deadline`]）
    Wake,
}

/// 把 [`Inbound`] 交给插件表线程。
pub type Post = Arc<dyn Fn(Inbound) + Send + Sync>;

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 最多留 `max` 个字，截了的最后一个字换成「…」。
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.into();
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

/// 一批要一起写进事件流的事。
struct Batch {
    /// 第一条的 `seq`
    first: u64,
    ts_ms: u64,
    list: Vec<Event>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn seq(&self) -> u64 {
        self.first + self.list.len() as u64
    }

    /// 给下一条事件要开的那件事编号：用它的 `seq`，重启以后也不重复。
    fn id(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.seq())
    }

    fn push(&mut self, actor: Actor, kind: Kind, task: Option<&str>, req: Option<&str>, payload: Value) {
        self.list.push(Event {
            seq: self.seq(),
            ts_ms: self.ts_ms,
            kind,
            actor,
            task_id: task.map(str::to_string),
            req_id: req.map(str::to_string),
            payload,
        });
    }

    fn core(&mut self, kind: Kind, task: Option<&str>, req: Option<&str>, payload: Value) {
        self.push(Actor::Core, kind, task, req, payload);
    }

    /// 这一批里已经给这件交办报过这种异常。
    fn has_anomaly(&self, task: &str, a: task::Anomaly) -> bool {
        self.list
            .iter()
            .any(|e| e.kind == Kind::NeedOpened && e.task_id.as_deref() == Some(task) && e.payload["need"]["anomaly"] == json!(a))
    }
}

/// 转出去、还没等到回包的 `start`、`send`：给它的那个待定令牌，和这个会话的事实。
struct Bound {
    token: String,
    conv: Option<String>,
    provider: String,
    generation: u64,
    sess: Sess,
}

/// 调过 `watch` 的。
#[derive(Debug, Default)]
struct Watcher {
    /// 是提供方：给它发 `deliver`；不是的给它发 `changed`
    provider: bool,
}

/// 协调和待处理的全部状态。只在插件表线程上用。
pub struct Coord {
    /// 打不开的时候是 `None`：要改状态的调用都回 `io`，别的照常
    store: Option<Store>,
    state: State,
    post: Post,
    tokens: Tokens,
    /// 代理通道的监听。只为了跟着这里一起收
    _listener: Option<Listener>,
    /// 代理通道的回调端点。监听起来了才有；没有就不下发 `coord_env`
    endpoint: Option<String>,
    /// 键是核心编的 `serve` 号。按回包决定令牌留不留；几个 `send` 同一个会话时指着同一个
    binding: BTreeMap<u64, Bound>,
    /// 键是能力、插件、代次
    watchers: BTreeMap<(&'static str, String, u64), Watcher>,
    /// 见过的（外部代理名，提供方）
    backends: BTreeSet<(String, String)>,
    /// 要送出去、还没确认送到的
    mails: BTreeMap<String, Mail>,
    /// 多久没确认算没送到
    deliver: Duration,
    /// 单调钟和 Unix 毫秒的对照
    base: (Instant, u64),
    /// 后台的事写不进事件流：到这时再试
    retry_at: Option<Instant>,
    /// 待处理变过、交办和记录变过：下一次取 [`Effect`] 时各发一条 `changed`
    changed: (bool, bool),
    /// 没等到人答、或者答了送不到就撤掉的（`changed` 里告诉界面）
    dropped: Vec<Value>,
    records: Arc<AtomicUsize>,
    hook: Option<Hook>,
    effects: Vec<Effect>,
}

impl Coord {
    /// `root` 是主程序的数据目录（事件文件在它下面的 [`event::DIR`]）；`post` 给本目录里另开的线程用。
    pub fn new(root: &Path, post: Post) -> Coord {
        let hook = Hook::from_env().unwrap_or_else(|e| {
            crate::log::log(&format!("外部记忆：不用（{}）：{}", e.code, e.text));
            None
        });
        // 测试入口：不等满 60 秒
        let ms = std::env::var("FINYARD_TEST_DELIVER_MS").ok().and_then(|v| v.parse().ok());
        let deliver = ms.map_or(Duration::from_secs(task::DELIVER_TIMEOUT_SECS), Duration::from_millis);
        Coord::open(root, post, deliver, hook)
    }

    /// `deliver` 是交办发出以后多久没确认算没送达。测试直接用这个。
    pub fn open(root: &Path, post: Post, deliver: Duration, hook: Option<Hook>) -> Coord {
        let t0 = Instant::now();
        let mut state = State::default();
        let store = Store::open(root, |ev| {
            if ev.seq <= state.seq {
                crate::log::log(&format!("协调：第 {} 条的号不对（前面到了 {}），照收", ev.seq, state.seq));
            }
            state.apply(ev);
        })
        .inspect_err(|e| crate::log::log(&format!("协调：事件流打不开，这次不能交办、不能答：{e}")))
        .ok();
        if store.is_none() {
            state = State::default();
        }
        let listener = Listener::start(root, post.clone())
            .inspect_err(|e| crate::log::log(&format!("协调：代理通道起不来，这次不下发协调工具：{e}")))
            .ok();
        let mut c = Coord {
            store,
            state,
            post,
            tokens: Tokens::default(),
            endpoint: listener.as_ref().map(Listener::endpoint),
            _listener: listener,
            binding: BTreeMap::new(),
            watchers: BTreeMap::new(),
            backends: BTreeSet::new(),
            mails: BTreeMap::new(),
            deliver,
            base: (Instant::now(), unix_ms()),
            retry_at: None,
            changed: (false, false),
            dropped: vec![],
            records: Arc::default(),
            hook,
            effects: vec![],
        };
        c.backends = c
            .state
            .sessions
            .iter()
            .filter_map(|((p, _), s)| Some((s.backend.clone()?, p.clone())))
            .collect();
        let (seq, needs, tasks) = (c.state.seq, c.state.needs.len(), c.state.tasks.values().filter(|t| !t.state.closed()).count());
        c.recover();
        c.settle(Instant::now());
        crate::log::log(&format!(
            "协调：读回 {seq} 条事件，没了结的待处理 {needs} 件、交办 {tasks} 件，用了 {} ms",
            t0.elapsed().as_millis()
        ));
        c
    }

    /// 当前未了结的「待处理」件数（供主程序壳层同步侧边栏红点）。
    pub fn needs_count(&self) -> usize {
        self.state.needs.len()
    }

    /// 插件表每调完一个入口取一次。
    pub fn take_effects(&mut self) -> Vec<Effect> {
        let (needs, coord) = std::mem::take(&mut self.changed);
        if needs {
            let data = json!({"rev": self.state.seq, "count": self.state.needs.len(), "dropped": std::mem::take(&mut self.dropped)});
            self.notify(CAP_NEEDS, "changed", &data);
        }
        if coord {
            self.notify(CAP_COORD, "changed", &json!({"rev": self.state.seq}));
        }
        std::mem::take(&mut self.effects)
    }

    // ───────────── 事件流

    fn batch(&self) -> Batch {
        Batch {
            first: self.state.seq + 1,
            // 钟往回拨了也不倒着走：分片按日期排，倒着走就乱了
            ts_ms: unix_ms().max(self.state.ts_ms),
            list: vec![],
        }
    }

    /// 事件里补上是哪个外部代理（`payload.backend`）：翻记录按代理名筛，光有提供方 id 分不出是谁。
    /// 从会话、交办里查，查不到就不写。
    fn name_agent(&self, ev: &mut Event) {
        let p = &ev.payload;
        if matches!(ev.kind, Kind::TaskSent | Kind::SessionOpened) || !p["backend"].is_null() {
            return;
        }
        let sess = |plugin: &str, conv: &str| self.state.sessions.get(&(plugin.to_string(), conv.to_string())).and_then(|s| s.backend.clone());
        let by_conv = match &ev.actor {
            Actor::Agent { plugin, conv, .. } => sess(plugin, conv),
            Actor::Plugin { plugin, .. } => p["conv"].as_str().or(p["need"]["conv"].as_str()).and_then(|c| sess(plugin, c)),
            _ => p["provider"].as_str().zip(p["conv"].as_str()).and_then(|(pr, c)| sess(pr, c)),
        };
        let task = || {
            ev.task_id
                .as_ref()
                .and_then(|id| self.state.tasks.get(id))
                .and_then(|t| t.sent.to.backend.clone())
        };
        if let Some(b) = by_conv.or_else(task) {
            if ev.payload.is_null() {
                ev.payload = json!({});
            }
            ev.payload["backend"] = json!(b);
        }
    }

    /// 先写事件流，写成了再改内存。写不进去什么都不变。
    fn commit(&mut self, b: Batch) -> Result<(), CallError> {
        let (mut evs, mut lines, mut flush) = (b.list, String::new(), false);
        for ev in &mut evs {
            self.name_agent(ev);
            event::scrub(&mut ev.payload);
            lines += &ev.to_line().map_err(|e| err("too_large", format!("{e}；写短一点再来")))?;
            flush |= !matches!(ev.kind, Kind::TaskProgress | Kind::TurnEnded | Kind::SessionOpened);
        }
        let Some(first) = evs.first() else { return Ok(()) };
        let wrote = match &mut self.store {
            Some(s) => s.append(first.ts_ms, &lines, flush).map_err(|e| e.to_string()),
            None => Err("事件流没打开".into()),
        };
        if let Err(e) = wrote {
            crate::log::log(&format!("协调：事件流写不进去：{e}"));
            return Err(err("io", "事件流写不进去，这件事没有记下，也没有办"));
        }
        for ev in &evs {
            let need = matches!(ev.kind, Kind::NeedOpened | Kind::NeedAnswered | Kind::NeedClosed | Kind::NeedWithdrawn);
            self.changed = (self.changed.0 | need, true);
            self.state.apply(ev);
        }
        Ok(())
    }

    /// 没有调用方在等的那种：写不进去只记日志。
    fn commit_or_log(&mut self, b: Batch, what: &str) {
        if self.commit(b).is_err() {
            crate::log::log(&format!("协调：{what} 没记下来"));
        }
    }

    // ───────────── 人通道：host.needs

    /// `host.needs` 的调用。能进到这里的调用方已经过了人通道的门（`caller.human`），这里再查一遍做保险。
    pub fn needs_call(&mut self, caller: &Caller, _id: u64, method: &str, args: &Value) -> Reply {
        if !caller.human {
            return Reply::Now(Err(err("denied", "host.needs 只给人通道的界面插件")));
        }
        Reply::Now(match method {
            "list" => Ok(self.need_list()),
            "watch" => {
                self.watchers.insert((CAP_NEEDS, caller.id.to_string(), caller.generation), Watcher::default());
                Ok(json!({}))
            }
            "answer" => self.answer(caller, args),
            _ => Err(err("unknown_method", format!("没有方法 {method}"))),
        })
    }

    /// 没了结的，先来的在前。每件多带几样给人看的：`agent`（代理名）、`task_title`；答过了的还有
    /// `sending`（正在送）、`error`（没送到的原因）、`held`（被轮数上限拦着，重送没用）。
    ///
    /// 一次装不下的先给来得早的（[`fit`]）。
    fn need_list(&self) -> Value {
        let mut l: Vec<&Need> = self.state.needs.values().collect();
        l.sort_by_key(|n| (n.opened_ms, n.req_id.len(), &n.req_id));
        let l = l
            .into_iter()
            .map(|n| {
                let mut v = json!(n);
                let task = n.task_id.as_ref().and_then(|id| self.state.tasks.get(id));
                let sess = self.state.sessions.get(&(n.provider.clone(), n.conv.clone()));
                let of_task = task.filter(|t| t.sent.to.provider == n.provider).map(|t| t.sent.to.label());
                v["agent"] = json!(sess.and_then(|s| s.backend.as_deref()).or(of_task).unwrap_or(&n.provider));
                if let Some(t) = task {
                    v["task_title"] = json!(t.sent.title);
                }
                if let Some(m) = self.mails.get(&format!("{}:answer", n.req_id)) {
                    v["sending"] = json!(m.error.is_none() && !m.held);
                    v["held"] = json!(m.held);
                    v["error"] = json!(if m.held {
                        Some("轮数到上限了，先定那一件")
                    } else {
                        m.error.as_deref()
                    });
                }
                v
            })
            .collect();
        fit(l)
    }

    /// 人答一件待处理：`(provider_gen, agent_gen, conv, req_id)` 全对上才算数。
    /// 记进事件流以后送给发起的一方，送到了才了结；没送到的留在队列里，同一个选项再答一次就是重送。
    fn answer(&mut self, caller: &Caller, args: &Value) -> Result<Value, CallError> {
        let a = Answer::from_args(args)?;
        let need = self.state.needs.get(&a.req_id).ok_or_else(|| err("gone", "没有这件待处理，或者已经了结了"))?;
        need.check_answer(&a)?;
        let need = need.clone();
        let now = Instant::now();
        if need.state == NeedState::Answered {
            let id = format!("{}:answer", a.req_id);
            // 还在送的不重发；等久了、送失败了的重来
            if self.mails.get(&id).is_some_and(|m| m.error.is_some()) {
                self.resend(&id, now);
            }
        } else {
            let who = Actor::Human { plugin: caller.id.into() };
            let mut b = self.batch();
            let payload = json!({"provider": need.provider, "conv": need.conv, "title": need.title, "choice": a.choice, "option": need.options[a.choice as usize], "note": a.note});
            b.push(who, Kind::NeedAnswered, need.task_id.as_deref(), Some(&need.req_id), payload);
            let resend = (need.kind == NeedKind::Anomaly).then(|| self.settle_anomaly(&need, a.choice, &mut b)).flatten();
            self.commit(b)?;
            if let Some(id) = resend {
                self.resend(&id, now);
            }
        }
        self.settle(now);
        Ok(json!({}))
    }

    // ───────────── 插件通道：host.coord

    /// `host.coord` 的调用。能进到这里的都是内置、清单写了 `uses = ["host.coord"]` 的插件。
    /// 这里没有、也不会有回答待处理的方法。
    pub fn coord_call(&mut self, caller: &Caller, id: u64, method: &str, args: &Value) -> Reply {
        if method == "records" {
            return self.records_call(caller, id, args);
        }
        Reply::Now(match method {
            "watch" => self.coord_watch(caller, args),
            "tasks" => {
                let mut l: Vec<_> = self.state.tasks.iter().collect();
                l.sort_by_key(|(_, t)| std::cmp::Reverse(t.seq));
                Ok(fit(l.into_iter().take(200).map(|(id, t)| t.json(id)).collect()))
            }
            m if COORD_PROVIDER.contains(&m) => {
                if caller.provider {
                    let r = self.provider_call(caller, m, args);
                    self.settle(Instant::now());
                    r
                } else {
                    Err(err("denied", format!("{m} 只有提供方能报")))
                }
            }
            m if COORD_HUMAN.contains(&m) => {
                if caller.human {
                    let r = tools::check(m, args).and_then(|_| self.assign(None, Actor::Human { plugin: caller.id.into() }, args));
                    self.settle(Instant::now());
                    r
                } else {
                    Err(err("denied", format!("{m} 只给人通道的界面插件")))
                }
            }
            _ => Err(err("unknown_method", format!("没有方法 {method}"))),
        })
    }

    fn coord_watch(&mut self, caller: &Caller, args: &Value) -> Result<Value, CallError> {
        let names: Vec<&str> = args["backends"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if names.len() > 32 || names.iter().any(|n| !finyard_plugin::proto::short_ok(n)) {
            return Err(err("bad_args", "backends 要是外部代理的名字，最多 32 个"));
        }
        if caller.provider {
            self.backends.retain(|(_, p)| p != caller.id);
            self.backends.extend(names.into_iter().map(|n| (n.to_string(), caller.id.to_string())));
        }
        self.watchers
            .insert((CAP_COORD, caller.id.to_string(), caller.generation), Watcher { provider: caller.provider });
        // 它不在的时候攒下的，现在送
        self.settle(Instant::now());
        Ok(json!({}))
    }

    /// 翻记录要读文件：另开线程，办完经 [`Inbound::Done`] 回。
    fn records_call(&mut self, caller: &Caller, id: u64, args: &Value) -> Reply {
        let q: store::Query = match serde_json::from_value(if args.is_null() { json!({}) } else { args.clone() }) {
            Ok(q) => q,
            Err(e) => return Reply::Now(Err(err("bad_args", format!("records 的条件不对：{e}")))),
        };
        let Some(dir) = self.store.as_ref().map(|s| s.dir().to_path_buf()) else {
            return Reply::Now(Err(err("io", "事件流没打开")));
        };
        let jobs = self.records.clone();
        if jobs.fetch_add(1, Ordering::SeqCst) >= RECORDS_JOBS {
            jobs.fetch_sub(1, Ordering::SeqCst);
            return Reply::Now(Err(err("busy", "同时在翻记录的太多")));
        }
        let (post, to, generation) = (self.post.clone(), caller.id.to_string(), caller.generation);
        let run = move || {
            let result = store::query(&dir, &q)
                .map(|p| json!({"list": p.list, "next": p.next}))
                .map_err(|e| err("io", format!("记录读不出来：{e}")));
            jobs.fetch_sub(1, Ordering::SeqCst);
            post(Inbound::Done { to, generation, id, result });
        };
        match std::thread::Builder::new().name("finyard-records".into()).spawn(run) {
            Ok(_) => Reply::Later,
            Err(e) => {
                self.records.fetch_sub(1, Ordering::SeqCst);
                Reply::Now(Err(err("failed", format!("起不了线程：{e}"))))
            }
        }
    }

    // ───────────── 代理通道

    /// 代理（经协调工具桥）调一个工具。是谁只看令牌：令牌不对一律 `denied`，不说哪里不对。
    /// 返回认出来的会话和核对过的工具，后面的动作都记在这个会话名下。
    pub fn agent_auth(&self, token: &str, tool: &str, args: &Value) -> Result<(Session, &'static tools::Tool), CallError> {
        let who = self.tokens.verify(token).ok_or_else(|| err("denied", "令牌不对"))?;
        let tool = tools::check(tool, args)?;
        Ok((who, tool))
    }

    /// 代理通道的入口。
    pub fn agent_call(&mut self, token: &str, tool: &str, args: &Value) -> Result<Value, CallError> {
        let (who, tool) = self.agent_auth(token, tool, args)?;
        let r = self.tool_call(&who, tool.name, args);
        let code = r.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok");
        crate::log::log(&format!("协调：{} 的会话 {} 调 {}：{code}", who.provider, who.conv, tool.name));
        self.settle(Instant::now());
        r
    }

    /// 别的线程交进来的事（见 [`Inbound`]）。
    pub fn inbound(&mut self, m: Inbound) {
        match m {
            Inbound::Agent { token, tool, args, reply } => reply(self.agent_call(&token, &tool, &args)),
            Inbound::Done { to, generation, id, result } => self.effects.push(Effect::Reply { to, generation, id, result }),
            Inbound::Summary { mail, text } => {
                self.summary_came(&mail, text);
                self.settle(Instant::now());
            }
            Inbound::Wake => {}
        }
    }

    // ───────────── 给 `agent` 的 `start`、`send` 下发协调通道

    /// 核心转发 `agent` 能力的每一个调用、订阅之前调。
    ///
    /// 1. 使用方自己写的顶层 `coord_env` 一律拿掉，不管是哪个方法：协调通道只有核心能下发；
    /// 2. `start`、`send`，提供方这一代的清单写了 `uses = ["host.coord"]`（`wants`；订阅一律是假），并且代理通道在听：
    ///    签一个令牌放进去。新签的都先待定，记下 `serve_id`，等提供方回了再定（[`Coord::agent_served`]、[`Coord::agent_unsent`]）：
    ///    `start` 这时还没有会话号，`send` 里的会话号是使用方写的，可能根本没有。
    pub fn agent_forward(&mut self, provider: &str, pgen: u64, wants: bool, serve_id: u64, method: &str, args: &mut Value) {
        let Some(obj) = args.as_object_mut() else { return };
        obj.remove("coord_env");
        let (true, Some(endpoint)) = (wants, self.endpoint.clone()) else { return };
        let conv = match (method, obj.get("conv").and_then(Value::as_str)) {
            ("start", _) => None,
            ("send", Some(c)) => Some(c),
            _ => return,
        };
        let Some(t) = self.tokens.issue(provider, pgen, conv, Instant::now()) else {
            crate::log::log(&format!("协调：令牌已经 {} 个，这次不给 {provider} 下发", token::LIVE_MAX));
            return;
        };
        // 待定的到点自己作废（[`token::PENDING_TTL`]），这里把对不上的记录也清掉
        self.binding.retain(|_, b| self.tokens.has(&b.token));
        if t.pending {
            // `start` 里写的目录、工作区、用哪个代理：交办时要知道新会话开在哪
            let short = |k: &str| obj.get(k).and_then(Value::as_str).filter(|s| s.len() <= 1024).map(str::to_string);
            let sess = if method == "start" {
                Sess {
                    seq: 0,
                    cwd: short("cwd"),
                    worktree: short("worktree"),
                    backend: short("backend"),
                }
            } else {
                Sess::default()
            };
            let b = Bound {
                token: t.id,
                conv: conv.map(str::to_string),
                provider: provider.into(),
                generation: pgen,
                sess,
            };
            self.binding.insert(serve_id, b);
        }
        let env = serde_json::to_value(CoordEnv { token: t.token, endpoint }).unwrap_or(Value::Null);
        obj.insert("coord_env".into(), env);
    }

    /// 这个 `serve` 等不到回包了（没转出去、提供方超时）：给它的待定令牌作废。
    /// 同一个会话还有别的 `send` 在路上、拿的是同一个令牌，就等最后那一个。
    pub fn agent_unsent(&mut self, serve_id: u64) {
        if let Some(b) = self.binding.remove(&serve_id)
            && !self.binding.values().any(|o| o.token == b.token)
        {
            self.tokens.discard(&b.token);
        }
    }

    /// 提供方回了一个 `agent` 的调用。`ok`：会话真的有，令牌从现在起算数；回错：和没转出去一样办。
    pub fn agent_served(&mut self, serve_id: u64, result: &Outcome) {
        match result {
            Outcome::Ok(v) => {
                if let Some(b) = self.binding.remove(&serve_id) {
                    let conv = v.get("conv").and_then(Value::as_str);
                    let fresh = !self.tokens.confirmed(&b.token);
                    if self.tokens.confirm(&b.token, conv)
                        && fresh
                        && let Some(c) = b.conv.as_deref().or(conv)
                    {
                        let mut ev = self.batch();
                        session_opened(&mut ev, &b.provider, b.generation, c, &b.sess);
                        self.commit_or_log(ev, "新会话");
                    }
                }
            }
            Outcome::Err(_) => self.agent_unsent(serve_id),
        }
    }

    // ───────────── 代次、定时

    /// 一个插件的一代结束了：它名下的令牌全作废，它的 `watch` 拿掉；它跑着的代理也都没了。
    pub fn gen_end(&mut self, id: &str, generation: u64) {
        let n = self.tokens.revoke_gen(id, generation);
        if n > 0 {
            crate::log::log(&format!("协调：{id} 第 {generation} 代结束，作废 {n} 个令牌"));
        }
        self.binding.retain(|_, b| self.tokens.has(&b.token));
        let was = self.watchers.remove(&(CAP_COORD, id.to_string(), generation)).is_some_and(|w| w.provider);
        self.watchers.remove(&(CAP_NEEDS, id.to_string(), generation));
        self.provider_gone(id, generation, was);
        self.settle(Instant::now());
    }

    /// 下一个要醒的时刻：送达超时、约定的交回时间。
    pub fn next_deadline(&self) -> Option<Instant> {
        self.wake_at()
    }

    /// 插件表每转一圈调一次。没到点不做事。
    pub fn tick(&mut self, now: Instant) {
        if self.wake_at().is_some_and(|t| now >= t) {
            self.settle(now);
        }
    }

    /// 给调过 `watch` 的每个界面插件发一条事件（放进待办的 [`Effect`]）。提供方只收 `deliver`，不收 `changed`。
    fn notify(&mut self, cap: &'static str, name: &str, data: &Value) {
        for ((c, to, generation), _) in self.watchers.iter().filter(|(_, w)| !w.provider) {
            if *c == cap {
                self.effects.push(Effect::Event {
                    to: to.clone(),
                    generation: *generation,
                    cap,
                    name: name.into(),
                    data: data.clone(),
                });
            }
        }
    }
}

fn session_opened(b: &mut Batch, provider: &str, generation: u64, conv: &str, sess: &Sess) {
    let mut p = json!(sess);
    (p["provider"], p["conv"]) = (provider.into(), conv.into());
    let who = Actor::Plugin {
        plugin: provider.into(),
        provider_gen: generation,
    };
    b.push(who, Kind::SessionOpened, None, None, p);
}

#[cfg(test)]
mod tests;
