//! 代理通道的 6 个协调工具。代理（经协调工具桥、带令牌）只能调这 6 个。
//!
//! 这张表里没有、以后也不加任何「批准、允许、回答」类的工具：答待处理只有人通道（`host.needs` 的 `answer`）一条路。
//! 下面的 `no_tool_can_answer` 测试守着这一条。

use finyard_plugin::proto::CallError;
use serde_json::{Map, Value, json};

/// 一个参数是什么样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 字符串，1 到这么多个字
    Text(usize),
    /// 字符串数组：最多几个、每个最多几个字
    Texts(usize, usize),
    /// 只能是这几个字之一
    OneOf(&'static [&'static str]),
    /// 不小于 1 的整数，最大这么多
    Count(u64),
}

#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    pub required: bool,
    pub about: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Tool {
    pub name: &'static str,
    pub about: &'static str,
    pub fields: &'static [Field],
}

const fn req(name: &'static str, kind: Kind, about: &'static str) -> Field {
    Field {
        name,
        kind,
        required: true,
        about,
    }
}

const fn opt(name: &'static str, kind: Kind, about: &'static str) -> Field {
    Field {
        name,
        kind,
        required: false,
        about,
    }
}

const TASK: Field = opt("task_id", Kind::Text(64), "和哪个交办有关");
const OPTIONS: Field = opt("options", Kind::Texts(3, 40), "给人选的固定选项，最多 3 个；不给就是「知道了」一个");

/// 全部工具。顺序就是给代理看的顺序。
pub const TOOLS: [Tool; 6] = [
    Tool {
        name: "assign",
        about: "把一件事交给另一个代理做。回交办号；对方交回或失败时你会收到下文",
        fields: &[
            req("to", Kind::Text(200), "交给谁：能起的代理名，或者一个已有的会话号"),
            req("title", Kind::Text(200), "一句话说清要做什么"),
            req("body", Kind::Text(16_000), "做这件事要知道的全部：背景、范围、怎么算做完"),
            opt("worktree", Kind::Text(19), "在哪个工作区做（wt_id）"),
            opt("reply_by_secs", Kind::Count(86_400), "多少秒内要交回，过了算超时"),
            opt("max_turns", Kind::Count(1000), "对方最多做几轮。到了还没交回就停下来问人；不写不限"),
        ],
    },
    Tool {
        name: "report_result",
        about: "交回一件交办的结果。交回以后这件交办了结",
        fields: &[
            req("task_id", Kind::Text(64), "交回哪个交办"),
            req("summary", Kind::Text(16_000), "做了什么、结果是什么、还剩什么"),
            opt("status", Kind::OneOf(&["done", "failed"]), "做成了还是没做成；不写是 done"),
            opt("evidence", Kind::Texts(20, 500), "证据：提交号、文件、命令和它的输出"),
        ],
    },
    Tool {
        name: "report_progress",
        about: "汇报进展。只记一笔，不打断、不叫醒任何人",
        fields: &[req("task_id", Kind::Text(64), "哪个交办的进展"), req("text", Kind::Text(2000), "现在到哪了")],
    },
    Tool {
        name: "ask",
        about: "有一件事要人定。进待处理，人答了你会收到",
        fields: &[req("question", Kind::Text(2000), "要人定什么"), OPTIONS, TASK],
    },
    Tool {
        name: "escalate",
        about: "这件事做不了或者不该接着做，上报给人。带了交办号的，那件交办算失败了结",
        fields: &[req("reason", Kind::Text(2000), "为什么做不了、卡在哪"), TASK],
    },
    Tool {
        name: "request_approval",
        about: "做一件要人点头的事之前请求批准。进待处理；批不批只有人能答",
        fields: &[
            req("title", Kind::Text(200), "要批准的是什么"),
            req("detail", Kind::Text(2000), "会改什么、有什么后果"),
            opt("options", Kind::Texts(3, 40), "给人选的固定选项，最多 3 个；不给就是「批准」「不批准」"),
            TASK,
        ],
    },
];

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

fn err(code: &str, text: impl Into<String>) -> CallError {
    CallError {
        code: code.into(),
        text: Some(text.into()),
    }
}

fn check_field(f: &Field, v: &Value) -> Result<(), String> {
    let text_ok = |v: &Value, max: usize| v.as_str().is_some_and(|s| !s.is_empty() && s.chars().count() <= max);
    let ok = match f.kind {
        Kind::Text(max) => text_ok(v, max),
        Kind::Texts(n, max) => v.as_array().is_some_and(|a| !a.is_empty() && a.len() <= n && a.iter().all(|x| text_ok(x, max))),
        Kind::OneOf(set) => v.as_str().is_some_and(|s| set.contains(&s)),
        Kind::Count(max) => v.as_u64().is_some_and(|n| (1..=max).contains(&n)),
    };
    if ok {
        return Ok(());
    }
    Err(match f.kind {
        Kind::Text(max) => format!("{} 要是 1 到 {max} 个字的字符串", f.name),
        Kind::Texts(n, max) => format!("{} 要是字符串数组，1 到 {n} 个，每个 1 到 {max} 个字", f.name),
        Kind::OneOf(set) => format!("{} 只能是 {}", f.name, set.join("、")),
        Kind::Count(max) => format!("{} 要是 1 到 {max} 的整数", f.name),
    })
}

/// 自报身份的参数。6 个工具都没有这些；写了就不是写错，是想冒充，回 `denied`。
const IDENTITY: &[&str] = &[
    "from",
    "conv",
    "provider",
    "provider_gen",
    "agent_gen",
    "token",
    "actor",
    "caller",
    "human",
    "session",
    "plugin",
];

/// 核对一次工具调用的参数。不认识的工具回 `unknown_tool`；
/// 参数不对回 `bad_args`，`text` 里一次列全缺了、错了、多了的每一项，代理照着重写。
pub fn check(name: &str, args: &Value) -> Result<&'static Tool, CallError> {
    let tool = find(name).ok_or_else(|| err("unknown_tool", format!("没有工具 {name}")))?;
    let Some(obj) = args.as_object() else {
        return Err(err("bad_args", "参数要是一个对象"));
    };
    if let Some(k) = obj.keys().find(|k| IDENTITY.contains(&k.as_str())) {
        return Err(err("denied", format!("是谁只看会话的令牌，不收参数里自报的 {k}")));
    }
    let mut bad = vec![];
    for f in tool.fields {
        match obj.get(f.name) {
            None | Some(Value::Null) if f.required => bad.push(format!("缺 {}（{}）", f.name, f.about)),
            None | Some(Value::Null) => {}
            Some(v) => bad.extend(check_field(f, v).err()),
        }
    }
    for k in obj.keys() {
        if !tool.fields.iter().any(|f| f.name == k) {
            bad.push(format!("没有参数 {k}"));
        }
    }
    if bad.is_empty() { Ok(tool) } else { Err(err("bad_args", bad.join("；"))) }
}

/// 给协调工具桥用：一个工具的 JSON Schema（MCP `tools/list` 的 `inputSchema`）。
pub fn input_schema(tool: &Tool) -> Value {
    let mut props = Map::new();
    for f in tool.fields {
        let s = match f.kind {
            Kind::Text(max) => json!({"type": "string", "minLength": 1, "maxLength": max}),
            Kind::Texts(n, max) => {
                json!({"type": "array", "minItems": 1, "maxItems": n, "items": {"type": "string", "minLength": 1, "maxLength": max}})
            }
            Kind::OneOf(set) => json!({"type": "string", "enum": set}),
            Kind::Count(max) => json!({"type": "integer", "minimum": 1, "maximum": max}),
        };
        let mut s = s;
        s["description"] = f.about.into();
        props.insert(f.name.into(), s);
    }
    let required: Vec<&str> = tool.fields.iter().filter(|f| f.required).map(|f| f.name).collect();
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

/// 给协调工具桥用：整张工具表（MCP `tools/list` 的 `tools`）。
pub fn listing() -> Value {
    TOOLS
        .iter()
        .map(|t| json!({"name": t.name, "description": t.about, "inputSchema": input_schema(t)}))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约层面就没有任何能让代理批准、回答的工具：表里正好这 6 个，名字、参数名都不沾边。
    #[test]
    fn no_tool_can_answer() {
        let names: Vec<&str> = TOOLS.iter().map(|t| t.name).collect();
        assert_eq!(names, ["assign", "report_result", "report_progress", "ask", "escalate", "request_approval"]);
        let banned = [
            "approve", "allow", "answer", "grant", "deny", "reject", "resolve", "confirm", "permit", "accept", "decide",
        ];
        for t in &TOOLS {
            for b in banned {
                assert!(!t.name.starts_with(b), "工具 {} 像是批准类的", t.name);
                assert!(find(b).is_none());
                for f in t.fields {
                    assert!(!f.name.starts_with(b), "{} 的参数 {} 像是批准类的", t.name, f.name);
                }
            }
        }
        for b in ["approve", "answer", "allow", "needs.answer", "host.needs"] {
            assert_eq!(check(b, &json!({})).unwrap_err().code, "unknown_tool");
        }
    }

    #[test]
    fn required_fields_come_back_all_at_once() {
        let e = check("assign", &json!({})).unwrap_err();
        let text = e.text.unwrap();
        assert_eq!(e.code, "bad_args");
        assert!(text.contains("缺 to") && text.contains("缺 title") && text.contains("缺 body"), "{text}");
        assert!(check("assign", &json!({"to": "agy", "title": "t", "body": "b"})).is_ok());
        assert!(
            check(
                "assign",
                &json!({"to": "agy", "title": "t", "body": "b", "reply_by_secs": 600, "max_turns": 2, "worktree": "wt-00112233aabbccdd"})
            )
            .is_ok()
        );
        for (tool, bad) in [
            ("assign", json!({"to": "agy", "title": "t", "body": "b", "reply_by_secs": 0})),
            ("assign", json!({"to": "agy", "title": "t", "body": "b", "max_turns": 0})),
            ("assign", json!({"to": "agy", "title": "", "body": "b"})),
            ("report_result", json!({"task_id": "t1", "summary": "s", "status": "approved"})),
            ("report_result", json!({"task_id": "t1", "summary": "s", "evidence": []})),
            ("report_progress", json!({"task_id": "t1"})),
            ("ask", json!({"question": "q", "options": ["a", "b", "c", "d"]})),
            ("ask", json!({"question": "q", "options": "a"})),
            ("escalate", json!({"reason": 1})),
            ("request_approval", json!({"title": "t"})),
            ("ask", json!("q")),
        ] {
            assert_eq!(check(tool, &bad).unwrap_err().code, "bad_args", "{tool} {bad}");
        }
        for k in IDENTITY {
            assert!(TOOLS.iter().all(|t| t.fields.iter().all(|f| f.name != *k)), "{k}");
            let mut a = json!({"to": "agy", "title": "t", "body": "b"});
            a[k] = json!("someone-else");
            assert_eq!(check("assign", &a).unwrap_err().code, "denied", "{k}");
        }
        assert!(
            check(
                "report_result",
                &json!({"task_id": "t1", "summary": "s", "status": "failed", "evidence": ["abc123"]})
            )
            .is_ok()
        );
        assert!(check("ask", &json!({"question": "q", "options": ["a", "b", "c"], "task_id": null})).is_ok());
    }

    #[test]
    fn schema_matches_table() {
        let l = listing();
        let l = l.as_array().unwrap();
        assert_eq!(l.len(), 6);
        let assign = &l[0]["inputSchema"];
        assert_eq!(assign["required"], json!(["to", "title", "body"]));
        assert_eq!(assign["additionalProperties"], false);
        assert_eq!(assign["properties"]["reply_by_secs"]["maximum"], 86_400);
        assert_eq!(l[1]["inputSchema"]["properties"]["status"]["enum"], json!(["done", "failed"]));
        assert_eq!(l[3]["inputSchema"]["properties"]["options"]["maxItems"], 3);
    }
}
