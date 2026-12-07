//! 条目和摘要的上限、切段、截短（Q4）。
use serde_json::Value;

/// 一个条目最大 128 KiB（按 JSON 字节）。
pub const ITEM_MAX: usize = 128 * 1024;
/// `text`、`note` 一段最多 16 KiB 的字（UTF-8）。
pub const SEG: usize = 16 * 1024;
/// 一条 `items`、`summaries`，一页 `history`、`list` 最多几个、多少字节（Q2、Q3）。
pub const BATCH_N: usize = 50;
pub const BATCH_BYTES: usize = 160 * 1024;
pub const PAGE_N: usize = 200;
/// `tool` 的 `input`、`output`，`permit` 的 `input`。
pub const TOOL_IN: usize = 4 * 1024;
pub const TOOL_OUT: usize = 16 * 1024;
pub const PERMIT_IN: usize = 8 * 1024;

/// 按字节截，不切开一个字。返回截后的和有没有截。
pub fn cut_bytes(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    (&s[..i], true)
}

/// 按字数截（给人看的那些上限是「字」）。
pub fn cut_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// 按 16 KiB 切成几段。空字符串也给一段。
pub fn split_segs(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = s;
    loop {
        let (head, cut) = cut_bytes(rest, SEG);
        out.push(head.to_string());
        if !cut {
            return out;
        }
        rest = &rest[head.len()..];
    }
}

pub fn json_len(v: &Value) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

/// 工具调用的一句话：「读 src/main.rs」「跑 cargo test」。最多 200 个字。
pub fn tool_summary(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
    let line = match name {
        "Read" => format!("读 {}", s("file_path")),
        "Write" => format!("写 {}", s("file_path")),
        "Edit" | "MultiEdit" => format!("改 {}", s("file_path")),
        "NotebookEdit" => format!("改 {}", s("notebook_path")),
        "Bash" => format!("跑 {}", s("command")),
        "Grep" => format!("搜 {}", s("pattern")),
        "Glob" => format!("找 {}", s("pattern")),
        "WebFetch" => format!("看 {}", s("url")),
        "WebSearch" => format!("搜网页 {}", s("query")),
        "Task" | "Agent" => format!("子 agent：{}", s("description")),
        "AskUserQuestion" => "问你选择题".to_string(),
        _ => name.to_string(),
    };
    // 命令可能有好几行，摘要只要一行
    let line = line.lines().next().unwrap_or("").to_string();
    cut_chars(&line, 200)
}

/// 给人看的 JSON：截到 `max` 字节。
pub fn shown_json(v: &Value, max: usize) -> (String, bool) {
    let s = serde_json::to_string(v).unwrap_or_default();
    let (h, cut) = cut_bytes(&s, max);
    (h.to_string(), cut)
}

/// `AskUserQuestion` 的题目拆成给人看的：最多 4 道题，每道最多 6 个选项，长了截。
pub fn shown_questions(input: &Value) -> Vec<Value> {
    let qs = input.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
    qs.iter()
        .take(4)
        .map(|q| {
            let s = |k: &str, n: usize| cut_chars(q.get(k).and_then(Value::as_str).unwrap_or(""), n);
            let opts: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .take(6)
                        .map(|o| {
                            let t = |k: &str, n: usize| cut_chars(o.get(k).and_then(Value::as_str).unwrap_or(""), n);
                            serde_json::json!({"label": t("label", 100), "description": t("description", 300)})
                        })
                        .collect()
                })
                .unwrap_or_default();
            serde_json::json!({
                "question": s("question", 500),
                "header": s("header", 30),
                "options": opts,
                "multi": q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

/// 摘要的动静条：一格里的条目和出字次数分四档。
pub fn bar_level(n: u32) -> u32 {
    match n {
        0 => 0,
        1..=2 => 1,
        3..=9 => 2,
        _ => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_keep_chars_whole() {
        let s = "好".repeat(10); // 每个 3 字节
        assert_eq!(cut_bytes(&s, 7), ("好好", true));
        assert_eq!(cut_chars(&s, 3), "好好好");
        let big = "汉".repeat(6000); // 18000 字节
        let segs = split_segs(&big);
        assert_eq!(segs.len(), 2);
        assert!(segs[0].len() <= SEG && segs[0].len() > SEG - 3);
        assert_eq!(segs.concat(), big);
        assert_eq!(split_segs(""), vec![String::new()]);
    }

    #[test]
    fn summaries_are_one_line() {
        let v = serde_json::json!({"command": "cargo test\necho hi"});
        assert_eq!(tool_summary("Bash", &v), "跑 cargo test");
        assert_eq!(tool_summary("Read", &serde_json::json!({"file_path": "src/main.rs"})), "读 src/main.rs");
        assert_eq!(tool_summary("Bash", &serde_json::json!({"command": "x".repeat(500)})).chars().count(), 200);
    }
}
