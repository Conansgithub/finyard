//! OpenAI 兼容的 Chat Completions：各家网关、本机的开源模型都讲它，细处不一样，读的时候宽一点。
use super::{Ask, Call, Delta, End, Fail, Reply, args_of, is_host, of_error};
use crate::http::{Events, Url};
use crate::meter::Usage;
use serde_json::{Value, json};

/// 这几家要求把自己前面的思考带回去（缺了报 400）；别家多半不认识这个字段。
fn wants_reasoning(base: &str, model: &str) -> bool {
    const HOSTS: &[&str] = &[
        "deepseek.com",
        "moonshot.ai",
        "moonshot.cn",
        "kimi.com",
        "bigmodel.cn",
        "z.ai",
        "minimax.io",
        "minimaxi.com",
        "aliyuncs.com",
    ];
    const NAMES: &[&str] = &["deepseek-", "kimi-k", "glm-", "minimax-m", "qwen", "qwq"];
    let host = Url::parse(base).map(|u| u.host).unwrap_or_default();
    let name = model.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    HOSTS.iter().any(|h| host.strip_suffix(h).is_some_and(|r| r.is_empty() || r.ends_with('.'))) || NAMES.iter().any(|n| name.starts_with(n))
}

pub fn body(a: &Ask) -> Value {
    let mut msgs = vec![json!({"role": "system", "content": a.system})];
    let keep = wants_reasoning(a.base, a.model);
    for it in a.items {
        let mut it = it.clone();
        if !keep && let Some(o) = it.as_object_mut() {
            o.remove("reasoning_content");
        }
        msgs.push(it);
    }
    let mut b = json!({"model": a.model, "messages": msgs, "stream": true});
    if !a.tools.is_empty() {
        b["tools"] = a
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.about, "parameters": t.schema}}))
            .collect();
    }
    if a.ask_usage {
        b["stream_options"] = json!({"include_usage": true});
    }
    if let Some(e) = a.effort {
        b["reasoning_effort"] = e.into();
    }
    if let Some(n) = a.max_out {
        b[if is_host(a.base, "api.openai.com") {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }] = n.into();
    }
    b
}

fn usage(u: &Value) -> Usage {
    let n = |v: &Value| v.as_u64();
    let d = &u["prompt_tokens_details"];
    Usage {
        input: n(&u["prompt_tokens"]).unwrap_or(0),
        cached: n(&d["cached_tokens"]).or(n(&u["prompt_cache_hit_tokens"])).unwrap_or(0),
        written: n(&d["cache_write_tokens"]).unwrap_or(0),
        output: n(&u["completion_tokens"]).unwrap_or(0),
        cost: u["cost"].as_f64(),
    }
}

/// 正在拼的一个工具调用。
#[derive(Default)]
struct Part {
    index: Option<u64>,
    id: String,
    name: String,
    args: String,
    /// 有的模型要求原样带回去的（思考签名）
    extra: Option<Value>,
}

/// 这一截属于哪一个：先看序号，没有序号的看编号，都没有就接在最后一个后面。
fn slot<'a>(parts: &'a mut Vec<Part>, d: &Value) -> &'a mut Part {
    let (index, id) = (d["index"].as_u64(), d["id"].as_str().unwrap_or(""));
    let at = match index {
        Some(_) => parts.iter().position(|p| p.index == index),
        None if id.is_empty() => parts.len().checked_sub(1),
        None => parts.iter().position(|p| p.id == id),
    };
    let at = at.unwrap_or_else(|| {
        parts.push(Part { index, ..Part::default() });
        parts.len() - 1
    });
    &mut parts[at]
}

pub fn read(ev: &mut Events, on: &mut dyn FnMut(Delta)) -> Result<Reply, Fail> {
    let (mut text, mut think) = (String::new(), String::new());
    let mut parts: Vec<Part> = vec![];
    let mut use_ = Usage::default();
    let mut why: Option<String> = None;
    loop {
        let Some(d) = ev.event()? else {
            // 有的网关不发 [DONE]，说过为什么停的就算完
            if why.is_some() {
                break;
            }
            return Err(Fail::Again("回答没收完，对方就关了连接".into(), None));
        };
        if d.trim() == "[DONE]" {
            break;
        }
        let v: Value = serde_json::from_str(&d).map_err(|_| Fail::Again("对方回了看不懂的数据".into(), None))?;
        if !v["error"].is_null() {
            let status = v["error"]["code"].as_u64().and_then(|n| u16::try_from(n).ok()).unwrap_or(0);
            return Err(of_error(&v["error"], status, None));
        }
        if v["usage"].is_object() {
            use_ = usage(&v["usage"]);
        }
        let c = &v["choices"][0];
        let delta = &c["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            text.push_str(t);
            on(Delta::Text(1, t));
        } else {
            on(Delta::Active);
        }
        if let Some(t) = delta["reasoning_content"].as_str().or(delta["reasoning"].as_str()) {
            think.push_str(t);
        }
        for d in delta["tool_calls"].as_array().into_iter().flatten() {
            let p = slot(&mut parts, d);
            let s = |v: &Value| v.as_str().unwrap_or("").to_string();
            if p.id.is_empty() {
                p.id = s(&d["id"]);
            }
            if p.name.is_empty() {
                p.name = s(&d["function"]["name"]);
            }
            p.args.push_str(d["function"]["arguments"].as_str().unwrap_or(""));
            if !d["extra_content"].is_null() {
                p.extra = Some(d["extra_content"].clone());
            }
        }
        if let Some(r) = c["finish_reason"].as_str() {
            why = Some(r.to_string());
        }
    }
    parts.retain(|p| !p.name.is_empty());
    let mut seen: Vec<String> = vec![];
    for (i, p) in parts.iter_mut().enumerate() {
        // 有的本机网关不给编号，或者每个都给一样的
        if p.id.is_empty() || seen.contains(&p.id) {
            p.id = format!("call_{}_{i}", crate::random_hex(4));
        }
        seen.push(p.id.clone());
    }
    let calls: Vec<Call> = parts
        .iter()
        .map(|p| Call {
            id: p.id.clone(),
            name: p.name.clone(),
            args: args_of(&p.args),
        })
        .collect();
    let mut msg = json!({"role": "assistant", "content": if text.is_empty() && !parts.is_empty() { Value::Null } else { text.into() }});
    if !think.is_empty() {
        msg["reasoning_content"] = think.into();
    }
    if !parts.is_empty() {
        msg["tool_calls"] = parts
            .into_iter()
            .zip(&calls)
            .map(|(p, c)| {
                // 写坏了的参数带回去，对方的模板可能解不开：换成空的，错在工具结果里说
                let args = if c.args.is_ok() && !p.args.trim().is_empty() { p.args } else { "{}".into() };
                let mut t = json!({"id": p.id, "type": "function", "function": {"name": p.name, "arguments": args}});
                if let Some(x) = p.extra {
                    t["extra_content"] = x;
                }
                t
            })
            .collect();
    }
    Ok(Reply {
        items: vec![msg],
        calls,
        usage: use_,
        end: match why.as_deref() {
            Some("length") => End::Cut,
            Some("content_filter") => End::Refused("内容被对方的过滤拦下了".into()),
            _ => End::Done,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_wants_reasoning_back() {
        assert!(wants_reasoning("https://api.deepseek.com/v1", "x"));
        assert!(wants_reasoning("http://127.0.0.1:1/v1", "zai-org/GLM-5"));
        assert!(!wants_reasoning("https://notdeepseek.com/v1", "gpt-6-sol"));
        assert!(!wants_reasoning("http://127.0.0.1:11434/v1", "llama-4"));
    }
}
