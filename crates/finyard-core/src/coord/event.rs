//! 事件流：协调和待处理的唯一事实来源。交办表、待处理表、记录页都从它推出来，不另存一份。
//!
//! 存盘约定：`<根>/coord/events/<UTC 日期>.jsonl`，按天分片，只往后加，一行一个事件；
//! `seq` 跨文件严格加一；一行最多 [`LINE_MAX`] 字节。启动时把最后一个文件没写完的那一行截掉再接着写。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// 一行（一个事件的 JSON 加换行）最多多少字节。
pub const LINE_MAX: usize = 64 * 1024;
/// 事件文件放在 `<根>` 下的哪里。
pub const DIR: &str = "coord/events";

/// 事件是哪一种。交办的 7 种、待处理的 4 种、会话的 3 种。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// 交办发出（`assign`）
    TaskSent,
    /// 接活的一方确认收到
    TaskDelivered,
    /// 接活的一方开工
    TaskWorking,
    /// 交回结果（`report_result`）
    TaskReturned,
    /// 失败：没送达、上报做不了（`escalate`）、接活的进程没了
    TaskFailed,
    /// 汇报进展（`report_progress`）：只记一笔，不叫醒任何人
    TaskProgress,
    /// 下文（交回的结果、失败的原因）送到了交办的那一方
    TaskReplied,
    /// 多了一件待处理
    NeedOpened,
    /// 人答了
    NeedAnswered,
    /// 回答送到了发起的一方，这一件了结
    NeedClosed,
    /// 发起的一方自己撤了
    NeedWithdrawn,
    /// 一个代理会话拿到了协调令牌
    SessionOpened,
    SessionClosed,
    /// 一轮结束（核对「交办必有下文」用）
    TurnEnded,
}

/// 谁干的。由核心按管道、按令牌填，不取调用参数里自报的任何字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Actor {
    /// 核心自己（超时、进程没了这类）
    Core,
    /// 人，经哪个界面插件点的
    Human { plugin: String },
    /// 代理，经令牌认出来的：哪个提供方、它的第几代（提供方插件的，不是代理子进程的）、哪个会话
    Agent { plugin: String, provider_gen: u64, conv: String },
    /// 提供方插件自己报的（权限卡、轮次结束）
    Plugin { plugin: String, provider_gen: u64 },
}

/// 事件流里的一条。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 从 1 起，严格加一
    pub seq: u64,
    /// Unix 毫秒
    pub ts_ms: u64,
    pub kind: Kind,
    pub actor: Actor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    /// 这一种事件自己的内容。令牌、密钥不准放进来
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

impl Event {
    /// 存盘的一行（带结尾的换行）。超过 [`LINE_MAX`] 不存，回 `Err`：调用方截短内容再来。
    pub fn to_line(&self) -> Result<String, String> {
        let mut s = serde_json::to_string(self).map_err(|e| e.to_string())?;
        s.push('\n');
        if s.len() > LINE_MAX {
            return Err(format!("一个事件 {} 字节，超过 {LINE_MAX}", s.len()));
        }
        Ok(s)
    }

    /// 读回一行。不认识的 `kind`、缺字段都算坏行。
    pub fn from_line(line: &str) -> Result<Event, String> {
        if line.len() > LINE_MAX {
            return Err(format!("一行 {} 字节，超过 {LINE_MAX}", line.len()));
        }
        serde_json::from_str(line.trim_end_matches('\n')).map_err(|e| e.to_string())
    }

    /// 这一条和这个会话、提供方、代理有没有关系（翻记录时筛）：看是谁干的，和内容里 `key` 这一项
    /// （顶层，或者交办的 `from`、`to`、待处理的 `need` 里）。
    pub fn about(&self, key: &str, want: &str) -> bool {
        let by = match (&self.actor, key) {
            (Actor::Agent { conv, .. }, "conv") => conv == want,
            (Actor::Agent { plugin, .. } | Actor::Plugin { plugin, .. }, "provider") => plugin == want,
            _ => false,
        };
        let p = &self.payload;
        by || [p, &p["from"], &p["to"], &p["need"]].iter().any(|v| v[key] == want)
    }

    /// 这一条该进哪个分片文件。
    pub fn shard(&self, root: &Path) -> PathBuf {
        root.join(DIR).join(shard_name(self.ts_ms))
    }
}

/// 把像密钥、令牌的字样换成 `<redacted>`：代理写的话会存盘、会转给别的代理，不能带着它们。
/// 只认写死的开头（各家令牌、协调令牌）和私钥块，别的话原样。
pub fn scrub(v: &mut Value) {
    match v {
        Value::String(s) => {
            if let Some(clean) = scrub_text(s) {
                *s = clean;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(scrub),
        Value::Object(o) => o.values_mut().for_each(scrub),
        _ => {}
    }
}

/// 没有要换的返回 `None`。
fn scrub_text(s: &str) -> Option<String> {
    const MARKS: &[&str] = &["fyc1.", "sk-", "ghp_", "gho_", "ghs_", "github_pat_", "glpat-", "xoxb-", "xoxp-", "AKIA"];
    const GONE: &str = "<redacted>";
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let (mut out, mut rest, mut hit) = (String::new(), s, false);
    while !rest.is_empty() {
        if let Some(pem) = rest.strip_prefix("-----BEGIN ")
            && pem.lines().next().is_some_and(|l| l.contains("PRIVATE KEY"))
        {
            let end = pem
                .find("-----END ")
                .and_then(|i| pem[i + 9..].find("-----").map(|j| i + 9 + j + 5))
                .unwrap_or(pem.len());
            (rest, hit) = (&pem[end..], true);
            out += GONE;
            continue;
        }
        let n = rest.find(|c| !word(c)).unwrap_or(rest.len());
        if n == 0 {
            let c = rest.chars().next().map_or(1, char::len_utf8);
            out += &rest[..c];
            rest = &rest[c..];
            continue;
        }
        // 私钥块的开头也是由这些字拼的：停在它前面
        let n = rest[..n].find("-----BEGIN").filter(|i| *i > 0).unwrap_or(n);
        let w = &rest[..n];
        // 开头后面至少还有 8 个字才像真的：`sk-` 这几个字本身不算
        if MARKS.iter().any(|m| w.starts_with(m) && w.len() >= m.len() + 8) {
            out += GONE;
            hit = true;
        } else {
            out += w;
        }
        rest = &rest[n..];
    }
    hit.then_some(out)
}

/// 接在 `prev_seq` 后面的下一条对不对：`seq` 正好加一。
pub fn follows(prev_seq: u64, next: &Event) -> bool {
    next.seq == prev_seq + 1
}

/// 分片文件名：这个时刻的 UTC 日期，`YYYY-MM-DD.jsonl`。
pub fn shard_name(ts_ms: u64) -> String {
    // 公历换算（从 1970-01-01 起的天数 → 年月日）
    let z = (ts_ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shard_names_by_utc_day() {
        assert_eq!(shard_name(0), "1970-01-01.jsonl");
        assert_eq!(shard_name(86_399_999), "1970-01-01.jsonl");
        assert_eq!(shard_name(86_400_000), "1970-01-02.jsonl");
        // 2024-02-29 23:59:59 UTC 和下一秒
        assert_eq!(shard_name(1_709_251_199_000), "2024-02-29.jsonl");
        assert_eq!(shard_name(1_709_251_200_000), "2024-03-01.jsonl");
        assert_eq!(shard_name(1_767_225_600_000), "2026-01-01.jsonl");
    }

    /// 令牌、密钥不进事件：整段换掉，前后的话留着；平常的字不动。样子像的字当场拼，不写在源码里。
    #[test]
    fn secrets_are_scrubbed() {
        let tail = "0123456789abcdef";
        for mark in ["fyc1.", "sk-", "ghp_", "github_pat_", "AKIA"] {
            let mut v = json!({"text": format!("用 {mark}{tail}，好了"), "list": [format!("k={mark}{tail}")], "n": 1});
            scrub(&mut v);
            assert_eq!(v, json!({"text": "用 <redacted>，好了", "list": ["k=<redacted>"], "n": 1}), "{mark}");
        }
        let pem = |k: &str| format!("前 -----BEGIN {k}-----\nabc\n-----END {k}----- 后");
        assert_eq!(scrub_text(&pem("RSA PRIVATE KEY")).as_deref(), Some("前 <redacted> 后"));
        assert_eq!(scrub_text("x-----BEGIN PRIVATE KEY-----\nabc").as_deref(), Some("x<redacted>"));
        for ok in ["task-0123456789abc、disk-usage", "sk-", "提到 ghp_ 这种开头", &pem("CERTIFICATE"), "-----", ""] {
            assert_eq!(scrub_text(ok), None, "{ok:?}");
        }
    }

    #[test]
    fn line_round_trip_and_shape() {
        let ev = Event {
            seq: 7,
            ts_ms: 1_709_251_200_000,
            kind: Kind::TaskSent,
            actor: Actor::Agent {
                plugin: "finyard.acp".into(),
                provider_gen: 3,
                conv: "c1".into(),
            },
            task_id: Some("t7".into()),
            req_id: None,
            payload: json!({"title": "跑测试"}),
        };
        let line = ev.to_line().unwrap();
        assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            v,
            json!({
                "seq": 7, "ts_ms": 1_709_251_200_000u64, "kind": "task_sent",
                "actor": {"kind": "agent", "plugin": "finyard.acp", "provider_gen": 3, "conv": "c1"},
                "task_id": "t7", "payload": {"title": "跑测试"},
            })
        );
        assert_eq!(Event::from_line(&line).unwrap(), ev);
        assert_eq!(ev.shard(Path::new("/r")), Path::new("/r/coord/events/2024-03-01.jsonl"));
        assert!(follows(6, &ev) && !follows(7, &ev) && !follows(5, &ev));
        assert!(ev.about("conv", "c1") && ev.about("provider", "finyard.acp") && !ev.about("conv", "c2"));
        let to = Event {
            payload: json!({"to": {"backend": "agy", "conv": "c2"}}),
            ..ev.clone()
        };
        assert!(to.about("conv", "c2") && to.about("backend", "agy") && !to.about("backend", "freehand"));
        assert!(Event::from_line("{\"seq\":1}").is_err());
        assert!(Event::from_line(&line.replace("task_sent", "task_approved")).is_err());
        let big = Event {
            payload: json!({"text": "x".repeat(LINE_MAX)}),
            ..ev
        };
        assert!(big.to_line().is_err());
    }
}
