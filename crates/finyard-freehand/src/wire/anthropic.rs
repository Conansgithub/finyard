//! Anthropic Messages API。
use super::{Ask, Call, Delta, End, Fail, Reply, args_of, is_host, next, of_error};
use crate::http::Events;
use crate::meter::Usage;
use serde_json::{Value, json};

/// 自己决定想多久的那些（4.6 起）。更早的、别家借这个接口的模型不认 `adaptive`，不发。
fn adaptive(model: &str) -> bool {
    const OLD: &[&str] = &[
        "claude-3",
        "claude-2",
        "claude-haiku-4",
        "claude-sonnet-4-5",
        "claude-sonnet-4-2",
        "claude-sonnet-4-0",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-opus-4-2",
    ];
    model.starts_with("claude-") && !OLD.iter().any(|o| model.starts_with(o))
}

pub fn body(a: &Ask) -> Value {
    let official = is_host(a.base, "api.anthropic.com");
    let mark = json!({"type": "ephemeral"});
    let mut msgs = a.items.to_vec();
    // 缓存记两处：系统提示（连着工具表）、最后一块。只写在发出去的这一份上
    if let Some(m) = msgs.last_mut() {
        if let Some(s) = m["content"].as_str() {
            m["content"] = json!([{"type": "text", "text": s}]);
        }
        if let Some(b) = m["content"].as_array_mut().and_then(|c| c.last_mut()).filter(|b| b.is_object()) {
            b["cache_control"] = mark.clone();
        }
    }
    let modern = adaptive(a.model);
    let mut b = json!({
        "model": a.model,
        "max_tokens": a.max_out.unwrap_or(if modern { 64_000 } else { 16_000 }),
        "system": [{"type": "text", "text": a.system, "cache_control": mark}],
        "messages": msgs,
        "stream": true,
    });
    if !a.tools.is_empty() {
        b["tools"] = a
            .tools
            .iter()
            .map(|t| {
                let mut v = json!({"name": t.name, "description": t.about, "input_schema": t.schema});
                if official {
                    // 参数边写边发，长命令不用等它整个写完
                    v["eager_input_streaming"] = true.into();
                }
                v
            })
            .collect();
    }
    if modern {
        b["thinking"] = json!({"type": "adaptive"});
        if let Some(e) = a.effort {
            b["output_config"] = json!({ "effort": e });
        }
    }
    b
}

fn count(u: &mut Usage, v: &Value) {
    let n = |k: &str| v[k].as_u64();
    if let Some(fresh) = n("input_tokens") {
        u.cached = n("cache_read_input_tokens").unwrap_or(0);
        u.written = n("cache_creation_input_tokens").unwrap_or(0);
        u.input = fresh + u.cached + u.written;
    }
    if let Some(o) = n("output_tokens") {
        u.output = o;
    }
}

pub fn read(ev: &mut Events, on: &mut dyn FnMut(Delta)) -> Result<Reply, Fail> {
    // 一块一块地拼。工具的参数先当字符串攒着
    let mut blocks: Vec<(Value, String)> = vec![];
    let mut u = Usage::default();
    let mut why = String::new();
    let mut told = String::new();
    loop {
        let mut v = next(ev)?;
        let at = v["index"].as_u64().unwrap_or(0) as usize;
        match v["type"].as_str().unwrap_or("") {
            "message_start" => count(&mut u, &v["message"]["usage"]),
            "content_block_start" => {
                // 编号总是挨着来的；跳着来的不留空洞
                blocks.truncate(at);
                blocks.push((v["content_block"].take(), String::new()));
                on(Delta::Active);
            }
            "content_block_delta" => {
                let Some((b, json)) = blocks.get_mut(at) else {
                    return Err(Fail::Again("回答的顺序不对".into(), None));
                };
                let d = &v["delta"];
                let mut more = |key: &str| {
                    let add = d[key].as_str().unwrap_or("");
                    match &mut b[key] {
                        Value::String(s) => s.push_str(add),
                        x => *x = add.into(),
                    }
                };
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        more("text");
                        on(Delta::Text(at, d["text"].as_str().unwrap_or("")));
                        continue;
                    }
                    "thinking_delta" => more("thinking"),
                    "signature_delta" => more("signature"),
                    "input_json_delta" => json.push_str(d["partial_json"].as_str().unwrap_or("")),
                    _ => {}
                }
                on(Delta::Active);
            }
            "message_delta" => {
                count(&mut u, &v["usage"]);
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    why = r.to_string();
                    told = v["delta"]["stop_details"]["explanation"].as_str().unwrap_or("").to_string();
                }
            }
            "message_stop" => break,
            "error" => return Err(of_error(&v["error"], 0, None)),
            _ => {}
        }
    }
    let mut calls = vec![];
    let mut content = vec![];
    for (mut b, json) in blocks {
        match b["type"].as_str().unwrap_or("") {
            // 空的一段带回去它不收
            "text" if b["text"].as_str().unwrap_or("").is_empty() => continue,
            "tool_use" => {
                let args = if json.is_empty() && b["input"].is_object() {
                    Ok(b["input"].clone())
                } else {
                    args_of(&json)
                };
                b["input"] = args.clone().unwrap_or_else(|_| json!({}));
                calls.push(Call {
                    id: b["id"].as_str().unwrap_or("").into(),
                    name: b["name"].as_str().unwrap_or("").into(),
                    args,
                });
            }
            _ => {}
        }
        content.push(b);
    }
    let end = match why.as_str() {
        "max_tokens" => End::Cut,
        "model_context_window_exceeded" => return Err(Fail::Overflow("上下文到窗口的上限了".into())),
        "refusal" => End::Refused(if told.is_empty() {
            "模型不肯答".into()
        } else {
            format!("模型不肯答：{told}")
        }),
        _ => End::Done,
    };
    Ok(Reply {
        items: if content.is_empty() {
            vec![]
        } else {
            vec![json!({"role": "assistant", "content": content})]
        },
        calls,
        usage: u,
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_modern_models_get_adaptive_thinking() {
        for m in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ] {
            assert!(adaptive(m), "{m}");
        }
        for m in [
            "claude-haiku-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-opus-4-5",
            "claude-opus-4-20250514",
            "claude-3-7-sonnet-latest",
            "my-model",
        ] {
            assert!(!adaptive(m), "{m}");
        }
    }
}
