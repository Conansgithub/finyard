//! 协调工具桥（`finyard-mcp`）：把代理的 MCP 工具调用转给主程序的代理通道。
//!
//! - 工具表就是核心那一张（[`tools::TOOLS`]），正好 6 个，没有批准、回答类的；
//! - 参数先在这里核对一遍，缺的、错的、多的一次说全，代理照着重写；主程序那边再核对一遍；
//! - 是谁只看令牌。令牌从环境变量来，不接受参数里写的，也不出现在任何输出里；
//! - 每调一次连一次主程序，不留连接：主程序重启、令牌作废都当场知道。
//!
//! # 提供方怎么挂上它
//!
//! 起外部代理的时候，把它写进代理的 MCP 服务表（标准输入输出那一种），环境变量取自 `start`、`send`、`deliver` 带来的 `coord_env`。
//! ACP 的 `session/new`、`session/load` 的 `mcpServers` 里，`env` 是**数组**，一项一个 `{"name","value"}`，写成对象的代理会回参数错：
//!
//! ```json
//! {"name": "finyard-coord", "command": "<finyard-mcp 的绝对路径>", "args": [],
//!  "env": [{"name": "FINYARD_COORD_TOKEN", "value": "<coord_env.token>"},
//!          {"name": "FINYARD_COORD_ENDPOINT", "value": "<coord_env.endpoint>"}]}
//! ```
//!
//! 代理自己的配置文件（例如 Claude Code 的 `.mcp.json`）里，同样的两项是对象：`"env": {"FINYARD_COORD_TOKEN": "…", …}`。
//!
//! 令牌只能放在环境变量里，不能放进命令行参数（别的进程看得到）。没有这两个变量也能起、能列工具，调用时回 `no_channel`。
//! 没做成的调用是 `isError: true`，`structuredContent` 是 `{"error":{"code":…,"text":…}}`；`code` 除了核心回的那些，
//! 这里自己加两种：`no_channel`（没接通道）、`unreachable`（连不上主程序，或者没回完就断了）。

use finyard_core::coord::listen::{REQUEST_MAX, SCHEME};
use finyard_core::coord::tools;
use finyard_plugin::agent::{ENV_COORD_ENDPOINT, ENV_COORD_TOKEN};
use finyard_plugin::proto::CallError;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// 代理发来的一行、主程序回的一行最多多少字节。和主程序那头一个请求的上限一样：再长它也不收，这里不白占内存。
const LINE_MAX: u64 = REQUEST_MAX;
/// 等主程序回包。比主程序那边办事的 10 秒长。
const TIMEOUT: Duration = Duration::from_secs(15);
/// 认的协议版本，新的在前。对方要的不在里面，就回最新的，由它决定接不接。
const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "和别的代理、和人协调用的工具。收到带交办号的活，做完一定要调 report_result 交回，做不了调 escalate；\
有事要人定调 ask 或 request_approval，批不批只有人能答。交办、提问以后不用等着，有下文会再发一条消息给你。";

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

/// 连回主程序的那一头。
#[derive(Default)]
pub struct Link {
    path: Option<PathBuf>,
    token: Option<String>,
}

impl Link {
    pub fn from_env() -> Link {
        let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        Link::new(var(ENV_COORD_ENDPOINT).as_deref(), var(ENV_COORD_TOKEN))
    }

    /// 端点只认 `unix:<绝对路径>`。
    pub fn new(endpoint: Option<&str>, token: Option<String>) -> Link {
        let path = endpoint.and_then(|e| e.strip_prefix(SCHEME)).map(PathBuf::from).filter(|p| p.is_absolute());
        Link { path, token }
    }

    /// 调一个工具（参数已经核对过）。
    fn call(&self, tool: &str, args: &Value) -> Result<Value, CallError> {
        let (Some(path), Some(token)) = (&self.path, &self.token) else {
            return Err(err("no_channel", "这个会话没有接协调通道，协调工具用不了"));
        };
        let lost = |e: io::Error| err("unreachable", format!("连不上主程序：{e}"));
        let mut s = UnixStream::connect(path).map_err(lost)?;
        s.set_read_timeout(Some(TIMEOUT)).map_err(lost)?;
        s.set_write_timeout(Some(TIMEOUT)).map_err(lost)?;
        s.write_all(format!("{}\n", json!({"token": token, "tool": tool, "args": args})).as_bytes())
            .map_err(lost)?;
        let mut line = vec![];
        BufReader::new(&s).take(LINE_MAX).read_until(b'\n', &mut line).map_err(lost)?;
        let mut v: Value = serde_json::from_slice(&line).map_err(|_| err("unreachable", "主程序没回完就断了，不知道办了没有"))?;
        match v["err"].take() {
            Value::Null => Ok(v["ok"].take()),
            e => Err(serde_json::from_value(e).unwrap_or_else(|_| err("failed", "主程序回了看不懂的错误"))),
        }
    }
}

/// 工具做成了、没做成都是一个 `result`（没做成的 `isError`），这样模型看得到原因、能改了再来。
fn tool_result(r: Result<Value, CallError>) -> Value {
    let (v, bad) = match r {
        Ok(v) => (v, false),
        Err(e) => (json!({ "error": e }), true),
    };
    json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": bad})
}

/// 一个请求的回答：`Ok` 是 `result`，`Err` 是 JSON-RPC 的错误码和说明。
fn handle(method: &str, params: &Value, link: &Link) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let want = params["protocolVersion"].as_str().unwrap_or("");
            let version = PROTOCOLS.iter().find(|p| **p == want).unwrap_or(&PROTOCOLS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "finyard", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools::listing()})),
        "tools/call" => {
            let name = params["name"].as_str().ok_or((-32602, "缺 name".to_string()))?;
            if tools::find(name).is_none() {
                return Err((-32602, format!("没有工具 {name}")));
            }
            let none = json!({});
            let args = match &params["arguments"] {
                Value::Null => &none,
                a => a,
            };
            Ok(tool_result(tools::check(name, args).and_then(|_| link.call(name, args))))
        }
        _ => Err((-32601, format!("没有方法 {method}"))),
    }
}

/// 一行进，要回的就给出一行。通知（没有 `id`）不回。
fn answer(line: &[u8], link: &Link) -> Option<Value> {
    let fail = |id: Value, code: i64, text: String| Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}));
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return fail(Value::Null, -32700, "不是 JSON".into());
    };
    let id = v["id"].clone();
    let Some(method) = v["method"].as_str() else {
        // 对方回我们的（我们不发请求）不管；别的是坏请求
        let reply = v.get("result").is_some() || v.get("error").is_some();
        return if reply {
            None
        } else {
            fail(Value::Null, -32600, "不是一个请求".into())
        };
    };
    if id.is_null() {
        return None;
    }
    match handle(method, &v["params"], link) {
        Ok(r) => Some(json!({"jsonrpc": "2.0", "id": id, "result": r})),
        Err((code, text)) => fail(id, code, text),
    }
}

/// 主循环：一行一条，一条办完再办下一条。读到头返回。
pub fn serve(input: &mut impl BufRead, out: &mut impl Write, link: &Link) -> io::Result<()> {
    let mut line = vec![];
    loop {
        line.clear();
        let n = input.by_ref().take(LINE_MAX + 1).read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        let reply = if n as u64 > LINE_MAX {
            // 太长的一行：读掉剩下的，不留在内存里
            while !line.ends_with(b"\n") {
                line.clear();
                if input.by_ref().take(LINE_MAX).read_until(b'\n', &mut line)? == 0 {
                    break;
                }
            }
            Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "一行太长"}}))
        } else if line.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            answer(&line, link)
        };
        // 用过一次大的不一直占着
        if line.capacity() > 64 * 1024 {
            line = vec![];
        }
        if let Some(r) = reply {
            out.write_all(format!("{r}\n").as_bytes())?;
            out.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(lines: &str) -> Vec<Value> {
        let mut out = vec![];
        serve(&mut lines.as_bytes(), &mut out, &Link::default()).unwrap();
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn req(id: u64, method: &str, params: Value) -> String {
        format!("{}\n", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
    }

    /// 握手：对方要的版本认得就用它的，不认得回最新的；通知不回；不认识的方法、坏行各有各的错误码。
    #[test]
    fn handshake_and_errors() {
        let v = talk(
            &(req(1, "initialize", json!({"protocolVersion": "2025-03-26"}))
                + "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\n"
                + &req(2, "initialize", json!({"protocolVersion": "1999-01-01"}))
                + &req(3, "ping", Value::Null)
                + &req(4, "resources/list", Value::Null)
                + "not json\n[]\n{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n"),
        );
        assert_eq!(v.len(), 6, "{v:?}");
        assert_eq!((&v[0]["id"], &v[0]["result"]["protocolVersion"]), (&json!(1), &json!("2025-03-26")));
        assert_eq!(v[1]["result"]["protocolVersion"], PROTOCOLS[0]);
        assert_eq!((&v[2]["id"], &v[2]["result"]), (&json!(3), &json!({})));
        let codes: Vec<i64> = v[3..].iter().map(|x| x["error"]["code"].as_i64().unwrap()).collect();
        assert_eq!(codes, [-32601, -32700, -32600]);
    }

    /// 正好 6 个工具，没有批准、回答类的；调不在表里的回协议错误。
    #[test]
    fn six_tools_and_no_approval() {
        let v = talk(&(req(1, "tools/list", json!({})) + &req(2, "tools/call", json!({"name": "answer", "arguments": {}}))));
        let names: Vec<&str> = v[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["assign", "report_result", "report_progress", "ask", "escalate", "request_approval"]);
        assert_eq!(v[1]["error"]["code"], -32602);
    }

    /// 缺必填项：当场回结构化的错误，一次说全；参数对了、没接通道的回 `no_channel`。
    #[test]
    fn bad_args_are_structured() {
        let call = |id, name: &str, args: Value| req(id, "tools/call", json!({"name": name, "arguments": args}));
        let v = talk(
            &(call(1, "assign", json!({"title": "t", "sql": "x"})) + &call(2, "ask", json!({"question": "q"})) + &req(3, "tools/call", json!({"name": "ask"}))),
        );
        let r = &v[0]["result"];
        let e = &r["structuredContent"]["error"];
        assert_eq!((&r["isError"], &e["code"]), (&json!(true), &json!("bad_args")));
        let text = e["text"].as_str().unwrap();
        assert!(text.contains("缺 to") && text.contains("缺 body") && text.contains("没有参数 sql"), "{text}");
        assert_eq!(
            serde_json::from_str::<Value>(r["content"][0]["text"].as_str().unwrap()).unwrap(),
            r["structuredContent"]
        );
        assert_eq!(v[1]["result"]["structuredContent"]["error"]["code"], "no_channel");
        assert_eq!(v[2]["result"]["structuredContent"]["error"]["code"], "bad_args");
        let v = talk(&call(4, "ask", json!({"question": "q", "from": "别人"})));
        assert_eq!(v[0]["result"]["structuredContent"]["error"]["code"], "denied");
    }

    /// 太长的一行丢掉，后面的照常；端点只认 `unix:` 加绝对路径。
    #[test]
    fn long_lines_and_endpoints() {
        let v = talk(&(format!("{}\n", "x".repeat(3 * LINE_MAX as usize)) + &req(7, "ping", Value::Null)));
        assert_eq!((v.len(), &v[0]["error"]["code"], &v[1]["id"]), (2, &json!(-32600), &json!(7)));
        for bad in ["tcp:1.2.3.4:5", "unix:relative", "/no/scheme", ""] {
            assert!(Link::new(Some(bad), Some("t".into())).path.is_none(), "{bad}");
        }
        let e = Link::new(Some("unix:/nonexistent-finyard/x.sock"), Some("secret-token".into()))
            .call("ask", &json!({}))
            .unwrap_err();
        assert!(e.code == "unreachable" && !e.text.unwrap().contains("secret-token"));
    }
}
