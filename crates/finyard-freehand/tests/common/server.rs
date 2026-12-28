//! 本机的假服务器：按写好的台词回 HTTP、SSE，记下收到的每个请求。`finyard-acp` 的测试也用它。
#![allow(dead_code)]
use finyard_freehand::wire::Proto;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 收到的一个请求。
#[derive(Debug, Clone)]
pub struct Got {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Got {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("请求不是 JSON：{}", self.body))
    }
}

/// 怎么回一个请求。
#[derive(Clone)]
pub enum Act {
    /// 200，流式，发完就关
    Sse(String),
    /// 200，流式，发完不关、也不再说话，直到对方断开
    Hang(String),
    /// 状态、另外的头、正文
    Http(u16, Vec<(&'static str, String)>, String),
}

pub fn fail(status: u16, message: &str) -> Act {
    Act::Http(status, vec![], json!({"error": {"message": message}}).to_string())
}

pub fn code(status: u16, code: &str) -> Act {
    Act::Http(status, vec![], json!({"error": {"message": code, "code": code}}).to_string())
}

type Handler = dyn Fn(&Got) -> Act + Send + Sync;

pub struct Server {
    pub url: String,
    got: Arc<Mutex<Vec<Got>>>,
    script: Arc<Mutex<VecDeque<Act>>>,
    quit: Arc<AtomicBool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

fn read_request(s: &mut TcpStream) -> Option<Got> {
    let (mut b, mut chunk) = (vec![], [0u8; 16 * 1024]);
    loop {
        if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&b[..i]).into_owned();
            let mut lines = head.lines();
            let mut first = lines.next()?.split(' ');
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':').map(|(k, v)| (k.to_string(), v.trim().to_string())))
                .collect();
            let mut g = Got {
                method: first.next()?.into(),
                path: first.next()?.into(),
                headers,
                body: String::new(),
            };
            let len: usize = g.header("content-length").map_or(0, |v| v.parse().unwrap());
            if b.len() >= i + 4 + len {
                g.body = String::from_utf8(b[i + 4..i + 4 + len].to_vec()).unwrap();
                return Some(g);
            }
        }
        match s.read(&mut chunk) {
            // TLS 握手的开头：这里不会，断开
            Ok(n) if n > 0 && b.is_empty() && chunk[0] == 0x16 => return None,
            Ok(n) if n > 0 => b.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}

fn respond(s: &mut TcpStream, a: Act) {
    const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
    let _ = match a {
        // 一小截一小截地发：收的那头要自己拼
        Act::Sse(t) => s
            .write_all(HEAD.as_bytes())
            .and_then(|()| t.as_bytes().chunks(700).try_for_each(|c| s.write_all(c))),
        Act::Hang(t) => {
            let _ = s.write_all(HEAD.as_bytes()).and_then(|()| s.write_all(t.as_bytes()));
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            s.read(&mut [0u8]).map(drop)
        }
        Act::Http(status, headers, body) => {
            let mut more: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            if !headers.iter().any(|h| h.0 == "Content-Type") {
                more += "Content-Type: application/json\r\n";
            }
            s.write_all(format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{more}\r\n{body}", body.len()).as_bytes())
        }
    };
}

impl Server {
    /// 一个请求一句台词，按先后；台词说完了还来请求，回 418。
    pub fn script(acts: Vec<Act>) -> Server {
        let script = Arc::new(Mutex::new(VecDeque::from(acts)));
        let s2 = script.clone();
        Server::start(script, move |_| {
            s2.lock().unwrap().pop_front().unwrap_or_else(|| Act::Http(418, vec![], "台词说完了".into()))
        })
    }

    pub fn handler(f: impl Fn(&Got) -> Act + Send + Sync + 'static) -> Server {
        Server::start(Arc::default(), f)
    }

    fn start(script: Arc<Mutex<VecDeque<Act>>>, f: impl Fn(&Got) -> Act + Send + Sync + 'static) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let (got, quit, f): (Arc<Mutex<Vec<Got>>>, Arc<AtomicBool>, Arc<Handler>) = (Arc::default(), Arc::default(), Arc::new(f));
        let (g2, q2) = (got.clone(), quit.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                if q2.load(Ordering::SeqCst) {
                    return;
                }
                let (Ok(mut s), g, f) = (s, g2.clone(), f.clone()) else { return };
                std::thread::spawn(move || {
                    let Some(r) = read_request(&mut s) else { return };
                    g.lock().unwrap().push(r.clone());
                    let a = f(&r);
                    respond(&mut s, a);
                });
            }
        });
        Server { url, got, script, quit }
    }

    pub fn add(&self, acts: impl IntoIterator<Item = Act>) {
        self.script.lock().unwrap().extend(acts);
    }

    /// 台词里的一段字换成别的（写台词时还不知道的路径）。
    pub fn rewrite(&self, from: &str, to: &str) {
        for a in self.script.lock().unwrap().iter_mut() {
            if let Act::Sse(t) = a {
                *t = t.replace(from, to);
            }
        }
    }

    pub fn got(&self) -> Vec<Got> {
        self.got.lock().unwrap().clone()
    }

    /// 第 `n` 个请求的正文。
    pub fn body(&self, n: usize) -> Value {
        self.got()[n].json()
    }

    pub fn wait(&self, n: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.got.lock().unwrap().len() < n {
            assert!(Instant::now() < end, "没等到第 {n} 个请求");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// 从中间切成两半，不切在一个字中间。
fn halves(s: &str) -> [&str; 2] {
    let i = s.char_indices().nth(s.chars().count() / 2).map_or(0, |x| x.0);
    [&s[..i], &s[i..]]
}

/// 各家流式回答的样子。
pub fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: x\ndata: {e}\n\n")).collect()
}

/// 一次回答：想一想、说几个字、调几个工具（编号，名字，参数）。用量都是输入 1000（其中缓存 800）、输出 50。
pub fn reply(p: Proto, said: &str, calls: &[(&str, &str, Value)]) -> String {
    match p {
        Proto::Responses => {
            let mut e = vec![json!({"type": "response.created", "response": {"id": "r"}})];
            let done = |item: Value| json!({"type": "response.output_item.done", "item": item});
            e.push(done(
                json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "PRIVATE-responses"}),
            ));
            if !said.is_empty() {
                e.extend(halves(said).map(|t| json!({"type": "response.output_text.delta", "item_id": "m1", "delta": t})));
                e.push(done(
                    json!({"type": "message", "id": "m1", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": said, "annotations": []}]}),
                ));
            }
            for (id, name, args) in calls {
                e.push(done(
                    json!({"type": "function_call", "id": "fc_1", "status": "completed", "call_id": id, "name": name, "arguments": args.to_string()}),
                ));
            }
            e.push(json!({"type": "response.completed", "response": {"id": "r", "output": [],
                "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 800}, "output_tokens": 50}}}));
            sse(&e)
        }
        Proto::Chat => {
            let d = |delta: Value| json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
            let mut e = vec![d(json!({"role": "assistant", "content": ""})), d(json!({"reasoning_content": "PRIVATE-chat"}))];
            e.extend(halves(said).iter().filter(|t| !t.is_empty()).map(|t| d(json!({ "content": t }))));
            for (i, (id, name, args)) in calls.iter().enumerate() {
                let args = args.to_string();
                let [a, b] = halves(&args);
                e.push(d(
                    json!({"tool_calls": [{"index": i, "id": id, "type": "function", "function": {"name": name, "arguments": a}}]}),
                ));
                e.push(d(json!({"tool_calls": [{"index": i, "function": {"arguments": b}}]})));
            }
            let why = if calls.is_empty() { "stop" } else { "tool_calls" };
            e.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": why}]}));
            e.push(json!({"choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 50, "prompt_tokens_details": {"cached_tokens": 800}}}));
            sse(&e) + "data: [DONE]\n\n"
        }
        Proto::Anthropic => {
            let mut e = vec![json!({"type": "message_start", "message": {"usage": {"input_tokens": 200, "cache_read_input_tokens": 800, "output_tokens": 1}}})];
            let mut n = 0;
            let mut block = |start: Value, deltas: Vec<Value>| {
                e.push(json!({"type": "content_block_start", "index": n, "content_block": start}));
                e.extend(deltas.into_iter().map(|d| json!({"type": "content_block_delta", "index": n, "delta": d})));
                e.push(json!({"type": "content_block_stop", "index": n}));
                n += 1;
            };
            block(
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": "hm"}),
                    json!({"type": "signature_delta", "signature": "PRIVATE-anthropic"}),
                ],
            );
            if !said.is_empty() {
                block(
                    json!({"type": "text", "text": ""}),
                    halves(said).iter().map(|t| json!({"type": "text_delta", "text": t})).collect(),
                );
            }
            for (id, name, args) in calls {
                let args = args.to_string();
                let [a, b] = halves(&args);
                block(
                    json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                    [a, b].iter().map(|t| json!({"type": "input_json_delta", "partial_json": t})).collect(),
                );
            }
            let why = if calls.is_empty() { "end_turn" } else { "tool_use" };
            e.push(json!({"type": "message_delta", "delta": {"stop_reason": why}, "usage": {"output_tokens": 50}}));
            e.push(json!({"type": "message_stop"}));
            sse(&e)
        }
    }
}

pub fn say(p: Proto, said: &str) -> Act {
    Act::Sse(reply(p, said, &[]))
}

/// 调一次 `bash`。
pub fn run(p: Proto, id: &str, args: Value) -> Act {
    Act::Sse(reply(p, "", &[(id, "bash", args)]))
}
