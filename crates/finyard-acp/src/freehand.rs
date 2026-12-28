//! `freehand`：就在本插件里跑的后端（核心是 `finyard-freehand`）。没有代理进程，不用另装东西。
//!
//! 一个会话一个线程。引擎调的方法都不等：说一句是往线程里送，打断、停是扳开关；回答、工具、权限从那个线程、
//! 后台命令的线程上经 [`Emit`] 交回来。协调工具直接连核心的套接字，不经 `finyard-mcp`，名字和别的代理报的一样，
//! 引擎才认得出「交办出去了」「交回了」。
use crate::acp::{COORD_NAME, mcp_name};
use crate::driver::*;
use crate::items::{PERMIT_IN, TOOL_IN, TOOL_OUT, cut_bytes, one_line, shown_json};
use crate::proc;
use finyard_freehand::Alone;
use finyard_freehand::agent::{self, Agent, Choice, Host, Permit, Setup, Step, Switch};
use finyard_freehand::auth;
use finyard_freehand::bash::{self, Watcher};
use finyard_freehand::config::Config;
use finyard_freehand::coord::Coord;
use finyard_freehand::meter::short;
use finyard_freehand::redact::Secrets;
use finyard_freehand::stop::Stop;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const NAME: &str = "freehand";
/// 插件的数据目录：引擎起它时放在 [`Open::env`] 里。设置、钥匙、会话都在它下面的 `freehand/`。
pub const DATA_DIR: &str = "FINYARD_DATA_DIR";
/// 模型列表最多报这么多个（`info` 事件要装得下）。
const MODELS_MAX: usize = 100;
/// 待处理的卡片上，命令最多显示这么多个字。
const CARD_CHARS: usize = 1700;
/// 想事情的时候隔这么久报一次「在动」。
const STIR: Duration = Duration::from_secs(1);

pub fn open(o: Open) -> Result<Box<dyn Driver>, String> {
    let data = o.env.iter().find(|(k, _)| k == DATA_DIR).map(|(_, v)| PathBuf::from(v));
    let home = data.ok_or("不知道插件的数据目录在哪")?.join(NAME);
    let sh = Arc::new(Shared {
        who: o.who.clone(),
        log: o.log.clone(),
        emit: o.emit.clone(),
        stop: Stop::default(),
        st: Mutex::default(),
        going: Mutex::default(),
    });
    let (tx, rx) = mpsc::channel();
    let (sh2, waits) = (sh.clone(), o.waits);
    (o.log)(&format!("启动 {}：在插件里跑，设置和会话在 {}", o.who, home.display()));
    std::thread::Builder::new()
        .name("finyard-freehand".into())
        .spawn(move || run(o, home, sh2, rx))
        .map_err(|e| format!("起不了线程：{e}"))?;
    Ok(Box::new(Freehand { sh, tx: Some(tx), waits }))
}

struct Freehand {
    sh: Arc<Shared>,
    /// 丢掉它，那个线程做完手上的就收
    tx: Option<Sender<String>>,
    waits: Waits,
}

#[derive(Default)]
struct St {
    /// 在等人答的权限：（号，答了什么）。命令一条一条跑，同时只有一张
    ask: Option<(u64, Option<Pick>)>,
    asks: u64,
    /// 给人看的「上下文变小了」编到第几条
    notes: u64,
    switch: Option<Switch>,
    watch: Option<Watcher>,
    secrets: Secrets,
    stirred: Option<Instant>,
    /// 最迟什么时候收完
    end: Option<Instant>,
}

/// 引擎线程、会话线程、后台命令的线程都用。拿着 `st` 时不发事件：发事件可能要等引擎，引擎可能正在等它。
struct Shared {
    who: String,
    log: Log,
    emit: Emit,
    stop: Stop,
    st: Mutex<St>,
    /// 还没完的工具，报「新开」时的样子。改它和发那一条事件要连着做，所以拿着它发：不然「完了」刚发出去，
    /// 又被别的线程手里旧的「在跑」盖掉。引擎线程不碰它，在这里等引擎不会互相等住
    going: Mutex<BTreeMap<String, ToolUp>>,
}

impl Shared {
    fn st(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn going(&self) -> MutexGuard<'_, BTreeMap<String, ToolUp>> {
        self.going.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tool(&self, up: ToolUp) {
        let len = |x: &Option<(String, bool)>| x.as_ref().map_or(0, |x| x.0.len());
        let size = 1 + len(&up.input) + len(&up.output);
        (self.emit)(Event::Tool(up), size);
    }

    /// 还在后台跑着的再报一次。
    fn again(&self) {
        let going = self.going();
        going.values().for_each(|up| self.tool(up.clone()));
    }
}

/// 线程不管怎么没的（包括崩了），最后都说一声「没了」，不然引擎一直等。
struct Gone(Arc<Shared>);

impl Drop for Gone {
    fn drop(&mut self) {
        let why = if std::thread::panicking() {
            "出错停了，看插件的日志"
        } else {
            "停了"
        };
        (self.0.emit)(Event::Gone(why.into()), 0);
    }
}

fn run(o: Open, home: PathBuf, sh: Arc<Shared>, rx: Receiver<String>) {
    let _gone = Gone(sh.clone());
    let alone: Alone = Arc::new(|f| proc::alone(f));
    let getenv = |k: &str| std::env::var(k).ok();
    let opened = Config::load(&home, &getenv).and_then(|cfg| {
        Agent::open(Setup {
            cfg,
            cwd: o.cwd.clone(),
            env: o.env.clone(),
            session: o.session.clone(),
            give_up: o.give_up,
            model: o.model.clone(),
            coord: o.coord.as_ref().map(|m| m.env.clone()),
            browse: auth::system_browser(alone.clone()),
            alone,
            host: sh.clone(),
            stop: sh.stop.clone(),
            getenv,
        })
    });
    let (mut a, how, model_err) = match opened {
        Ok(x) => x,
        Err(e) => return (sh.emit)(Event::StartFailed(format!("{} 起不来：{e}", o.title)), 0),
    };
    {
        let mut st = sh.st();
        (st.switch, st.watch, st.secrets) = (Some(a.switch()), Some(a.watcher()), a.secrets());
    }
    let model = |r: &finyard_freehand::config::Route| Model {
        value: r.id.clone(),
        name: r.name.clone(),
        description: r.about(),
    };
    let ready = Ready {
        session: a.id().into(),
        how: match how {
            agent::How::New => How::New,
            agent::How::Resumed => How::Resumed,
            agent::How::Lost(why) => How::Lost(why),
        },
        version: env!("CARGO_PKG_VERSION").into(),
        models: a.routes().iter().filter(|r| r.id.len() <= 200).take(MODELS_MAX).map(model).collect(),
        model: a.model().into(),
        model_err,
    };
    (sh.emit)(Event::Ready(ready), 0);
    // 送话的那一头丢了（要停了）就出来
    while let Ok(text) = rx.recv() {
        let e = a.turn(&text);
        let failed = !matches!(e.stopped, agent::Stopped::Done);
        let end = TurnEnd {
            stopped: match e.stopped {
                agent::Stopped::Done => Stopped::Done,
                agent::Stopped::Cancelled => Stopped::Cancelled,
                agent::Stopped::Failed(why) => Stopped::Failed(why),
            },
            tokens: Some((e.usage.input, e.usage.output)),
            cost_usd: e.cost,
        };
        (sh.emit)(Event::TurnEnd(end), 1);
        // 没做完的一轮，引擎把还没收尾的工具都当成断了。后台的还在跑：再报一次，不然会话会被当成闲着停掉
        if failed {
            sh.again();
        }
    }
    let end = sh.st().end.unwrap_or_else(|| Instant::now() + o.waits.term);
    let ran = a.close(end);
    // 隔了几层又脱离出去的，只有主程序跟得住
    if let Some(reap) = &o.reap {
        ran.into_iter().filter(|r| r.1 != 0).for_each(|(pid, uid)| reap(pid, uid));
    }
}

impl Driver for Freehand {
    fn start_turn(&mut self, text: &str) -> Result<(), String> {
        let gone = || "它在停".to_string();
        let tx = self.tx.as_ref().ok_or_else(gone)?;
        // 在这里清，不在那个线程里清：之后来的打断不会被清掉
        self.sh.stop.clear();
        tx.send(text.into()).map_err(|_| gone())
    }

    fn cancel(&mut self) {
        self.sh.stop.set();
    }

    fn reply_permission(&mut self, key: &str, pick: Pick) -> Result<(), Err> {
        {
            let mut st = self.sh.st();
            let ask = st.ask.as_mut().filter(|a| a.0.to_string() == key && a.1.is_none());
            ask.ok_or_else(|| err("gone", "这张卡已经撤了"))?.1 = Some(pick);
        }
        self.sh.stop.wake();
        Ok(())
    }

    fn set_model(&mut self, model: &str) -> Result<(), Err> {
        let switch = self.sh.st().switch.clone().ok_or_else(|| err("broken", "还没起来"))?;
        switch.set(model).map_err(|e| err("bad_args", e))?;
        // 从引擎线程上发：不占字节，不会等
        (self.sh.emit)(Event::ModelSet(Ok(model.into())), 0);
        Ok(())
    }

    fn shutdown(&mut self, how: Halt) {
        let wait = match how {
            Halt::Gentle => self.waits.stdin + self.waits.term,
            Halt::Now => self.waits.term,
            // 核心两秒后强杀，等不完的由守着那一组的小进程收
            Halt::Bye => self.waits.bye + Duration::from_millis(600),
        };
        {
            let mut st = self.sh.st();
            let end = Instant::now() + wait;
            st.end = Some(st.end.map_or(end, |e| e.min(end)));
        }
        self.tx = None;
        self.sh.stop.set();
    }

    fn working_since(&self, unix_us: u64) -> bool {
        self.sh.st().watch.as_ref().is_some_and(|w| w.since(unix_us))
    }
}

impl Drop for Freehand {
    fn drop(&mut self) {
        self.shutdown(Halt::Now);
    }
}

/// 留末尾：出错的原因、退出码都在后面。
fn tail(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.into(), false);
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    (s[i..].into(), true)
}

/// 一个工具调用在对话里叫什么、一行怎么说。
fn title(name: &str, args: &Value) -> (String, String) {
    let long = |s: &str| one_line(s, 190);
    if name == bash::NAME {
        let how = if args["detach"] == true { "后台跑" } else { "跑" };
        return ("Bash".into(), format!("{how} {}", long(args["command"].as_str().unwrap_or(""))));
    }
    if Coord::has(name) {
        return (mcp_name(COORD_NAME, name), format!("{COORD_NAME}: {name}"));
    }
    (long(name), long(name))
}

impl Host for Shared {
    fn text(&self, part: &str, text: &str) {
        let ev = Event::Text {
            msg: Some(part.into()),
            text: text.into(),
        };
        (self.emit)(ev, text.len() + 1);
    }

    fn active(&self) {
        {
            let mut st = self.st();
            if st.stirred.is_some_and(|t| t.elapsed() < STIR) {
                return;
            }
            st.stirred = Some(Instant::now());
        }
        (self.emit)(Event::Active, 1);
    }

    fn step(&self, s: Step) {
        let mut going = self.going();
        let up = match s {
            Step::Start { id, name, args } => {
                let (name, summary) = title(name, args);
                let up = ToolUp {
                    id: id.into(),
                    new: true,
                    name: Some(name),
                    summary: Some(summary),
                    input: Some(shown_json(args, TOOL_IN)),
                    output: None,
                    state: Some(ToolState::Running),
                };
                going.insert(id.into(), up.clone());
                up
            }
            Step::Going { id, text } => ToolUp {
                id: id.into(),
                output: Some(tail(text, TOOL_OUT)),
                state: Some(ToolState::Running),
                ..ToolUp::default()
            },
            Step::End { id, text, ok } => {
                going.remove(id);
                ToolUp {
                    id: id.into(),
                    output: Some(tail(text, TOOL_OUT)),
                    state: Some(if ok { ToolState::Done } else { ToolState::Failed }),
                    ..ToolUp::default()
                }
            }
        };
        self.tool(up);
    }

    fn context(&self, before: u64, after: u64, by_model: bool) {
        let n = {
            let mut st = self.st();
            st.notes += 1;
            st.notes
        };
        let what = if by_model {
            "模型改了自己的上下文"
        } else {
            "上下文快满了，前面的换成了摘要"
        };
        self.tool(ToolUp {
            id: format!("context-{n}"),
            new: true,
            name: Some("Context".into()),
            summary: Some(format!("{what}：{} → {} token", short(before), short(after))),
            state: Some(ToolState::Done),
            ..ToolUp::default()
        });
    }

    fn permit(&self, p: &Permit) -> Option<Choice> {
        let key = {
            let mut st = self.st();
            st.asks += 1;
            st.ask = Some((st.asks, None));
            st.asks
        };
        let input = shown_json(p.args, PERMIT_IN);
        let chars = p.args.to_string().chars().count();
        let ask = Ask {
            key: key.to_string(),
            tool: p.id.into(),
            name: None,
            // 显示不全的要说：人点的是「允许」，允许的是整条
            summary: (chars > CARD_CHARS).then(|| {
                let (_, s) = title(bash::NAME, p.args);
                format!("{}（整条 {chars} 个字，卡片上显示不全）", one_line(&s, 150))
            }),
            input: Some(input),
            picks: vec![Pick::Once, Pick::Always, Pick::No],
            always: Some(cut_bytes(&p.always, 1000).0.into()),
        };
        let size = 1 + ask.input.as_ref().map_or(0, |i| i.0.len());
        (self.emit)(Event::Ask(ask), size);
        let pick = self.stop.wait(None, || self.st().ask.and_then(|a| a.1));
        self.st().ask = None;
        Some(match pick? {
            Pick::Once => Choice::Once,
            Pick::Always => Choice::Always,
            Pick::No => Choice::No,
        })
    }

    fn log(&self, line: &str) {
        let line = self.st().secrets.scrub(line);
        (self.log)(&format!("{}：{line}", self.who));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::OnceLock;

    /// 再报「还在跑」的当口，后台的正好完了：最后说的一定是「完了」，不然引擎一直当它在跑，会话停不下来。
    #[test]
    fn a_job_that_ends_while_being_reported_again_stays_ended() {
        let sh: Arc<OnceLock<Arc<Shared>>> = Arc::default();
        let (seen, ends) = (Arc::<Mutex<Vec<(String, ToolState)>>>::default(), Arc::<Mutex<Vec<_>>>::default());
        let (sh2, seen2, ends2) = (sh.clone(), seen.clone(), ends.clone());
        let emit: Emit = Arc::new(move |e, _| {
            let Event::Tool(up) = e else { return };
            let first = seen2.lock().unwrap().len() == 2;
            seen2.lock().unwrap().push((up.id, up.state.unwrap()));
            // 前两条是开头报的。第三条是再报的头一条：这时两个都完了，引擎又正忙，这一条迟迟交不掉
            if first {
                for id in ["a", "b"] {
                    let sh = sh2.get().unwrap().clone();
                    ends2
                        .lock()
                        .unwrap()
                        .push(std::thread::spawn(move || sh.step(Step::End { id, text: "", ok: true })));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let shared = Arc::new(Shared {
            who: String::new(),
            log: Arc::new(|_| {}),
            emit,
            stop: Stop::default(),
            st: Mutex::default(),
            going: Mutex::default(),
        });
        let _ = sh.set(shared.clone());
        for id in ["a", "b"] {
            shared.step(Step::Start {
                id,
                name: bash::NAME,
                args: &json!({"command": "x"}),
            });
        }
        shared.again();
        let ends: Vec<_> = std::mem::take(&mut *ends.lock().unwrap());
        ends.into_iter().for_each(|h| h.join().unwrap());
        let seen = seen.lock().unwrap();
        for id in ["a", "b"] {
            assert_eq!(seen.iter().rfind(|x| x.0 == id).unwrap().1, ToolState::Done, "{id}：{seen:?}");
        }
    }
}
