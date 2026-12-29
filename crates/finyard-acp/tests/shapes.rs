//! `fake-acp` 演不出来的：真代理的消息形状（请求号是字符串、先报在跑再报等批准、续接时重放工具调用、换模型的两种方法、
//! 累计美元）、轮次外面的动静、没收尾的工具。拿一段 `/bin/sh` 脚本当代理，照实测到的样子回。
//! 最后一项证明引擎只认 `Driver`：换一个没有进程的驱动，引擎一行不改。
mod common;
use common::*;
use finyard_acp::driver::*;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;

const AGENT: &str = r#"
sid=s-1
out() { printf '%s\n' "$1"; }
up() { out "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$sid\",\"update\":$1}}"; }
say() { up "{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"$1\",\"content\":{\"type\":\"text\",\"text\":\"$2\"}}"; }
tool() { up "{\"sessionUpdate\":\"$1\",\"toolCallId\":\"$2\",\"name\":\"run_command\",\"kind\":\"$5\",\"title\":\"$4\",\"status\":\"$3\",\"rawInput\":{\"CommandLine\":\"$4\"}}"; }
ok() { out "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$1}"; }
end() { ok "{\"stopReason\":\"end_turn\",\"usage\":{\"inputTokens\":10,\"outputTokens\":3}}"; }
models='"models":{"currentModelId":"m:high","availableModels":[{"modelId":"m:high","name":"M (High)"},{"modelId":"m:low","name":"M (Low)"}]}'
while read -r l; do
  id=$(printf '%s' "$l" | sed -n 's/.*"id":\([0-9]*\),.*/\1/p')
  case "$l" in
    *'"method":"initialize"'*) ok '{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"version":"9.9"}}' ;;
    *'"method":"session/new"'*) ok "{\"sessionId\":\"$sid\",$models}" ;;
    *'"method":"session/load"'*)
      up '{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"旧话"}}'
      tool tool_call old completed "echo old" execute; say step-1 "旧回答"
      ok "{\"sessionId\":\"$sid\",$models}" ;;
    *'"method":"session/set_model"'*'"modelId":"m:bad"'*) out "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"no quota\"}}" ;;
    *'"method":"session/set_model"'*) echo "$l" >> set_model.txt; ok '{}' ;;
    *'"text":"perm"'*|*'"text":"always"'*)
      once=allow_once; case "$l" in *always*) once=allow_always ;; esac
      tool tool_call t1 in_progress "touch a.txt" execute; tool tool_call_update t1 pending "touch a.txt" execute
      out "{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"$sid\",\"toolCall\":{\"toolCallId\":\"t1\"},\"options\":[{\"optionId\":\"yes\",\"name\":\"Allow\",\"kind\":\"$once\"},{\"optionId\":\"no\",\"name\":\"Deny\",\"kind\":\"reject_once\"}]}}"
      p=$id; read -r a; id=$p; echo "$a" >> answers.txt
      case "$a" in
        *'"id":"1"'*'"optionId":"yes"'*) tool tool_call_update t1 completed "touch a.txt" execute; say step-4 "ok" ;;
        *) tool tool_call_update t1 failed "touch a.txt" execute; say step-4 "no" ;;
      esac
      end ;;
    *'"text":"later"'*)
      tool tool_call t2 in_progress "sleep 1" execute; say a "started"; end
      sleep 1; tool tool_call_update t2 completed "sleep 1" execute; say b "done later" ;;
    *'"text":"lateperm"'*)
      tool tool_call t9 in_progress "make" execute; end; sleep 0.3
      out "{\"jsonrpc\":\"2.0\",\"id\":\"9\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"$sid\",\"toolCall\":{\"toolCallId\":\"t9\"},\"options\":[{\"optionId\":\"yes\",\"name\":\"Allow\",\"kind\":\"allow_once\"},{\"optionId\":\"no\",\"name\":\"Deny\",\"kind\":\"reject_once\"}]}}"
      read -r a; tool tool_call_update t9 completed "make" execute ;;
    *'"text":"forgot"'*) tool tool_call t3 in_progress "x" execute; end ;;
    *'"text":"bgcmd"'*) tool tool_call t4 in_progress "sleep" execute; /bin/sleep 300 >/dev/null 2>&1 & echo $! >> bg.pid; end ;;
    *'"text":"cost '*)
      n=$(printf '%s' "$l" | sed -n 's/.*"text":"cost \([0-9.]*\)".*/\1/p')
      up "{\"sessionUpdate\":\"usage_update\",\"used\":1,\"size\":9,\"cost\":{\"amount\":$n,\"currency\":\"USD\"}}"; end ;;
    *'"text":"assign agy"'*)
      a='"toolCallId":"t5","name":"call_mcp_tool","kind":"execute","title":"MCP Tool assign","rawInput":{"Arguments":{"to":"a"},"ServerName":"finyard-coord","ToolName":"assign"}'
      up "{\"sessionUpdate\":\"tool_call\",$a,\"status\":\"in_progress\"}"; up "{\"sessionUpdate\":\"tool_call_update\",$a,\"status\":\"completed\",\"rawOutput\":\"sent\"}"; end ;;
    *'"text":"assign claude"'*)
      up '{"sessionUpdate":"tool_call","toolCallId":"t6","name":"mcp__finyard-coord__assign","kind":"other","title":"finyard-coord: assign","status":"pending","rawInput":{},"content":[]}'
      up '{"sessionUpdate":"tool_call_update","toolCallId":"t6","rawInput":{"to":"a"}}'
      up '{"sessionUpdate":"tool_call_update","toolCallId":"t6","status":"completed","rawOutput":[{"type":"text","text":"sent"}]}'; end ;;
    *'"text":"assign no"'*) tool tool_call t7 completed "grep mcp__finyard-coord__assign ." execute; end ;;
    *'"text":"drop bash"'*)
      up '{"sessionUpdate":"tool_call","toolCallId":"t0","name":"run_command","kind":"execute","title":"npm test","status":"failed","rawInput":{"CommandLine":"npm test"},"rawOutput":"mcp client test: finyard-coord: connection closed"}'; end ;;
    *'"text":"drop agy"'*)
      a='"toolCallId":"t8","name":"call_mcp_tool","kind":"execute","title":"MCP Tool inbox","rawInput":{"ServerName":"finyard-coord","ToolName":"inbox"}'
      up "{\"sessionUpdate\":\"tool_call\",$a,\"status\":\"failed\",\"rawOutput\":\"MCP error -32000: Connection closed\"}"
      up "{\"sessionUpdate\":\"tool_call_update\",\"toolCallId\":\"t8\"}"; end ;;
    *'"method":"session/prompt"'*) say z "echo"; end ;;
  esac
done
"#;

fn h(name: &str) -> H {
    H::script(name, quick(), AGENT)
}

/// 请求号是字符串 `"1"`：原样带回。卡片上没写的字从工具调用那里拿。只有「以后都允许」时不替人升级，卡片留着。
#[test]
fn string_ids_and_permission_options() {
    let h = h("ids");
    let c = h.start("perm");
    let card = h.wait_card(&c);
    assert_eq!(
        (&card["summary"], &card["input"]),
        (&json!("跑 touch a.txt"), &json!(r#"{"CommandLine":"touch a.txt"}"#))
    );
    h.ok("answer", json!({"conv": c, "req": card["req"], "allow": true}));
    let items = h.wait_turns(&c, 1);
    assert_eq!((texts(&items), &last(&items, "tool")["state"]), (vec!["ok"], &json!("done")));
    assert_eq!(last(&items, "turn_end")["tokens"], json!({"input": 10, "output": 3}));
    h.send(&c, "always");
    let card = h.wait_card(&c);
    assert_eq!(h.code("answer", json!({"conv": c, "req": card["req"], "allow": true})), "unsupported");
    assert_eq!(h.wait_card(&c)["req"], card["req"], "卡片还在");
    h.ok("answer", json!({"conv": c, "req": card["req"], "allow": false}));
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["ok", "no"]);
    let sent: Vec<Value> = std::fs::read_to_string(h.cwd.join("answers.txt"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(sent[0]["id"], "1");
    assert_eq!(sent[1]["result"], json!({"outcome": {"outcome": "selected", "optionId": "no"}}));
}

/// 换模型：在跑时马上换；停着时记下，唤醒后先换好再说话；续接时重放的旧话、旧工具不再记一遍；没换成的说原因。
#[test]
fn models_follow_the_session() {
    let h = h("models");
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let c = h.start_with("hi", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    assert_eq!(h.summary(&c)["model"], "m:high");
    let info = h.events(1).into_iter().rfind(|e| e.0 == "info").unwrap().1;
    assert_eq!(
        info["models"][1],
        json!({"value": "m:low", "name": "M (Low)", "description": "", "backend": "fake-acp"})
    );
    assert_eq!(h.code("set_model", json!({"conv": c, "model": "nope"})), "bad_args");
    h.ok("set_model", json!({"conv": c, "model": "m:low"}));
    h.wait_item(&c, |i| i["text"] == "换成了 m:low");
    h.wait_state(&c, "stopped");
    let n = h.items(&c).len();
    h.send(&c, "hi");
    let items = h.wait_turns(&c, 2);
    let kinds: Vec<&str> = items[n..].iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["note", "user", "text", "turn_end"]);
    assert_eq!(h.summary(&c)["model"], "m:low");
    let sent = std::fs::read_to_string(h.cwd.join("set_model.txt")).unwrap();
    assert_eq!(sent.lines().count(), 2, "续接以后它回到了默认的，要再换一次");
}

/// 一轮结束了工具还没收尾：算后台任务，有它在不停、不倒计时；它做完、代理在轮次外面说的话照样记。
#[test]
fn background_tool_keeps_the_session_alive() {
    let h = h("bg");
    let c = h.start_with("later", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    let s = h.summary(&c);
    assert_eq!((&s["state_5"], &s["bg"]), (&json!("idle"), &json!(1)));
    assert!(s.get("idle_deadline_ms").is_none());
    let said = h.wait_item(&c, |i| i["text"] == "done later");
    assert!(said["n"].as_u64() > last(&h.items(&c), "turn_end")["n"].as_u64());
    assert_eq!((&last(&h.items(&c), "tool")["state"], &h.summary(&c)["bg"]), (&json!("done"), &json!(0)));
    h.wait_state(&c, "stopped");
    assert_eq!(last(&h.items(&c), "text")["open"], false);
    // 真有命令在跑：过了空闲时间也不停，一次性交办也不停；命令没了才停，并且说一声
    let b = h.start_with("bgcmd", json!({"ephemeral": true}));
    h.wait_turns(&b, 1);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!((&h.summary(&b)["state_5"], &h.summary(&b)["bg"]), (&json!("idle"), &json!(1)));
    finyard_core::reap::sig(h.bg_pids()[0], libc::SIGKILL);
    h.wait_state(&b, "stopped");
    assert!(h.wait_note(&b, "exited").contains("一直没收尾"));
    assert_eq!(last(&h.items(&b), "tool")["state"], "interrupted");
}

/// 代理忘了报收尾、又什么都没在跑：照样按时停，不会一直占着。
#[test]
fn forgotten_tool_does_not_pin_the_process() {
    let h = h("forgot");
    let c = h.start_with("forgot", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    assert_eq!(h.summary(&c)["bg"], 1);
    h.wait_state(&c, "stopped");
    assert_eq!(h.agents(), [0; 0]);
}

/// 花费：代理报的是会话累计，每一轮记差出来的；唤醒以后接着减。交办出去还没下文的是 `waiting_agent`。
#[test]
fn cost_deltas_and_waiting_agent() {
    let h = h("cost");
    let c = h.start_with("cost 0.25", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    h.wait_state(&c, "stopped");
    h.send(&c, "cost 0.75");
    let items = h.wait_turns(&c, 2);
    let usd: Vec<f64> = items.iter().filter_map(|i| i["turn_usd"].as_f64()).collect();
    assert_eq!((usd, h.summary(&c)["total_usd"].as_f64()), (vec![0.25, 0.5], Some(0.75)));
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let info = h.wait(2000, "info", || h.events(1).into_iter().find(|e| e.0 == "info")).1;
    assert_eq!((&info["today_usd"], &info["capabilities"]["budget_usd"]), (&json!(0.75), &json!(true)));
}

/// 交办出去以后是「等别的代理」：`agy` 和 Claude Code 的桥报协调工具的样子不一样，都要认得；命令里碰巧有这些字的不算。
/// 协调工具断了的，同一件事只说一次。
#[test]
fn coord_tools_in_both_shapes() {
    let h = h("assign");
    let c = h.start("assign no");
    h.wait_turns(&c, 1);
    h.wait_state(&c, "idle");
    for (n, how) in ["assign agy", "assign claude"].iter().enumerate() {
        h.send(&c, how);
        let items = h.wait_turns(&c, 2 * n + 2);
        assert_eq!(last(&items, "tool")["name"], "mcp__finyard-coord__assign", "{how}");
        let s = h.wait_state(&c, "waiting_agent");
        assert!(s["state"] == "idle" && s["idle_deadline_ms"].is_u64(), "等别的代理时照样倒计时：{s}");
        h.send(&c, "hi");
        h.wait_turns(&c, 2 * n + 3);
        h.wait_state(&c, "idle");
    }
    h.send(&c, "drop agy");
    let items = h.wait_turns(&c, 6);
    let notes: Vec<&Value> = items.iter().filter(|i| i["kind"] == "note" && i["what"] == "mcp").collect();
    assert!(notes.len() == 1 && notes[0]["text"].as_str().unwrap().contains("协调工具断开了"), "{notes:?}");
}

/// 普通命令失败，输出里碰巧有「mcp」「connection closed」：不当成 MCP 断了，不重启代理。
#[test]
fn command_output_is_not_a_lost_mcp() {
    let h = h("bashlost");
    let c = h.start("drop bash");
    let items = h.wait_turns(&c, 1);
    assert_eq!(
        (&last(&items, "tool")["name"], &last(&items, "tool")["state"]),
        (&json!("Bash"), &json!("error"))
    );
    h.send(&c, "hi");
    let items = h.wait_turns(&c, 2);
    assert!(!items.iter().any(|i| i["kind"] == "note"), "{items:?}");
    assert_eq!(h.log_lines("启动 ").len(), 1, "还是原来那个代理");
}

/// 握手以前就关了输出、人还在：停掉它，算接不上，不自己一遍遍重起。人再说一句才再试一次。
#[test]
fn closed_output_before_ready_is_not_retried() {
    let h = H::script("mute", quick(), "exec >&-\nexec /bin/sleep 60\n");
    let c = h.start("hi");
    let s = h.wait(8000, "停下", || Some(h.summary(&c)).filter(|s| s["state"] == "broken"));
    assert_eq!(s["queued"].as_array().unwrap().len(), 1, "话还排着");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(h.log_lines("启动 ").len(), 1, "没人说话不自己重试");
    h.send(&c, "再试");
    h.wait(2000, "再起一次", || (h.log_lines("启动 ").len() == 2).then_some(()));
}

/// 重新挂协调工具要重启代理：后台任务还在跑时不重启，说一声；做完了以后的下一句话才挂。
#[test]
fn remount_waits_for_background_tools() {
    let h = h("remount");
    h.bridge();
    let c = h.start("later");
    h.wait_turns(&c, 1);
    let coord = json!({"token": "fyc1.x.Y", "endpoint": "unix:/tmp/x"});
    h.ok("send", json!({"conv": c, "text": "hi", "coord_env": coord}));
    assert!(h.wait_note(&c, "mcp").contains("先不重启"));
    let items = h.wait_turns(&c, 2);
    assert_eq!(
        (texts(&items), &last(&items, "tool")["state"]),
        (vec!["started", "done later", "echo"], &json!("done"))
    );
    assert_eq!(h.log_lines("启动 ").len(), 1, "还是原来那个代理");
    h.send(&c, "hi");
    h.wait_turns(&c, 3);
    assert!(h.wait_note(&c, "woke").contains("协调工具重新挂上了"));
    assert_eq!(h.log_lines("启动 ").len(), 2);
}

/// 一轮完了、后台的活才来要权限：人没答就一直等着，答了、做完了才照常倒计时。
#[test]
fn card_after_the_turn_keeps_the_session_alive() {
    let h = h("lateperm");
    let c = h.start_with("lateperm", json!({"idle_stop_secs": 1}));
    h.wait_turns(&c, 1);
    let card = h.wait_card(&c);
    std::thread::sleep(Duration::from_millis(1600));
    let s = h.summary(&c);
    assert_eq!((&s["state_5"], &s["idle_deadline_ms"]), (&json!("waiting_human"), &Value::Null), "{s}");
    h.ok("answer", json!({"conv": c, "req": card["req"], "allow": true}));
    h.wait_state(&c, "stopped");
    assert_eq!(last(&h.items(&c), "tool")["state"], "done");
}

// ───────────── 换一种驱动

/// 没有进程的驱动：说什么回什么。
struct Echo(Emit);

fn echo(o: Open) -> Result<Box<dyn Driver>, String> {
    let how = if o.session.is_some() { How::Resumed } else { How::New };
    let ready = Ready {
        session: "e1".into(),
        how,
        version: "1".into(),
        models: vec![],
        model: "echo".into(),
        model_err: None,
    };
    (o.emit)(Event::Ready(ready), 0);
    Ok(Box::new(Echo(o.emit)))
}

impl Driver for Echo {
    fn start_turn(&mut self, text: &str) -> Result<(), String> {
        let text = format!("回：{text}");
        (self.0)(Event::Text { msg: None, text }, 1);
        let end = TurnEnd {
            stopped: Stopped::Done,
            tokens: None,
            cost_usd: None,
        };
        (self.0)(Event::TurnEnd(end), 1);
        Ok(())
    }
    fn cancel(&mut self) {}
    fn reply_permission(&mut self, _: &str, _: Pick) -> Result<(), Err> {
        Err(err("gone", "没有卡片"))
    }
    fn set_model(&mut self, _: &str) -> Result<(), Err> {
        Err(err("unsupported", "不能换"))
    }
    fn shutdown(&mut self, _: Halt) {
        (self.0)(Event::Gone("没有进程".into()), 0);
    }
}

#[test]
fn engine_runs_on_any_driver() {
    let mut b = fake_backend("echo-drv", "/usr/bin/true".into(), vec![]);
    b.open = echo;
    let h = H::build(tmp("driver"), quick(), vec![b], None);
    let c = h.start_with("你好", json!({"backend": "echo-drv", "ephemeral": true}));
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["回：你好"]);
    h.wait_state(&c, "stopped");
    h.send(&c, "再说");
    assert_eq!(texts(&h.wait_turns(&c, 2)), ["回：你好", "回：再说"]);
    assert!(h.wait_note(&c, "woke").contains("接上了原来的会话"));
}

/// 每次起的驱动各自往回说话的口子，按起的先后。
static MOUTHS: Mutex<Vec<Emit>> = Mutex::new(vec![]);

fn kept(o: Open) -> Result<Box<dyn Driver>, String> {
    MOUTHS.lock().unwrap().push(o.emit.clone());
    echo(o)
}

/// 停掉的那个代理迟到的话、迟到的「没了」：都不算到现在这个头上。
#[test]
fn late_events_from_an_old_agent_are_dropped() {
    let mut b = fake_backend("kept-drv", "/usr/bin/true".into(), vec![]);
    b.open = kept;
    let h = H::build(tmp("late"), quick(), vec![b], None);
    let c = h.start_with("一", json!({"backend": "kept-drv", "idle_stop_secs": 1}));
    h.wait_state(&c, "stopped");
    h.ok("set_policy", json!({"conv": c, "idle_stop_secs": 900}));
    h.send(&c, "二");
    h.wait_turns(&c, 2);
    let old = MOUTHS.lock().unwrap()[0].clone();
    let text = "迟到的".to_string();
    old(Event::Text { msg: None, text }, 1);
    old(Event::Gone("迟到的".into()), 0);
    h.send(&c, "三");
    assert_eq!(texts(&h.wait_turns(&c, 3)), ["回：一", "回：二", "回：三"]);
    assert_eq!(h.summary(&c)["state_5"], "idle");
    assert_eq!(MOUTHS.lock().unwrap().len(), 2, "没有多起一个");
}
