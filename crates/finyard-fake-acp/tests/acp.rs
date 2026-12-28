//! `fake-acp` 自己的检查：别的模块拿它当外部代理用之前，先证明它讲的 ACP 和各个场景是对的。全离线。
use finyard_fake_acp::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_fake-acp");
const WAIT: Duration = Duration::from_secs(5);

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fy-fake-acp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn client(args: &[&str]) -> Client {
    Client::spawn(Path::new(EXE), args, &[]).unwrap()
}

fn alive(pid: i32) -> bool {
    // SAFETY: 信号 0 只问不发。
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_gone(pid: i32) -> bool {
    let end = Instant::now() + WAIT;
    while alive(pid) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    !alive(pid)
}

fn bg_pids(d: &Path) -> Vec<i32> {
    std::fs::read_to_string(d.join("bg.pid"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.parse().ok())
        .collect()
}

/// 握手、建会话、说一句话：出字是 `agent_message_chunk`，回包带 `stopReason`。不认识的方法回 -32601。
#[test]
fn handshake_and_echo() {
    let d = dir("echo");
    let mut c = client(&[]);
    let init = c.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}})).unwrap();
    assert_eq!((&init["protocolVersion"], &init["agentCapabilities"]["loadSession"]), (&json!(1), &json!(true)));
    assert_eq!(init["agentInfo"]["name"], "fake-acp");
    let s = c.call("session/new", json!({"cwd": d, "mcpServers": []})).unwrap();
    let sid = s["sessionId"].as_str().unwrap().to_string();
    assert_eq!(c.turn(&sid, "你好", WAIT).unwrap(), ("end_turn".to_string(), "echo: 你好".to_string()));
    assert_eq!(c.call("session/new", json!({"cwd": "relative"})).unwrap_err()["code"], -32602);
    assert_eq!(
        c.call("session/prompt", json!({"sessionId": "nope", "prompt": []})).unwrap_err()["code"],
        -32002
    );
    assert_eq!(c.call("no/such", json!({})).unwrap_err()["code"], -32601);
    c.send(&json!("不是请求"));
    c.close_stdin();
    assert_eq!(c.wait_exit(WAIT), Some(Some(0)), "标准输入到头就退");
    std::fs::remove_dir_all(&d).unwrap();
}

/// 流式出字：一段一段到，连起来正好；思考是另一种更新。两个会话各出各的。
#[test]
fn streams_in_chunks() {
    let d = dir("stream");
    let mut c = client(&[]);
    let a = c.open(&d, json!([]));
    let b = c.call("session/new", json!({"cwd": d, "mcpServers": []})).unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let (ia, ib) = (c.prompt(&a, "fake:text 95"), c.prompt(&b, "fake:think"));
    assert_eq!(c.response(ia, WAIT).unwrap().unwrap()["stopReason"], "end_turn");
    assert_eq!(c.response(ib, WAIT).unwrap().unwrap()["stopReason"], "end_turn");
    let ups = c.take_updates(&a);
    assert_eq!(ups.len(), 10, "95 个字，每 10 个一段");
    let all: String = ups.iter().map(|u| u["content"]["text"].as_str().unwrap()).collect();
    assert_eq!(all, "字".repeat(95));
    let ups = c.take_updates(&b);
    let kinds: Vec<&str> = ups.iter().map(|u| u["sessionUpdate"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["agent_thought_chunk", "agent_message_chunk"]);
    assert_eq!(c.turn(&a, "fake:refuse", WAIT).unwrap().0, "refusal");
    assert_eq!(c.turn(&a, "fake:maxtokens", WAIT).unwrap(), ("max_tokens".to_string(), "说到一半".to_string()));
    std::fs::remove_dir_all(&d).unwrap();
}

/// 权限请求：允许、拒绝、回 cancelled 三种回法。
#[test]
fn permission_allow_reject_cancel() {
    let d = dir("permit");
    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    for (answer, stop, text, tool) in [
        (
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
            "end_turn",
            "allowed",
            "completed",
        ),
        (
            json!({"outcome": {"outcome": "selected", "optionId": "reject"}}),
            "end_turn",
            "rejected",
            "failed",
        ),
        (json!({"outcome": {"outcome": "cancelled"}}), "cancelled", "", ""),
    ] {
        let id = c.prompt(&sid, "fake:permit");
        let req = c.wait_for(WAIT, |v| v["method"] == "session/request_permission").unwrap();
        let p = &req["params"];
        assert_eq!(p["sessionId"], sid.as_str());
        let kinds: Vec<&str> = p["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
        let call = p["toolCall"]["toolCallId"].as_str().unwrap().to_string();
        c.respond(&req["id"], answer);
        assert_eq!(c.response(id, WAIT).unwrap().unwrap()["stopReason"], stop);
        let ups = c.take_updates(&sid);
        assert!(
            ups.iter()
                .any(|u| u["sessionUpdate"] == "tool_call" && u["toolCallId"] == call.as_str() && u["status"] == "pending")
        );
        let done: Vec<&Value> = ups.iter().filter(|u| u["sessionUpdate"] == "tool_call_update").collect();
        assert_eq!(done.first().map_or("", |u| u["status"].as_str().unwrap()), tool);
        let said: String = ups
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(said, text);
    }
    // 等权限时取消、宿主一直不回：2 秒后自己按 cancelled 收尾
    let id = c.prompt(&sid, "fake:permit");
    c.wait_for(WAIT, |v| v["method"] == "session/request_permission").unwrap();
    c.notify("session/cancel", json!({"sessionId": sid}));
    assert_eq!(c.response(id, WAIT).unwrap().unwrap()["stopReason"], "cancelled");
    std::fs::remove_dir_all(&d).unwrap();
}

/// 取消：跑着的工具、挂住的一轮都马上按 cancelled 回；取消以后下一轮照常。慢回包：到点才回。
#[test]
fn cancel_slow_and_hang() {
    let d = dir("cancel");
    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    for cmd in ["fake:sleep 60000", "fake:hang", "fake:slow 60000"] {
        let t = Instant::now();
        let id = c.prompt(&sid, cmd);
        assert!(c.response(id, Duration::from_millis(200)).is_none(), "{cmd} 不该自己回");
        c.notify("session/cancel", json!({"sessionId": sid}));
        assert_eq!(c.response(id, WAIT).unwrap().unwrap()["stopReason"], "cancelled", "{cmd}");
        assert!(t.elapsed() < Duration::from_secs(3), "{cmd}");
        c.take_updates(&sid);
    }
    let t = Instant::now();
    assert_eq!(c.turn(&sid, "fake:slow 300", WAIT).unwrap(), ("end_turn".to_string(), "slow done".to_string()));
    assert!(t.elapsed() >= Duration::from_millis(300));
    assert_eq!(c.turn(&sid, "fake:sleep 20", WAIT).unwrap().1, "slept");
    std::fs::remove_dir_all(&d).unwrap();
}

/// 子进程和退出：自己退出时收掉 `bg` 的、留下 `bgleak` 的；崩掉没有回包；`exit N` 回完再退；
/// 不理 SIGTERM 的要强杀；聋了的不回、SIGTERM 照常退。
#[test]
fn children_and_exits() {
    let d = dir("exit");
    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    assert!(c.turn(&sid, "fake:bg 300", WAIT).unwrap().1.starts_with("bg "));
    assert!(c.turn(&sid, "fake:bgleak 300", WAIT).unwrap().1.starts_with("bg "));
    let pids = bg_pids(&d);
    assert!(pids.len() == 2 && alive(pids[0]) && alive(pids[1]), "{pids:?}");
    c.signal(libc::SIGTERM);
    assert_eq!(c.wait_exit(WAIT), Some(Some(143)));
    assert!(wait_gone(pids[0]), "bg 的没收掉");
    assert!(alive(pids[1]), "bgleak 的该留下");
    // SAFETY: 只发信号。收掉留下的那个。
    unsafe { libc::kill(pids[1], libc::SIGKILL) };

    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    let id = c.prompt(&sid, "fake:crash");
    assert_eq!(c.wait_exit(WAIT), Some(Some(3)));
    assert!(c.response(id, Duration::from_millis(100)).is_none(), "崩了不该有回包");

    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    assert_eq!(c.turn(&sid, "fake:exit 7", WAIT).unwrap(), ("end_turn".to_string(), "bye".to_string()));
    assert_eq!(c.wait_exit(WAIT), Some(Some(7)));

    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    c.turn(&sid, "fake:termignore", WAIT).unwrap();
    c.signal(libc::SIGTERM);
    assert_eq!(c.wait_exit(Duration::from_millis(300)), None, "不理 SIGTERM");
    assert_eq!(c.turn(&sid, "还在吗", WAIT).unwrap().1, "echo: 还在吗");
    c.signal(libc::SIGKILL);
    assert_eq!(c.wait_exit(WAIT), Some(None));

    let mut c = client(&[]);
    let sid = c.open(&d, json!([]));
    let id = c.prompt(&sid, "fake:deaf");
    c.wait_for(WAIT, |v| v["params"]["update"]["content"]["text"] == "聋了").unwrap();
    let id2 = c.prompt(&sid, "听得见吗");
    c.notify("session/cancel", json!({"sessionId": sid}));
    assert!(c.response(id, Duration::from_millis(300)).is_none() && c.response(id2, Duration::from_millis(100)).is_none());
    c.signal(libc::SIGTERM);
    assert_eq!(c.wait_exit(WAIT), Some(Some(143)));
    std::fs::remove_dir_all(&d).unwrap();
}

/// 空闲退出：没有在跑的轮次、够久没消息就自己退，顺手收掉子进程；轮次跑着的时候不退。
#[test]
fn idle_exit() {
    let d = dir("idle");
    let mut c = client(&["--fake-idle-exit-ms", "300"]);
    let sid = c.open(&d, json!([]));
    c.turn(&sid, "fake:bg 300", WAIT).unwrap();
    let pid = bg_pids(&d)[0];
    // 一轮跑 700 毫秒，比空闲时间长：跑完之前不退
    let t = Instant::now();
    assert_eq!(c.turn(&sid, "fake:sleep 700", WAIT).unwrap().1, "slept");
    assert!(t.elapsed() >= Duration::from_millis(700));
    assert_eq!(c.wait_exit(WAIT), Some(Some(0)));
    assert!(t.elapsed() >= Duration::from_millis(1000), "轮次结束以后再闲够 300 毫秒才退");
    assert!(wait_gone(pid), "退出时没收掉子进程");
    // 不设就不退
    let mut c = client(&[]);
    c.open(&d, json!([]));
    assert_eq!(c.wait_exit(Duration::from_millis(500)), None);
    std::fs::remove_dir_all(&d).unwrap();
}

/// MCP：挂了哪些服务看得到；令牌这类环境变量只认名字、不出值；断连是一个 failed 的工具调用，这一轮照常结束。
#[test]
fn mcp_attach_and_disconnect() {
    let d = dir("mcp");
    let mut c = client(&[]);
    let secret = "fyc1.0011223344556677.SECRETSECRET";
    let servers = json!([
        {"name": "finyard-coord", "command": "/nonexistent-finyard/finyard-mcp", "args": [],
         "env": [{"name": "FINYARD_COORD_TOKEN", "value": secret}, {"name": "FINYARD_COORD_ENDPOINT", "value": "unix:/x"}]},
        {"name": "other", "command": "/nonexistent-finyard/other", "args": [], "env": []},
    ]);
    let sid = c.open(&d, servers);
    assert_eq!(c.turn(&sid, "fake:mcp", WAIT).unwrap().1, "mcp: finyard-coord,other");
    assert_eq!(c.turn(&sid, "fake:mcpenv FINYARD_COORD_TOKEN", WAIT).unwrap().1, "env: 有");
    assert_eq!(c.turn(&sid, "fake:mcpenv NOPE", WAIT).unwrap().1, "env: 没有");
    let id = c.prompt(&sid, "fake:mcpdrop");
    assert_eq!(c.response(id, WAIT).unwrap().unwrap()["stopReason"], "end_turn");
    let ups = c.take_updates(&sid);
    assert_eq!(ups[0]["title"], "mcp__finyard-coord__report_progress");
    assert_eq!(
        (&ups[1]["status"], &ups[1]["content"][0]["content"]["text"]),
        (&json!("failed"), &json!("MCP server disconnected: finyard-coord"))
    );
    assert!(!format!("{ups:?}").contains("SECRET"));
    // 没挂 MCP 的会话
    let bare = c.call("session/new", json!({"cwd": d})).unwrap()["sessionId"].as_str().unwrap().to_string();
    assert_eq!(c.turn(&bare, "fake:mcp", WAIT).unwrap().1, "mcp: ");
    std::fs::remove_dir_all(&d).unwrap();
}

/// 续接：进程换了一个，`session/load` 先把说过的话重放一遍再回；MCP 重新挂上。没有的会话、不支持续接的都回错。
#[test]
fn load_replays_history() {
    let d = dir("load");
    let state = d.join("state");
    let args = ["--fake-state", state.to_str().unwrap()];
    let mut c = client(&args);
    let sid = c.open(&d, json!([]));
    c.turn(&sid, "第一句", WAIT).unwrap();
    c.turn(&sid, "fake:exit 0", WAIT).unwrap();
    assert_eq!(c.wait_exit(WAIT), Some(Some(0)));

    let mut c = client(&args);
    c.call("initialize", json!({"protocolVersion": 1})).unwrap();
    let mcp = json!([{"name": "finyard-coord", "command": "/nonexistent-finyard/finyard-mcp", "args": [], "env": []}]);
    assert_eq!(
        c.call("session/load", json!({"sessionId": sid, "cwd": d, "mcpServers": mcp})).unwrap(),
        json!({})
    );
    let ups = c.take_updates(&sid);
    let replay: Vec<(&str, &str)> = ups
        .iter()
        .map(|u| (u["sessionUpdate"].as_str().unwrap(), u["content"]["text"].as_str().unwrap()))
        .collect();
    assert_eq!(
        replay,
        [
            ("user_message_chunk", "第一句"),
            ("agent_message_chunk", "echo: 第一句"),
            ("user_message_chunk", "fake:exit 0"),
            ("agent_message_chunk", "bye"),
        ]
    );
    assert_eq!(c.turn(&sid, "fake:mcp", WAIT).unwrap().1, "mcp: finyard-coord");
    assert_eq!(c.call("session/load", json!({"sessionId": "sess-none", "cwd": d})).unwrap_err()["code"], -32002);

    let mut c = client(&["--fake-load", "unsupported"]);
    let init = c.call("initialize", json!({"protocolVersion": 1})).unwrap();
    assert_eq!(init["agentCapabilities"]["loadSession"], false);
    assert_eq!(c.call("session/load", json!({"sessionId": sid, "cwd": d})).unwrap_err()["code"], -32601);
    std::fs::remove_dir_all(&d).unwrap();
}

/// 别的 crate 的测试靠 `find_bin` 找到它。
#[test]
fn find_bin_locates_the_built_binary() {
    let found = finyard_fake_acp::find_bin().expect("找不到 fake-acp");
    assert_eq!(found.canonicalize().unwrap(), Path::new(EXE).canonicalize().unwrap());
}

/// 握手的几种坏法，和不认识的消息。
#[test]
fn init_modes_and_unknown() {
    let mut c = client(&["--fake-init", "none"]);
    let id = c.request("initialize", json!({"protocolVersion": 1}));
    assert!(c.response(id, Duration::from_millis(300)).is_none());
    let mut c = client(&["--fake-init", "bad"]);
    c.request("initialize", json!({"protocolVersion": 1}));
    assert!(c.wait_for(WAIT, |v| v.get("_raw").is_some()).is_some());
    let mut c = client(&["--fake-init", "exit"]);
    c.request("initialize", json!({"protocolVersion": 1}));
    assert_eq!(c.wait_exit(WAIT), Some(Some(4)));
    let mut c = client(&["--fake-init-delay-ms", "300"]);
    let t = Instant::now();
    c.call("initialize", json!({"protocolVersion": 1})).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(300));
    // 不认识的通知和请求：宿主回 -32601，它照常把这一轮回完
    let d = dir("unknown");
    let sid = c.call("session/new", json!({"cwd": d})).unwrap()["sessionId"].as_str().unwrap().to_string();
    let id = c.prompt(&sid, "fake:unknown");
    let req = c.wait_for(WAIT, |v| v["method"] == "fake/unknown_request").unwrap();
    c.send(&json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "Method not found"}}));
    assert_eq!(c.response(id, WAIT).unwrap().unwrap()["stopReason"], "end_turn");
    assert!(c.seen.iter().any(|v| v["method"] == "fake/unknown_note"));
    assert_eq!(c.take_text(&sid), "unknown: -32601");
    std::fs::remove_dir_all(&d).unwrap();
}
