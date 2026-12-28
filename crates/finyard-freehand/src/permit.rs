//! 命令跑之前要不要问人，和「以后都允许」允许的是什么。
//!
//! 默认每条都问。记住的只有两种：一模一样的命令；写法简单（没有管道、重定向、变量、引号）、
//! 开头是认得的工具加子命令的，记开头和这一次用到的选项。拿不准的一律按一模一样的算。
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    Same(String),
    /// 开头这几个词一样、选项都是批过的（第二样）的简单命令。没见过的选项要再问：
    /// 同一个子命令换个选项就可能去跑别的程序（`git fetch --upload-pack=…`）
    Starts(String, Vec<String>),
}

/// 子命令能说清在做什么的工具。能替人起别的命令的（`docker`、`ssh`、`xargs`）不在里面。
const TOOLS: &[&str] = &["git", "cargo", "npm", "pnpm", "yarn", "go", "swift"];
/// 这些子命令后面跟着的才是真的在跑的东西。
const RUNNERS: &[&str] = &[
    "run",
    "exec",
    "x",
    "dlx",
    "create",
    "init",
    "config",
    "tool",
    "generate",
    "bisect",
    "rebase",
    "submodule",
    "filter-branch",
];

/// 没有任何 shell 会特别看待的字符，拆成词就是它要跑的。
fn words(cmd: &str) -> Option<Vec<&str>> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b" _-./:=@,+%".contains(&b) || b >= 0x80;
    // 开头写着「变量=值」的，后面才是命令
    let w: Vec<&str> = cmd.trim().split(' ').filter(|w| !w.is_empty()).collect();
    (cmd.trim().bytes().all(plain) && !w.first()?.contains('=')).then_some(w)
}

/// 用到的选项。`--a=b` 只看 `=` 前面的。
fn options(w: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = w
        .iter()
        .filter(|w| w.starts_with('-'))
        .map(|w| w.split('=').next().unwrap_or("").to_string())
        .collect();
    v.sort();
    v.dedup();
    v
}

impl Rule {
    /// 人对这条命令选了「以后都允许」，记下的是什么。
    pub fn of(cmd: &str) -> Rule {
        if let Some(w) = words(cmd)
            && w.len() >= 2
            && TOOLS.contains(&w[0])
            && w[1].bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            && !w[1].starts_with('-')
            && !RUNNERS.contains(&w[1])
        {
            return Rule::Starts(w[..2].join(" "), options(&w[2..]));
        }
        Rule::Same(cmd.to_string())
    }

    /// 卡片上怎么说。
    pub fn say(&self) -> String {
        match self {
            Rule::Same(_) => "这个会话里，一模一样的这条命令以后不再问".into(),
            Rule::Starts(p, o) if o.is_empty() => format!("这个会话里，以「{p}」开头、不带选项的简单命令以后不再问（带管道、重定向、变量的还问）"),
            Rule::Starts(p, o) => format!(
                "这个会话里，以「{p}」开头、选项只有 {} 的简单命令以后不再问（带别的选项、管道、重定向、变量的还问）",
                o.join("、")
            ),
        }
    }

    fn covers(&self, cmd: &str) -> bool {
        match self {
            Rule::Same(c) => c == cmd,
            Rule::Starts(p, o) => starts(p, cmd) && words(cmd).is_some_and(|w| options(&w).iter().all(|x| o.contains(x))),
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Rule::Same(c) => json!({ "same": c }),
            Rule::Starts(p, o) => json!({ "starts": p, "options": o }),
        }
    }

    pub fn from(v: &Value) -> Option<Rule> {
        let s = |k: &str| v[k].as_str().map(str::to_string);
        let options = || v["options"].as_array().into_iter().flatten().filter_map(|o| o.as_str().map(str::to_string));
        s("same").map(Rule::Same).or_else(|| s("starts").map(|p| Rule::Starts(p, options().collect())))
    }
}

fn starts(prefix: &str, cmd: &str) -> bool {
    let p: Vec<&str> = prefix.split_whitespace().collect();
    !p.is_empty() && words(cmd).is_some_and(|w| w.starts_with(&p))
}

/// 不用问就能跑：人在这个会话里说过，或者设置里写着的开头。
pub fn allowed(rules: &[Rule], preset: &[String], cmd: &str) -> bool {
    rules.iter().any(|r| r.covers(cmd)) || preset.iter().any(|p| starts(p, cmd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_always_means() {
        assert_eq!(Rule::of("git status -s"), Rule::Starts("git status".into(), vec!["-s".into()]));
        assert_eq!(
            Rule::of("cargo test --target-dir=/t -p a -p b"),
            Rule::Starts("cargo test".into(), vec!["--target-dir".into(), "-p".into()])
        );
        for exact in [
            "ls -la",
            "git -C /x status",
            "git status; rm -rf x",
            "git",
            "npm run build",
            "cargo run",
            "FOO=1 git status",
            "git log | sh",
            "git status $(x)",
            "git status\nrm x",
        ] {
            assert_eq!(Rule::of(exact), Rule::Same(exact.into()), "{exact}");
        }
        let r = [Rule::of("git status -s")];
        assert!(allowed(&r, &[], "git status") && allowed(&r, &[], "git  status -s src/a.rs"));
        for no in [
            "git statusx",
            "git status --porcelain",
            "git status -s --upload-pack=x",
            "git push",
            "git status && rm x",
            "git status > f",
            "git status `x`",
            "git status \"$(x)\"",
            "git status\nrm x",
            "git status &",
            "x git status",
        ] {
            assert!(!allowed(&r, &[], no), "{no}");
        }
        assert!(allowed(&[], &["ls".into()], "ls -la") && !allowed(&[], &["ls".into()], "ls; rm x") && !allowed(&[], &["".into()], "rm x"));
        for r in [Rule::of("git status"), Rule::of("rm x")] {
            assert_eq!(Rule::from(&r.json()), Some(r));
        }
    }
}
