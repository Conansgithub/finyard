//! 密钥一律不出现在日志、界面、交给模型的输出里：知道的每一把都记在这里，出去的字先过一遍。
use crate::stop::lock;
use serde_json::Value;
use std::sync::{Arc, Mutex};

const MASK: &str = "[redacted]";
/// 太短的不当密钥：会把平常的字也盖掉。
const MIN: usize = 8;

/// 一个会话知道的全部密钥。克隆出来的是同一份。
#[derive(Clone, Default)]
pub struct Secrets(Arc<Mutex<Vec<String>>>);

impl Secrets {
    pub fn add(&self, s: &str) {
        let mut v = lock(&self.0);
        if s.len() >= MIN && !v.iter().any(|x| x == s) {
            v.push(s.to_string());
            // 长的先盖：一把是另一把的开头时，不留下半截
            v.sort_by_key(|x| std::cmp::Reverse(x.len()));
        }
    }

    pub fn scrub(&self, s: &str) -> String {
        let mut out = s.to_string();
        for k in lock(&self.0).iter() {
            if out.contains(k.as_str()) {
                out = out.replace(k.as_str(), MASK);
            }
        }
        out
    }

    /// 给人看的参数。
    pub fn clean(&self, v: &Value) -> Value {
        let s = v.to_string();
        let c = self.scrub(&s);
        if c == s { v.clone() } else { serde_json::from_str(&c).unwrap_or(Value::Null) }
    }

    /// 一段一段来的输出：`buf` 里能放出去的盖好拿出来，末尾像是一把密钥开头的那几个字节留着等下一段。
    /// `last` 是后面没有了，全放出去。
    pub fn drain(&self, buf: &mut Vec<u8>, last: bool) -> Vec<u8> {
        let keys = lock(&self.0);
        for k in keys.iter() {
            while let Some(i) = position(buf, k.as_bytes()) {
                // 也可能是更长的那一把的前半截：等下一段来了再说
                if !last && keys.iter().any(|l| l.len() > k.len() && l.as_bytes().starts_with(&buf[i..])) {
                    break;
                }
                buf.splice(i..i + k.len(), MASK.bytes());
            }
        }
        let hold = if last {
            0
        } else {
            keys.iter()
                .map(|k| (1..k.len().min(buf.len() + 1)).rev().find(|n| buf.ends_with(&k.as_bytes()[..*n])).unwrap_or(0))
                .max()
                .unwrap_or(0)
        };
        let rest = buf.split_off(buf.len() - hold);
        std::mem::replace(buf, rest)
    }
}

fn position(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut from = 0;
    while let Some(i) = hay[from..].iter().position(|b| *b == first) {
        if hay[from + i..].starts_with(needle) {
            return Some(from + i);
        }
        from += i + 1;
    }
    None
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({})", lock(&self.0).len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_whole_and_split_text() {
        let s = Secrets::default();
        s.add("short");
        s.add("sk-abcdefgh");
        s.add("sk-abcdefgh-long");
        assert_eq!(s.scrub("short a sk-abcdefgh b sk-abcdefgh-long"), "short a [redacted] b [redacted]");
        let v = serde_json::json!({"command": "echo sk-abcdefgh", "n": 1});
        assert_eq!(s.clean(&v), serde_json::json!({"command": "echo [redacted]", "n": 1}));
        // 一个字节一个字节来也漏不出去
        let text = b"x sk-abcdefg sk-abcdefgh. sk-abcdefgh-long sk-abc";
        let (mut buf, mut out) = (vec![], vec![]);
        for b in text {
            buf.push(*b);
            let got = s.drain(&mut buf, false);
            out.extend(got);
            assert!(!String::from_utf8_lossy(&out).contains("sk-abcdefgh"));
        }
        out.extend(s.drain(&mut buf, true));
        assert_eq!(String::from_utf8(out).unwrap(), "x sk-abcdefg [redacted]. [redacted] sk-abc");
        assert!(!format!("{s:?}").contains("sk-"));
    }
}
