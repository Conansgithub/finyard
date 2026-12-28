//! 用于离线测试的模拟外部代理：在标准输入输出上讲 ACP（Agent Client Protocol，一行一条 JSON-RPC 2.0），不连网、不花钱。
//!
//! 认的方法：`initialize`、`session/new`、`session/load`、`session/prompt`、通知 `session/cancel`；别的回 `-32601`。
//! 它发的：通知 `session/update`（`agent_message_chunk`、`agent_thought_chunk`、`user_message_chunk`、`tool_call`、`tool_call_update`）、
//! 请求 `session/request_permission`。
//!
//! 你发的话（`session/prompt` 里第一个文字块）就是指令，`fake:` 开头。话里有几行是 `fake:` 开头的就按先后一行一行做
//! （核心交来的话前后有别的字，也照样认得），前一行没好好做完（取消、出错）后面的不做：
//!   （一行都没有）      回「echo: 你的话」
//!   fake:text N         出 N 个「字」，每 10 个一段，段间停 2 毫秒
//!   fake:think          先出一段思考（agent_thought_chunk），再出字
//!   fake:permit         一个工具要权限（session/request_permission）；允许 → 工具 completed、出「allowed」；
//!                       拒绝 → 工具 failed、出「rejected」；回的是 cancelled → 这一轮 stopReason cancelled
//!   fake:permitmany     同上，给 5 个选项：允许一次、两种以后都允许、拒绝一次、以后都拒绝。出「picked: 选项号」
//!   fake:sleep MS       一个工具跑 MS 毫秒，能取消（session/cancel → stopReason cancelled）
//!   fake:slow MS        慢回包：MS 毫秒里什么都不出，然后照常回。能取消
//!   fake:hang           挂住：工具一直 in_progress，不出结果。取消照常认
//!   fake:deaf           出一段字以后不再读标准输入（最多再读走一行），也不出结果（试宿主的写队列排满）。SIGTERM 照常退
//!   fake:crash          工具开始后以退出码 3 崩掉，这一轮没有回包
//!   fake:exit N         这一轮照常回完，然后以退出码 N 退出
//!   fake:bg SECS        起一个 setsid 的 /bin/sleep SECS，进程号追加进 cwd/bg.pid；自己退出时收掉它
//!   fake:bgleak SECS    同上，但自己退出时不收它（试宿主补杀后代进程）
//!   fake:bgorphan SECS  后台命令的父进程（自己一个 setsid）起完它马上退：它的父进程成了 1 号，按父子关系找不到它
//!   fake:termignore     之后收到 SIGTERM 不理（试宿主收掉一棵树）
//!   fake:mcp            出「mcp: 名字,名字」：这个会话挂了哪些 MCP 服务（session/new、session/load 给的）
//!   fake:mcpenv NAME    出「env: 有」或「env: 没有」：挂的 MCP 服务里有没有哪个带环境变量 NAME（不出它的值）
//!   fake:mcpcall 工具 参数   真的起第一个 MCP 服务（头一次用时起，之后一直开着），调这个工具；参数是一行 JSON，
//!                       里面的 $TASK 换成话里「【交办 …】」的号。出「工具: 回的字」，做没做成照 isError
//!   fake:next 指令      记下来，下一句话不管说什么都改做它（给了 STATE 的，换一个进程也记得）
//!   fake:mcpdrop        MCP 断连：一个 MCP 工具调用 failed，内容是「MCP server disconnected: 名字」，这一轮照常结束
//!   fake:refuse / fake:maxtokens   stopReason 是 refusal / max_tokens
//!   fake:unknown        发一条不认识的通知、一个不认识的请求（宿主该回 -32601），然后照常回
//! 参数 `--fake-<名字> 值` 或环境变量 `FAKE_ACP_<名字>`（参数优先；测试同时跑好几个时各给各的）：
//!   INIT            ok（默认）/ none（收到 initialize 不回）/ bad（回一行不是 JSON 的）/ exit（收到就退，码 4）
//!   INIT_DELAY_MS   回 initialize 之前停多久
//!   LOAD            ok（默认）/ unsupported（agentCapabilities.loadSession 是 false，session/load 回 -32601）
//!   IDLE_EXIT_MS    空闲退出：没有在跑的轮次、这么久没收到任何消息，自己以退出码 0 退出
//!   STATE           一个目录：会话的对话记到 <目录>/<会话号>.jsonl，换一个进程也能 session/load 回来。不给只记在内存里
//!   LOG             把参数和收到的每一行追加到这个文件
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static TERM: AtomicBool = AtomicBool::new(false);
static IGNORE_TERM: AtomicBool = AtomicBool::new(false);
extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Ordering::SeqCst);
}

/// 先看参数 `--fake-<名字>`（FAKE_ACP_INIT_DELAY_MS → --fake-init-delay-ms），再看环境变量。
fn env(k: &str) -> String {
    let flag = format!("--fake-{}", k.trim_start_matches("FAKE_ACP_").to_lowercase().replace('_', "-"));
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| *a == flag) {
        return args.get(i + 1).cloned().unwrap_or_default();
    }
    std::env::var(k).unwrap_or_default()
}

fn env_ms(k: &str) -> Option<Duration> {
    env(k).parse().ok().map(Duration::from_millis)
}

fn log(s: &str) {
    let p = env("FAKE_ACP_LOG");
    if !p.is_empty()
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{s}");
    }
}

fn out(v: Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Session {
    cwd: String,
    /// 挂的 MCP 服务：名字、环境变量名
    mcp: Vec<(String, Vec<String>)>,
    /// 第一个 MCP 服务，`mcpServers` 里原来的样子
    server: Value,
    /// 起着的第一个 MCP 服务
    conn: Arc<Mutex<Option<Mcp>>>,
    /// 说过的话：谁（user、agent）、什么
    history: Vec<(String, String)>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct Shared {
    sessions: Mutex<HashMap<String, Session>>,
    /// 发给宿主、在等回的请求
    waiting: Mutex<HashMap<u64, Sender<Value>>>,
    next_req: AtomicU64,
    next_session: AtomicU64,
    next_tool: AtomicU64,
    /// 在跑的轮次数
    turns: AtomicU64,
    /// 自己退出时要收的、不收的后台进程
    bg: Mutex<Vec<u32>>,
    /// 最近一次收到消息、轮次结束的时刻
    last: Mutex<Option<Instant>>,
    /// 会话 → fake:next 记下的指令（没给 STATE 时）
    next: Mutex<HashMap<String, String>>,
    /// fake:deaf 以后不再读
    deaf: AtomicBool,
}

impl Shared {
    fn touch(&self) {
        *lock(&self.last) = Some(Instant::now());
    }

    fn update(&self, sid: &str, update: Value) {
        out(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}}));
    }

    fn chunk(&self, sid: &str, text: &str) {
        self.update(sid, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
    }

    /// 一个新工具调用，状态 `status`。返回它的号。
    fn tool(&self, sid: &str, title: &str, status: &str) -> String {
        let id = format!("call_fake_{}", self.next_tool.fetch_add(1, Ordering::SeqCst) + 1);
        self.update(
            sid,
            json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "kind": "execute", "status": status, "rawInput": {"command": title}}),
        );
        id
    }

    fn tool_done(&self, sid: &str, id: &str, status: &str, text: &str) {
        self.update(
            sid,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]}),
        );
    }

    fn cancelled(&self, sid: &str) -> bool {
        lock(&self.sessions).get(sid).is_some_and(|s| s.cancel.load(Ordering::SeqCst))
    }

    /// 停 `ms` 毫秒。中途被取消返回 false。
    fn pause(&self, sid: &str, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if self.cancelled(sid) {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }

    /// 向宿主发一个请求，等它回。取消以后再等 2 秒还没回就不等了。
    fn ask(&self, sid: &str, method: &str, params: Value) -> Option<Value> {
        let id = self.next_req.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = mpsc::channel();
        lock(&self.waiting).insert(id, tx);
        out(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut give_up: Option<Instant> = None;
        loop {
            if let Ok(v) = rx.recv_timeout(Duration::from_millis(5)) {
                return Some(v);
            }
            if self.cancelled(sid) {
                let at = *give_up.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                if Instant::now() >= at {
                    lock(&self.waiting).remove(&id);
                    return None;
                }
            }
        }
    }

    fn say(&self, sid: &str, who: &str, text: &str) {
        if let Some(s) = lock(&self.sessions).get_mut(sid) {
            s.history.push((who.into(), text.into()));
        }
        let dir = env("FAKE_ACP_STATE");
        if !dir.is_empty() {
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{dir}/{sid}.jsonl")) {
                let _ = writeln!(f, "{}", json!({"who": who, "text": text}));
            }
        }
    }

    /// 起一个 MCP 服务调一个工具。返回（回的字，是不是没做成）。
    fn mcp_call(&self, sid: &str, tool: &str, args: Value) -> Result<(String, bool), String> {
        let (server, conn) = {
            let all = lock(&self.sessions);
            let s = all.get(sid).ok_or("没有这个会话")?;
            (s.server.clone(), s.conn.clone())
        };
        let mut conn = lock(&conn);
        if conn.is_none() {
            *conn = Some(Mcp::start(&server)?);
        }
        let m = conn.as_mut().expect("刚起的");
        let r = m.request("tools/call", json!({"name": tool, "arguments": args}))?;
        Ok((r["content"][0]["text"].as_str().unwrap_or("").to_string(), r["isError"] == true))
    }

    /// 权限请求。返回人选的选项号；取消了、回了错的是 `None`。
    fn permit(&self, sid: &str, tool: &str, options: Value) -> Option<String> {
        let answer = self.ask(
            sid,
            "session/request_permission",
            json!({"sessionId": sid, "toolCall": {"toolCallId": tool, "title": "echo hi", "kind": "execute", "status": "pending"}, "options": options}),
        );
        let o = &answer.as_ref()?["result"]["outcome"];
        o["optionId"].as_str().filter(|_| o["outcome"] == "selected").map(str::to_string)
    }

    fn note_bg(&self, sid: &str, pid: &str) {
        let cwd = lock(&self.sessions).get(sid).map(|s| s.cwd.clone()).unwrap_or_default();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{cwd}/bg.pid")) {
            let _ = writeln!(f, "{pid}");
        }
    }

    fn spawn_orphan(&self, sid: &str, secs: u64) -> Result<String, String> {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &format!("/bin/sleep {secs} >/dev/null 2>&1 </dev/null & echo $!")]);
        // SAFETY: setsid 是异步信号安全的，fork 以后、exec 之前只调它。
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let out = c.stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
        let pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        self.note_bg(sid, &pid);
        Ok(pid)
    }

    fn spawn_bg(&self, sid: &str, secs: &str, leak: bool) -> Result<u32, String> {
        let mut c = Command::new("/bin/sleep");
        c.arg(secs).stdin(Stdio::null()).stdout(Stdio::null());
        // SAFETY: setsid 是异步信号安全的，fork 以后、exec 之前只调它。
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = c.spawn().map_err(|e| e.to_string())?;
        let pid = child.id();
        if !leak {
            lock(&self.bg).push(pid);
        }
        self.note_bg(sid, &pid.to_string());
        Ok(pid)
    }

    /// 自己退出：先收掉该收的后台进程。
    fn quit(&self, code: i32) -> ! {
        for pid in lock(&self.bg).drain(..) {
            // SAFETY: 只发信号。
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        std::process::exit(code);
    }
}

/// 起着的一个 MCP 服务。代理退出时标准输入关了，它自己退。
struct Mcp {
    _child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    /// 只认 ACP 定的写法：`command` 是绝对路径，`env` 是 `[{"name","value"}]`。写错的说得出是哪一样。
    fn start(server: &Value) -> Result<Mcp, String> {
        let bin = server["command"]
            .as_str()
            .filter(|c| c.starts_with('/'))
            .ok_or("没挂 MCP 服务，或者 command 不是绝对路径")?;
        let args = server["args"].as_array().ok_or("args 不是数组")?.iter().filter_map(Value::as_str);
        let env = server["env"].as_array().ok_or("env 不是数组")?;
        let env = env.iter().filter_map(|e| Some((e["name"].as_str()?, e["value"].as_str()?)));
        let mut c = Command::new(bin);
        c.args(args).envs(env).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("起不了 {bin}：{e}"))?;
        let (stdin, out) = (child.stdin.take().expect("接了管道"), child.stdout.take().expect("接了管道"));
        let mut m = Mcp {
            _child: child,
            stdin,
            out: BufReader::new(out),
            next: 0,
        };
        m.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-acp", "version": "0"}}),
        )?;
        m.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(m)
    }

    fn write(&mut self, v: Value) -> Result<(), String> {
        writeln!(self.stdin, "{v}").map_err(|e| format!("MCP 服务断了：{e}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        self.write(json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}))?;
        let mut line = String::new();
        self.out.read_line(&mut line).map_err(|e| format!("MCP 服务断了：{e}"))?;
        let mut v: Value = serde_json::from_str(&line).map_err(|_| format!("MCP 服务没好好回 {method}"))?;
        match v["error"].take() {
            Value::Null => Ok(v["result"].take()),
            e => Err(format!("MCP 服务回错：{e}")),
        }
    }
}

/// `mcpServers` 里每个服务的名字和它带的环境变量名（两种写法都认：`[{name,value}]` 和 `{名: 值}`）。
fn mcp_of(params: &Value) -> Vec<(String, Vec<String>)> {
    let Some(list) = params.get("mcpServers").and_then(Value::as_array) else {
        return vec![];
    };
    list.iter()
        .map(|s| {
            let name = s.get("name").and_then(Value::as_str).unwrap_or("?").to_string();
            let envs = match s.get("env") {
                Some(Value::Array(a)) => a.iter().filter_map(|e| e.get("name").and_then(Value::as_str)).map(str::to_string).collect(),
                Some(Value::Object(o)) => o.keys().cloned().collect(),
                _ => vec![],
            };
            (name, envs)
        })
        .collect()
}

fn rpc_err(code: i64, message: &str) -> Value {
    json!({"code": code, "message": message})
}

/// 跑一轮。返回 `session/prompt` 的 `result`；`None` 是这一轮不回（挂住、聋了）。
fn turn(sh: &Shared, sid: &str, text: &str) -> Option<Value> {
    let task = text.split_once("【交办 ").map_or("", |(_, t)| t.split([' ', '】']).next().unwrap_or(""));
    let kept = lock(&sh.next).remove(sid).or_else(|| {
        let p = next_file(sid)?;
        let l = std::fs::read_to_string(&p).ok()?;
        let _ = std::fs::remove_file(p);
        Some(l)
    });
    let mut lines: Vec<String> = text.lines().filter(|l| l.starts_with("fake:")).map(str::to_string).collect();
    if !task.is_empty() {
        lines.iter_mut().for_each(|l| *l = l.replace("$TASK", task));
    }
    if let Some(l) = kept {
        lines = vec![l];
    }
    if lines.is_empty() {
        return step(sh, sid, text);
    }
    let mut last = None;
    for l in &lines {
        last = step(sh, sid, l);
        if last.as_ref().is_none_or(|r| r["stopReason"] != "end_turn" || r.get("_exit").is_some()) {
            break;
        }
    }
    last
}

/// `fake:next` 记在哪：和会话的对话放一起。
fn next_file(sid: &str) -> Option<String> {
    let dir = env("FAKE_ACP_STATE");
    (!dir.is_empty()).then(|| format!("{dir}/{sid}.next"))
}

/// 做一行指令。
fn step(sh: &Shared, sid: &str, text: &str) -> Option<Value> {
    let stop = |reason: &str| Some(json!({"stopReason": reason}));
    let mut words = text.split_whitespace();
    let cmd = words.next().unwrap_or("");
    let arg = words.next().unwrap_or("");
    let n: u64 = arg.parse().unwrap_or(0);
    let mut said = String::new();
    let mut emit = |t: &str| {
        sh.chunk(sid, t);
        said.push_str(t);
    };
    let reason = match cmd {
        "fake:text" => {
            let all: Vec<char> = "字".repeat(n as usize).chars().collect();
            for seg in all.chunks(10) {
                if !sh.pause(sid, 2) {
                    return stop("cancelled");
                }
                emit(&seg.iter().collect::<String>());
            }
            "end_turn"
        }
        "fake:think" => {
            sh.update(
                sid,
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "想一想"}}),
            );
            emit("想好了");
            "end_turn"
        }
        "fake:permit" => {
            let id = sh.tool(sid, "echo hi", "pending");
            let options = json!([
                {"optionId": "allow", "name": "允许", "kind": "allow_once"},
                {"optionId": "reject", "name": "拒绝", "kind": "reject_once"},
            ]);
            match sh.permit(sid, &id, options).as_deref() {
                Some("allow") => {
                    sh.tool_done(sid, &id, "completed", "hi");
                    emit("allowed");
                    "end_turn"
                }
                Some(_) => {
                    sh.tool_done(sid, &id, "failed", "用户拒绝了");
                    emit("rejected");
                    "end_turn"
                }
                // 回的是 cancelled、回了个错、取消以后没等到回
                None => "cancelled",
            }
        }
        "fake:permitmany" => {
            let id = sh.tool(sid, "echo hi", "pending");
            let options = json!([
                {"optionId": "once", "name": "这一次", "kind": "allow_once"},
                {"optionId": "cmd", "name": "echo 开头的命令以后都允许", "kind": "allow_always"},
                {"optionId": "all", "name": "什么命令以后都允许", "kind": "allow_always"},
                {"optionId": "no", "name": "这一次不行", "kind": "reject_once"},
                {"optionId": "never", "name": "以后都不行", "kind": "reject_always"},
            ]);
            match sh.permit(sid, &id, options) {
                Some(o) => {
                    sh.tool_done(sid, &id, if matches!(o.as_str(), "no" | "never") { "failed" } else { "completed" }, &o);
                    emit(&format!("picked: {o}"));
                    "end_turn"
                }
                None => "cancelled",
            }
        }
        "fake:sleep" | "fake:hang" => {
            let id = sh.tool(sid, "sleep", "in_progress");
            let ms = if cmd == "fake:hang" { u64::MAX / 4 } else { n };
            if !sh.pause(sid, ms) {
                return stop("cancelled");
            }
            sh.tool_done(sid, &id, "completed", "睡醒了");
            emit("slept");
            "end_turn"
        }
        "fake:slow" => {
            if !sh.pause(sid, n) {
                return stop("cancelled");
            }
            emit("slow done");
            "end_turn"
        }
        "fake:deaf" => {
            emit("聋了");
            sh.deaf.store(true, Ordering::SeqCst);
            return None;
        }
        "fake:crash" => {
            sh.tool(sid, "crash", "in_progress");
            std::process::exit(3);
        }
        "fake:exit" => {
            emit("bye");
            sh.say(sid, "agent", "bye");
            return Some(json!({"stopReason": "end_turn", "_exit": n}));
        }
        "fake:bg" | "fake:bgleak" => match sh.spawn_bg(sid, arg, cmd == "fake:bgleak") {
            Ok(pid) => {
                emit(&format!("bg {pid}"));
                "end_turn"
            }
            Err(e) => {
                emit(&format!("bg 起不来：{e}"));
                "end_turn"
            }
        },
        "fake:bgorphan" => {
            emit(&match sh.spawn_orphan(sid, n) {
                Ok(pid) => format!("bg {pid}"),
                Err(e) => format!("bg 起不来：{e}"),
            });
            "end_turn"
        }
        "fake:termignore" => {
            IGNORE_TERM.store(true, Ordering::SeqCst);
            emit("之后不理 SIGTERM");
            "end_turn"
        }
        "fake:mcp" => {
            let names: Vec<String> = lock(&sh.sessions)
                .get(sid)
                .map(|s| s.mcp.iter().map(|m| m.0.clone()).collect())
                .unwrap_or_default();
            emit(&format!("mcp: {}", names.join(",")));
            "end_turn"
        }
        "fake:mcpenv" => {
            let has = lock(&sh.sessions).get(sid).is_some_and(|s| s.mcp.iter().any(|m| m.1.iter().any(|e| e == arg)));
            emit(if has { "env: 有" } else { "env: 没有" });
            "end_turn"
        }
        "fake:mcpcall" => {
            let name = lock(&sh.sessions)
                .get(sid)
                .and_then(|s| s.mcp.first().map(|m| m.0.clone()))
                .unwrap_or_else(|| "none".into());
            let args = text.split_once(arg).map_or("", |(_, a)| a.trim());
            let id = sh.tool(sid, &format!("mcp__{name}__{arg}"), "in_progress");
            let r = serde_json::from_str(if args.is_empty() { "{}" } else { args }).map_err(|e| format!("参数不是 JSON：{e}"));
            let (said, bad) = r.and_then(|a| sh.mcp_call(sid, arg, a)).unwrap_or_else(|e| (e, true));
            sh.tool_done(sid, &id, if bad { "failed" } else { "completed" }, &said);
            emit(&format!("{arg}: {said}\n"));
            "end_turn"
        }
        "fake:next" => {
            let l = text.split_once(' ').map_or("", |(_, l)| l).to_string();
            match next_file(sid) {
                Some(p) => drop(std::fs::write(p, l)),
                None => drop(lock(&sh.next).insert(sid.into(), l)),
            }
            "end_turn"
        }
        "fake:mcpdrop" => {
            let name = lock(&sh.sessions)
                .get(sid)
                .and_then(|s| s.mcp.first().map(|m| m.0.clone()))
                .unwrap_or_else(|| "none".into());
            let id = sh.tool(sid, &format!("mcp__{name}__report_progress"), "in_progress");
            sh.tool_done(sid, &id, "failed", &format!("MCP server disconnected: {name}"));
            emit("mcp 断了");
            "end_turn"
        }
        "fake:refuse" => "refusal",
        "fake:maxtokens" => {
            emit("说到一半");
            "max_tokens"
        }
        "fake:unknown" => {
            out(json!({"jsonrpc": "2.0", "method": "fake/unknown_note", "params": {"x": 1}}));
            let r = sh.ask(sid, "fake/unknown_request", json!({"sessionId": sid}));
            let code = r.as_ref().and_then(|r| r["error"]["code"].as_i64());
            emit(&format!("unknown: {}", code.map_or("没回错".to_string(), |c| c.to_string())));
            "end_turn"
        }
        _ => {
            emit(&format!("echo: {text}"));
            "end_turn"
        }
    };
    if !said.is_empty() {
        sh.say(sid, "agent", &said);
    }
    stop(reason)
}

fn handle(sh: &Arc<Shared>, v: Value) {
    let id = v.get("id").cloned();
    let method = v.get("method").and_then(Value::as_str);
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    let reply = |r: Result<Value, Value>| {
        let Some(id) = &id else { return };
        match r {
            Ok(result) => out(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err(error) => out(json!({"jsonrpc": "2.0", "id": id, "error": error})),
        }
    };
    let Some(method) = method else {
        // 没有 method：是宿主回我们的请求
        if let Some(tx) = id.as_ref().and_then(Value::as_u64).and_then(|i| lock(&sh.waiting).remove(&i)) {
            let _ = tx.send(v);
        }
        return;
    };
    let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
    match method {
        "initialize" => {
            if let Some(d) = env_ms("FAKE_ACP_INIT_DELAY_MS") {
                std::thread::sleep(d);
            }
            match env("FAKE_ACP_INIT").as_str() {
                "none" => {}
                "bad" => {
                    let mut o = std::io::stdout().lock();
                    let _ = writeln!(o, "这一行不是 JSON");
                    let _ = o.flush();
                }
                "exit" => std::process::exit(4),
                _ => reply(Ok(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": env("FAKE_ACP_LOAD") != "unsupported",
                        "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
                        "mcpCapabilities": {"http": false, "sse": false},
                    },
                    "agentInfo": {"name": "fake-acp", "title": "Fake ACP Agent", "version": env!("CARGO_PKG_VERSION")},
                    "authMethods": [],
                }))),
            }
        }
        "session/new" => {
            let Some(cwd) = params.get("cwd").and_then(Value::as_str).filter(|c| c.starts_with('/')) else {
                return reply(Err(rpc_err(-32602, "cwd 要是绝对路径")));
            };
            let sid = format!("sess-{}-{}", std::process::id(), sh.next_session.fetch_add(1, Ordering::SeqCst) + 1);
            let s = Session {
                cwd: cwd.into(),
                mcp: mcp_of(&params),
                server: params["mcpServers"][0].clone(),
                ..Session::default()
            };
            lock(&sh.sessions).insert(sid.clone(), s);
            reply(Ok(json!({"sessionId": sid})));
        }
        "session/load" => {
            if env("FAKE_ACP_LOAD") == "unsupported" {
                return reply(Err(rpc_err(-32601, "不支持 session/load")));
            }
            let dir = env("FAKE_ACP_STATE");
            let saved = (!dir.is_empty()).then(|| std::fs::read_to_string(format!("{dir}/{sid}.jsonl")).ok()).flatten();
            let known = lock(&sh.sessions).get(&sid).map(|s| s.history.clone());
            let history: Vec<(String, String)> = match (known, saved) {
                (Some(h), _) => h,
                (None, Some(text)) => text
                    .lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .map(|v| (v["who"].as_str().unwrap_or("").to_string(), v["text"].as_str().unwrap_or("").to_string()))
                    .collect(),
                (None, None) => return reply(Err(rpc_err(-32002, "没有这个会话"))),
            };
            for (who, text) in &history {
                let kind = if who == "user" { "user_message_chunk" } else { "agent_message_chunk" };
                sh.update(&sid, json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
            }
            let s = Session {
                cwd: params.get("cwd").and_then(Value::as_str).unwrap_or("/").into(),
                mcp: mcp_of(&params),
                server: params["mcpServers"][0].clone(),
                history,
                ..Session::default()
            };
            lock(&sh.sessions).insert(sid, s);
            reply(Ok(json!({})));
        }
        "session/prompt" => {
            let cancel = match lock(&sh.sessions).get(&sid) {
                Some(s) => s.cancel.clone(),
                None => return reply(Err(rpc_err(-32002, "没有这个会话"))),
            };
            cancel.store(false, Ordering::SeqCst);
            let text = params
                .get("prompt")
                .and_then(Value::as_array)
                .and_then(|a| a.iter().find_map(|b| b.get("text").and_then(Value::as_str)))
                .unwrap_or("")
                .to_string();
            sh.turns.fetch_add(1, Ordering::SeqCst);
            let sh2 = sh.clone();
            // 每一轮一个线程：别的会话照常跑，这一轮等权限、等取消时照常读标准输入
            std::thread::spawn(move || {
                sh2.say(&sid, "user", &text);
                let result = turn(&sh2, &sid, &text);
                sh2.turns.fetch_sub(1, Ordering::SeqCst);
                sh2.touch();
                let Some(mut result) = result else { return };
                let exit = result.as_object_mut().and_then(|o| o.remove("_exit")).and_then(|c| c.as_i64());
                if let Some(id) = &id {
                    out(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                }
                if let Some(code) = exit {
                    sh2.quit(code as i32);
                }
            });
        }
        "session/cancel" => {
            if let Some(s) = lock(&sh.sessions).get(&sid) {
                s.cancel.store(true, Ordering::SeqCst);
            }
        }
        _ => reply(Err(rpc_err(-32601, &format!("没有方法 {method}")))),
    }
}

fn main() {
    // SAFETY: 处理函数只存一个原子量，是异步信号安全的。
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
    log(&format!("ARGS {:?}", std::env::args().skip(1).collect::<Vec<_>>()));
    let sh = Arc::new(Shared::default());
    sh.touch();
    // 看着 SIGTERM 和空闲退出
    let sh2 = sh.clone();
    let idle = env_ms("FAKE_ACP_IDLE_EXIT_MS");
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(10));
            if TERM.swap(false, Ordering::SeqCst) && !IGNORE_TERM.load(Ordering::SeqCst) {
                sh2.quit(143);
            }
            let quiet = lock(&sh2.last).is_some_and(|t| idle.is_some_and(|d| t.elapsed() >= d));
            if quiet && sh2.turns.load(Ordering::SeqCst) == 0 {
                log("IDLE_EXIT");
                sh2.quit(0);
            }
        }
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if sh.deaf.load(Ordering::SeqCst) {
            // 聋了：不再读。留着进程，等人来收
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        log(&line);
        sh.touch();
        match serde_json::from_str::<Value>(&line) {
            Ok(v) => handle(&sh, v),
            Err(_) => out(json!({"jsonrpc": "2.0", "id": null, "error": rpc_err(-32700, "不是 JSON")})),
        }
    }
    // 标准输入读到头：宿主没了
    sh.quit(0);
}
