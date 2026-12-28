//! 设置：有哪些模型、各走哪个接口和网关、钥匙从哪来。
//!
//! 都在 `<私有目录>/config.json`，环境变量 `FINYARD_FREEHAND_*` 盖过它。什么都不写也能用：几个写好的模型，
//! 钥匙从环境变量、`api_keys.json` 或者 ChatGPT 登录来。
use crate::http::Url;
use crate::meter::{self, Price};
use crate::wire::Proto;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const OPENAI: &str = "https://api.openai.com/v1";
pub const ANTHROPIC: &str = "https://api.anthropic.com";
const CONFIG_MAX: u64 = 1024 * 1024;
/// 只剩这么多窗口就算快满了，没开压缩也压一次。
const NEAR_FULL: f64 = 0.95;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    /// 登录过 ChatGPT 就用它（只限 OpenAI 自己的地址），否则找 API Key，都没有而且是本机网关就不带
    Auto,
    Chatgpt,
    ApiKey,
    None,
}

/// 能选的一个模型，和它走哪条路。
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// 选模型时用的值，不重复
    pub id: String,
    pub name: String,
    /// 发给对方的模型名
    pub model: String,
    pub proto: Proto,
    pub base: String,
    pub key_env: String,
    pub auth: Auth,
    pub effort: Option<String>,
    pub max_out: Option<u64>,
    pub window: Option<u64>,
    pub price: Option<Price>,
    pub version: String,
}

impl Route {
    pub fn is_openai(&self) -> bool {
        Url::parse(&self.base).is_ok_and(|u| u.tls && u.host == "api.openai.com")
    }

    pub fn is_loopback(&self) -> bool {
        Url::parse(&self.base).is_ok_and(|u| u.is_loopback())
    }

    /// 给人看的一句：走哪个接口、哪个地址。
    pub fn about(&self) -> String {
        let host = Url::parse(&self.base).map_or_else(|_| self.base.clone(), |u| u.host);
        format!("{} · {host}", self.proto.name())
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// 私有目录：`config.json`、`api_keys.json`、`chatgpt.json`、`sessions/` 都在里面
    pub home: PathBuf,
    /// 第一个是默认的
    pub routes: Vec<Route>,
    /// 平时就压缩，不等快满
    pub compact: bool,
    /// 用到窗口的几成时压缩
    pub compact_at: f64,
    pub proxy: Option<String>,
    /// 不用问就能跑的命令开头，例如 `git status`
    pub allow: Vec<String>,
    /// ChatGPT 登录的服务器（检查时换成本机假的）
    pub auth_base: String,
    /// 重试从等多久开始
    pub retry: Duration,
}

/// 每个模型都能写、写在最外层就是默认模型的那几样。
const FIELDS: &[&str] = &[
    "protocol",
    "api_base",
    "api_key_env",
    "auth",
    "reasoning_effort",
    "max_output_tokens",
    "context_window",
    "price",
    "anthropic_version",
];
const TOP: &[&str] = &["model", "models", "compact", "compact_at", "proxy", "allow", "auth_base"];

impl Config {
    /// `env` 是怎么查环境变量。文件写坏了是错，不悄悄用默认的。
    pub fn load(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, String> {
        let path = home.join("config.json");
        let mut v = match std::fs::metadata(&path) {
            Ok(m) if m.len() > CONFIG_MAX => return Err("freehand 的 config.json 太大".into()),
            Ok(_) => {
                let b = std::fs::read(&path).map_err(|e| format!("读不了 freehand 的 config.json：{e}"))?;
                serde_json::from_slice::<Value>(&b).map_err(|e| format!("freehand 的 config.json 不是 JSON：{e}"))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(format!("读不了 freehand 的 config.json：{e}")),
        };
        let Some(o) = v.as_object_mut() else {
            return Err("freehand 的 config.json 要是一个对象".into());
        };
        for (var, key) in [
            ("MODEL", "model"),
            ("PROTOCOL", "protocol"),
            ("API_BASE", "api_base"),
            ("API_KEY_ENV", "api_key_env"),
            ("AUTH", "auth"),
            ("EFFORT", "reasoning_effort"),
            ("CONTEXT_WINDOW", "context_window"),
            ("MAX_OUTPUT_TOKENS", "max_output_tokens"),
            ("PROXY", "proxy"),
            ("COMPACT", "compact"),
            ("AUTH_BASE", "auth_base"),
        ] {
            let Some(s) = env(&format!("FINYARD_FREEHAND_{var}")).filter(|s| !s.is_empty()) else {
                continue;
            };
            let val = match key {
                "context_window" | "max_output_tokens" => s.parse::<u64>().map_err(|_| format!("FINYARD_FREEHAND_{var} 要是一个整数"))?.into(),
                "compact" => (s == "1" || s == "true").into(),
                _ => s.into(),
            };
            o.insert(key.into(), val);
        }
        let mut c = Config::from_json(home, o)?;
        if c.proxy.is_none() {
            c.proxy = ["HTTPS_PROXY", "https_proxy"].iter().find_map(|k| env(k)).filter(|p| p.starts_with("http://"));
        }
        Ok(c)
    }

    fn from_json(home: &Path, o: &Map<String, Value>) -> Result<Config, String> {
        if let Some(k) = o.keys().find(|k| !TOP.contains(&k.as_str()) && !FIELDS.contains(&k.as_str())) {
            return Err(format!("freehand 的设置里不认识 {k}"));
        }
        let text = |k: &str| match &o.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("freehand 的设置 {k} 要是字符串")),
        };
        let mut routes = vec![];
        for m in match o.get("models") {
            None => &[][..],
            Some(Value::Array(a)) => a,
            Some(_) => return Err("freehand 的设置 models 要是数组".into()),
        } {
            let r = route(m.as_object().ok_or("freehand 的设置 models 里每一项都要是对象")?)?;
            if routes.iter().any(|x: &Route| x.id == r.id) {
                return Err(format!("freehand 的设置里有两个模型都叫 {}", r.id));
            }
            routes.push(r);
        }
        let own = FIELDS.iter().any(|k| o.contains_key(*k));
        let model = text("model")?;
        if routes.is_empty() {
            routes = builtin();
        }
        // 最外层写了接口、地址这些：就是默认模型自己的。没写的，默认模型是表里的一个，或者按名字认
        if own || model.is_some() {
            let id = model.unwrap_or_else(|| routes[0].id.clone());
            let at = routes.iter().position(|r| r.id == id);
            let first = match at {
                Some(i) if !own => routes.remove(i),
                _ => {
                    let mut m: Map<String, Value> = o
                        .iter()
                        .filter(|(k, _)| FIELDS.contains(&k.as_str()))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    m.insert("id".into(), id.into());
                    if let Some(i) = at {
                        routes.remove(i);
                    }
                    route(&m)?
                }
            };
            routes.insert(0, first);
        }
        let compact_at = match o.get("compact_at") {
            None => 0.8,
            Some(v) => v
                .as_f64()
                .filter(|n| (0.1..=NEAR_FULL).contains(n))
                .ok_or("freehand 的设置 compact_at 要在 0.1 和 0.95 之间")?,
        };
        let allow = match o.get("allow") {
            None => vec![],
            Some(v) => v
                .as_array()
                .and_then(|a| a.iter().map(|x| x.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string)).collect())
                .ok_or("freehand 的设置 allow 要是字符串数组")?,
        };
        let auth_base = text("auth_base")?.unwrap_or_else(|| crate::auth::BASE.into());
        let u = Url::parse(&auth_base)?;
        if !u.tls && !u.is_loopback() {
            return Err("freehand 的设置 auth_base 只能是 https 的".into());
        }
        Ok(Config {
            home: home.to_path_buf(),
            routes,
            compact: match o.get("compact") {
                None => false,
                Some(v) => v.as_bool().ok_or("freehand 的设置 compact 要是 true 或 false")?,
            },
            compact_at,
            proxy: text("proxy")?.filter(|p| !p.is_empty()),
            allow,
            auth_base,
            retry: Duration::from_secs(1),
        })
    }

    pub fn route(&self, id: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.id == id)
    }

    /// 到多少 token 该压缩：平时按设置，没开的只在快满时压。
    pub fn compact_over(&self, r: &Route) -> Option<u64> {
        let part = if self.compact { self.compact_at } else { NEAR_FULL };
        r.window.map(|w| (w as f64 * part) as u64)
    }
}

/// 一个模型。只写 `id` 时按名字认：`claude-` 开头的走 Anthropic，别的走 OpenAI Responses；
/// 换了地址没写接口的走 Chat Completions，各种网关都认它。
fn route(o: &Map<String, Value>) -> Result<Route, String> {
    let id = o
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("freehand 的设置里有一个模型没写 id")?
        .to_string();
    let bad = |k: &str, want: &str| format!("freehand 的模型 {id} 的 {k} {want}");
    if let Some(k) = o
        .keys()
        .find(|k| !["id", "name", "model"].contains(&k.as_str()) && !FIELDS.contains(&k.as_str()))
    {
        return Err(bad(k, "不认识"));
    }
    let text = |k: &str| match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(bad(k, "要是字符串")),
    };
    let num = |k: &str| match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().filter(|n| *n > 0).map(Some).ok_or_else(|| bad(k, "要是大于 0 的整数")),
    };
    let model = text("model")?.unwrap_or_else(|| id.clone());
    let base = text("api_base")?;
    let proto = match text("protocol")? {
        Some(p) => Proto::parse(&p).ok_or_else(|| bad("protocol", "只能是 responses、chat、anthropic"))?,
        None if base.is_some() => Proto::Chat,
        None if model.starts_with("claude-") => Proto::Anthropic,
        None => Proto::Responses,
    };
    let official = if proto == Proto::Anthropic { ANTHROPIC } else { OPENAI };
    let own_base = base.as_deref().is_some_and(|b| b.trim_end_matches('/') != official);
    let base = base.unwrap_or_else(|| official.into());
    let url = Url::parse(&base)?;
    if !url.tls && !url.is_near() {
        return Err(bad("api_base", "在外网上，要用 https：明文会把钥匙和对话露出去"));
    }
    let auth = match text("auth")?.as_deref() {
        None | Some("auto") => Auth::Auto,
        Some("chatgpt") if proto != Proto::Responses => return Err(bad("auth", "是 chatgpt 时 protocol 要是 responses")),
        Some("chatgpt") if !url.tls && !url.is_loopback() => return Err(bad("auth", "是 chatgpt 时 api_base 要是 https 的")),
        Some("chatgpt") => Auth::Chatgpt,
        Some("api_key") => Auth::ApiKey,
        Some("none") => Auth::None,
        Some(_) => return Err(bad("auth", "只能是 auto、chatgpt、api_key、none")),
    };
    let price = match o.get("price") {
        // 别家网关上同名的模型不一定是这个价
        None | Some(Value::Null) => (!own_base).then(|| meter::price_of(&model)).flatten(),
        Some(v) => {
            let n = |k: &str| v[k].as_f64().filter(|n| *n >= 0.0);
            let input = n("input").ok_or_else(|| bad("price", "要写 input、output，每 100 万 token 多少美元"))?;
            Some(Price {
                input,
                cached: n("cached").unwrap_or(input),
                write: n("cache_write").unwrap_or(input),
                output: n("output").ok_or_else(|| bad("price", "要写 input、output，每 100 万 token 多少美元"))?,
                long: None,
            })
        }
    };
    Ok(Route {
        name: text("name")?.unwrap_or_else(|| id.clone()),
        proto,
        key_env: text("api_key_env")?.unwrap_or_else(|| if proto == Proto::Anthropic { "ANTHROPIC_API_KEY" } else { "OPENAI_API_KEY" }.into()),
        auth,
        effort: text("reasoning_effort")?,
        max_out: num("max_output_tokens")?,
        window: num("context_window")?.or_else(|| meter::window_of(&model)),
        price,
        version: text("anthropic_version")?.unwrap_or_else(|| "2023-06-01".into()),
        base,
        model,
        id,
    })
}

fn builtin() -> Vec<Route> {
    [
        ("gpt-6.2-sol", "GPT-6.2 Sol"),
        ("gpt-6.3-astra", "GPT-6.3 Astra"),
        ("claude-opus-5-6", "Claude Opus 5.6"),
        ("claude-sonnet-5-6", "Claude Sonnet 5.6"),
    ]
    .iter()
    .map(|(id, name)| route(json!({"id": id, "name": name}).as_object().unwrap()).expect("写好的模型都对"))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(v: Value) -> Result<Config, String> {
        Config::from_json(Path::new("/h"), v.as_object().unwrap())
    }

    #[test]
    fn defaults_work_without_any_file() {
        let c = Config::load(Path::new("/nonexistent-freehand"), &|_| None).unwrap();
        assert_eq!(c.routes[0].id, "gpt-6.2-sol");
        assert!(c.routes[0].is_openai() && c.routes[0].proto == Proto::Responses && c.routes[0].price.is_some());
        let r = c.route("claude-opus-5-6").unwrap();
        assert_eq!(
            (r.proto, r.key_env.as_str(), r.base.as_str()),
            (Proto::Anthropic, "ANTHROPIC_API_KEY", ANTHROPIC)
        );
        assert!(!c.compact && c.compact_over(r) == Some(950_000));
    }

    /// 只有「没有这个文件」才用默认的；看不到、读不了是错，不能悄悄换成别的模型。
    #[test]
    fn an_unreadable_file_is_not_a_missing_one() {
        let f = std::env::temp_dir().join(format!("fyf-config-{}", std::process::id()));
        std::fs::write(&f, "").unwrap();
        let r = Config::load(&f, &|_| None);
        std::fs::remove_file(&f).unwrap();
        assert!(matches!(&r, Err(e) if e.contains("读不了") && e.contains("config.json")), "{:?}", r.err());
    }

    #[test]
    fn a_gateway_from_the_environment() {
        let env = |k: &str| {
            Some(match k {
                "FINYARD_FREEHAND_MODEL" => "qwen3-coder".to_string(),
                "FINYARD_FREEHAND_API_BASE" => "http://127.0.0.1:11434/v1".into(),
                "FINYARD_FREEHAND_CONTEXT_WINDOW" => "32000".into(),
                "FINYARD_FREEHAND_COMPACT" => "1".into(),
                "HTTPS_PROXY" => "http://127.0.0.1:7890".into(),
                _ => return None,
            })
        };
        let c = Config::load(Path::new("/nonexistent-freehand"), &env).unwrap();
        let r = &c.routes[0];
        assert_eq!((r.id.as_str(), r.proto, r.window), ("qwen3-coder", Proto::Chat, Some(32_000)));
        assert!(r.is_loopback() && !r.is_openai() && r.price.is_none());
        assert_eq!(c.compact_over(r), Some(25_600));
        assert_eq!(c.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(c.routes.len(), 5, "写好的那几个还能选");
    }

    #[test]
    fn models_table_and_a_chosen_default() {
        let c = cfg(json!({"model": "b", "models": [
            {"id": "a", "protocol": "responses"},
            {"id": "b", "model": "gpt-6.2-sol", "api_base": "https://gw.example/v1", "protocol": "chat", "price": {"input": 1, "output": 2}, "api_key_env": "GW_KEY"},
        ]}))
        .unwrap();
        assert_eq!(c.routes.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(
            (c.routes[0].model.as_str(), c.routes[0].key_env.as_str(), c.routes[0].price.unwrap().cached),
            ("gpt-6.2-sol", "GW_KEY", 1.0)
        );
        assert_eq!(c.routes[0].about(), "chat · gw.example");
    }

    #[test]
    fn mistakes_are_named() {
        for (v, want) in [
            (json!({"modle": "x"}), "modle"),
            (json!({"model": 1}), "model"),
            (json!({"protocol": "grpc"}), "protocol"),
            (json!({"api_base": "file:///etc"}), "http"),
            (json!({"auth": "chatgpt", "protocol": "chat"}), "responses"),
            (json!({"api_base": "http://gw.example/v1"}), "https"),
            (json!({"auth": "chatgpt", "protocol": "responses", "api_base": "http://10.0.0.1/v1"}), "https"),
            (json!({"models": [{"id": "a"}, {"id": "a"}]}), "两个"),
            (json!({"models": [{"id": "a", "api_key": "sk-x"}]}), "api_key"),
            (json!({"compact_at": 2}), "compact_at"),
            (json!({"auth_base": "http://evil.example"}), "https"),
        ] {
            let e = cfg(v.clone()).unwrap_err();
            assert!(e.contains(want), "{v} → {e}");
        }
    }
}
