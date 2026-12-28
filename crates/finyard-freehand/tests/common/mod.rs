//! 起一个会话、接假的模型服务器，记下交给外面的每一样。
#![allow(dead_code)]
pub mod server;
use finyard_freehand::agent::{Agent, Choice, Host, How, Permit, Setup, Step, Stopped, TurnEnd};
use finyard_freehand::config::Config;
use finyard_freehand::stop::Stop;
use finyard_freehand::wire::Proto;
use finyard_freehand::{Alone, auth::Browse};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ALL: [Proto; 3] = [Proto::Responses, Proto::Chat, Proto::Anthropic];
/// 测试里的 API Key：哪里都不该看到它。
pub const KEY: &str = "sk-test-very-secret-key";

#[derive(Default)]
pub struct Seen {
    pub texts: Vec<(String, String)>,
    pub steps: Vec<String>,
    pub contexts: Vec<(u64, u64, bool)>,
    pub asked: Vec<(Value, String)>,
    pub logs: Vec<String>,
}

pub struct Out {
    pub seen: Mutex<Seen>,
    /// 问到时怎么答。`None` 是一直不答，等叫停
    pub choice: Mutex<Option<Choice>>,
    stop: Stop,
}

impl Host for Out {
    fn text(&self, part: &str, text: &str) {
        let mut s = self.seen.lock().unwrap();
        match s.texts.last_mut().filter(|t| t.0 == part) {
            Some(t) => t.1.push_str(text),
            None => s.texts.push((part.into(), text.into())),
        }
    }
    fn active(&self) {}
    fn step(&self, st: Step) {
        self.seen.lock().unwrap().steps.push(match st {
            Step::Start { id, name, args } => format!("start {id} {name} {args}"),
            Step::Going { id, text } => format!("going {id} {text}"),
            Step::End { id, text, ok } => format!("end {id} {ok} {text}"),
        });
    }
    fn context(&self, before: u64, after: u64, by_model: bool) {
        self.seen.lock().unwrap().contexts.push((before, after, by_model));
    }
    fn permit(&self, p: &Permit) -> Option<Choice> {
        self.seen.lock().unwrap().asked.push((p.args.clone(), p.always.clone()));
        let c = *self.choice.lock().unwrap();
        c.or_else(|| self.stop.wait(None, || None))
    }
    fn log(&self, line: &str) {
        eprintln!("[freehand] {line}");
        self.seen.lock().unwrap().logs.push(line.into());
    }
}

pub fn alone() -> Alone {
    static ONE: Mutex<()> = Mutex::new(());
    Arc::new(|f| {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        f();
    })
}

pub fn no_browser() -> Browse {
    Arc::new(|_| panic!("这里不该打开浏览器"))
}

/// 一个会话和它的目录。丢掉时收干净。
pub struct T {
    pub dir: PathBuf,
    pub cfg: Value,
    pub out: Arc<Out>,
    pub stop: Stop,
    pub browse: Browse,
    pub a: Option<Agent>,
    pub how: How,
}

impl Drop for T {
    fn drop(&mut self) {
        self.close();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 三种接口各一个模型，都指到 `url`，叫 `m-responses`、`m-chat`、`m-anthropic`。
pub fn models(url: &str) -> Value {
    let one = |p: Proto| {
        let base = if p == Proto::Anthropic { url.to_string() } else { format!("{url}/v1") };
        json!({"id": format!("m-{}", p.name()), "model": format!("real-{}", p.name()), "protocol": p.name(), "api_base": base,
            "api_key_env": "TEST_KEY", "context_window": 100_000, "price": {"input": 1.0, "cached": 0.1, "output": 10.0}})
    };
    ALL.iter().map(|p| one(*p)).collect()
}

pub fn id(p: Proto) -> String {
    format!("m-{}", p.name())
}

impl T {
    pub fn new(name: &str, url: &str, p: Proto) -> T {
        T::with(name, json!({"model": id(p), "models": models(url)}))
    }

    pub fn with(name: &str, cfg: Value) -> T {
        T::browsing(name, cfg, no_browser())
    }

    pub fn browsing(name: &str, cfg: Value, browse: Browse) -> T {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("fyf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let stop = Stop::default();
        let out = Arc::new(Out {
            seen: Mutex::default(),
            choice: Mutex::new(Some(Choice::Once)),
            stop: stop.clone(),
        });
        let mut t = T {
            dir,
            cfg,
            out,
            stop,
            browse,
            a: None,
            how: How::New,
        };
        t.open(None).unwrap();
        t
    }

    pub fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// 起（或者重起）会话。返回没换成模型的原因。
    pub fn open(&mut self, session: Option<&str>) -> Result<Option<String>, String> {
        self.close();
        std::fs::create_dir_all(self.home()).unwrap();
        std::fs::write(self.home().join("config.json"), self.cfg.to_string()).unwrap();
        let mut cfg = Config::load(&self.home(), &|_| None).unwrap();
        cfg.retry = Duration::from_millis(5);
        let (a, how, model_err) = Agent::open(Setup {
            cfg,
            cwd: self.dir.join("work"),
            // OTHER：只有 `api_keys.json` 里提到它时才算钥匙
            env: vec![("PATH".into(), "/usr/bin:/bin".into()), ("OTHER".into(), "value-in-env".into())],
            session: session.map(str::to_string),
            give_up: false,
            model: None,
            coord: None,
            alone: alone(),
            browse: self.browse.clone(),
            host: self.out.clone(),
            stop: self.stop.clone(),
            getenv: |k| (k == "TEST_KEY").then(|| KEY.into()),
        })?;
        (self.a, self.how) = (Some(a), how);
        Ok(model_err)
    }

    pub fn close(&mut self) {
        if let Some(a) = self.a.take() {
            a.close(Instant::now() + Duration::from_secs(5));
        }
    }

    pub fn agent(&mut self) -> &mut Agent {
        self.a.as_mut().unwrap()
    }

    pub fn turn(&mut self, text: &str) -> TurnEnd {
        self.stop.clear();
        self.agent().turn(text)
    }

    /// 说一句，做完了。
    pub fn ok(&mut self, text: &str) -> TurnEnd {
        let e = self.turn(text);
        assert_eq!(e.stopped, Stopped::Done);
        e
    }

    pub fn failed(&mut self, text: &str) -> String {
        match self.turn(text).stopped {
            Stopped::Failed(why) => why,
            s => panic!("该没做成的：{s:?}"),
        }
    }

    pub fn session(&self) -> PathBuf {
        self.home().join("sessions").join(self.a.as_ref().unwrap().id())
    }

    pub fn transcript(&self) -> PathBuf {
        self.session().join("transcript.json")
    }

    pub fn seen<R>(&self, f: impl FnOnce(&mut Seen) -> R) -> R {
        f(&mut self.out.seen.lock().unwrap())
    }

    pub fn said(&self) -> Vec<String> {
        self.seen(|s| s.texts.iter().map(|t| t.1.clone()).collect())
    }

    pub fn choose(&self, c: Option<Choice>) {
        *self.out.choice.lock().unwrap() = c;
    }
}

pub fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// 请求正文里的对话那一段。
pub fn talk(p: Proto, body: &Value) -> Vec<Value> {
    body[if p == Proto::Responses { "input" } else { "messages" }].as_array().unwrap().clone()
}

/// 这个目录下哪些文件里有这段字。
pub fn files_with(dir: &Path, pat: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_with(&p, pat));
        } else if std::fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(pat)) {
            out.push(p);
        }
    }
    out
}

/// 等文件里有了一整行。
pub fn wait_file(p: &Path) -> String {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match std::fs::read_to_string(p) {
            Ok(s) if s.ends_with('\n') => return s.trim().to_string(),
            _ if Instant::now() > end => panic!("没等到 {}", p.display()),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

pub fn gone(pid: i32) -> bool {
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if finyard_core::reap::uniq(pid).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}
