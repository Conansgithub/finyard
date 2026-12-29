//! `agent` 能力的公共契约（v1.2）。提供方（跑外部代理的插件）和使用方（界面插件）都按这里的类型收发。
//!
//! v1.1 / v1.2 只加可选字段和可选方法，v1 的方法、事件、字段一个不改：
//! 不认识新字段的 v1 提供方照旧能用，使用方缺什么按 [`InfoExt::from_info`]、[`SummaryExt::from_summary`] 的规矩补。
//! 说明见 `docs/protocol.md` 的「`agent` 能力」。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 能力名。
pub const CAP: &str = "agent";
/// 契约版本。只加可选字段不改主版本。
pub const VERSION: &str = "1.2";

/// v1 的方法（调用）。
pub const V1_METHODS: &[&str] = &["start", "send", "unqueue", "interrupt", "answer", "set_model", "rename", "history", "list"];
/// v1.1 新增的方法。提供方不支持时回 `err.code = "unsupported"`（v1 提供方回的是 `bad_args`，使用方两种都当「不支持」）。
pub const V1_1_METHODS: &[&str] = &["set_policy"];
/// v1.2 新增的代理目录与配置管理方法（零一等公民三源管理）。
pub const V1_2_METHODS: &[&str] = &["catalog", "refresh_catalog", "install_backend", "configure_backend"];
/// 订阅。
pub const SUBS: &[&str] = &["sessions", "conv"];

/// 长期交互会话空闲多久停进程（秒）：默认 15 分钟。
pub const IDLE_STOP_DEFAULT_SECS: u64 = 900;
/// 界面上给人选的几档：5、15、30、60 分钟。
pub const IDLE_STOP_PRESETS: [u64; 4] = [300, 900, 1800, 3600];
/// 进程停了以后多久把会话从内存卸掉（秒）。
pub const UNLOAD_DEFAULT_SECS: u64 = 300;
/// `idle_stop_secs`、`unload_secs` 能设的范围（秒）。没有「永不停」这一档。
pub const POLICY_MIN_SECS: u64 = 1;
pub const POLICY_MAX_SECS: u64 = 86_400;

/// 核心起外部代理的协调工具桥时给它的两个环境变量名（值取自 [`CoordEnv`]）。
pub const ENV_COORD_TOKEN: &str = "FINYARD_COORD_TOKEN";
pub const ENV_COORD_ENDPOINT: &str = "FINYARD_COORD_ENDPOINT";

/// `info` 事件里声明的可选能力。界面照它把不支持的按钮变灰或藏起来。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    /// 进程停了以后能按会话号续上
    pub resume: bool,
    /// 支持 `set_model`
    pub set_model: bool,
    /// 花费按美元记（摘要的 `total_usd`、`info` 的 `today_usd` 有意义）
    pub budget_usd: bool,
    /// 支持选择题卡片（`answer` 带 `answers`）
    pub choices: bool,
    /// 能把 `coord_env` 指的协调工具桥挂给外部代理
    pub mcp_inject: bool,
    /// 支持 `set_policy` 和 `start` 的 `idle_stop_secs`
    pub idle_stop_cfg: bool,
}

impl Capabilities {
    /// `info` 里没写 `capabilities` 的 v1 提供方按这一份算。
    pub const V1: Capabilities = Capabilities {
        resume: true,
        set_model: true,
        budget_usd: true,
        choices: true,
        mcp_inject: false,
        idle_stop_cfg: false,
    };
}

/// `info` 事件 v1.1 / v1.2 多带的字段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfoExt {
    /// 提供方是哪一类，例如 `"acp"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 这个提供方能起的外部代理，例如 `["pi-acp", "freehand"]`。`start` 的 `backend` 从里面取
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<String>,
    /// 用户显式设置的默认代理名（v1.2）；未设置时为 `None`，使用方绝不隐式把首项当默认
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_backend: Option<String>,
    pub capabilities: Capabilities,
}

impl InfoExt {
    /// 从 `info` 事件的 `data` 里取。没写 `capabilities` 的按 [`Capabilities::V1`]；写错了的字段当没写。
    pub fn from_info(data: &Value) -> InfoExt {
        let caps = data.get("capabilities").filter(|c| c.is_object());
        InfoExt {
            provider: data.get("provider").and_then(Value::as_str).filter(|s| short(s)).map(str::to_string),
            backends: data
                .get("backends")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).filter(|s| short(s)).map(str::to_string).collect())
                .unwrap_or_default(),
            default_backend: data.get("default_backend").and_then(Value::as_str).filter(|s| short(s)).map(str::to_string),
            capabilities: match caps {
                Some(c) => serde_json::from_value(c.clone()).unwrap_or_default(),
                None => Capabilities::V1,
            },
        }
    }
}

/// 核心给一个会话发的协调通道：一次性令牌和回调端点。
///
/// 只有核心能下发：使用方自己写在 `args` 顶层的 `coord_env`，不管哪个方法、哪个订阅，核心一律先拿掉。
/// 提供方只读 `start`、`send` 的 `args` 顶层那一个（[`StartExt::from_args`]）；大小写不一样的、套在里面的是使用方写的，不准读。
/// `start`、`send` 回了错的，那一次给的作废，不要再用。
/// 提供方只能把它交给自己起的协调工具桥（环境变量 [`ENV_COORD_TOKEN`]、[`ENV_COORD_ENDPOINT`]），
/// 不准写进日志、底账、摘要、条目，也不准再发给任何插件。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordEnv {
    pub token: String,
    pub endpoint: String,
}

impl std::fmt::Debug for CoordEnv {
    /// 令牌不进日志：`{:?}` 只打端点。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordEnv")
            .field("token", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// 打日志、存盘之前调：把 `args` 里的 `coord_env.token` 换成 `"<redacted>"`。
pub fn redact_coord_env(args: &mut Value) {
    if let Some(t) = args.get_mut("coord_env").and_then(|e| e.get_mut("token")) {
        *t = Value::String("<redacted>".into());
    }
}

/// `start` v1.1 多带的可选字段（v1 的 `cwd`、`text` 照旧）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartExt {
    /// 工作区号（`host.worktree` 给的 `wt_id`）。目录还是看 `cwd`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// 用哪个外部代理，取自 `info` 的 `backends`。不写用提供方的默认
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// 这个会话空闲多久停进程（秒）。不写用提供方的默认（[`IDLE_STOP_DEFAULT_SECS`]）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_stop_secs: Option<u64>,
    /// 一次性交办：这一轮交回就停进程，不等空闲时间
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    /// 核心下发的协调通道，见 [`CoordEnv`]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coord_env: Option<CoordEnv>,
}

impl StartExt {
    /// 从 `start` 的 `args` 里取并核对。不对的回一句给人看的原因（提供方回 `bad_args`）。
    pub fn from_args(args: &Value) -> Result<StartExt, String> {
        let ext: StartExt = serde_json::from_value(pick(args, &["worktree", "backend", "idle_stop_secs", "ephemeral", "coord_env"]))
            .map_err(|e| format!("start 的可选字段不对：{e}"))?;
        if ext.worktree.as_deref().is_some_and(|w| !wt_id_ok(w)) {
            return Err("worktree 要是 host.worktree 给的 wt_id".into());
        }
        if ext.backend.as_deref().is_some_and(|b| !short(b)) {
            return Err("backend 不合规则".into());
        }
        if ext.idle_stop_secs.is_some_and(|s| !policy_ok(s)) {
            return Err(format!("idle_stop_secs 要在 {POLICY_MIN_SECS} 到 {POLICY_MAX_SECS} 之间"));
        }
        Ok(ext)
    }

    /// 这个会话的空闲停进程时间：写了用写的，没写用 `default`。
    pub fn idle_stop(&self, default: u64) -> u64 {
        self.idle_stop_secs.unwrap_or(default)
    }
}

/// 统一的 5 种会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State5 {
    /// 在干活（含正在起）
    Working,
    /// 等人：有权限、选择题、批准卡片没答
    WaitingHuman,
    /// 等别的代理：交办出去了还没交回
    WaitingAgent,
    /// 进程在，闲着
    Idle,
    /// 进程停了（空闲到点、交回即停、出错）
    Stopped,
}

impl State5 {
    /// v1 摘要的 `state` 换成 5 态。v1 没有「等别的代理」。不认识的当已停。
    pub fn from_v1(state: &str) -> State5 {
        match state {
            "running" | "starting" => State5::Working,
            "waiting" => State5::WaitingHuman,
            "idle" => State5::Idle,
            _ => State5::Stopped,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State5::Working => "working",
            State5::WaitingHuman => "waiting_human",
            State5::WaitingAgent => "waiting_agent",
            State5::Idle => "idle",
            State5::Stopped => "stopped",
        }
    }
}

/// 摘要（`summaries` 事件、`list` 的每一项）v1.1 多带的可选字段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryExt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// 工作区号（`wt_id`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_5: Option<State5>,
    /// 照现在这样闲下去，进程几点停（Unix 毫秒）。不在倒计时就不带
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_deadline_ms: Option<u64>,
}

impl SummaryExt {
    /// 从一条摘要里取。没带 `state_5` 的照 v1 的 `state` 换算；写错了的字段当没写。
    pub fn from_summary(sum: &Value) -> SummaryExt {
        let s = |k: &str| sum.get(k).and_then(Value::as_str).map(str::to_string);
        SummaryExt {
            provider: s("provider"),
            backend: s("backend"),
            worktree: s("worktree").filter(|w| wt_id_ok(w)),
            branch: s("branch"),
            state_5: sum
                .get("state_5")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .or_else(|| sum.get("state").and_then(Value::as_str).map(State5::from_v1)),
            idle_deadline_ms: sum.get("idle_deadline_ms").and_then(Value::as_u64),
        }
    }
}

/// `set_policy` 的参数。不带 `conv` 改的是提供方的默认（之后新起的会话用），带了只改这一个会话。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_stop_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unload_secs: Option<u64>,
}

impl SetPolicy {
    /// 两个时间都没写是只问不改，照样回 [`Policy`]。
    pub fn from_args(args: &Value) -> Result<SetPolicy, String> {
        let p: SetPolicy = serde_json::from_value(pick(args, &["conv", "idle_stop_secs", "unload_secs"])).map_err(|e| format!("set_policy 的参数不对：{e}"))?;
        for (k, v) in [("idle_stop_secs", p.idle_stop_secs), ("unload_secs", p.unload_secs)] {
            if v.is_some_and(|s| !policy_ok(s)) {
                return Err(format!("{k} 要在 {POLICY_MIN_SECS} 到 {POLICY_MAX_SECS} 之间"));
            }
        }
        Ok(p)
    }
}

/// `set_policy` 的回包：改完以后实际生效的值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub idle_stop_secs: u64,
    pub unload_secs: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            idle_stop_secs: IDLE_STOP_DEFAULT_SECS,
            unload_secs: UNLOAD_DEFAULT_SECS,
        }
    }
}

/// `answer` v1.1 多带的可选绑定：卡片条目里给了 `agent_gen`、`turn_seq` 的，回答时原样带回。
/// 带了又对不上现在这张卡（进程换过一轮、轮次过了），提供方回 `err.code = "stale"`，不把回答交给代理。
///
/// `agent_gen` 是外部代理**子进程**的代次，提供方自己数；和 `host.needs` 里的 `provider_gen`（提供方**插件**的代次，核心数）是两回事。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerBind {
    /// 发卡时外部代理子进程是第几次起的。同一个会话每起一次加一，提供方插件活着期间不重复
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_gen: Option<u64>,
    /// 发卡时是这个会话的第几轮
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
}

impl AnswerBind {
    pub fn from_args(args: &Value) -> Result<AnswerBind, String> {
        serde_json::from_value(pick(args, &["agent_gen", "turn_seq"])).map_err(|e| format!("answer 的 agent_gen、turn_seq 不对：{e}"))
    }

    /// 带了的每一项都要和现在这张卡的一样；没带的不查（v1 的使用方）。
    pub fn matches(&self, agent_gen: u64, turn_seq: u64) -> bool {
        self.agent_gen.is_none_or(|g| g == agent_gen) && self.turn_seq.is_none_or(|t| t == turn_seq)
    }
}

/// 工作区号的样子：`wt-` 加 16 位小写十六进制（`host.worktree` 按规范化路径算的）。
pub fn wt_id_ok(s: &str) -> bool {
    s.strip_prefix("wt-")
        .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn policy_ok(secs: u64) -> bool {
    (POLICY_MIN_SECS..=POLICY_MAX_SECS).contains(&secs)
}

fn short(s: &str) -> bool {
    crate::proto::short_ok(s)
}

/// 只取 `args` 里这几个键（别的键是 v1 的或者别人的，不归这里核对）。`null` 当没写。
fn pick(args: &Value, keys: &[&str]) -> Value {
    let mut m = serde_json::Map::new();
    for k in keys {
        if let Some(v) = args.get(*k).filter(|v| !v.is_null()) {
            m.insert((*k).to_string(), v.clone());
        }
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// v1 的 `info`（没有 capabilities）按 v1 基线算；v1.1 / v1.2 的照写的，向后兼容 `default_backend`。
    #[test]
    fn info_v1_baseline_and_v1_1() {
        let v1 = InfoExt::from_info(&json!({"today_usd": 0.5, "version": "2.1", "models": []}));
        assert_eq!(
            (v1.provider, v1.backends.len(), v1.default_backend, v1.capabilities),
            (None, 0, None, Capabilities::V1)
        );
        let v11 = InfoExt::from_info(&json!({
            "provider": "acp", "backends": ["pi-acp", "freehand", "Bad Name"],
            "capabilities": {"resume": true, "mcp_inject": true, "idle_stop_cfg": true, "later_added": true},
        }));
        assert_eq!(v11.provider.as_deref(), Some("acp"));
        assert_eq!(v11.backends, ["pi-acp", "freehand"]);
        assert_eq!(v11.default_backend, None);
        let c = v11.capabilities;
        assert!(c.resume && c.mcp_inject && c.idle_stop_cfg && !c.set_model && !c.budget_usd && !c.choices);

        let v12 = InfoExt::from_info(&json!({
            "provider": "acp",
            "backends": ["pi-acp", "freehand"],
            "default_backend": "pi-acp",
            "capabilities": {"resume": true},
        }));
        assert_eq!(v12.default_backend.as_deref(), Some("pi-acp"));
        let bad_def = InfoExt::from_info(&json!({"default_backend": "Bad Name", "capabilities": {}}));
        assert_eq!(bad_def.default_backend, None);
        // None 序列化时省略 default_backend，确保 v1.1 消费方零破坏
        let s11 = serde_json::to_value(&v11).unwrap();
        assert!(s11.get("default_backend").is_none(), "{s11}");
        let s12 = serde_json::to_value(&v12).unwrap();
        assert_eq!(s12["default_backend"], "pi-acp");
    }

    /// v1 的 `start`（只有 cwd、text）过；新字段各有默认；不合规则的说得出是哪一项。
    #[test]
    fn start_ext_defaults_and_checks() {
        let v1 = StartExt::from_args(&json!({"cwd": "/tmp", "text": "hi"})).unwrap();
        assert_eq!(v1, StartExt::default());
        assert_eq!(v1.idle_stop(IDLE_STOP_DEFAULT_SECS), 900);
        assert!(!v1.ephemeral);
        let full = StartExt::from_args(&json!({
            "cwd": "/tmp", "text": "hi", "worktree": "wt-00112233aabbccdd", "backend": "agy",
            "idle_stop_secs": 300, "ephemeral": true, "coord_env": {"token": "a.b", "endpoint": "unix:/x"},
        }))
        .unwrap();
        assert_eq!((full.idle_stop(900), full.ephemeral, full.backend.as_deref()), (300, true, Some("agy")));
        for (bad, why) in [
            (json!({"worktree": "/some/path"}), "wt_id"),
            (json!({"backend": "A B"}), "backend"),
            (json!({"idle_stop_secs": 0}), "idle_stop_secs"),
            (json!({"idle_stop_secs": 86_401}), "idle_stop_secs"),
            (json!({"ephemeral": "yes"}), "可选字段"),
        ] {
            let e = StartExt::from_args(&bad).unwrap_err();
            assert!(e.contains(why), "{bad}：{e}");
        }
        assert!(IDLE_STOP_PRESETS.contains(&IDLE_STOP_DEFAULT_SECS));
    }

    /// 令牌不出现在 `{:?}` 里；`redact_coord_env` 之后的 `args` 里也没有。
    #[test]
    fn coord_env_never_prints_token() {
        let secret = "0123456789abcdef.SECRETSECRETSECRET";
        let ext = StartExt::from_args(&json!({"coord_env": {"token": secret, "endpoint": "unix:/x"}})).unwrap();
        let shown = format!("{ext:?}");
        assert!(
            !shown.contains("SECRET") && shown.contains("<redacted>") && shown.contains("unix:/x"),
            "{shown}"
        );
        let mut args = json!({"cwd": "/tmp", "coord_env": {"token": secret, "endpoint": "unix:/x"}});
        redact_coord_env(&mut args);
        assert!(!args.to_string().contains("SECRET"));
        assert_eq!(args["coord_env"]["endpoint"], "unix:/x");
    }

    /// 5 态的字和 v1 `state` 的换算。
    #[test]
    fn state5_names_and_v1_mapping() {
        let all = [State5::Working, State5::WaitingHuman, State5::WaitingAgent, State5::Idle, State5::Stopped];
        let names: Vec<Value> = all.iter().map(|s| serde_json::to_value(s).unwrap()).collect();
        assert_eq!(
            names,
            [
                json!("working"),
                json!("waiting_human"),
                json!("waiting_agent"),
                json!("idle"),
                json!("stopped")
            ]
        );
        for s in all {
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
        for (v1, to) in [
            ("running", State5::Working),
            ("starting", State5::Working),
            ("waiting", State5::WaitingHuman),
            ("idle", State5::Idle),
            ("off", State5::Stopped),
            ("broken", State5::Stopped),
            ("later_added", State5::Stopped),
        ] {
            assert_eq!(State5::from_v1(v1), to, "{v1}");
        }
        let old = SummaryExt::from_summary(&json!({"conv": "c1", "state": "waiting"}));
        assert_eq!(old.state_5, Some(State5::WaitingHuman));
        let new = SummaryExt::from_summary(&json!({
            "conv": "c1", "state": "idle", "state_5": "waiting_agent", "provider": "acp", "backend": "agy",
            "worktree": "wt-00112233aabbccdd", "branch": "task/a", "idle_deadline_ms": 1_700_000_000_000u64,
        }));
        assert_eq!(new.state_5, Some(State5::WaitingAgent));
        assert_eq!((new.branch.as_deref(), new.idle_deadline_ms), (Some("task/a"), Some(1_700_000_000_000)));
        assert_eq!(new.worktree.as_deref(), Some("wt-00112233aabbccdd"));
    }

    #[test]
    fn set_policy_and_answer_bind() {
        assert_eq!(SetPolicy::from_args(&json!({})).unwrap(), SetPolicy::default());
        let p = SetPolicy::from_args(&json!({"conv": "c1", "idle_stop_secs": 1800})).unwrap();
        assert_eq!((p.conv.as_deref(), p.idle_stop_secs, p.unload_secs), (Some("c1"), Some(1800), None));
        assert!(SetPolicy::from_args(&json!({"unload_secs": 0})).unwrap_err().contains("unload_secs"));
        assert_eq!(
            serde_json::to_value(Policy::default()).unwrap(),
            json!({"idle_stop_secs": 900, "unload_secs": 300})
        );
        // v1 的 answer 不带绑定：不查
        let none = AnswerBind::from_args(&json!({"conv": "c1", "req": "r1", "allow": true})).unwrap();
        assert!(none.matches(3, 9));
        let b = AnswerBind::from_args(&json!({"agent_gen": 3, "turn_seq": 9})).unwrap();
        assert!(b.matches(3, 9) && !b.matches(4, 9) && !b.matches(3, 10));
        assert_eq!(serde_json::to_value(b).unwrap(), json!({"agent_gen": 3, "turn_seq": 9}));
        assert!(AnswerBind::from_args(&json!({"agent_gen": "3"})).is_err());
    }

    #[test]
    fn wt_id_shape() {
        assert!(wt_id_ok("wt-00112233aabbccdd"));
        for bad in [
            "",
            "wt-",
            "wt-00112233AABBCCDD",
            "wt-00112233aabbccd",
            "wt-00112233aabbccdde",
            "xx-00112233aabbccdd",
        ] {
            assert!(!wt_id_ok(bad), "{bad}");
        }
    }
}
