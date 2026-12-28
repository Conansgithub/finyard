//! 条目和摘要的上限、切段、截短。和 `docs/protocol.md` 里转发内容的上限（一条 192 KiB）配着定的。
use serde_json::Value;

/// 一个条目最大 128 KiB（按 JSON 字节）。
pub const ITEM_MAX: usize = 128 * 1024;
/// `text`、`note` 一段最多 16 KiB 的字（UTF-8）。
pub const SEG: usize = 16 * 1024;
/// 一条 `items`、`summaries`，一页 `history`、`list` 最多几个、多少字节。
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

/// 只要第一行，最多 `n` 个字。
pub fn one_line(s: &str, n: usize) -> String {
    cut_chars(s.trim().lines().next().unwrap_or(""), n)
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

/// 给人看的 JSON：截到 `max` 字节。
pub fn shown_json(v: &Value, max: usize) -> (String, bool) {
    let s = serde_json::to_string(v).unwrap_or_default();
    let (h, cut) = cut_bytes(&s, max);
    (h.to_string(), cut)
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

/// 装得进一批：最多 50 个、160 KiB。
pub fn fits(v: &[Value]) -> bool {
    v.len() <= BATCH_N && v.iter().map(json_len).sum::<usize>() <= BATCH_BYTES
}

/// 切成一批批：每批最多 50 个、160 KiB，至少一个。
pub fn batches(v: Vec<Value>) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = vec![];
    let mut bytes = 0;
    for it in v {
        let l = json_len(&it);
        match out.last_mut() {
            Some(b) if b.len() < BATCH_N && bytes + l <= BATCH_BYTES => {
                bytes += l;
                b.push(it);
            }
            _ => {
                bytes = l;
                out.push(vec![it]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_keep_chars_whole() {
        let s = "好".repeat(10); // 每个 3 字节
        assert_eq!(cut_bytes(&s, 7), ("好好", true));
        assert_eq!(cut_chars(&s, 3), "好好好");
        assert_eq!(one_line("  第一行\n第二行", 2), "第一");
        let big = "汉".repeat(6000); // 18000 字节
        let segs = split_segs(&big);
        assert_eq!(segs.len(), 2);
        assert!(segs[0].len() <= SEG && segs[0].len() > SEG - 3);
        assert_eq!(segs.concat(), big);
        assert_eq!(split_segs(""), vec![String::new()]);
    }

    #[test]
    fn batches_respect_both_limits() {
        let small: Vec<Value> = (0..120).map(Value::from).collect();
        assert_eq!(batches(small).iter().map(Vec::len).collect::<Vec<_>>(), [50, 50, 20]);
        let big: Vec<Value> = (0..3).map(|_| Value::from("x".repeat(100 * 1024))).collect();
        assert!(!fits(&big));
        assert_eq!(batches(big).len(), 3);
    }
}
