//! 协调工具：直接连主程序的代理通道，不另起 `finyard-mcp`。
//!
//! 工具表就是核心那一张，正好 6 个，没有批准、回答类的。令牌只在这里用，不进环境变量、不进上下文、不进日志。
use crate::redact::Secrets;
use crate::stop::Stop;
use crate::wire::Tool;
use finyard_core::coord::listen::{REQUEST_MAX, SCHEME};
use finyard_core::coord::tools;
use finyard_plugin::agent::CoordEnv;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 等主程序回包。比主程序那边办事的 10 秒长。
const WAIT: Duration = Duration::from_secs(15);

pub struct Coord {
    path: Option<PathBuf>,
    token: String,
}

impl Coord {
    pub fn new(env: &CoordEnv, secrets: &Secrets) -> Coord {
        secrets.add(&env.token);
        Coord {
            // 端点只认 `unix:<绝对路径>`
            path: env.endpoint.strip_prefix(SCHEME).map(PathBuf::from).filter(|p| p.is_absolute()),
            token: env.token.clone(),
        }
    }

    pub fn has(name: &str) -> bool {
        tools::find(name).is_some()
    }

    pub fn tools() -> Vec<Tool> {
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        tools::listing()
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| Tool {
                name: text(&t["name"]),
                about: text(&t["description"]),
                schema: t["inputSchema"].clone(),
            })
            .collect()
    }

    /// 调一个。返回给模型看的字和成没成。
    pub fn call(&self, name: &str, args: &Value, stop: &Stop) -> (String, bool) {
        let fail = |code: &str, text: String| (json!({"error": {"code": code, "text": text}}).to_string(), false);
        // 先在这里核对一遍，缺的、错的一次说全；主程序那边再核对一遍
        if let Err(e) = tools::check(name, args) {
            return (json!({ "error": e }).to_string(), false);
        }
        match self.ask(name, args, stop) {
            Ok(mut v) => match v["err"].take() {
                Value::Null => (v["ok"].take().to_string(), true),
                e => (json!({ "error": e }).to_string(), false),
            },
            Err(_) if stop.on() => fail("cancelled", "停下了，不知道办了没有".into()),
            Err(e) => fail("unreachable", format!("连不上主程序：{e}")),
        }
    }

    fn ask(&self, name: &str, args: &Value, stop: &Stop) -> io::Result<Value> {
        let path = self.path.as_ref().ok_or_else(|| io::Error::other("端点看不懂"))?;
        let mut s = UnixStream::connect(path)?;
        s.set_write_timeout(Some(WAIT))?;
        // 隔一会儿醒一下，看有没有叫停
        s.set_read_timeout(Some(Duration::from_millis(100)))?;
        s.write_all(format!("{}\n", json!({"token": self.token, "tool": name, "args": args})).as_bytes())?;
        let end = Instant::now() + WAIT;
        let mut r = BufReader::new(&s).take(REQUEST_MAX);
        let mut line = vec![];
        while !line.ends_with(b"\n") {
            match r.read_until(b'\n', &mut line) {
                Ok(_) if line.ends_with(b"\n") => {}
                Ok(_) => return Err(io::Error::other("没回完就断了，不知道办了没有")),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                    if stop.on() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if Instant::now() > end {
                        return Err(io::Error::other("太久没有回，不知道办了没有"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        serde_json::from_slice(&line).map_err(|_| io::Error::other("回了看不懂的"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn server(reply: &'static str) -> (Coord, std::thread::JoinHandle<Value>) {
        let p = std::env::temp_dir().join(format!("fyf-coord-{}-{}.sock", std::process::id(), crate::random_hex(4)));
        let l = UnixListener::bind(&p).unwrap();
        let env = CoordEnv {
            token: "tok-0123456789".into(),
            endpoint: format!("unix:{}", p.display()),
        };
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            // 连上了就用不着这个文件了：测试可能不等这个线程
            let _ = std::fs::remove_file(p);
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            (&s).write_all(reply.as_bytes()).unwrap();
            if reply.is_empty() {
                std::thread::sleep(Duration::from_secs(2));
            }
            serde_json::from_str(&line).unwrap()
        });
        (Coord::new(&env, &Secrets::default()), h)
    }

    #[test]
    fn exactly_six_and_none_can_answer() {
        let names: Vec<String> = Coord::tools().into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["assign", "report_result", "report_progress", "ask", "escalate", "request_approval"]);
        for n in ["approve", "answer", "resolve", "permit", "bash", ""] {
            assert!(!Coord::has(n), "{n}");
        }
    }

    #[test]
    fn talks_to_the_socket() {
        let (c, h) = server("{\"ok\":{\"id\":\"t1\"}}\n");
        let args = json!({"question": "?"});
        assert_eq!(c.call("ask", &args, &Stop::default()), (r#"{"id":"t1"}"#.to_string(), true));
        assert_eq!(h.join().unwrap(), json!({"token": "tok-0123456789", "tool": "ask", "args": args}));
        let (c, _h) = server("{\"err\":{\"code\":\"denied\",\"text\":\"x\"}}\n");
        let (t, ok) = c.call("ask", &args, &Stop::default());
        assert!(!ok && t.contains("denied"));
        let (c, _h) = server("{\"ok\":");
        assert!(c.call("ask", &args, &Stop::default()).0.contains("unreachable"));
        // 参数不对：不去连
        let (t, ok) = c.call("ask", &json!({}), &Stop::default());
        assert!(!ok && t.contains("question"), "{t}");
        // 叫停马上回
        let (c, _h) = server("");
        let stop = Stop::default();
        let s2 = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s2.set();
        });
        let t = Instant::now();
        assert!(c.call("ask", &args, &stop).0.contains("cancelled"));
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
