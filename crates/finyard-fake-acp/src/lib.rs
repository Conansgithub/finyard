//! 测试用的 ACP 客户端：起一个 `fake-acp`（或任何讲 ACP 的程序），发请求、等消息。
//!
//! `fake-acp` 认哪些指令、哪些参数，见 `src/main.rs` 开头。别的 crate 的测试把本 crate 写进
//! `[dev-dependencies]`，用 [`find_bin`] 找到编好的 `fake-acp`（先 `cargo build -p finyard-fake-acp`）。
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// 找编好的 `fake-acp`：先看环境变量 `FAKE_ACP_BIN`，再从当前测试程序所在的目录往上找六层。
pub fn find_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FAKE_ACP_BIN").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(1).take(6).map(|d| d.join("fake-acp")).find(|p| p.is_file())
}

/// 一个起着的代理进程，和它发来的消息。丢掉时强杀进程。
pub struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next: u64,
    /// 等别的消息时顺手收下的（没被 [`Client::wait_for`] 认领的），按到达的先后
    pub seen: Vec<Value>,
}

impl Client {
    /// 起 `exe`。标准错误直接透出来（测试失败时看得到）。
    pub fn spawn(exe: &Path, args: &[&str], envs: &[(&str, &str)]) -> std::io::Result<Client> {
        let mut c = Command::new(exe);
        c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("FAKE_ACP_")) {
                c.env_remove(k);
            }
        }
        c.envs(envs.iter().copied());
        let mut child = c.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("要了管道");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                // 不是 JSON 的行也交上去：测试要看得到
                let v = serde_json::from_str(&line).unwrap_or_else(|_| json!({"_raw": line}));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Ok(Client {
            child,
            stdin,
            rx,
            next: 0,
            seen: vec![],
        })
    }

    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// 原样发一行。
    pub fn send(&mut self, v: &Value) {
        if let Some(w) = self.stdin.as_mut() {
            let _ = writeln!(w, "{v}");
            let _ = w.flush();
        }
    }

    /// 发一个请求，返回它的号。
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}));
        self.next
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// 回代理发来的一个请求。
    pub fn respond(&mut self, id: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// 等第一条让 `pred` 为真的消息。先在 [`Client::seen`] 里找；别的消息收进 `seen`。到点没等到返回 `None`。
    pub fn wait_for(&mut self, timeout: Duration, pred: impl Fn(&Value) -> bool) -> Option<Value> {
        if let Some(i) = self.seen.iter().position(&pred) {
            return Some(self.seen.remove(i));
        }
        let end = Instant::now() + timeout;
        loop {
            let v = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok()?;
            if pred(&v) {
                return Some(v);
            }
            self.seen.push(v);
        }
    }

    /// 等 `id` 这个请求的回包：`Ok(result)` 或 `Err(error)`。到点没等到返回 `None`。
    pub fn response(&mut self, id: u64, timeout: Duration) -> Option<Result<Value, Value>> {
        let v = self.wait_for(timeout, |v| v.get("method").is_none() && v["id"] == id)?;
        Some(match v.get("error") {
            Some(e) => Err(e.clone()),
            None => Ok(v["result"].clone()),
        })
    }

    /// 发请求并等回包，最多 5 秒。没等到算错。
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.request(method, params);
        self.response(id, Duration::from_secs(5))
            .unwrap_or_else(|| Err(json!({"code": 0, "message": format!("{method} 5 秒没回")})))
    }

    /// `initialize`，再 `session/new`。返回会话号。
    pub fn open(&mut self, cwd: &Path, mcp_servers: Value) -> String {
        self.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}))
            .expect("initialize");
        let r = self
            .call("session/new", json!({"cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers}))
            .expect("session/new");
        r["sessionId"].as_str().expect("sessionId").to_string()
    }

    /// 发一句话，返回这个 `session/prompt` 的号（回包用 [`Client::response`] 等）。
    pub fn prompt(&mut self, session: &str, text: &str) -> u64 {
        self.request("session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}))
    }

    /// 发一句话，等这一轮回完。返回（`stopReason`，这一轮出的字连起来）。
    pub fn turn(&mut self, session: &str, text: &str, timeout: Duration) -> Option<(String, String)> {
        let id = self.prompt(session, text);
        let r = self.response(id, timeout)?.ok()?;
        Some((r["stopReason"].as_str().unwrap_or("").to_string(), self.take_text(session)))
    }

    /// 取走 [`Client::seen`] 里这个会话的全部 `session/update`。
    pub fn take_updates(&mut self, session: &str) -> Vec<Value> {
        let (mine, rest): (Vec<Value>, Vec<Value>) = std::mem::take(&mut self.seen)
            .into_iter()
            .partition(|v| v["method"] == "session/update" && v["params"]["sessionId"] == session);
        self.seen = rest;
        mine.into_iter().map(|v| v["params"]["update"].clone()).collect()
    }

    /// 取走这个会话攒着的更新，把里面 `agent_message_chunk` 的字连起来。
    pub fn take_text(&mut self, session: &str) -> String {
        self.take_updates(session)
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|u| u["content"]["text"].as_str())
            .collect()
    }

    /// 关掉它的标准输入（宿主没了的样子）。
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn signal(&self, sig: i32) {
        // SAFETY: 只发信号。
        unsafe { libc::kill(self.pid(), sig) };
    }

    /// 等进程自己退出，返回退出码（被信号结束的是 `None` 包在 `Some` 里）。到点没退返回 `None`。
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<Option<i32>> {
        let end = Instant::now() + timeout;
        loop {
            if let Ok(Some(s)) = self.child.try_wait() {
                return Some(s.code());
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
