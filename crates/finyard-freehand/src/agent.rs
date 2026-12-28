//! 循环：把上下文发给模型 → 跑它要的工具 → 结果接上 → 再发，直到它不再调工具。
use crate::Alone;
use crate::auth::{self, Browse, Keys};
use crate::bash::{self, Ran, Run, Shell};
use crate::compact;
use crate::config::{Config, Route};
use crate::coord::Coord;
use crate::files;
use crate::http::Client;
use crate::meter::{Meter, Usage};
use crate::permit::{self, Rule};
use crate::redact::Secrets;
use crate::stop::{Stop, lock};
use crate::transcript::{Sync, Transcript};
use crate::wire::pieces::{NOTE, Piece};
use crate::wire::{self, Ask, Call, Delta, End, Fail, Key, Reply, Tool};
use finyard_plugin::agent::CoordEnv;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 限流、对方忙、断线，最多再试几次；对方要等得比这还久，就不等了。
const TRIES: u32 = 6;
const WAIT_MAX: Duration = Duration::from_secs(30);
const WAIT_TOLD: Duration = Duration::from_secs(120);
/// 还没有数过的时候，按一个 token 四个字节估。数出来的超出这个范围，是对方的数不能信。
const BYTES: f64 = 4.0;
const BYTES_OK: (f64, f64) = (1.0, 16.0);
/// 人打断以后，后台的命令最多等这么久收完。
const CANCEL: Duration = Duration::from_secs(3);
/// 压缩以后至少要小到这样才换。
const WORTH: f64 = 0.7;
const ARCHIVES: u64 = 5;

/// 一个工具调用怎么样了。
pub enum Step<'a> {
    Start {
        id: &'a str,
        name: &'a str,
        args: &'a Value,
    },
    /// 在后台跑着，之后还有一条 `End`
    Going {
        id: &'a str,
        text: &'a str,
    },
    End {
        id: &'a str,
        text: &'a str,
        ok: bool,
    },
}

/// 要人点头的一条命令。
pub struct Permit<'a> {
    pub id: &'a str,
    pub args: &'a Value,
    /// 选「以后都允许」是允许什么
    pub always: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Always,
    No,
}

/// 外面那一头：给人看的都交给它，要人定的都问它。从会话自己的线程、后台命令的线程上调。
pub trait Host: Send + std::marker::Sync {
    /// 回答的一截字。`part` 换了就是另一段
    fn text(&self, part: &str, text: &str);
    /// 在动，没有要给人看的
    fn active(&self);
    fn step(&self, s: Step);
    /// 上下文变小（或者变了）：之前、之后大约多少 token，是不是模型自己改的
    fn context(&self, before: u64, after: u64, by_model: bool);
    /// 问人，等到有答复。`None` 是不等了（被叫停）
    fn permit(&self, p: &Permit) -> Option<Choice>;
    fn log(&self, line: &str);
}

pub struct Setup {
    pub cfg: Config,
    pub cwd: PathBuf,
    /// 命令的环境里另外要设的（登录 shell 的 `PATH`）
    pub env: Vec<(String, String)>,
    /// 要续上的会话
    pub session: Option<String>,
    /// 续不上时不管什么原因都开新的。平时一时读不了盘的是错，不当成会话没了
    pub give_up: bool,
    pub model: Option<String>,
    pub coord: Option<CoordEnv>,
    pub alone: Alone,
    pub browse: Browse,
    pub host: Arc<dyn Host>,
    pub stop: Stop,
    /// 查环境变量（找钥匙用）
    pub getenv: fn(&str) -> Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum How {
    New,
    Resumed,
    /// 续不上，开了新的：为什么
    Lost(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stopped {
    Done,
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub stopped: Stopped,
    /// 这一轮的用量
    pub usage: Usage,
    /// 这个会话累计花了多少美元。不知道价钱（订阅、别家的网关）就没有
    pub cost: Option<f64>,
}

/// 换模型的把手：别的线程上换，循环在下一次请求之前看到。
#[derive(Clone)]
pub struct Switch {
    ids: Arc<Vec<String>>,
    want: Arc<Mutex<Option<String>>>,
}

impl Switch {
    pub fn set(&self, id: &str) -> Result<(), String> {
        if !self.ids.iter().any(|i| i == id) {
            return Err(format!("没有模型 {id}"));
        }
        *lock(&self.want) = Some(id.into());
        Ok(())
    }
}

/// 存在 `state.json` 里的。
#[derive(Default)]
struct State {
    route: String,
    /// 思考块是哪个接口、模型、地址的：换了就不能带回去
    bound: String,
    rounds: u64,
    total: Usage,
    cost: Option<f64>,
    ms: u64,
    /// 一个 token 大约几个字节，按上一次的用量算
    bytes: f64,
    rules: Vec<Rule>,
    /// 下一句话前面要带上的：上一轮的仪表、说明
    pending: Vec<String>,
    archives: u64,
}

impl State {
    fn json(&self) -> Value {
        json!({
            "route": self.route, "bound": self.bound, "rounds": self.rounds, "ms": self.ms, "bytes": self.bytes,
            "input": self.total.input, "cached": self.total.cached, "written": self.total.written, "output": self.total.output,
            "cost": self.cost, "rules": self.rules.iter().map(Rule::json).collect::<Vec<_>>(), "pending": self.pending, "archives": self.archives,
        })
    }

    fn from(v: &Value) -> Option<State> {
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        Some(State {
            route: v["route"].as_str()?.into(),
            bound: v["bound"].as_str()?.into(),
            rounds: n("rounds"),
            ms: n("ms"),
            bytes: v["bytes"].as_f64().unwrap_or(0.0),
            total: Usage {
                input: n("input"),
                cached: n("cached"),
                written: n("written"),
                output: n("output"),
                cost: None,
            },
            cost: v["cost"].as_f64(),
            rules: list("rules").iter().filter_map(Rule::from).collect(),
            pending: list("pending").iter().filter_map(|s| s.as_str().map(str::to_string)).collect(),
            archives: n("archives"),
        })
    }
}

/// 一轮提前收场。
enum Halt {
    Cancelled,
    Failed(String),
}

pub struct Agent {
    cfg: Config,
    id: String,
    dir: PathBuf,
    st: State,
    ts: Transcript,
    http: Client,
    keys: Keys,
    secrets: Secrets,
    shell: Shell,
    coord: Option<Coord>,
    tools: Vec<Tool>,
    system: String,
    /// 每次都带着的那些（系统提示、工具表）有多少字节：也占上下文
    fixed: u64,
    switch: Switch,
    browse: Browse,
    host: Arc<dyn Host>,
    stop: Stop,
    getenv: fn(&str) -> Option<String>,
    /// 有的网关不认「报用量」：碰过一次就不再要
    ask_usage: bool,
    /// 回答的段号，重试换一段
    part: u64,
    /// 给外面看的工具调用编号：对方给的可能每次都一样
    run: String,
    calls: u64,
    /// 压过、没压下来：比这还大再试
    no_compact: u64,
}

impl Agent {
    pub fn open(s: Setup) -> Result<(Agent, How, Option<String>), String> {
        let secrets = Secrets::default();
        let root = s.cfg.home.join("sessions");
        let disk = |e: std::io::Error| format!("freehand 的私有目录用不了：{e}");
        files::private_dir(&s.cfg.home).map_err(disk)?;
        let fresh = || format!("fh-{}", crate::random_hex(12));
        let (how, id, mut st, ts) = match s.session.as_deref().map(|id| (id, resume(&root, id))) {
            Some((id, Ok(Ok((st, ts))))) => (How::Resumed, id.to_string(), st, ts),
            Some((_, Ok(Err(why)))) => (How::Lost(why), fresh(), State::default(), None),
            Some((_, Err(e))) if s.give_up => (How::Lost(e.to_string()), fresh(), State::default(), None),
            Some((_, Err(e))) => return Err(format!("一时读不了原来的会话：{e}")),
            None => (How::New, fresh(), State::default(), None),
        };
        let dir = root.join(&id);
        files::private_dir(&dir.join("out")).map_err(disk)?;
        // 人选过的 → 上次用的 → 默认的
        let mut model_err = None;
        let first = s.cfg.routes.first().ok_or("freehand 的设置里一个模型都没有")?;
        let pick = [s.model.as_deref(), Some(st.route.as_str()).filter(|r| !r.is_empty())]
            .into_iter()
            .flatten()
            .find_map(|m| {
                let r = s.cfg.route(m);
                if r.is_none() {
                    model_err.get_or_insert(format!("freehand 的设置里没有模型 {m}"));
                }
                r
            });
        let route = pick.unwrap_or(first).clone();
        st.route = route.id.clone();
        let keys = Keys::new(&s.cfg.home, &s.cfg.auth_base, secrets.clone());
        let hide: Vec<String> = s
            .cfg
            .routes
            .iter()
            .map(|r| r.key_env.clone())
            .chain(["OPENAI_API_KEY".into(), "ANTHROPIC_API_KEY".into()])
            .chain(keys.names())
            .collect();
        let mut tools = vec![bash::tool()];
        if s.coord.is_some() {
            tools.extend(Coord::tools());
        }
        let ts = ts.unwrap_or_else(|| Transcript::new(&dir, route.proto));
        let system = include_str!("prompt.txt").replace("{path}", &ts.path().to_string_lossy());
        let fixed = system.len() + tools.iter().map(|t| t.name.len() + t.about.len() + t.schema.to_string().len()).sum::<usize>();
        let a = Agent {
            shell: Shell::new(&s.cwd, &s.env, &hide, &dir.join("out"), s.alone, secrets.clone(), s.stop.clone()),
            keys,
            coord: s.coord.as_ref().map(|e| Coord::new(e, &secrets)),
            system,
            fixed: fixed as u64,
            switch: Switch {
                ids: Arc::new(s.cfg.routes.iter().map(|r| r.id.clone()).collect()),
                want: Arc::default(),
            },
            http: Client::new(s.cfg.proxy.clone()),
            cfg: s.cfg,
            id,
            dir,
            st,
            ts,
            secrets,
            tools,
            browse: s.browse,
            host: s.host,
            stop: s.stop,
            getenv: s.getenv,
            ask_usage: true,
            part: 0,
            run: crate::random_hex(4),
            calls: 0,
            no_compact: 0,
        };
        a.save_state();
        Ok((a, how, model_err))
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn routes(&self) -> &[Route] {
        &self.cfg.routes
    }

    pub fn model(&self) -> &str {
        &self.st.route
    }

    pub fn switch(&self) -> Switch {
        self.switch.clone()
    }

    pub fn secrets(&self) -> Secrets {
        self.secrets.clone()
    }

    pub fn watcher(&self) -> bash::Watcher {
        self.shell.watcher()
    }

    /// 会话收掉：后台的命令全停下。返回跑过的（进程号，唯一编号）。
    pub fn close(self, end: Instant) -> Vec<(i32, u64)> {
        self.save_state();
        self.shell.close(end)
    }

    fn save_state(&self) {
        if let Err(e) = files::write_private(&self.dir.join("state.json"), self.st.json().to_string().as_bytes()) {
            self.host.log(&format!("会话的状态存不了盘：{e}"));
        }
    }

    fn route(&self) -> Route {
        self.cfg.route(&self.st.route).unwrap_or(&self.cfg.routes[0]).clone()
    }

    /// 说一句话，做到模型不再调工具为止。开始之前由调用方 [`Stop::clear`]。
    pub fn turn(&mut self, text: &str) -> TurnEnd {
        let t0 = Instant::now();
        let mut used = Usage::default();
        let r = match text.trim() {
            "/login" => self.login(false),
            "/login new" => self.login(true),
            "/logout" => self.logout(),
            _ => self.go(text, t0, &mut used),
        };
        let stopped = match r {
            Ok(()) => Stopped::Done,
            Err(Halt::Cancelled) => Stopped::Cancelled,
            Err(Halt::Failed(e)) => Stopped::Failed(self.secrets.scrub(&e)),
        };
        // 没人用就不占着：上下文在盘上，根证书下次再读
        self.ts.unload();
        self.http.rest();
        self.st.ms += t0.elapsed().as_millis() as u64;
        self.save_state();
        TurnEnd {
            stopped,
            usage: used,
            cost: self.st.cost,
        }
    }

    fn login(&mut self, other: bool) -> Result<(), Halt> {
        self.part += 1;
        let part = self.part.to_string();
        self.keys
            .login(&self.http, &self.stop, &self.browse, other, &|t| self.host.text(&part, t))
            .map_err(halt)?;
        self.host.text(&part, "登录好了。OpenAI 的模型接下来用这个 ChatGPT 账号的订阅额度。");
        Ok(())
    }

    fn logout(&mut self) -> Result<(), Halt> {
        self.part += 1;
        let sure = self.keys.logout(&self.http, &self.stop).map_err(halt)?;
        self.host.text(
            &self.part.to_string(),
            if sure {
                "退出登录了。"
            } else {
                "本机的登录清掉了，但没有得到 OpenAI 的确认。可以在 ChatGPT 的设置里断开 Finyard。"
            },
        );
        Ok(())
    }

    fn go(&mut self, text: &str, t0: Instant, used: &mut Usage) -> Result<(), Halt> {
        let said = match self.ts.exists() {
            true => self.ts.load().map_err(Halt::Failed)?,
            false => Sync::Same,
        };
        let mut lead = std::mem::take(&mut self.st.pending);
        lead.extend(self.told(said));
        self.settle();
        lead.extend(self.news());
        let mut ps = vec![];
        if !lead.is_empty() {
            ps.push(Piece::Note(lead.join("\n")));
        }
        ps.push(Piece::User(text.into()));
        self.ts.push(ps);
        let mut partial = String::new();
        let r = self.rounds(t0, used, &mut partial);
        if r.is_err() {
            self.ts.close_calls("[not run: the turn was stopped]");
            if !partial.trim().is_empty() {
                self.ts.push(vec![Piece::Said(partial)]);
            }
            if matches!(r, Err(Halt::Cancelled)) {
                self.shell.cancel(Instant::now() + CANCEL);
                self.st.pending.push(format!("{NOTE} the person stopped the previous turn"));
            }
        }
        // 出了错也落盘：下一轮从这里接着
        if let Err(e) = self.ts.save() {
            self.host.log(&format!("上下文存不了盘：{e}"));
        }
        r
    }

    fn rounds(&mut self, t0: Instant, used: &mut Usage, partial: &mut String) -> Result<(), Halt> {
        loop {
            let t1 = Instant::now();
            self.settle();
            self.save()?;
            self.maybe_compact(used)?;
            let reply = self.ask(used, partial)?;
            self.st.rounds += 1;
            // 请求在路上的时候，后台的命令也可能改了上下文
            let s = self.ts.sync();
            let mut notes: Vec<String> = self.told(s).into_iter().collect();
            if let End::Refused(why) = reply.end {
                return Err(Halt::Failed(why));
            }
            let (calls, end) = (reply.calls, reply.end);
            self.ts.push_reply(reply.items);
            // 整个回答收下了，半截的那份不用了
            partial.clear();
            if calls.is_empty() {
                self.st.pending = vec![self.meter(t0, t1)];
                self.st.pending.extend(notes);
                self.save()?;
                return match end {
                    End::Cut => Err(Halt::Failed("回答到了输出上限，没有说完。说「继续」可以接着来".into())),
                    _ => Ok(()),
                };
            }
            // 命令跑之前先落盘：它看到、改到的就是现在这一份
            self.save()?;
            for c in &calls {
                if self.stop.on() {
                    return Err(Halt::Cancelled);
                }
                let (text, ok) = if end == End::Cut {
                    ("[not run: the reply was cut off at the output limit]".to_string(), false)
                } else {
                    self.call(c)
                };
                self.ts.push(vec![Piece::Out {
                    id: c.id.clone(),
                    text,
                    failed: !ok,
                }]);
            }
            if self.stop.on() {
                return Err(Halt::Cancelled);
            }
            let s = self.ts.sync();
            notes.extend(self.told(s));
            notes.extend(self.news());
            notes.insert(0, self.meter(t0, t1));
            self.ts.push(vec![Piece::Note(notes.join("\n"))]);
        }
    }

    fn save(&mut self) -> Result<(), Halt> {
        self.ts.save().map_err(|e| Halt::Failed(format!("上下文存不了盘：{e}")))
    }

    /// 对话有这么多字节时，整个上下文大约多少 token。
    fn tokens(&self, bytes: u64) -> u64 {
        ((bytes + self.fixed) as f64 / self.ratio()) as u64
    }

    fn ratio(&self) -> f64 {
        if self.st.bytes > 0.0 { self.st.bytes } else { BYTES }
    }

    fn meter(&self, t0: Instant, t1: Instant) -> String {
        Meter {
            round: self.st.rounds,
            context: self.tokens(self.ts.size()),
            window: self.route().window,
            total: self.st.total,
            cost: self.st.cost,
            round_time: t1.elapsed(),
            total_time: Duration::from_millis(self.st.ms) + t0.elapsed(),
        }
        .line()
    }

    /// 模型改过上下文：告诉外面；改坏了的，告诉模型。
    fn told(&self, s: Sync) -> Option<String> {
        match s {
            Sync::Same => None,
            Sync::Edited(a, b) => {
                self.host.context(self.tokens(a), self.tokens(b), true);
                None
            }
            Sync::Broken(why) => {
                self.host.log(&format!("模型改坏了上下文，用回上一份：{why}"));
                Some(format!(
                    "{NOTE} your version of transcript.json was not used: {why}. The last good version is back in place; yours is in transcript.rejected.json"
                ))
            }
        }
    }

    fn news(&self) -> Vec<String> {
        self.shell.news().into_iter().map(|n| format!("{NOTE} {n}")).collect()
    }

    /// 换了模型、接口、地址：转成新的格式，旧的思考块去掉。
    fn settle(&mut self) {
        if let Some(id) = lock(&self.switch.want).take() {
            self.st.route = id;
        }
        let r = self.route();
        let bound = format!("{} {} {}", r.proto.name(), r.model, r.base);
        if bound == self.st.bound {
            return;
        }
        if r.proto != self.ts.proto() {
            match wire::pieces::convert(self.ts.proto(), r.proto, self.ts.items()) {
                Ok(items) => self.ts.set(r.proto, items),
                // 收进来的都核对过，到不了这里
                Err(e) => self.host.log(&format!("上下文转不成 {} 的格式：{e}", r.proto.name())),
            }
        } else {
            self.ts.strip();
        }
        self.st.bound = bound;
        self.st.bytes = 0.0;
        self.no_compact = 0;
        self.save_state();
    }

    /// 跑一个工具。返回给模型的话和成没成。
    fn call(&mut self, c: &Call) -> (String, bool) {
        let none = json!({});
        // 给人看的这一份盖掉密钥
        let shown = self.secrets.clean(c.args.as_ref().unwrap_or(&none));
        self.calls += 1;
        let id = format!("{}-{}", self.run, self.calls);
        self.host.step(Step::Start {
            id: &id,
            name: &c.name,
            args: &shown,
        });
        let (text, ok) = match &c.args {
            Err(e) => (format!("[not run: {e}]"), false),
            Ok(a) if c.name == bash::NAME => match self.bash(&id, a, &shown) {
                Did::Done(text, ok) => (text, ok),
                // 收尾由后台那个线程报
                Did::Going(text) => return (text, true),
            },
            Ok(a) => match &self.coord {
                Some(k) if Coord::has(&c.name) => k.call(&c.name, a, &self.stop),
                _ => (format!("[there is no tool called {}]", crate::cut(&c.name, 80)), false),
            },
        };
        let text = self.secrets.scrub(&text);
        self.host.step(Step::End { id: &id, text: &text, ok });
        (text, ok)
    }

    fn bash(&mut self, id: &str, args: &Value, shown: &Value) -> Did {
        let run = match Run::parse(args) {
            Ok(r) => r,
            Err(e) => return Did::Done(format!("[not run: {e}]"), false),
        };
        if !permit::allowed(&self.st.rules, &self.cfg.allow, &run.command) {
            let rule = Rule::of(&run.command);
            let choice = self.host.permit(&Permit {
                id,
                args: shown,
                always: self.secrets.scrub(&rule.say()),
            });
            match choice {
                // 问到一半叫停的，答了也不跑
                _ if self.stop.on() => return Did::Done("[not run: the turn was stopped]".into(), false),
                Some(Choice::Once) => {}
                Some(Choice::Always) => {
                    self.st.rules.push(rule);
                    self.save_state();
                }
                Some(Choice::No) | None => return Did::Done("[not run: the person declined this command]".into(), false),
            }
        }
        // 后台的命令可能马上就完：「在跑」先报，「完了」后报
        let gate = Arc::new(Mutex::new(()));
        let (host, own, after) = (self.host.clone(), id.to_string(), gate.clone());
        let _first = lock(&gate);
        let ended = Box::new(move |d: &bash::Done| {
            let _then = lock(&after);
            host.step(Step::End {
                id: &own,
                text: &d.text,
                ok: d.ok,
            });
        });
        match self.shell.run(&run, ended) {
            Ran::Done(d) => Did::Done(d.text, d.ok),
            Ran::Going(text) => {
                self.host.step(Step::Going { id, text: &text });
                Did::Going(text)
            }
        }
    }

    /// 问模型，一直到有回答。内容上的毛病在这里收拾：思考块不认就去掉、装不下就压缩、改过的上下文不收就退回。
    fn ask(&mut self, used: &mut Usage, partial: &mut String) -> Result<Reply, Halt> {
        let (mut stripped, mut compacted) = (false, false);
        loop {
            let f = match self.send(None, used, partial) {
                Ok(r) => {
                    self.ts.accepted();
                    return Ok(r);
                }
                Err(f) => f,
            };
            let again = match &f {
                Fail::Stopped => return Err(Halt::Cancelled),
                Fail::Thinking(_) if !stripped => {
                    stripped = true;
                    self.ts.strip() || self.undo(&f, stripped)
                }
                Fail::Overflow(_) if !compacted => {
                    compacted = true;
                    self.compact(used)? || self.undo(&f, stripped)
                }
                Fail::Thinking(_) | Fail::Overflow(_) | Fail::Rejected(_) => self.undo(&f, stripped),
                _ => false,
            };
            if !again {
                return Err(Halt::Failed(f.text().into()));
            }
            self.save()?;
        }
    }

    /// 模型改过的上下文对方不收：退回改之前的，告诉模型。
    fn undo(&mut self, f: &Fail, strip: bool) -> bool {
        if !self.ts.revert() {
            return false;
        }
        if strip {
            self.ts.strip();
        }
        let why = self.secrets.scrub(crate::cut(f.text(), 300));
        self.host.log(&format!("对方不收模型改过的上下文，退回改之前的：{why}"));
        self.ts.push(vec![Piece::Note(format!(
            "{NOTE} the model API rejected your edited transcript.json ({why}). The version before your edit is back in place; yours is in transcript.rejected.json"
        ))]);
        true
    }

    /// 发一次请求，限流、断线、令牌过期这些在这里重试。`aside` 是另外问的（写摘要），不给人看，也不带工具。
    fn send(&mut self, aside: Option<&[Value]>, used: &mut Usage, partial: &mut String) -> Result<Reply, Fail> {
        let route = self.route();
        let mut tries = 0;
        // 被拒了的订阅令牌，和换过一次没有
        let mut old: Option<String> = None;
        let mut renewed = false;
        loop {
            partial.clear();
            self.part += 1;
            let mut voice = Voice {
                host: &*self.host,
                secrets: &self.secrets,
                attempt: self.part,
                part: 0,
                held: vec![],
                said: partial,
            };
            let key = match self.keys.key_for(&route, &self.getenv, &self.http, &self.stop, old.as_deref()) {
                Ok(k) => Ok(k),
                Err(auth::Fail::Stopped) => return Err(Fail::Stopped),
                Err(auth::Fail::Need(s)) => return Err(Fail::Fatal(s)),
                Err(auth::Fail::Net(s)) => Err(Fail::Again(s, None)),
            };
            let r = key.and_then(|key| {
                let ask = Ask {
                    proto: route.proto,
                    base: &route.base,
                    key: &key,
                    model: &route.model,
                    system: if aside.is_some() { compact::SYSTEM } else { &self.system },
                    items: aside.unwrap_or(self.ts.items()),
                    tools: if aside.is_some() { &[] } else { &self.tools },
                    effort: route.effort.as_deref(),
                    max_out: route.max_out,
                    session: &self.id,
                    version: &route.version,
                    ask_usage: self.ask_usage,
                };
                let r = wire::call(&self.http, &ask, &self.stop, &mut |d| match d {
                    Delta::Text(n, t) if aside.is_none() => voice.text(n, t),
                    _ => self.host.active(),
                });
                voice.flush();
                r.map(|r| (r, matches!(key, Key::Plan(_)))).inspect_err(|f| {
                    if let (Fail::Auth(_), Key::Plan(t), None) = (f, &key, &old) {
                        old = Some(t.clone());
                    }
                })
            });
            let (text, told) = match r {
                Ok((reply, plan)) => {
                    let u = reply.usage;
                    used.add(&u);
                    self.st.total.add(&u);
                    // 订阅不按 token 收钱
                    if let Some(c) = u.cost_at(route.price).filter(|_| !plan) {
                        self.st.cost = Some(self.st.cost.unwrap_or(0.0) + c);
                    }
                    if aside.is_none() && u.input > 0 {
                        self.st.bytes = ((self.ts.size() + self.fixed) as f64 / u.input as f64).clamp(BYTES_OK.0, BYTES_OK.1);
                    }
                    return Ok(reply);
                }
                Err(Fail::NoUsage(_)) if self.ask_usage => {
                    self.ask_usage = false;
                    continue;
                }
                // 订阅的令牌刚被拒，换一个再来一次
                Err(Fail::Auth(_)) if old.is_some() && !renewed => {
                    renewed = true;
                    continue;
                }
                Err(Fail::Again(text, told)) => (text, told),
                Err(f) => return Err(f),
            };
            if tries >= TRIES {
                return Err(Fail::Fatal(format!("{text}（试了 {} 次）", tries + 1)));
            }
            if let Some(t) = told.filter(|t| *t > WAIT_TOLD) {
                return Err(Fail::Fatal(format!("{text}（对方要等 {} 秒）", t.as_secs())));
            }
            let base = (self.cfg.retry * 2u32.pow(tries)).min(WAIT_MAX).max(told.unwrap_or_default());
            // 错开一点：几个会话不一起撞上去
            let wait = base.mul_f64(1.0 + f64::from(crate::random(1)[0]) / 1024.0);
            self.host.log(&format!("{}，{:.1} 秒后再试", self.secrets.scrub(&text), wait.as_secs_f64()));
            self.host.active();
            tries += 1;
            if self.stop.sleep(wait) {
                return Err(Fail::Stopped);
            }
        }
    }

    fn maybe_compact(&mut self, used: &mut Usage) -> Result<(), Halt> {
        let size = self.ts.size();
        let full = self.cfg.compact_over(&self.route()).is_some_and(|over| self.tokens(size) >= over);
        if full && size > self.no_compact {
            self.compact(used)?;
        }
        Ok(())
    }

    /// 压一次。返回压下来没有；没压下来的原样不动。
    fn compact(&mut self, used: &mut Usage) -> Result<bool, Halt> {
        let (proto, size) = (self.ts.proto(), self.ts.size());
        self.no_compact = size + size / 10;
        let window = self.route().window.map_or(size, |w| (w as f64 * self.ratio()) as u64);
        let room = window.min(size) as usize;
        let Some(plan) = compact::plan(proto, self.ts.items(), room / 5, room / 2) else {
            return Ok(false);
        };
        let ask = wire::pieces::join(proto, vec![Piece::User(plan.text.clone())]);
        let reply = match self.send(Some(&ask), used, &mut String::new()) {
            Ok(r) => r,
            Err(Fail::Stopped) => return Err(Halt::Cancelled),
            Err(f) => {
                self.host.log(&format!("压缩没成，上下文没有动：{}", self.secrets.scrub(f.text())));
                return Ok(false);
            }
        };
        let said: Vec<String> = wire::pieces::split(proto, &reply.items)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| if let Piece::Said(t) = p { Some(t) } else { None })
            .collect();
        let archive = self.dir.join(format!("archive-{}.json", self.st.archives % ARCHIVES + 1));
        let new = plan.done(proto, &said.join("\n"), &archive.to_string_lossy());
        let len = |v: &[Value]| v.iter().map(|i| i.to_string().len() as u64 + 2).sum::<u64>();
        if said.iter().all(|s| s.trim().is_empty()) || len(&new) as f64 > size as f64 * WORTH {
            self.host.log("压缩出来的摘要是空的，或者没有小多少，上下文没有动");
            return Ok(false);
        }
        if let Err(e) = self.ts.archive(&archive) {
            self.host.log(&format!("原来的上下文没能另存，没有压缩：{e}"));
            return Ok(false);
        }
        self.st.archives += 1;
        self.ts.set(proto, new);
        self.save()?;
        self.no_compact = 0;
        self.host.context(self.tokens(size), self.tokens(self.ts.size()), false);
        Ok(true)
    }
}

enum Did {
    Done(String, bool),
    Going(String),
}

/// 回答的字先过一遍密钥再给人看。一把可能分在两截里来：像是开头的那几个字节先压着。
struct Voice<'a> {
    host: &'a dyn Host,
    secrets: &'a Secrets,
    /// 第几次请求，和它的第几段
    attempt: u64,
    part: usize,
    held: Vec<u8>,
    said: &'a mut String,
}

impl Voice<'_> {
    fn text(&mut self, part: usize, t: &str) {
        if part != self.part {
            self.flush();
            self.part = part;
        }
        self.held.extend_from_slice(t.as_bytes());
        let out = self.secrets.drain(&mut self.held, false);
        self.out(&out);
    }

    fn flush(&mut self) {
        let out = self.secrets.drain(&mut self.held, true);
        self.out(&out);
    }

    fn out(&mut self, b: &[u8]) {
        if !b.is_empty() {
            let t = String::from_utf8_lossy(b);
            self.said.push_str(&t);
            self.host.text(&format!("{}.{}", self.attempt, self.part), &t);
        }
    }
}

/// 找回原来的会话。外面那层错是一时读不了盘，里面那层是会话没了、坏了。
fn resume(root: &Path, id: &str) -> std::io::Result<Result<(State, Option<Transcript>), String>> {
    // 会话号拼进路径里：只认自己起的那种
    if !id
        .strip_prefix("fh-")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(Err("不是 freehand 的会话".into()));
    }
    let dir = root.join(id);
    let state = files::read_private(&dir.join("state.json"))?;
    Ok((|| {
        let b = state.ok_or("原来的会话不在了")?;
        let st = serde_json::from_slice(&b).ok().as_ref().and_then(State::from).ok_or("原来的会话的状态读不懂")?;
        let ts = Transcript::find(&dir)?;
        // 还没说过话的，没有上下文
        if ts.is_none() && st.rounds > 0 {
            return Err("原来的会话的上下文不在了".to_string());
        }
        Ok((st, ts))
    })())
}

fn halt(f: auth::Fail) -> Halt {
    match f {
        auth::Fail::Stopped => Halt::Cancelled,
        f => Halt::Failed(f.to_string()),
    }
}
