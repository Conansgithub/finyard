//! 兜底的压缩：模型自己没整理、窗口快满了，请它把前面的写成一段摘要，换掉原文，最近的一截原样留着。
//!
//! 平时不开（设置 `compact`）；快满了、或者对方已经说装不下了，压一次。原文另存一份，摘要里写着在哪。
use crate::wire::Proto;
use crate::wire::pieces::{Piece, extend, split};
use serde_json::Value;

pub const SYSTEM: &str = "You write hand-over notes. The text you get is the earlier part of an agent's working conversation. \
Write down what the agent needs to go on without it: the request and its constraints, what was done and found (exact paths, commands, numbers, errors), \
decisions and why, what is unfinished, what was about to happen next. Do not invent anything. Plain text, at most about 800 words.";

/// 一片最多抄这么多字给写摘要的看；最后那句人话原样留这么多。
const PIECE: usize = 3000;
const REQUEST: usize = 8000;

pub struct Plan {
    /// 要写成摘要的部分，拼成的一段字
    pub text: String,
    /// 原样留下的
    keep: Vec<Piece>,
    /// 最近的一句人话，要是不在留下的里面
    request: Option<String>,
}

/// 分成两截：`keep` 是最近的最多留多少字节，`send` 是给写摘要的最多看多少字节。前面没有可压的是 `None`。
pub fn plan(proto: Proto, items: &[Value], keep: usize, send: usize) -> Option<Plan> {
    let mut ps = split(proto, items).ok()?;
    let len = |p: &Piece| match p {
        Piece::User(t) | Piece::Note(t) | Piece::Said(t) => t.len(),
        Piece::Call { args, .. } => args.len() + 80,
        Piece::Out { text, .. } => text.len() + 80,
    };
    // 从后往前找能下刀的地方：不能把调用和它的结果切开
    let (mut at, mut sum, mut open) = (ps.len(), 0, 0i64);
    for (i, p) in ps.iter().enumerate().rev() {
        sum += len(p);
        match p {
            Piece::Out { .. } => open += 1,
            Piece::Call { .. } => open -= 1,
            _ => {}
        }
        if sum > keep {
            break;
        }
        // 说明不单独打头：它说的是前面那一轮
        if open == 0 && !matches!(p, Piece::Note(_) | Piece::Out { .. }) {
            at = i;
        }
    }
    let tail = ps.split_off(at);
    let is_user = |p: &Piece| matches!(p, Piece::User(_));
    let request = (!tail.iter().any(is_user)).then(|| ps.iter().rfind(|p| is_user(p))).flatten().map(|p| match p {
        Piece::User(t) => crate::cut(t, REQUEST).to_string(),
        _ => unreachable!(),
    });
    // 只有最近那句人话的，没有可压的
    if ps.iter().filter(|p| !matches!(p, Piece::Note(_))).count() < 2 {
        return None;
    }
    let mut parts = vec![];
    let mut room = send;
    for p in ps.iter().rev() {
        let s = match p {
            Piece::User(t) => format!("PERSON: {}", ends(t)),
            Piece::Said(t) => format!("AGENT: {}", ends(t)),
            Piece::Call { name, args, .. } => format!("AGENT CALLS {name}: {}", ends(args)),
            Piece::Out { text, .. } => format!("RESULT: {}", ends(text)),
            Piece::Note(_) => continue,
        };
        if s.len() > room {
            parts.push("[older parts left out]".into());
            break;
        }
        room -= s.len();
        parts.push(s);
    }
    parts.reverse();
    Some(Plan {
        text: parts.join("\n\n"),
        keep: tail,
        request,
    })
}

/// 太长的留头尾。
fn ends(t: &str) -> String {
    if t.len() <= PIECE {
        return t.to_string();
    }
    let mut b = t.len() - PIECE / 2;
    while !t.is_char_boundary(b) {
        b += 1;
    }
    format!("{} [...] {}", crate::cut(t, PIECE / 2), &t[b..])
}

impl Plan {
    /// 摘要写好了：拼成新的上下文。
    pub fn done(self, proto: Proto, summary: &str, archive: &str) -> Vec<Value> {
        let mut t = format!(
            "[Summary of the earlier conversation, which no longer fits. The full text is in {archive}]\n\n{}",
            summary.trim()
        );
        if let Some(r) = self.request {
            t.push_str(&format!("\n\n[The latest request, word for word]\n\n{r}"));
        }
        let mut out = vec![];
        extend(proto, &mut out, vec![Piece::User(t)]);
        extend(proto, &mut out, self.keep);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::pieces::{check, join};

    fn long() -> Vec<Piece> {
        let mut v = vec![Piece::User("build the thing, never touch main".into())];
        for i in 0..20 {
            v.push(Piece::Said(format!("step {i}")));
            v.push(Piece::Call {
                id: format!("c{i}"),
                name: "bash".into(),
                args: "{}".into(),
            });
            v.push(Piece::Out {
                id: format!("c{i}"),
                text: format!("out {i} {}", "x".repeat(1000)),
                failed: false,
            });
            v.push(Piece::Note("[meter] m".into()));
        }
        v
    }

    #[test]
    fn keeps_the_recent_part_whole() {
        for p in [Proto::Responses, Proto::Chat, Proto::Anthropic] {
            let items = join(p, long());
            let plan = plan(p, &items, 5000, 12_000).unwrap();
            assert!(
                plan.text.contains("out 10") && plan.text.len() < 13_000 && plan.text.starts_with("[older parts"),
                "{}",
                plan.text.len()
            );
            let new = plan.done(p, "did things", "a.json");
            check(p, &new).unwrap();
            let s = serde_json::to_string(&new).unwrap();
            assert!(
                s.contains("did things") && s.contains("never touch main") && s.contains("out 19") && !s.contains("out 10"),
                "{p:?}"
            );
            assert!(s.len() < 7000, "{}", s.len());
        }
    }

    #[test]
    fn nothing_to_compact() {
        for v in [
            vec![],
            vec![Piece::User("x".repeat(9999))],
            vec![Piece::Note("[meter]".into()), Piece::User("x".repeat(9999))],
        ] {
            assert!(plan(Proto::Chat, &join(Proto::Chat, v), 100, 1000).is_none());
        }
        assert!(ends(&"字".repeat(5000)).contains("[...]"));
    }
}
