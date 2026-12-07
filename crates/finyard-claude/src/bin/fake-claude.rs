//! 用于离线集成测试的模拟 `claude` 进程：按 stream-json 协议回放消息，不连网、不花钱。
//!
//! 你发的话就是指令，`fake:` 开头：
//!   （别的字）          回「echo: 你的话」
//!   fake:text N         出 N 个「字」，每 10 个一段增量，段间停 2 毫秒
//!   fake:fix            增量是 "helo wrld"，全文是 "hello world"（全文校正）
//!   fake:big N          出 N 字节，增量每段 1000 字节
//!   fake:twoblocks      一条消息两个文字块
//!   fake:permit         Bash 要权限；允许回 tool_result "hi"，拒绝回 is_error
//!   fake:ask N [long|huge]  一次问 N 道选择题；long：选项名 150 字、前 100 字一样；huge：第一道题的题目 3 MiB
//!   fake:cancel         要权限，马上又撤回（control_cancel_request）
//!   fake:sleep MS       Bash 跑 MS 毫秒，能打断
//!   fake:hang           Bash 一直跑，打断回成功但不出 result
//!   fake:crash          工具开始后以退出码 3 崩掉
//!   fake:bg SECS        Bash 后台起一个 setsid 的 /bin/sleep SECS，进程号追加进 cwd/bg.pid
//!   fake:bgleak SECS    同上，但收到 SIGTERM 时不收它（试插件补杀）
//!   fake:termignore     之后收到 SIGTERM 不理（试收掉一棵树）
//!   fake:closeout       关掉标准输出，人不退
//!   fake:local TEXT     本地命令：<synthetic> 的 assistant，num_turns 0
//!   fake:sub            子 agent：Task 里面用了 2 个工具
//!   fake:error / fake:budget   result 出错 / 花到上限
//!   fake:title T        system/session_title_changed
//!   fake:unknown        不认识的消息和 control_request
//!   fake:image          工具结果里有图片
//!   fake:many N         N 个工具调用（每个 2 KiB 输出），量内存用
//!   fake:bgdone SECS    后台命令 SECS 秒后自己跑完，来 tasks:[]，然后自己开一轮（真 claude 这样）
//!   fake:tick N MS      出 N 段字，每 MS 毫秒一段。每段是「@<单调钟毫秒>;」：写出那一刻的时间（量出字的时间用）
//!   fake:deaf           出一段字以后不再读标准输入，也不出 result（试插件的写线程排满）。SIGTERM 照常退
//!   fake:huge MIB       一个工具，结果是一行 MIB MiB（试插件读一行的上限），之后照常出字、result
//!   fake:fullonly       一条 assistant 两个文字块，前面没有流事件
//!   fake:closein        关掉标准输入（换成 /dev/null），这一轮照常收尾，人不退（试插件写不进去）
//!   fake:lateresult     自己先退，留一个子进程拿着标准输出，0.3 秒后替它写这一轮的 result（试退了以后不再派话）
//!   fake:nocost         result 里没有 total_cost_usd（花费照样累计）
//!   fake:longid KIB     权限请求的 request_id、工具的 id 和 name 都是 KIB KiB
//!   fake:bgout          起一个 setsid 的 /bin/sleep 300 拿着标准输出，自己马上退（试读线程收得掉）
//!   /context /clear /compact    照任务 2 的样子
//! 参数或环境变量：FAKE_CLAUDE_VERSION（版本）、FAKE_CLAUDE_INIT（ok/none/bad/exit：收到 initialize 不回就退）、FAKE_CLAUDE_CHECK（ok/fail：闲着时的 interrupt）、
//! FAKE_CLAUDE_INIT_DELAY_MS、FAKE_CLAUDE_REPLAY_DELAY_MS、FAKE_CLAUDE_LOG（把参数和收到的每一行追加到这个文件）。
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static TERM: AtomicBool = AtomicBool::new(false);
extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Ordering::SeqCst);
}

/// 先看参数 `--fake-<名字>`（FAKE_CLAUDE_INIT_DELAY_MS → --fake-init-delay-ms），再看环境变量。
/// 测试同时跑好几个，参数各给各的；经插件起时放在 FINYARD_CLAUDE_ARGS 里。
fn env(k: &str) -> String {
    let flag = format!("--fake-{}", k.trim_start_matches("FAKE_CLAUDE_").to_lowercase().replace('_', "-"));
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| *a == flag) {
        return args.get(i + 1).cloned().unwrap_or_default();
    }
    std::env::var(k).unwrap_or_default()
}

fn log(s: &str) {
    let p = env("FAKE_CLAUDE_LOG");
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

enum In {
    Line(Value),
    Eof,
}

struct S {
    session: String,
    model: String,
    cost: HashMap<String, f64>,
    bg: Vec<u32>,
    leak: Vec<u32>,
    ignore_term: bool,
    nmsg: u64,
    /// 增量之间停 2 毫秒（fake:text），让出字合并看得出来
    slow: bool,
    /// fake:closein 以后：标准输入读到头也不退
    stay: bool,
}

impl S {
    fn total(&self) -> f64 {
        *self.cost.get(&self.session).unwrap_or(&0.0)
    }
    fn mid(&mut self) -> String {
        self.nmsg += 1;
        format!("msg_fake_{}_{}", std::process::id(), self.nmsg)
    }
    fn sys(&self, sub: &str, extra: Value) {
        let mut v = json!({"type": "system", "subtype": sub, "session_id": self.session, "uuid": "u"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        out(v);
    }
    fn se(&self, mid: &str, ev: Value, parent: Option<&str>) {
        out(json!({"type": "stream_event", "event": ev, "session_id": self.session, "parent_tool_use_id": parent, "uuid": "u", "api_message_id": mid}));
    }
    fn assistant(&self, mid: &str, content: Value, parent: Option<&str>) {
        out(
            json!({"type": "assistant", "message": {"model": self.model, "id": mid, "type": "message", "role": "assistant", "content": content},
            "parent_tool_use_id": parent, "session_id": self.session, "uuid": "u"}),
        );
    }
    /// 一个文字块：start、增量、全文、stop。`full` 不给就和增量一样。
    fn block(&self, mid: &str, index: u64, deltas: &[String], full: Option<&str>) {
        self.se(
            mid,
            json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
            None,
        );
        for d in deltas {
            if self.slow {
                std::thread::sleep(Duration::from_millis(2));
            }
            self.se(
                mid,
                json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": d}}),
                None,
            );
        }
        let all = deltas.concat();
        self.assistant(mid, json!([{"type": "text", "text": full.unwrap_or(&all)}]), None);
        self.se(mid, json!({"type": "content_block_stop", "index": index}), None);
    }
    fn say(&mut self, text: &str, chunk: usize) {
        let mid = self.mid();
        self.se(&mid, json!({"type": "message_start", "message": {"model": self.model, "id": mid}}), None);
        self.block(&mid, 0, &chunks(text, chunk), None);
    }
    fn tool(&mut self, name: &str, input: Value) -> String {
        let mid = self.mid();
        let id = format!("toolu_{mid}");
        self.se(
            &mid,
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
            None,
        );
        self.assistant(&mid, json!([{"type": "tool_use", "id": id, "name": name, "input": input}]), None);
        id
    }
    fn tool_result(&self, id: &str, content: Value, err: bool, parent: Option<&str>) {
        out(
            json!({"type": "user", "message": {"role": "user", "content": [{"tool_use_id": id, "type": "tool_result", "content": content, "is_error": err}]},
            "parent_tool_use_id": parent, "session_id": self.session, "uuid": "u"}),
        );
    }
    fn result(&mut self, subtype: &str, num_turns: u64, text: &str, spend: f64, extra: Value) {
        // 和真的一样：--resume 以后花费接着累计（任务 2 的 s0-resume）。假的把累计记在工作目录里
        let saved: HashMap<String, f64> = std::fs::read(".fake-cost.json")
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let before = self.cost.get(&self.session).copied().or(saved.get(&self.session).copied()).unwrap_or(0.0);
        self.cost.insert(self.session.clone(), before + spend);
        let mut all = saved;
        all.insert(self.session.clone(), before + spend);
        let _ = std::fs::write(".fake-cost.json", serde_json::to_vec(&all).unwrap());
        let mut v = json!({"type": "result", "subtype": subtype, "is_error": subtype != "success", "num_turns": num_turns, "result": text,
            "total_cost_usd": self.total(), "duration_ms": 12, "session_id": self.session, "uuid": "u",
            "terminal_reason": if subtype == "success" { json!("completed") } else { Value::Null }});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        out(v);
    }
    /// 等一个 control_response（对我们发的 can_use_tool），或者打断。
    fn wait_answer(&mut self, rx: &Receiver<In>, rid: &str) -> Option<Value> {
        loop {
            match recv(rx, self, Duration::from_secs(600))? {
                In::Line(m) if m["type"] == "control_response" && m["response"]["request_id"] == rid => {
                    // --replay-user-messages：真 claude 会把我们回的回显一次
                    out(m.clone());
                    return Some(m["response"]["response"].clone());
                }
                In::Line(m) if is_interrupt(&m) => {
                    ack(&m, json!({"still_queued": []}));
                    out(json!({"type": "control_cancel_request", "request_id": rid}));
                    return None;
                }
                In::Line(m) => other(self, &m),
                In::Eof => return None,
            }
        }
    }
}

fn chunks(s: &str, n: usize) -> Vec<String> {
    let mut v = vec![];
    let mut cur = String::new();
    for ch in s.chars() {
        if cur.len() + ch.len_utf8() > n {
            v.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        v.push(cur);
    }
    v
}

fn is_interrupt(m: &Value) -> bool {
    m["type"] == "control_request" && m["request"]["subtype"] == "interrupt"
}

fn ack(m: &Value, resp: Value) {
    out(json!({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": resp}}));
}

/// 轮与轮之间、等的时候也要回的消息。
fn other(st: &mut S, m: &Value) {
    if m["type"] != "control_request" {
        return;
    }
    match m["request"]["subtype"].as_str().unwrap_or("") {
        "initialize" => {
            if env("FAKE_CLAUDE_INIT") == "none" {
                return;
            }
            if env("FAKE_CLAUDE_INIT") == "exit" {
                log("收到 initialize，不回，退出 1");
                std::process::exit(1);
            }
            let d: u64 = env("FAKE_CLAUDE_INIT_DELAY_MS").parse().unwrap_or(0);
            std::thread::sleep(Duration::from_millis(d));
            let ver = Some(env("FAKE_CLAUDE_VERSION")).filter(|v| !v.is_empty()).unwrap_or("2.1.327".into());
            let mut r = json!({"claude_code_version": ver, "pid": std::process::id(),
                "models": [{"value": "default", "displayName": "Default", "description": "默认"},
                           {"value": "claude-haiku-test", "displayName": "Haiku", "description": "轻量测试模型"}],
                "commands": [{"name": "clear", "aliases": ["reset", "new"]}, {"name": "config", "aliases": ["settings"]},
                             {"name": "context"}, {"name": "compact"}, {"name": "model"}, {"name": "help"},
                             {"name": "doctor", "aliases": ["checkup"]}]});
            if env("FAKE_CLAUDE_INIT") == "bad" {
                r.as_object_mut().unwrap().remove("models");
            }
            ack(m, r);
        }
        "interrupt" => {
            if env("FAKE_CLAUDE_CHECK") == "fail" {
                out(json!({"type": "control_response", "response": {"subtype": "error", "request_id": m["request_id"], "error": "no"}}));
            } else {
                ack(m, json!({"still_queued": []}));
            }
        }
        "set_model" => {
            st.model = m["request"]["model"].as_str().unwrap_or("").into();
            ack(m, json!({"model": st.model}));
        }
        _ => {}
    }
}

/// 收一条，顺便看 SIGTERM。
fn recv(rx: &Receiver<In>, st: &mut S, wait: Duration) -> Option<In> {
    let end = Instant::now() + wait;
    loop {
        check_term(st);
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(m) => {
                if let In::Line(v) = &m {
                    log(&format!("< {v}"));
                }
                return Some(m);
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() < end => {}
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => return Some(In::Eof),
        }
    }
}

fn check_term(st: &mut S) {
    if !TERM.load(Ordering::SeqCst) || st.ignore_term {
        return;
    }
    // 和真的一样：收到 SIGTERM 先收掉后台命令，再以 143 退出（s4-term.log）
    for p in st.bg.drain(..) {
        // SAFETY: 只是系统调用；这些是自己起的子进程，还没回收，进程号不会被别人占。
        unsafe { libc::kill(p as i32, libc::SIGKILL) };
    }
    st.sys("background_tasks_changed", json!({"tasks": []}));
    log("SIGTERM，退出 143");
    std::process::exit(143);
}

fn bg_spawn(secs: &str) -> u32 {
    let mut c = std::process::Command::new("/bin/sleep");
    c.arg(secs).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
    // SAFETY: 子进程里只调 setsid。和真 claude 的 Bash 工具一样换会话。
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let ch = c.spawn().expect("起后台命令");
    let pid = ch.id();
    std::mem::forget(ch);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("bg.pid")
        .and_then(|mut f| writeln!(f, "{pid}"));
    pid
}

fn main() {
    // SAFETY: 处理函数只写一个原子变量。
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term as *const () as usize;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
    let args: Vec<String> = std::env::args().collect();
    log(&format!("ARGV {}", serde_json::to_string(&args[1..]).unwrap()));
    log(&format!("PATH {}", std::env::var("PATH").unwrap_or_default()));
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let mut st = S {
        session: arg("--session-id").or(arg("--resume")).unwrap_or_else(|| "fake-session".into()),
        model: arg("--model").unwrap_or_else(|| "fake-default".into()),
        cost: HashMap::new(),
        bg: vec![],
        leak: vec![],
        ignore_term: false,
        nmsg: 0,
        slow: false,
        stay: false,
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            let deaf = l.contains("fake:deaf");
            if let Ok(v) = serde_json::from_str::<Value>(&l) {
                let _ = tx.send(In::Line(v));
            }
            if deaf {
                // 不再读：管道满了插件那边写不进来
                log("不再读标准输入");
                loop {
                    std::thread::sleep(Duration::from_secs(3600));
                }
            }
        }
        let _ = tx.send(In::Eof);
    });
    let bgdone: Arc<Mutex<Vec<Instant>>> = Arc::default();
    loop {
        let m = match recv(&rx, &mut st, Duration::from_millis(100)) {
            None => {
                // 后台命令自己跑完：来一条 tasks:[]
                let mut g = bgdone.lock().unwrap();
                if g.first().is_some_and(|t| Instant::now() >= *t) {
                    g.remove(0);
                    drop(g);
                    st.sys("background_tasks_changed", json!({"tasks": []}));
                    // 和真的一样：后台命令跑完，claude 自己开一轮（不带我们的话）
                    st.sys("task_notification", json!({"status": "completed"}));
                    st.sys("init", json!({"model": st.model}));
                    st.say("后台命令跑完了", 2);
                    std::thread::sleep(Duration::from_millis(300));
                    st.result("success", 1, "后台命令跑完了", 0.001, json!({}));
                }
                continue;
            }
            Some(m) => m,
        };
        match m {
            In::Eof => {
                // 关了标准输入：有后台命令在跑就不退（任务 2 看到的）
                if st.bg.is_empty() && st.leak.is_empty() && !st.stay {
                    return;
                }
                loop {
                    check_term(&mut st);
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            In::Line(m) if m["type"] == "user" => turn(&mut st, &rx, &m, &bgdone),
            In::Line(m) => other(&mut st, &m),
        }
    }
}

fn turn(st: &mut S, rx: &Receiver<In>, m: &Value, bgdone: &Arc<Mutex<Vec<Instant>>>) {
    let text = m["message"]["content"].as_str().unwrap_or("").to_string();
    let mut w = text.split_whitespace();
    let cmd = w.next().unwrap_or("").to_string();
    let a1 = w.next().unwrap_or("").to_string();
    let a2 = w.next().unwrap_or("").to_string();
    // 本地命令：没有回显、不跑模型（s2-slash-*.log）
    match cmd.as_str() {
        "/context" => {
            let body = format!("## Context Usage\n{}", "| x | 1 |\n".repeat(2500));
            out(
                json!({"type": "assistant", "message": {"model": "<synthetic>", "id": "s", "content": [{"type": "text", "text": body}]}, "parent_tool_use_id": null, "session_id": st.session}),
            );
            return st.result("success", 0, &body, 0.0, json!({}));
        }
        "/clear" => {
            out(json!({"type": "conversation_reset", "new_conversation_id": "x", "trigger": "clear", "session_id": st.session}));
            st.session = format!("cleared-{}", std::process::id());
            st.sys("background_tasks_changed", json!({"tasks": []}));
            return st.result("success", 0, "", 0.0, json!({}));
        }
        "/compact" => {
            st.sys(
                "compact_boundary",
                json!({"compact_metadata": {"trigger": "manual", "pre_tokens": 29583, "post_tokens": 10104}}),
            );
            out(
                json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>Compacted</local-command-stdout>"}, "isReplay": true, "session_id": st.session}),
            );
            return st.result("success", 0, "", 0.0005, json!({}));
        }
        "fake:local" => {
            let body = text["fake:local".len()..].trim().to_string();
            out(
                json!({"type": "assistant", "message": {"model": "<synthetic>", "id": "s", "content": [{"type": "text", "text": body}]}, "parent_tool_use_id": null, "session_id": st.session}),
            );
            return st.result("success", 0, &body, 0.0, json!({}));
        }
        _ => {}
    }
    st.sys("init", json!({"model": st.model, "cwd": std::env::current_dir().unwrap_or_default()}));
    let d: u64 = env("FAKE_CLAUDE_REPLAY_DELAY_MS").parse().unwrap_or(0);
    std::thread::sleep(Duration::from_millis(d));
    let mut replay = m.clone();
    replay["isReplay"] = true.into();
    replay["session_id"] = st.session.clone().into();
    out(replay);
    let spend = 0.001;
    match cmd.as_str() {
        "fake:text" => {
            st.slow = true;
            st.say(&"字".repeat(a1.parse().unwrap_or(10)), 30);
            st.slow = false;
        }
        "fake:tick" => {
            let (n, every) = (a1.parse().unwrap_or(10), a2.parse().unwrap_or(33));
            let mid = st.mid();
            st.se(&mid, json!({"type": "message_start", "message": {"model": st.model, "id": mid}}), None);
            st.se(
                &mid,
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                None,
            );
            let mut all = String::new();
            let t0 = Instant::now();
            for i in 0..n {
                // 按开头算下一段的时刻，不越睡越晚
                let due = t0 + Duration::from_millis(every * i);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let d = format!("@{:.3};", finyard_core::procinfo::mono_ms());
                all.push_str(&d);
                st.se(
                    &mid,
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": d}}),
                    None,
                );
            }
            st.assistant(&mid, json!([{"type": "text", "text": all}]), None);
            st.se(&mid, json!({"type": "content_block_stop", "index": 0}), None);
        }
        "fake:deaf" => {
            st.say("deaf", 100);
            loop {
                check_term(st);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        "fake:huge" => {
            let id = st.tool("Read", json!({"file_path": "huge.txt"}));
            let mib: usize = a1.parse().unwrap_or(40);
            st.tool_result(&id, json!("h".repeat(mib << 20)), false, None);
            st.say("after huge", 100);
        }
        "fake:fullonly" => {
            let mid = st.mid();
            st.assistant(&mid, json!([{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]), None);
        }
        "fake:closein" => {
            // SAFETY: 只是把标准输入换成 /dev/null：管道的读端没人拿着了，插件再写就是 EPIPE。
            unsafe {
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                libc::dup2(null, 0);
            }
            st.stay = true;
            log("关了标准输入");
            st.say("closed in", 100);
        }
        "fake:lateresult" => {
            st.say("late", 100);
            let mut v = json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 1, "result": "late",
                "total_cost_usd": st.total() + 0.001, "duration_ms": 12, "session_id": st.session, "uuid": "u"});
            v["terminal_reason"] = "completed".into();
            let _ = std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 0.3; printf '%s\\n' \"$1\"", "sh", &v.to_string()])
                .spawn();
            log("先退，子进程替我写 result");
            std::process::exit(0);
        }
        "fake:nocost" => {
            st.say("nocost", 100);
            return st.result("success", 1, "done", spend, json!({"total_cost_usd": null}));
        }
        "fake:longid" => {
            let k: usize = a1.parse().unwrap_or(200);
            let big = "i".repeat(k << 10);
            let mid = st.mid();
            st.assistant(&mid, json!([{"type": "tool_use", "id": big, "name": big, "input": {}}]), None);
            out(json!({"type": "control_request", "request_id": big, "request": {"subtype": "can_use_tool", "tool_name": big, "input": {"command": "x"}}}));
            st.say("long ids sent", 100);
        }
        "fake:bgout" => {
            let mut c = std::process::Command::new("/bin/sleep");
            c.arg("300").stdin(std::process::Stdio::null());
            // SAFETY: 子进程里只调 setsid。
            unsafe {
                c.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let ch = c.spawn().expect("起后台命令");
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("bg.pid")
                .and_then(|mut f| writeln!(f, "{}", ch.id()));
            log("后台命令拿着标准输出，我先退");
            std::process::exit(0);
        }
        "fake:big" => st.say(&"b".repeat(a1.parse().unwrap_or(1000)), 1000),
        "fake:fix" => {
            let mid = st.mid();
            st.block(&mid, 1, &["helo ".into(), "wrld".into()], Some("hello world"));
        }
        "fake:twoblocks" => {
            let mid = st.mid();
            st.block(&mid, 0, &["first".into()], None);
            st.block(&mid, 1, &["second".into()], None);
        }
        "fake:permit" => {
            let id = st.tool("Bash", json!({"command": "echo hi", "description": "say hi"}));
            let rid = format!("perm-{id}");
            out(
                json!({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "echo hi", "description": "say hi"}, "tool_use_id": id}}),
            );
            match st.wait_answer(rx, &rid) {
                Some(r) if r["behavior"] == "allow" => {
                    st.tool_result(&id, json!("hi"), false, None);
                    st.say(&format!("permit:allow {}", r["updatedInput"]), 100);
                }
                Some(r) => {
                    st.tool_result(&id, r["message"].clone(), true, None);
                    st.say("permit:deny", 100);
                }
                None => return interrupted(st, &id),
            }
        }
        "fake:ask" => {
            let n: usize = a1.parse().unwrap_or(1);
            let long = a2 == "long";
            // huge：第一道题的题目 3 MiB（试插件答卡前算整个回包）
            let q0 = if a2 == "huge" { "题".repeat(1 << 20) } else { String::new() };
            let qs: Vec<Value> = (0..n)
                .map(|i| {
                    let opts: Vec<Value> = (0..3)
                        .map(|j| {
                            let label = if long { format!("{}{j}", "长".repeat(149)) } else { format!("opt{i}{j}") };
                            json!({"label": label, "description": format!("选 {j}")})
                        })
                        .collect();
                    json!({"question": format!("{}第 {i} 题？", if i == 0 { q0.as_str() } else { "" }), "header": format!("H{i}"), "options": opts, "multiSelect": i == 1})
                })
                .collect();
            let id = st.tool("AskUserQuestion", json!({"questions": qs}));
            let rid = format!("ask-{id}");
            out(
                json!({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": {"questions": qs}, "tool_use_id": id, "requires_user_interaction": true}}),
            );
            match st.wait_answer(rx, &rid) {
                Some(r) => {
                    st.tool_result(&id, json!("answered"), false, None);
                    st.say(&format!("ANSWER={}", r["updatedInput"]["answers"]), 200);
                }
                None => return interrupted(st, &id),
            }
        }
        "fake:cancel" => {
            let id = st.tool("Bash", json!({"command": "rm -rf x"}));
            let rid = format!("perm-{id}");
            out(
                json!({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "rm -rf x"}}}),
            );
            out(json!({"type": "control_cancel_request", "request_id": rid}));
            st.tool_result(&id, json!("cancelled"), true, None);
        }
        "fake:sleep" | "fake:hang" => {
            let id = st.tool("Bash", json!({"command": format!("sleep {a1}")}));
            let hang = cmd == "fake:hang";
            let end = Instant::now() + Duration::from_millis(a1.parse().unwrap_or(600_000));
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match recv(rx, st, left) {
                    Some(In::Line(m)) if is_interrupt(&m) => {
                        ack(&m, json!({"still_queued": []}));
                        if hang {
                            continue;
                        }
                        return interrupted(st, &id);
                    }
                    Some(In::Line(m)) => other(st, &m),
                    Some(In::Eof) => {
                        if hang {
                            continue;
                        }
                        return;
                    }
                    None => break,
                }
            }
            st.tool_result(&id, json!("slept"), false, None);
        }
        "fake:crash" => {
            st.tool("Bash", json!({"command": "boom"}));
            log("崩掉，退出 3");
            std::process::exit(3);
        }
        "fake:bg" | "fake:bgleak" | "fake:bgdone" => {
            let id = st.tool("Bash", json!({"command": format!("/bin/sleep {a1}"), "run_in_background": true}));
            let pid = bg_spawn(&a1);
            match cmd.as_str() {
                "fake:bgleak" => st.leak.push(pid),
                _ => st.bg.push(pid),
            }
            if cmd == "fake:bgdone" {
                bgdone.lock().unwrap().push(Instant::now() + Duration::from_secs(a1.parse().unwrap_or(1)));
            }
            // bgleak：claude 自己没记着它（tasks 是空的），试插件按记下的后代补杀
            let tasks = if cmd == "fake:bgleak" {
                json!([])
            } else {
                json!([{"task_id": "t", "task_type": "local_bash", "description": "sleep"}])
            };
            st.sys("background_tasks_changed", json!({"tasks": tasks}));
            st.tool_result(&id, json!(format!("Command running in background with ID: {pid}")), false, None);
            st.say("started.", 100);
        }
        "fake:termignore" => {
            st.ignore_term = true;
            st.say("ok", 100);
        }
        "fake:closeout" => {
            // SAFETY: 只是把标准输出换成 /dev/null。
            unsafe {
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
                libc::dup2(null, 1);
            }
            log("关了标准输出");
            loop {
                check_term(st);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        "fake:sub" => {
            let task = st.tool("Task", json!({"description": "看看代码", "prompt": "x"}));
            for i in 0..2 {
                let mid = st.mid();
                let tid = format!("toolu_sub{i}");
                st.se(
                    &mid,
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                    Some(&task),
                );
                st.se(
                    &mid,
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "子 agent 的字"}}),
                    Some(&task),
                );
                st.assistant(
                    &mid,
                    json!([{"type": "tool_use", "id": tid, "name": "Read", "input": {"file_path": "a"}}]),
                    Some(&task),
                );
                st.tool_result(&tid, json!("x"), false, Some(&task));
            }
            st.tool_result(&task, json!([{"type": "text", "text": "子 agent 做完了"}]), false, None);
            st.say("sub done", 100);
        }
        "fake:error" => {
            return st.result(
                "error_during_execution",
                1,
                "",
                spend,
                json!({"errors": ["boom"], "terminal_reason": "model_error"}),
            );
        }
        "fake:budget" => return st.result("error_max_budget_usd", 1, "", spend, json!({})),
        "fake:title" => {
            st.sys("session_title_changed", json!({"title": a1}));
            st.say("titled", 100);
        }
        "fake:unknown" => {
            out(json!({"type": "weird_new_thing", "session_id": st.session}));
            st.sys("brand_new", json!({}));
            out(json!({"type": "control_request", "request_id": "hook-1", "request": {"subtype": "hook_callback"}}));
            st.say("unknown sent", 100);
        }
        "fake:image" => {
            let id = st.tool("Read", json!({"file_path": "a.png"}));
            st.tool_result(
                &id,
                json!([{"type": "text", "text": "看图"}, {"type": "image", "source": {"data": "AAAA"}}]),
                false,
                None,
            );
        }
        "fake:many" => {
            let n: usize = a1.parse().unwrap_or(10);
            for i in 0..n {
                let id = st.tool("Read", json!({"file_path": format!("src/f{i}.rs")}));
                st.tool_result(&id, json!(format!("{i:04} {}", "x".repeat(2000))), false, None);
            }
        }
        _ => st.say(&format!("echo: {text}"), 4),
    }
    st.result("success", 1, "done", spend, json!({}));
}

/// 打断后的样子（s0-interrupt.log）。
fn interrupted(st: &mut S, tool: &str) {
    st.tool_result(tool, json!("The user doesn't want to proceed with this tool use."), true, None);
    out(
        json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}, "parent_tool_use_id": null, "session_id": st.session}),
    );
    st.result(
        "error_during_execution",
        3,
        "",
        0.0005,
        json!({"terminal_reason": "aborted_tools", "errors": []}),
    );
}
