//! 可选的外部记忆挂载口。默认关着：环境变量 [`ENV`] 没设或是空的，这里什么都不做。
//!
//! finyard 自己不带记忆库，也不知道外面那一套存在哪、长什么样。设了 [`ENV`]（一个可执行文件的绝对路径）以后，
//! 只经它做两件事，一读一加：
//!
//! - **读短摘要**：`<钩子> summary`，标准输入给一行 JSON（[`Scope`]），标准输出是给代理看的短上下文，
//!   只取前 [`SUMMARY_MAX`] 字节；
//! - **投一份草稿**：`<钩子> propose`，标准输入给一行 JSON（[`Draft`]）。钩子只能把它追加到自己的待审区，
//!   不准直接改正式的记忆。草稿必须带 `evidence`，看着像密钥、令牌的不投。
//!
//! 这里的函数会等钩子跑完（最多 [`TIMEOUT`]），不要在插件表线程上调。
//! 说明见 `docs/protocol.md` 的「外部记忆挂载口」。

use crate::cmd::RunError;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// 环境变量名。值是钩子可执行文件的绝对路径；没设、空的都是关。
pub const ENV: &str = "FINYARD_MEMORY_HOOK";
/// 摘要的硬上限：2 KiB。
pub const SUMMARY_MAX: usize = 2048;
/// 一份草稿（整行 JSON）最多多少字节。
pub const DRAFT_MAX: usize = 16 * 1024;
/// 一份草稿最多几条证据。
pub const EVIDENCE_MAX: usize = 20;
/// 等钩子最多多久。
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// 两种请求的格式版本。
pub const FORMAT: u32 = 1;

/// 出错：`code` 是 `off`、`bad_hook`、`bad_draft`、`secret`、`timeout`、`failed` 之一。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub text: String,
}

fn e(code: &'static str, text: impl Into<String>) -> Error {
    Error { code, text: text.into() }
}

/// 要哪个范围的摘要、草稿是在哪个范围里得来的。全是可选的。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// 仓库根的路径
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// 工作区号（`wt_id`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// 交办号
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// 一份新经验的草稿。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// 要记下的话
    pub text: String,
    /// 凭什么这么说：提交号、文件、命令和输出。至少一条，每条不空
    pub evidence: Vec<String>,
    /// 谁写的，例如 `"agent:agy"`
    pub source: String,
    #[serde(default)]
    pub scope: Scope,
}

#[derive(Serialize)]
struct Request<'a, T: Serialize> {
    v: u32,
    op: &'static str,
    #[serde(flatten)]
    body: &'a T,
}

/// 看着像密钥、令牌的字样。返回是哪一种（只说种类，不带原文）。宁可多拦。
pub fn looks_secret(s: &str) -> Option<&'static str> {
    const MARKS: &[(&str, &str)] = &[
        ("-----BEGIN ", "私钥或证书"),
        ("ghp_", "GitHub 令牌"),
        ("gho_", "GitHub 令牌"),
        ("github_pat_", "GitHub 令牌"),
        ("glpat-", "GitLab 令牌"),
        ("xoxb-", "Slack 令牌"),
        ("xoxp-", "Slack 令牌"),
        ("AKIA", "云访问密钥"),
        ("fyc1.", "协调令牌"),
    ];
    if let Some((_, what)) = MARKS.iter().find(|(m, _)| s.contains(m)) {
        return Some(what);
    }
    // 前面紧挨着字母、数字的不算：`task-1`、`disk-usage` 不是密钥
    if s.match_indices("sk-").any(|(i, _)| !s[..i].ends_with(|c: char| c.is_ascii_alphanumeric())) {
        return Some("API 密钥");
    }
    let low = s.to_ascii_lowercase();
    if low.split("bearer").skip(1).any(|rest| rest.starts_with(char::is_whitespace)) {
        return Some("令牌");
    }
    assigns_secret(&low).then_some("口令或令牌的赋值")
}

/// 有没有「名字 = 值」「名字: 值」这样的，名字说的是口令、密钥、令牌（`low` 已经换成小写）。
///
/// 名字和 `=`、`:`（含全角的）之间可以有空格、引号；名字前面可以带别的（`client_secret`、`AWS_SECRET_ACCESS_KEY`、`accessToken`）。
/// 值是中文的当成在说话，不拦（`token：核心签发`）；紧挨着的 `名字=` 不看值，一律拦。
fn assigns_secret(low: &str) -> bool {
    /// 去掉 `_`、`-` 以后，名字以它们结尾，或者哪一段正好是
    const NAMES: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "credential",
        "credentials",
        "authorization",
    ];
    const NAMES_ZH: &[&str] = &["密码", "口令", "密钥", "令牌"];
    let quote = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '\\');
    low.char_indices().filter(|(_, c)| matches!(c, '=' | ':' | '＝' | '：')).any(|(i, sep)| {
        let (before, after) = (&low[..i], &low[i + sep.len_utf8()..]);
        let left = before.trim_end_matches(quote);
        let tight = sep == '=' && left.len() == before.len();
        let start = left
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            .map_or(0, |k| k + left[k..].chars().next().map_or(0, char::len_utf8));
        let name = &left[start..];
        let whole = name.replace(['_', '-'], "");
        let named = NAMES.iter().any(|n| whole.ends_with(n) || name.split(['_', '-']).any(|p| p == *n)) || NAMES_ZH.iter().any(|n| left.ends_with(n));
        // 空着一格的 `==` 是比较，`::` 是代码里的路径
        named && (tight || !after.starts_with(sep) && after.trim_start_matches(quote).chars().next().is_none_or(|c| c.is_ascii()))
    })
}

/// 一份草稿能不能投：有话、有证据、不超长、不像带着密钥（要投出去的每一段字都查，含 `scope` 里的）。
pub fn check_draft(d: &Draft) -> Result<(), Error> {
    if d.text.trim().is_empty() {
        return Err(e("bad_draft", "text 是空的"));
    }
    if d.evidence.is_empty() || d.evidence.len() > EVIDENCE_MAX || d.evidence.iter().any(|x| x.trim().is_empty()) {
        return Err(e("bad_draft", format!("evidence 要 1 到 {EVIDENCE_MAX} 条，每条不空")));
    }
    if d.source.trim().is_empty() {
        return Err(e("bad_draft", "source 是空的"));
    }
    // 逐个字段拆开写：以后加了字段，这里编译不过，提醒把它也查上
    let Draft { text, evidence, source, scope } = d;
    let Scope { repo, worktree, task_id } = scope;
    for part in [text, source]
        .into_iter()
        .chain(evidence)
        .chain([repo, worktree, task_id].into_iter().flatten())
    {
        if let Some(what) = looks_secret(part) {
            return Err(e("secret", format!("草稿里像是有{what}，不投")));
        }
    }
    Ok(())
}

/// 按字节截到 `max` 以内，不截坏一个字。
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 一个设好了的钩子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    exe: PathBuf,
}

impl Hook {
    /// 看环境变量 [`ENV`]。没设、空的：`Ok(None)`，就是关着。设了但不是绝对路径、不是普通文件：`Err`。
    pub fn from_env() -> Result<Option<Hook>, Error> {
        match std::env::var_os(ENV) {
            None => Ok(None),
            Some(v) if v.is_empty() => Ok(None),
            Some(v) => Hook::at(PathBuf::from(v)).map(Some),
        }
    }

    /// 用这个可执行文件做钩子。
    pub fn at(exe: PathBuf) -> Result<Hook, Error> {
        if !exe.is_absolute() {
            return Err(e("bad_hook", format!("{ENV} 要是绝对路径")));
        }
        if !exe.is_file() {
            return Err(e("bad_hook", format!("{ENV} 指的不是一个文件")));
        }
        Ok(Hook { exe })
    }

    fn run(&self, op: &'static str, line: Vec<u8>, out_max: usize) -> Result<Vec<u8>, Error> {
        let mut c = Command::new(&self.exe);
        c.arg(op);
        let out = crate::cmd::run(c, Some(line), TIMEOUT, out_max).map_err(|x| match x {
            RunError::Spawn(x) => e("bad_hook", format!("钩子起不来：{x}")),
            RunError::Timeout => e("timeout", format!("钩子 {} 秒没回，杀掉了", TIMEOUT.as_secs())),
            RunError::Wait(x) => e("failed", format!("等钩子出错：{x}")),
        })?;
        if !out.status.success() {
            return Err(e("failed", format!("钩子 {op} 退出码 {:?}", out.status.code())));
        }
        Ok(out.stdout)
    }

    /// 读短摘要。钩子给多少都只取前 [`SUMMARY_MAX`] 字节（不截坏一个字）；不是 UTF-8 的地方换成替代字符。
    pub fn summary(&self, scope: &Scope) -> Result<String, Error> {
        let req = Request {
            v: FORMAT,
            op: "summary",
            body: scope,
        };
        let mut line = serde_json::to_vec(&req).map_err(|x| e("failed", x.to_string()))?;
        line.push(b'\n');
        let out = self.run("summary", line, SUMMARY_MAX)?;
        let text = String::from_utf8_lossy(&out);
        Ok(cut(&text, SUMMARY_MAX).to_string())
    }

    /// 投一份草稿。先过 [`check_draft`]；钩子退出码 0 算收下了。
    pub fn propose(&self, draft: &Draft) -> Result<(), Error> {
        check_draft(draft)?;
        let req = Request {
            v: FORMAT,
            op: "propose",
            body: draft,
        };
        let mut line = serde_json::to_vec(&req).map_err(|x| e("failed", x.to_string()))?;
        line.push(b'\n');
        if line.len() > DRAFT_MAX {
            return Err(e("bad_draft", format!("草稿 {} 字节，超过 {DRAFT_MAX}", line.len())));
        }
        self.run("propose", line, 0).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 一个假钩子：`summary` 吐 `$1` 那么多字节再加一个汉字；`propose` 把收到的那一行追加进 `inbox.jsonl`。
    fn hook(name: &str, summary_bytes: usize) -> (PathBuf, Hook) {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fy-mem-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("hook.sh");
        let script = format!(
            "#!/bin/sh\ncd \"$(dirname \"$0\")\"\ncase \"$1\" in\n  summary) cat > last-summary.json; head -c {summary_bytes} /dev/zero | tr '\\0' 'a'; printf '字' ;;\n  propose) cat >> inbox.jsonl ;;\n  *) exit 9 ;;\nesac\n"
        );
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let h = Hook::at(exe).unwrap();
        (dir, h)
    }

    fn draft() -> Draft {
        Draft {
            text: "这个仓库的测试要先跑 scripts/stage.sh".into(),
            evidence: vec!["提交 e53f3e6".into()],
            source: "agent:agy".into(),
            scope: Scope::default(),
        }
    }

    #[test]
    fn bad_hook_paths() {
        assert_eq!(Hook::at(PathBuf::from("relative/hook")).unwrap_err().code, "bad_hook");
        assert_eq!(Hook::at(PathBuf::from("/nonexistent-finyard/hook")).unwrap_err().code, "bad_hook");
    }

    /// 摘要：短的原样；长的只取前 2 KiB，不截坏汉字。请求是一行带版本的 JSON。
    #[test]
    fn summary_is_capped_at_2_kib() {
        let (dir, h) = hook("short", 10);
        let scope = Scope {
            worktree: Some("wt-00112233aabbccdd".into()),
            ..Scope::default()
        };
        assert_eq!(h.summary(&scope).unwrap(), format!("{}字", "a".repeat(10)));
        let sent: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("last-summary.json")).unwrap()).unwrap();
        assert_eq!(sent, serde_json::json!({"v": 1, "op": "summary", "worktree": "wt-00112233aabbccdd"}));
        std::fs::remove_dir_all(&dir).unwrap();
        // 正好卡在汉字中间：2047 个 a 加一个 3 字节的字
        let (dir, h) = hook("edge", SUMMARY_MAX - 1);
        assert_eq!(h.summary(&Scope::default()).unwrap(), "a".repeat(SUMMARY_MAX - 1));
        std::fs::remove_dir_all(&dir).unwrap();
        let (dir, h) = hook("long", 100_000);
        let s = h.summary(&Scope::default()).unwrap();
        assert_eq!(s.len(), SUMMARY_MAX);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 草稿：只追加；没证据的、像带着密钥的不投，钩子根本不会被调。
    #[test]
    fn propose_appends_and_refuses_secrets() {
        let (dir, h) = hook("propose", 0);
        h.propose(&draft()).unwrap();
        h.propose(&Draft {
            text: "第二条".into(),
            ..draft()
        })
        .unwrap();
        let inbox = std::fs::read_to_string(dir.join("inbox.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = inbox.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            (&lines[0]["op"], &lines[0]["v"], &lines[0]["evidence"][0]),
            (&"propose".into(), &1.into(), &"提交 e53f3e6".into())
        );
        assert_eq!(lines[1]["text"], "第二条");
        let bad = [
            (Draft { evidence: vec![], ..draft() }, "bad_draft"),
            (
                Draft {
                    evidence: vec!["  ".into()],
                    ..draft()
                },
                "bad_draft",
            ),
            (Draft { text: " ".into(), ..draft() }, "bad_draft"),
            (
                Draft {
                    text: "x".repeat(DRAFT_MAX),
                    ..draft()
                },
                "bad_draft",
            ),
            (
                Draft {
                    text: "密钥是 sk-abcdefghijklmnop".into(),
                    ..draft()
                },
                "secret",
            ),
            (
                Draft {
                    evidence: vec!["curl -H 'Authorization: Bearer abc'".into()],
                    ..draft()
                },
                "secret",
            ),
            (
                Draft {
                    text: "export API_KEY=abc".into(),
                    ..draft()
                },
                "secret",
            ),
            (
                Draft {
                    text: "令牌 fyc1.0011223344556677.aabb".into(),
                    ..draft()
                },
                "secret",
            ),
        ];
        for (d, code) in bad {
            assert_eq!(h.propose(&d).unwrap_err().code, code, "{d:?}");
        }
        // `scope` 里的三项也查
        let leak = || Some("https://x/?access_token=abc".to_string());
        for scope in [
            Scope {
                repo: leak(),
                ..Scope::default()
            },
            Scope {
                worktree: leak(),
                ..Scope::default()
            },
            Scope {
                task_id: leak(),
                ..Scope::default()
            },
        ] {
            assert_eq!(h.propose(&Draft { scope, ..draft() }).unwrap_err().code, "secret");
        }
        assert_eq!(std::fs::read_to_string(dir.join("inbox.jsonl")).unwrap().lines().count(), 2);
        // 正常的 `scope` 照投：`task-1` 里的 `sk-` 不是密钥
        let scope = Scope {
            repo: Some("/work/task-runner".into()),
            worktree: Some("wt-00112233aabbccdd".into()),
            task_id: Some("task-1".into()),
        };
        h.propose(&Draft { scope, ..draft() }).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("inbox.jsonl")).unwrap().lines().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 常见写法都拦：大小写、空格、冒号、引号、全角、名字前后带别的。平常说到这些词的不拦。
    #[test]
    fn secret_spellings() {
        for bad in [
            "bearer abc",
            "BEARER\tabc",
            "authorization: basic abc",
            "secret = abc",
            "secret: abc",
            "Token : abc",
            "token=",
            "token=中文",
            "password:\n  abc",
            "PASSWORD：abc",
            "{\"client_secret\": \"abc\"}",
            "{\\\"token\\\":\\\"abc\\\"}",
            "'api-key': 'abc'",
            "x-api-key: abc",
            "AWS_SECRET_ACCESS_KEY = abc",
            "GITHUB_TOKEN: abc",
            "accessToken: abc",
            "db_password=abc",
            "token==abc",
            "密码：abc",
            "数据库口令 = abc",
            "(sk-abc)",
        ] {
            assert!(looks_secret(bad).is_some(), "{bad:?}");
        }
        for ok in [
            "普通的一句话，提到 token 这个词",
            "token：核心签发、核心校验",
            "令牌：只在内存里",
            "max_tokens=4096，用了 tokens: 1200",
            "见 token::LIVE_MAX，crates/finyard-core/src/coord/token.rs:66",
            "if token == expected",
            "task-1、disk-usage、risk-free",
            "提交 e53f3e6，key = value",
            "时间 12:30，比例 1:2",
        ] {
            assert_eq!(looks_secret(ok), None, "{ok:?}");
        }
    }
}
