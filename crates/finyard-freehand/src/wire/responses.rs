//! OpenAI Responses API。
use super::{Ask, Call, Delta, End, Fail, Key, Reply, args_of, next, of_error};
use crate::http::Events;
use crate::meter::Usage;
use serde_json::{Value, json};

/// 订阅那条路只收放在组里的工具，这是组的名字。
const GROUP: &str = "finyard";

pub fn body(a: &Ask) -> Value {
    let plan = matches!(a.key, Key::Plan(_));
    let mut tools: Vec<Value> = a
        .tools
        .iter()
        .map(|t| json!({"type": "function", "name": t.name, "description": t.about, "parameters": t.schema, "strict": false}))
        .collect();
    if plan && !tools.is_empty() {
        tools = vec![json!({"type": "namespace", "name": GROUP, "description": "Everything you can call here.", "tools": tools})];
    }
    // 中途登录、退出过的，以前的调用跟着现在的写法走
    let mut input = a.items.to_vec();
    for o in input.iter_mut().filter(|i| i["type"] == "function_call").filter_map(Value::as_object_mut) {
        if plan {
            o.insert("namespace".into(), GROUP.into());
        } else {
            o.remove("namespace");
        }
    }
    let mut b = json!({
        "model": a.model,
        "instructions": a.system,
        "input": input,
        "stream": true,
        // 对方不留底，思考要自己带回去
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": a.session,
    });
    if !tools.is_empty() {
        b["tools"] = tools.into();
        b["parallel_tool_calls"] = true.into();
    }
    if let Some(e) = a.effort {
        b["reasoning"] = json!({ "effort": e });
    }
    // 订阅那条路不收这个参数
    if let (Some(n), false) = (a.max_out, plan) {
        b["max_output_tokens"] = n.into();
    }
    b
}

/// 存进上下文的：去掉对方给的编号和状态（没留底，带回去它也不认得）；没有密文的思考带回去没有用。
fn keep(mut it: Value) -> Option<Value> {
    if it["type"] == "reasoning" && !it["encrypted_content"].is_string() {
        return None;
    }
    let o = it.as_object_mut()?;
    o.remove("id");
    o.remove("status");
    Some(it)
}

fn usage(u: &Value) -> Usage {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let d = &u["input_tokens_details"];
    Usage {
        input: n(&u["input_tokens"]),
        cached: n(&d["cached_tokens"]),
        written: n(&d["cache_write_tokens"]),
        output: n(&u["output_tokens"]),
        cost: None,
    }
}

pub fn read(ev: &mut Events, on: &mut dyn FnMut(Delta)) -> Result<Reply, Fail> {
    let mut raw: Vec<Value> = vec![];
    // 一段回答是一个 item：换了就是另一段
    let (mut part, mut last) = (0, String::new());
    loop {
        let mut v = next(ev)?;
        let kind = v["type"].as_str().unwrap_or("").to_string();
        match kind.as_str() {
            "response.output_text.delta" | "response.refusal.delta" => {
                let id = v["item_id"].as_str().unwrap_or("");
                if id != last {
                    part += 1;
                    last = id.to_string();
                }
                on(Delta::Text(part, v["delta"].as_str().unwrap_or("")));
            }
            "response.output_item.done" => raw.push(v["item"].take()),
            t @ ("response.completed" | "response.incomplete") => {
                let r = &mut v["response"];
                if raw.is_empty()
                    && let Value::Array(a) = r["output"].take()
                {
                    raw = a;
                }
                let end = match (t, r["incomplete_details"]["reason"].as_str()) {
                    ("response.completed", _) => End::Done,
                    (_, Some("content_filter")) => End::Refused("内容被对方的过滤拦下了".into()),
                    _ => End::Cut,
                };
                let calls = raw
                    .iter()
                    .filter(|i| i["type"] == "function_call")
                    .map(|i| Call {
                        id: i["call_id"].as_str().unwrap_or("").into(),
                        name: i["name"].as_str().unwrap_or("").into(),
                        args: args_of(i["arguments"].as_str().unwrap_or("")),
                    })
                    .collect();
                return Ok(Reply {
                    usage: usage(&r["usage"]),
                    calls,
                    items: raw.into_iter().filter_map(keep).collect(),
                    end,
                });
            }
            "response.failed" => return Err(of_error(&v["response"]["error"], 0, None)),
            "error" => return Err(of_error(if v["error"].is_object() { &v["error"] } else { &v }, 0, None)),
            _ => on(Delta::Active),
        }
    }
}
