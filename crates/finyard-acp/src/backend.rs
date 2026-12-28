//! 能起的外部代理：一种一份启动配置。只写怎么起它，不碰它自己的配置文件：
//! 登录、模型、权限规则、它自己挂的 MCP 都照人在终端里用它时的样子。
use crate::driver::{Log, Opener};
use crate::{acp, freehand, proc, registry};
use std::path::PathBuf;

#[derive(Clone)]
pub struct Backend {
    /// `start` 的 `backend`、`info` 的 `backends` 里的名字
    pub name: String,
    /// 给人看的
    pub title: String,
    /// 可执行文件叫什么，按先后在登录 shell 的 `PATH` 里找
    pub bins: Vec<String>,
    /// 指定了就用它，不找
    pub bin: Option<PathBuf>,
    pub args: Vec<String>,
    /// 环境变量 → 程序名：在 `PATH` 里找得到就把它的路径设进去
    pub env_bins: Vec<(String, String)>,
    /// 找不到时告诉人怎么办
    pub missing: String,
    /// 没登录时告诉人怎么办
    pub login: String,
    /// 怎么接：[`acp`]，或者另写一个 [`crate::driver::Driver`]，在这里指过去
    pub open: Opener,
    /// 就在本插件里跑：没有可执行文件要找，协调工具由它自己连，不用 `finyard-mcp`
    pub inside: bool,
    /// `agents.json`、官方注册表添的，见 [`registry`]。内置的不用管，写 `Default::default()`
    pub extra: registry::Extra,
}

/// 内置的三份。第一个是默认的。
pub fn builtin() -> Vec<Backend> {
    let strs = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
    vec![
        Backend {
            name: "agy".into(),
            title: "agy".into(),
            bins: strs(&["agy"]),
            bin: None,
            args: strs(&["acp"]),
            env_bins: vec![],
            missing: "找不到 agy。终端里能用的话，看看 `which agy` 的结果".into(),
            login: "agy 没登录：在终端里跑一次 `agy login`，再发一次".into(),
            open: acp::open,
            inside: false,
            extra: Default::default(),
        },
        // Claude Code 自己不讲 ACP，经它的桥。桥默认用自带的 claude，这里指到本机装的那个，登录和版本跟终端里一致
        Backend {
            name: "claude".into(),
            title: "Claude Code".into(),
            bins: strs(&["claude-agent-acp", "claude-code-acp"]),
            bin: None,
            args: vec![],
            env_bins: vec![("CLAUDE_CODE_EXECUTABLE".into(), "claude".into())],
            missing: "找不到 Claude Code 的 ACP 桥 claude-agent-acp。装法：npm install -g @agentclientprotocol/claude-agent-acp".into(),
            login: "Claude Code 没登录：在终端里跑一次 `claude`，按提示登录，再发一次".into(),
            open: acp::open,
            inside: false,
            extra: Default::default(),
        },
        Backend {
            name: freehand::NAME.into(),
            title: freehand::NAME.into(),
            bins: vec![],
            bin: None,
            args: vec![],
            env_bins: vec![],
            missing: String::new(),
            login: "freehand 没登录：发一句 /login，用 ChatGPT 账号登录".into(),
            open: freehand::open,
            inside: true,
            extra: Default::default(),
        },
    ]
}

/// 内置的，加上本机的环境变量改的：`FINYARD_ACP_<名字>_BIN` 指定可执行文件，`FINYARD_ACP_<名字>_ARGS` 换掉全部参数
/// （字符串的 JSON 数组）。相对路径按插件现在的目录算：起代理时会换到会话的文件夹。
/// 数据目录里有 `agents.json`、注册表缓存的，再按它们改、往后加；都没有就只有内置的。不联网、不等。
pub fn from_env(log: &Log) -> Vec<Backend> {
    let more = registry::Catalog::from_env(log);
    let mut all = more.overlay(builtin());
    for b in &mut all {
        let key = |k: &str| format!("FINYARD_ACP_{}_{k}", b.name.to_uppercase());
        let (bin, args) = (key("BIN"), key("ARGS"));
        if let Some(p) = std::env::var_os(&bin).filter(|v| !v.is_empty()) {
            b.bin = Some(proc::absolute(&PathBuf::from(p)));
        }
        if let Ok(s) = std::env::var(&args)
            && !s.is_empty()
        {
            match serde_json::from_str(&s) {
                Ok(v) => b.args = v,
                Err(e) => log(&format!("{args} 不是字符串的 JSON 数组（{e}），不用")),
            }
        }
    }
    more.append(&mut all, log);
    all
}

impl Backend {
    /// 在 `path` 里找到可执行文件，和要另设的环境变量。找不到回给人看的原因。
    pub fn find(&self, path: &str) -> Result<(PathBuf, Vec<(String, String)>), String> {
        if self.inside {
            return Ok((PathBuf::new(), self.extra.env.0.clone()));
        }
        if let Some(d) = &self.extra.dist {
            return d.find(path);
        }
        let bin = match &self.bin {
            Some(b) => b.clone(),
            None => self.bins.iter().find_map(|b| proc::find_in_path(b, path)).ok_or_else(|| self.missing.clone())?,
        };
        let env = self
            .env_bins
            .iter()
            .filter_map(|(k, b)| Some((k.clone(), proc::find_in_path(b, path)?.to_str()?.to_string())))
            .chain(self.extra.env.0.iter().cloned())
            .collect();
        Ok((bin, env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_and_lookup() {
        let all = builtin();
        assert_eq!(all.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["agy", "claude", "freehand"]);
        assert!(all.iter().all(|b| finyard_plugin::proto::short_ok(&b.name)));
        assert_eq!(all[0].args, ["acp"]);
        assert!(all[2].find("/nonexistent-finyard").is_ok(), "不用装东西");
        for b in &all[..2] {
            let why = b.find("/nonexistent-finyard").unwrap_err();
            assert!(why.starts_with("找不到"), "{why}");
        }
        let sh = Backend {
            bins: vec!["no-such-fy".into(), "sh".into()],
            env_bins: vec![("X_BIN".into(), "ls".into()), ("Y_BIN".into(), "no-such-fy".into())],
            ..all[1].clone()
        };
        let (bin, env) = sh.find("/bin").unwrap();
        assert_eq!(bin, PathBuf::from("/bin/sh"));
        assert_eq!(env, [("X_BIN".to_string(), "/bin/ls".to_string())], "找不到的不设");
    }
}
