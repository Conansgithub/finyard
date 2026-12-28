//! 三种格式之间的公共说法：换接口、检查模型改过的上下文、压缩，都先拆成一片一片。
use super::Proto;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// 上下文里的一片。私有的思考不在里面。
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    User(String),
    /// 核心自己插的话：仪表、说明
    Note(String),
    Said(String),
    Call {
        id: String,
        name: String,
        /// 参数的 JSON 文本
        args: String,
    },
    Out {
        id: String,
        text: String,
        failed: bool,
    },
}

/// `content` 里的字：一个字符串，或者一块一块的。
fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| b["text"].as_str().or(b["refusal"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 核心自己插的话总是用这两个开头，自己占一段，后面隔一个空行才是人的话。
pub const NOTE: &str = "[note]";

fn user(t: &str, out: &mut Vec<Piece>) {
    let ours = t.starts_with(NOTE) || t.starts_with(crate::meter::MARK);
    let (note, rest) = if ours { t.split_once("\n\n").unwrap_or((t, "")) } else { ("", t) };
    if ours {
        out.push(Piece::Note(note.into()));
    }
    if !ours || !rest.is_empty() {
        out.push(Piece::User(rest.into()));
    }
}

/// 拆开。认不得的不说错，跳过；形状不对的说清是第几条。
pub fn split(proto: Proto, items: &[Value]) -> Result<Vec<Piece>, String> {
    let mut out = vec![];
    for (i, it) in items.iter().enumerate() {
        split_one(proto, i, it, &mut out)?;
    }
    Ok(out)
}

/// 第 `i` 条。
fn split_one(proto: Proto, i: usize, it: &Value, out: &mut Vec<Piece>) -> Result<(), String> {
    let bad = |why: &str| format!("item {i}: {why}");
    if !it.is_object() {
        return Err(bad("not a JSON object"));
    }
    let s = |k: &str| it[k].as_str().unwrap_or("").to_string();
    let need = |k: &str, v: String| if v.is_empty() { Err(bad(&format!("missing {k}"))) } else { Ok(v) };
    match (proto, it["type"].as_str(), it["role"].as_str()) {
        (Proto::Responses, Some("function_call"), _) => out.push(Piece::Call {
            id: need("call_id", s("call_id"))?,
            name: need("name", s("name"))?,
            args: s("arguments"),
        }),
        (Proto::Responses, Some("function_call_output"), _) => out.push(Piece::Out {
            id: need("call_id", s("call_id"))?,
            text: text_of(&it["output"]),
            failed: false,
        }),
        (Proto::Responses, Some(t), None) if t != "message" => {}
        (_, _, Some("user")) => {
            let blocks = it["content"].as_array().map_or(&[][..], |a| a);
            for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                out.push(Piece::Out {
                    id: need("tool_use_id", b["tool_use_id"].as_str().unwrap_or("").into())?,
                    text: text_of(&b["content"]),
                    failed: b["is_error"] == true,
                });
            }
            match it["content"].as_str() {
                Some(t) => user(t, out),
                None => blocks.iter().filter_map(|b| b["text"].as_str()).for_each(|t| user(t, out)),
            }
        }
        (_, _, Some("developer" | "system")) => out.push(Piece::Note(text_of(&it["content"]))),
        (Proto::Chat, _, Some("tool")) => out.push(Piece::Out {
            id: need("tool_call_id", s("tool_call_id"))?,
            text: text_of(&it["content"]),
            failed: false,
        }),
        (_, _, Some("assistant")) => {
            let t = text_of(&it["content"]);
            if !t.is_empty() {
                out.push(Piece::Said(t));
            }
            for c in it["tool_calls"].as_array().into_iter().flatten() {
                let f = &c["function"];
                out.push(Piece::Call {
                    id: need("tool call id", c["id"].as_str().unwrap_or("").into())?,
                    name: need("tool call name", f["name"].as_str().unwrap_or("").into())?,
                    args: f["arguments"].as_str().unwrap_or("").into(),
                });
            }
            for b in it["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
                out.push(Piece::Call {
                    id: need("tool_use id", b["id"].as_str().unwrap_or("").into())?,
                    name: need("tool_use name", b["name"].as_str().unwrap_or("").into())?,
                    args: b["input"].to_string(),
                });
            }
        }
        (_, _, Some(r)) => return Err(bad(&format!("unknown role {:?}", crate::cut(r, 40)))),
        (_, _, None) => return Err(bad("no role")),
    }
    Ok(())
}

/// 这份上下文发出去对方收不收：每个工具调用都有结果，结果前面都有调用，中间不夹别的话。
pub fn check(proto: Proto, items: &[Value]) -> Result<(), String> {
    let mut open: Vec<String> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let mut ps = vec![];
    for (i, it) in items.iter().enumerate() {
        ps.clear();
        split_one(proto, i, it, &mut ps)?;
        // 这两家要求结果紧跟在调用后面；Responses 只要都在就行
        if let (Some(id), true) = (open.first(), proto != Proto::Responses && it["role"] == "assistant") {
            return Err(format!("tool call {} has no result", short(id)));
        }
        for p in ps.drain(..) {
            pair(p, &mut open, &mut seen)?;
        }
        // 有的本机网关每次回答都从同一个编号数起：结果紧跟着调用，不会认错
        if proto == Proto::Chat && open.is_empty() {
            seen.clear();
        }
    }
    match open.first() {
        Some(id) => Err(format!("tool call {} has no result", short(id))),
        None => Ok(()),
    }
}

fn short(id: &str) -> &str {
    crate::cut(id, 80)
}

fn pair(p: Piece, open: &mut Vec<String>, seen: &mut HashSet<String>) -> Result<(), String> {
    match p {
        Piece::Call { id, .. } => {
            if !seen.insert(id.clone()) {
                return Err(format!("tool call id {} is used twice", short(&id)));
            }
            open.push(id);
        }
        Piece::Out { id, .. } => match open.iter().position(|o| *o == id) {
            Some(i) => drop(open.remove(i)),
            None => return Err(format!("tool result {} has no tool call right before it", short(&id))),
        },
        Piece::User(_) | Piece::Note(_) => {
            if let Some(id) = open.first() {
                return Err(format!("tool call {} has no result", short(id)));
            }
        }
        Piece::Said(_) => {}
    }
    Ok(())
}

/// 还没有结果的工具调用（编号）。
pub fn dangling(proto: Proto, items: &[Value]) -> Vec<String> {
    let mut open: Vec<String> = vec![];
    for p in split(proto, items).unwrap_or_default() {
        match p {
            Piece::Call { id, .. } => open.push(id),
            Piece::Out { id, .. } => open.retain(|o| *o != id),
            _ => {}
        }
    }
    open
}

/// 拼成这个接口的格式。
pub fn join(proto: Proto, pieces: Vec<Piece>) -> Vec<Value> {
    let mut out = vec![];
    extend(proto, &mut out, pieces);
    out
}

/// 接在后面。Chat、Anthropic 里同一方连着说的并进最后一条，不多出一条。
pub fn extend(proto: Proto, items: &mut Vec<Value>, pieces: Vec<Piece>) {
    match proto {
        Proto::Responses => items.extend(pieces.into_iter().map(responses)),
        Proto::Chat => chat(items, pieces),
        Proto::Anthropic => anthropic(items, pieces),
    }
}

/// 换接口：拆开再拼上。工具调用的编号各家认的字符不一样，不合的换掉，调用和结果换成同一个。
pub fn convert(from: Proto, to: Proto, items: &[Value]) -> Result<Vec<Value>, String> {
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut fix = |id: &mut String| {
        if id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            let n = ids.len();
            *id = ids.entry(id.clone()).or_insert_with(|| format!("call_moved_{n}")).clone();
        }
    };
    let mut ps = split(from, items)?;
    for p in &mut ps {
        match p {
            Piece::Call { id, .. } | Piece::Out { id, .. } => fix(id),
            _ => {}
        }
    }
    Ok(join(to, ps))
}

fn responses(p: Piece) -> Value {
    match p {
        Piece::User(t) => json!({"role": "user", "content": t}),
        Piece::Note(t) => json!({"role": "developer", "content": t}),
        Piece::Said(t) => json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": t, "annotations": []}]}),
        Piece::Call { id, name, args } => json!({"type": "function_call", "call_id": id, "name": name, "arguments": args}),
        Piece::Out { id, text, .. } => json!({"type": "function_call_output", "call_id": id, "output": text}),
    }
}

/// 接在 `content` 后面，隔一个空行；一块一块写的，多加一块。
fn append(m: &mut Value, t: &str) {
    if let Some(a) = m["content"].as_array_mut() {
        a.push(json!({"type": "text", "text": t}));
        return;
    }
    let old = m["content"].as_str().unwrap_or("");
    m["content"] = if old.is_empty() { t.into() } else { format!("{old}\n\n{t}").into() };
}

/// 连着的几片同一方的合成一条。核心插的话接在工具结果的末尾、或者并进后面那句人话：
/// 有的开源模型的模板不许「工具结果后面紧跟用户的话」。
fn chat(out: &mut Vec<Value>, pieces: Vec<Piece>) {
    for p in pieces {
        let last = out.last_mut().filter(|m| match &p {
            Piece::User(_) => m["role"] == "user",
            Piece::Note(_) => m["role"] == "tool" || m["role"] == "user",
            Piece::Said(_) | Piece::Call { .. } => m["role"] == "assistant",
            Piece::Out { .. } => false,
        });
        match (p, last) {
            (Piece::User(t) | Piece::Note(t), Some(m)) => append(m, &t),
            (Piece::Said(t), Some(m)) if m["tool_calls"].is_null() => append(m, &t),
            (Piece::User(t) | Piece::Note(t), None) => out.push(json!({"role": "user", "content": t})),
            (Piece::Said(t), _) => out.push(json!({"role": "assistant", "content": t})),
            (Piece::Call { id, name, args }, last) => {
                let c = json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}});
                match last {
                    Some(m) => match m["tool_calls"].as_array_mut() {
                        Some(a) => a.push(c),
                        None => m["tool_calls"] = json!([c]),
                    },
                    None => out.push(json!({"role": "assistant", "content": null, "tool_calls": [c]})),
                }
            }
            (Piece::Out { id, text, .. }, _) => out.push(json!({"role": "tool", "tool_call_id": id, "content": text})),
        }
    }
}

fn anthropic(out: &mut Vec<Value>, pieces: Vec<Piece>) {
    for p in pieces {
        let (role, block) = match p {
            // 空的字块它不收
            Piece::User(t) | Piece::Note(t) => ("user", json!({"type": "text", "text": if t.trim().is_empty() { "(empty)".into() } else { t }})),
            Piece::Said(t) => ("assistant", json!({"type": "text", "text": t})),
            Piece::Call { id, name, args } => {
                let input = super::args_of(&args).unwrap_or_else(|_| json!({}));
                ("assistant", json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            }
            Piece::Out { id, text, failed } => {
                let mut b = json!({"type": "tool_result", "tool_use_id": id, "content": text});
                if failed {
                    b["is_error"] = true.into();
                }
                ("user", b)
            }
        };
        match out.last_mut().filter(|m| m["role"] == role).and_then(|m| m["content"].as_array_mut()) {
            Some(c) => c.push(block),
            None => out.push(json!({"role": role, "content": [block]})),
        }
    }
}

/// 从第 `from` 条起去掉私有的思考块。返回去掉了没有。
pub fn strip_thinking(proto: Proto, items: &mut Vec<Value>, from: usize) -> bool {
    let mut hit = false;
    let mut i = from;
    while i < items.len() {
        let it = &mut items[i];
        let mut gone = false;
        match proto {
            Proto::Responses => gone = it["type"] == "reasoning",
            Proto::Chat => hit |= it.as_object_mut().is_some_and(|o| o.remove("reasoning_content").is_some()),
            Proto::Anthropic => {
                if it["role"] == "assistant"
                    && let Some(c) = it["content"].as_array_mut()
                {
                    let n = c.len();
                    c.retain(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking");
                    hit |= c.len() != n;
                    gone = c.is_empty();
                }
            }
        }
        if gone {
            items.remove(i);
            hit = true;
        } else {
            i += 1;
        }
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk() -> Vec<Piece> {
        let call = |id: &str| Piece::Call {
            id: id.into(),
            name: "bash".into(),
            args: r#"{"command":"ls"}"#.into(),
        };
        let out = |id: &str| Piece::Out {
            id: id.into(),
            text: format!("out of {id}"),
            failed: false,
        };
        vec![
            Piece::User("hi".into()),
            Piece::Said("looking".into()),
            call("a"),
            call("b"),
            out("a"),
            out("b"),
            Piece::Note("[meter] 1".into()),
            Piece::Said("done".into()),
        ]
    }

    #[test]
    fn every_pair_of_formats_keeps_the_talk() {
        let all = [Proto::Responses, Proto::Chat, Proto::Anthropic];
        for from in all {
            let a = join(from, talk());
            check(from, &a).unwrap();
            for to in all {
                let b = convert(from, to, &a).unwrap();
                check(to, &b).unwrap();
                let ps = split(to, &b).unwrap();
                let calls = ps.iter().filter(|p| matches!(p, Piece::Call { args, .. } if args.contains("ls"))).count();
                let text = format!("{ps:?}");
                assert_eq!(calls, 2, "{from:?} → {to:?}");
                for want in ["hi", "looking", "out of a", "out of b", "[meter] 1", "done"] {
                    assert!(text.contains(want), "{from:?} → {to:?} 少了 {want}：{text}");
                }
            }
        }
        // Chat：仪表并进最后一条工具结果，不多出一条用户的话
        let c = join(Proto::Chat, talk());
        assert_eq!(
            c.iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(),
            ["user", "assistant", "tool", "tool", "assistant"]
        );
        // Anthropic：工具结果和仪表在同一条里，结果在前
        let a = join(Proto::Anthropic, talk());
        assert_eq!(a[2]["content"][2], json!({"type": "text", "text": "[meter] 1"}));
    }

    /// 仪表和人的话并在一条里的，换接口时还分得开。
    #[test]
    fn notes_and_words_come_apart_again() {
        let ps = vec![Piece::Note("[meter] 1\n[note] x".into()), Piece::User("a\n\nb".into())];
        for p in [Proto::Responses, Proto::Chat, Proto::Anthropic] {
            assert_eq!(split(p, &join(p, ps.clone())).unwrap(), ps, "{p:?}");
        }
    }

    #[test]
    fn odd_ids_are_replaced_in_pairs() {
        let long = "x".repeat(90);
        let items = [
            json!({"role": "user", "content": "q"}),
            json!({"type": "function_call", "call_id": "fc|1", "name": "bash", "arguments": "{}"}),
            json!({"type": "function_call", "call_id": long, "name": "bash", "arguments": "not json"}),
            json!({"type": "function_call_output", "call_id": "fc|1", "output": "1"}),
            json!({"type": "function_call_output", "call_id": long, "output": [{"type": "input_text", "text": "2"}]}),
        ];
        let a = convert(Proto::Responses, Proto::Anthropic, &items).unwrap();
        check(Proto::Anthropic, &a).unwrap();
        let id = |v: &Value| v.as_str().unwrap().to_string();
        assert_eq!(id(&a[1]["content"][0]["id"]), id(&a[2]["content"][0]["tool_use_id"]));
        assert!(id(&a[1]["content"][1]["id"]).len() <= 64);
        assert_eq!(a[1]["content"][1]["input"], json!({}));
        assert_eq!(a[2]["content"][1]["content"], "2");
    }

    #[test]
    fn broken_talks_are_named() {
        let bad = |p, v: Value| check(p, v.as_array().unwrap()).unwrap_err();
        assert!(bad(Proto::Chat, json!([1])).contains("item 0"));
        assert!(bad(Proto::Chat, json!([{"content": "x"}])).contains("no role"));
        assert!(bad(Proto::Chat, json!([{"role": "robot"}])).contains("robot"));
        assert!(bad(Proto::Chat, json!([{"role": "tool", "tool_call_id": "a", "content": "x"}])).contains("no tool call"));
        assert!(
            bad(
                Proto::Responses,
                json!([{"type": "function_call", "call_id": "a", "name": "bash", "arguments": "{}"}])
            )
            .contains("no result")
        );
        let mut a = join(Proto::Anthropic, talk());
        a.remove(2);
        assert!(check(Proto::Anthropic, &a).unwrap_err().contains("no result"));
        assert_eq!(dangling(Proto::Anthropic, &a), ["a", "b"]);
        check(Proto::Chat, &[]).unwrap();
    }

    #[test]
    fn thinking_is_stripped_from_an_index_on() {
        let msg = json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "s"}, {"type": "text", "text": "a"}]});
        let only = json!({"role": "assistant", "content": [{"type": "redacted_thinking", "data": "s"}]});
        let mut v = vec![msg.clone(), msg.clone(), only];
        assert!(strip_thinking(Proto::Anthropic, &mut v, 1));
        assert_eq!(v, [msg, json!({"role": "assistant", "content": [{"type": "text", "text": "a"}]})]);
        let mut v = vec![json!({"type": "reasoning", "encrypted_content": "x"}), json!({"role": "user", "content": "q"})];
        assert!(strip_thinking(Proto::Responses, &mut v, 0) && v.len() == 1);
        assert!(!strip_thinking(Proto::Responses, &mut v, 0));
    }
}
