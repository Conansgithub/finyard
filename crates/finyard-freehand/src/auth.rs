//! 钥匙：用 ChatGPT 账号登录（OpenAI 给本机应用的公开 OAuth 流程），或者 API Key。
//!
//! 登录：开本机回环上的监听 → 系统浏览器打开授权页 → 收到回调先核对 `state` → 换令牌 → 核对 ID 令牌的签名、
//! 签发方、受众、有效期、`nonce` → 看有没有给「直接用订阅额度」的权限 → 存盘。没有客户端密钥，靠 PKCE。
//!
//! 令牌只存在私有目录的 `chatgpt.json`（`0600`），不进日志、不进界面、不进上下文，也不碰别的程序的登录文件。
use crate::Alone;
use crate::config::{Auth, Route};
use crate::files;
use crate::http::{Client, Fail as Net, Req, form, parse_form};
use crate::redact::Secrets;
use crate::stop::Stop;
use crate::wire::Key;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const BASE: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DIRECT: &str = "chatgpt.tokens.use.direct";
/// 第一次登录用的公共编号；回调里带回发给这台机器的那个，以后都用它。
const FIRST: &str = "dynamic_agent_client";
const APP: &str = "Finyard";
const PORT: u16 = 1455;
const CALLBACK: &str = "/auth/callback";
/// 等人在浏览器里点完。
const LOGIN_WAIT: Duration = Duration::from_secs(600);
/// 令牌还剩这么久就先换新的。
const EARLY: u64 = 300;
/// 换令牌时回这些，是这次登录不管用了，要人重新登录。
const ENDED: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    Stopped,
    /// 要人做点什么（登录、填钥匙）
    Need(String),
    /// 过一会儿再试可能就行
    Net(String),
}

impl From<Net> for Fail {
    fn from(f: Net) -> Fail {
        match f {
            Net::Stopped => Fail::Stopped,
            Net::Net(s) => Fail::Net(s),
            Net::Bad(s) => Fail::Need(s),
        }
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Stopped => f.write_str("停下了"),
            Fail::Need(s) | Fail::Net(s) => f.write_str(s),
        }
    }
}

/// `chatgpt.json` 的内容。`Debug` 不打令牌。
#[derive(Default, Clone, PartialEq)]
struct Saved {
    /// 这台机器的编号，生成一次一直用
    host: String,
    /// 发给这台机器的客户端编号，和它绑着的账号
    client: String,
    sub: String,
    access: String,
    refresh: String,
    /// 访问令牌到什么时候（Unix 秒）
    until: u64,
}

impl Saved {
    fn from(v: &Value) -> Saved {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        Saved {
            host: s("ext_agent_host_id"),
            client: s("client_id"),
            sub: s("subject"),
            access: s("access_token"),
            refresh: s("refresh_token"),
            until: v["expires_at"].as_u64().unwrap_or(0),
        }
    }

    fn json(&self) -> Value {
        json!({
            "ext_agent_host_id": self.host, "client_id": self.client, "subject": self.sub,
            "access_token": self.access, "refresh_token": self.refresh, "expires_at": self.until,
        })
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn token(n: usize) -> String {
    B64.encode(crate::random(n))
}

/// `urn:uuid:` 加一个随机的 v4。
fn host_id() -> String {
    let mut b = crate::random(16);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("urn:uuid:{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// 一次只有一个在换令牌：刷新令牌用一次就换新的，两个一起换会把登录弄坏。锁文件管住别的进程、别的会话。
struct Lock(#[allow(dead_code)] File);

impl Lock {
    fn take(home: &Path, stop: &Stop) -> Result<Lock, Fail> {
        let f = files::open_private(&home.join("chatgpt.lock")).map_err(|e| Fail::Net(format!("开不了登录的锁文件：{e}")))?;
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            // SAFETY: 描述符有效。关文件时锁自己松开。
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Lock(f));
            }
            if stop.sleep(Duration::from_millis(50)) {
                return Err(Fail::Stopped);
            }
            if Instant::now() > end {
                return Err(Fail::Net("别的会话一直在换登录的令牌".into()));
            }
        }
    }
}

/// 打开浏览器。检查时换成假的。
pub type Browse = std::sync::Arc<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>;

pub fn system_browser(alone: Alone) -> Browse {
    std::sync::Arc::new(move |url| {
        let mut c = Command::new("/usr/bin/open");
        c.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut got = None;
        alone(&mut || got = Some(c.spawn()));
        let ok = got.unwrap_or_else(|| Err(ErrorKind::Other.into()))?.wait()?.success();
        if ok { Ok(()) } else { Err(ErrorKind::Other.into()) }
    })
}

#[derive(Clone)]
pub struct Keys {
    home: PathBuf,
    base: String,
    secrets: Secrets,
}

impl Keys {
    pub fn new(home: &Path, base: &str, secrets: Secrets) -> Keys {
        let k = Keys {
            home: home.to_path_buf(),
            base: base.trim_end_matches('/').to_string(),
            secrets,
        };
        // 先都认下来：命令把这两个文件打印出来，也不会原样露出去
        k.load();
        for v in k.file().ok().flatten().iter().filter_map(Value::as_object).flat_map(|o| o.values()) {
            k.secrets.add(v.as_str().unwrap_or(""));
        }
        k
    }

    /// 这条路现在用哪把钥匙。`old` 是刚被对方拒了的访问令牌：不等到期，马上换。
    pub fn key_for(&self, r: &Route, env: &dyn Fn(&str) -> Option<String>, http: &Client, stop: &Stop, old: Option<&str>) -> Result<Key, Fail> {
        // 订阅的令牌只交给 OpenAI 自己；写明了 chatgpt 的，那个地址是人自己定的
        let plan = match r.auth {
            Auth::Chatgpt => true,
            Auth::Auto => r.is_openai() && r.proto == crate::wire::Proto::Responses && !self.load().access.is_empty(),
            _ => false,
        };
        if plan {
            return self.access(http, stop, old).map(Key::Plan);
        }
        if r.auth == Auth::None {
            return Ok(Key::None);
        }
        match self.api_key(&r.key_env, env)? {
            Some(k) => {
                self.secrets.add(&k);
                Ok(Key::Api(k))
            }
            None if r.auth == Auth::Auto && r.is_loopback() => Ok(Key::None),
            None => Err(Fail::Need(format!(
                "没有 {} 的钥匙：设好环境变量 {}，或者写进 freehand 私有目录的 api_keys.json{}",
                r.name,
                r.key_env,
                if r.is_openai() {
                    "；也可以在对话里发 /login，用 ChatGPT 账号登录"
                } else {
                    ""
                }
            ))),
        }
    }

    /// 环境变量优先，然后是 `api_keys.json`：`{"OPENAI_API_KEY": "…"}`。从访达打开的程序看不到 shell 里设的变量，所以要有这个文件。
    fn api_key(&self, name: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Option<String>, Fail> {
        if let Some(k) = env(name).map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
            return Ok(Some(k));
        }
        let v = self.file()?.unwrap_or(Value::Null);
        Ok(v[name].as_str().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()))
    }

    /// `api_keys.json` 里写着哪些名字：同名的环境变量也当钥匙，不带给命令。
    pub fn names(&self) -> Vec<String> {
        let v = self.file().ok().flatten().unwrap_or(Value::Null);
        v.as_object().map_or(vec![], |o| o.keys().cloned().collect())
    }

    fn file(&self) -> Result<Option<Value>, Fail> {
        let b = files::read_private(&self.home.join("api_keys.json")).map_err(|e| Fail::Need(format!("读不了 api_keys.json：{e}")))?;
        // 不说哪里不对：错误里会带上文件的一截
        b.map(|b| serde_json::from_slice(&b).map_err(|_| Fail::Need("api_keys.json 不是 JSON".into())))
            .transpose()
    }

    fn path(&self) -> PathBuf {
        self.home.join("chatgpt.json")
    }

    fn load(&self) -> Saved {
        let v = files::read_private(&self.path())
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let s = Saved::from(&v);
        self.secrets.add(&s.access);
        self.secrets.add(&s.refresh);
        s
    }

    fn save(&self, s: &Saved) -> Result<(), Fail> {
        self.secrets.add(&s.access);
        self.secrets.add(&s.refresh);
        files::write_private(&self.path(), s.json().to_string().as_bytes()).map_err(|e| Fail::Need(format!("登录存不了盘：{e}")))
    }

    fn post(&self, http: &Client, stop: &Stop, path: &str, pairs: &[(&str, &str)]) -> Result<(u16, Value), Fail> {
        let r = http.send(
            &Req {
                method: "POST",
                url: &format!("{}{path}", self.base),
                headers: &[
                    ("Content-Type".into(), "application/x-www-form-urlencoded".into()),
                    ("Accept".into(), "application/json".into()),
                ],
                body: form(pairs).as_bytes(),
            },
            stop,
        )?;
        let status = r.status;
        let v = serde_json::from_str(&r.text()?).unwrap_or(Value::Null);
        Ok((status, v))
    }

    /// 能用的访问令牌，快到期的先换。
    fn access(&self, http: &Client, stop: &Stop, old: Option<&str>) -> Result<String, Fail> {
        let fresh = |s: &Saved| !s.access.is_empty() && s.until > now() + EARLY && old != Some(s.access.as_str());
        let s = self.load();
        if fresh(&s) {
            return Ok(s.access);
        }
        let need = || Fail::Need("还没有用 ChatGPT 账号登录：在对话里发 /login".into());
        if s.refresh.is_empty() {
            return Err(need());
        }
        let _lock = Lock::take(&self.home, stop)?;
        // 等锁的时候别的会话可能换好了
        let mut s = self.load();
        if fresh(&s) {
            return Ok(s.access);
        }
        if s.refresh.is_empty() {
            return Err(need());
        }
        let (status, v) = self.post(
            http,
            stop,
            "/api/accounts/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &s.client),
                ("refresh_token", &s.refresh),
                ("resource", RESOURCE),
            ],
        )?;
        if status != 200 {
            let code = error_code(&v);
            if ENDED.contains(&code) {
                // 编号留着，重新登录还是同一个
                (s.access, s.refresh, s.until) = (String::new(), String::new(), 0);
                self.save(&s)?;
                return Err(Fail::Need("ChatGPT 的登录过期了：在对话里发 /login 重新登录".into()));
            }
            return Err(Fail::Net(format!("换 ChatGPT 的令牌没成：HTTP {status} {code}")));
        }
        take_tokens(&mut s, &v)?;
        self.save(&s)?;
        Ok(s.access)
    }

    /// 登录。`tell` 把要给人看的话交出去。`other` 是换一个账号：不沿用原来的编号。
    pub fn login(&self, http: &Client, stop: &Stop, browse: &Browse, other: bool, tell: &dyn Fn(&str)) -> Result<(), Fail> {
        let mut s = self.load();
        if s.host.is_empty() {
            s.host = host_id();
            self.save(&s)?;
        }
        let first = other || s.client.is_empty();
        let client = if first { FIRST } else { &s.client };
        let (state, nonce, verifier) = (token(32), token(32), token(48));
        let challenge = B64.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
        // 端口被占了就换一个：只有端口可以变
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))
            .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| Fail::Need(format!("开不了接登录回调的端口：{e}")))?;
        let port = l.local_addr().map_err(|e| Fail::Need(e.to_string()))?.port();
        let redirect = format!("http://127.0.0.1:{port}{CALLBACK}");
        let mut q = vec![
            ("client_id", client),
            ("ext_agent_host_id", &s.host),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        if first {
            q.push(("agent_name_hint", APP));
        }
        let url = format!("{}/api/accounts/authorize?{}", self.base, form(&q));
        match browse(&url) {
            Ok(()) => tell(&format!(
                "在浏览器里用 ChatGPT 账号登录并同意。没有自动打开的话，手动打开这个地址：\n\n{url}\n\n"
            )),
            Err(_) => tell(&format!("打不开浏览器。手动打开这个地址，用 ChatGPT 账号登录并同意：\n\n{url}\n\n")),
        }
        let back = wait_callback(&l, &state, stop)?;
        drop(l);
        let get = |k: &str| back.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
        if get("iss").is_some_and(|i| i != self.base) {
            return Err(Fail::Need("登录的回调不是 OpenAI 发的，没有登录".into()));
        }
        if let Some(e) = get("error") {
            return Err(Fail::Need(if e == "access_denied" {
                "没有同意，没有登录".into()
            } else {
                format!("登录没成：{}", crate::cut(e, 100))
            }));
        }
        let code = get("code").ok_or_else(|| Fail::Need("登录的回调里没有授权码".into()))?;
        let client = match get("client_id") {
            Some(c) if first && c != FIRST => c.to_string(),
            _ if first => return Err(Fail::Need("登录没登记完：回调里没有发给这台机器的编号。再试一次".into())),
            Some(c) if c != s.client => return Err(Fail::Need("登录的回调换了编号，没有登录".into())),
            _ => s.client.clone(),
        };
        let (status, v) = self.post(
            http,
            stop,
            "/api/accounts/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client),
                ("code", code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect),
                ("resource", RESOURCE),
            ],
        )?;
        if status != 200 {
            return Err(Fail::Need(format!("登录没成：HTTP {status} {}", error_code(&v))));
        }
        let jwks = self.get_json(http, stop, "/.well-known/jwks.json")?;
        let id = v["id_token"].as_str().unwrap_or("");
        let sub = check_id_token(id, &jwks, &self.base, &client, &nonce, now()).map_err(|e| Fail::Need(format!("登录没成：{e}")))?;
        if !first && !s.sub.is_empty() && s.sub != sub {
            return Err(Fail::Need("登录的是另一个 ChatGPT 账号，没有换。要换账号，发 /login new".into()));
        }
        // 没写给了哪些权限，就是要的都给了
        if v["scope"].as_str().is_some_and(|g| !g.split(' ').any(|x| x == DIRECT)) {
            return Err(Fail::Need("登录了，但这个账号没有同意（或者不能）让本机应用用 ChatGPT 订阅的额度".into()));
        }
        let _lock = Lock::take(&self.home, stop)?;
        (s.client, s.sub) = (client, sub);
        s.refresh.clear();
        take_tokens(&mut s, &v)?;
        self.save(&s)
    }

    fn get_json(&self, http: &Client, stop: &Stop, path: &str) -> Result<Value, Fail> {
        let r = http.send(
            &Req {
                method: "GET",
                url: &format!("{}{path}", self.base),
                headers: &[],
                body: b"",
            },
            stop,
        )?;
        let status = r.status;
        let v = serde_json::from_str(&r.text()?).unwrap_or(Value::Null);
        if status == 200 {
            Ok(v)
        } else {
            Err(Fail::Net(format!("取签名用的公钥没成：HTTP {status}")))
        }
    }

    /// 退出登录：请对方作废，再清掉本机的。返回对方确认了没有。编号留着，下次登录还是同一个。
    pub fn logout(&self, http: &Client, stop: &Stop) -> Result<bool, Fail> {
        let _lock = Lock::take(&self.home, stop)?;
        let mut s = self.load();
        let sure = s.refresh.is_empty()
            || self
                .post(
                    http,
                    stop,
                    "/api/accounts/oauth/revoke",
                    &[("token", &s.refresh), ("token_type_hint", "refresh_token"), ("client_id", &s.client)],
                )
                .is_ok_and(|(n, _)| n == 200);
        (s.access, s.refresh, s.until) = (String::new(), String::new(), 0);
        self.save(&s)?;
        Ok(sure)
    }
}

fn error_code(v: &Value) -> &str {
    v["error"]["code"].as_str().or(v["error"].as_str()).or(v["code"].as_str()).unwrap_or("")
}

fn take_tokens(s: &mut Saved, v: &Value) -> Result<(), Fail> {
    let get = |k: &str| v[k].as_str().filter(|t| !t.is_empty()).map(str::to_string);
    s.access = get("access_token").ok_or_else(|| Fail::Net("对方没有给访问令牌".into()))?;
    // 没给新的就接着用原来那个
    if let Some(r) = get("refresh_token") {
        s.refresh = r;
    }
    s.until = now() + v["expires_in"].as_u64().unwrap_or(3600);
    Ok(())
}

/// 等浏览器回来。`state` 对不上的不理、接着等：本机别的程序、网页也能碰这个端口。
fn wait_callback(l: &TcpListener, state: &str, stop: &Stop) -> Result<Vec<(String, String)>, Fail> {
    l.set_nonblocking(true).map_err(|e| Fail::Need(e.to_string()))?;
    let end = Instant::now() + LOGIN_WAIT;
    loop {
        match l.accept() {
            Ok((mut s, _)) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                if let Some(q) = callback(&mut s, state) {
                    return Ok(q);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(Fail::Need(format!("接不了登录的回调：{e}"))),
        }
        if stop.sleep(Duration::from_millis(50)) {
            return Err(Fail::Stopped);
        }
        if Instant::now() > end {
            return Err(Fail::Need("等了 10 分钟没有登录完，先停了。再发一次 /login".into()));
        }
    }
}

fn callback(s: &mut TcpStream, state: &str) -> Option<Vec<(String, String)>> {
    let mut b = vec![];
    let mut chunk = [0u8; 2048];
    while !b.windows(4).any(|w| w == b"\r\n\r\n") && b.len() < 16 * 1024 {
        match s.read(&mut chunk) {
            Ok(n) if n > 0 => b.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&b);
    let target = text.lines().next()?.strip_prefix("GET ")?.split(' ').next()?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let q = parse_form(query);
    let ours = path == CALLBACK && q.iter().any(|(k, v)| k == "state" && same(v, state));
    let (code, page) = match () {
        () if path != CALLBACK => ("404 Not Found", "没有这个页面。"),
        () if !ours => ("400 Bad Request", "这个链接和正在等的登录对不上。"),
        () if q.iter().any(|(k, _)| k == "error") => ("200 OK", "没有登录。可以关掉这个页面了。"),
        () => ("200 OK", "登录信息收到了。可以关掉这个页面，回到 Finyard。"),
    };
    let html = format!("<!doctype html><meta charset=utf-8><title>Finyard</title><p>{page}");
    let _ = write!(
        s,
        "HTTP/1.1 {code}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    ours.then_some(q)
}

/// 比较花的时间和内容无关。
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// 核对 ID 令牌：签名（只认 RS256）、签发方、受众、有效期、`nonce`。返回账号的编号。
fn check_id_token(t: &str, jwks: &Value, iss: &str, aud: &str, nonce: &str, now: u64) -> Result<String, &'static str> {
    let mut parts = t.split('.');
    let (Some(h), Some(p), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("没有给 ID 令牌");
    };
    let decode = |s: &str| B64.decode(s).map_err(|_| "ID 令牌看不懂");
    let parse = |s: &str| serde_json::from_slice::<Value>(&decode(s)?).map_err(|_| "ID 令牌看不懂");
    let head = parse(h)?;
    if head["alg"] != "RS256" {
        return Err("ID 令牌的签名算法不对");
    }
    let sig = decode(sig)?;
    let signed = &t.as_bytes()[..h.len() + 1 + p.len()];
    let good = jwks["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|k| k["kty"] == "RSA" && (head["kid"].is_null() || k["kid"] == head["kid"]))
        .any(|k| {
            let part = |x: &str| k[x].as_str().and_then(|s| B64.decode(s).ok()).unwrap_or_default();
            RsaPublicKeyComponents { n: part("n"), e: part("e") }
                .verify(&RSA_PKCS1_2048_8192_SHA256, signed, &sig)
                .is_ok()
        });
    if !good {
        return Err("ID 令牌的签名不对");
    }
    let c = parse(p)?;
    if c["iss"] != iss {
        return Err("ID 令牌不是 OpenAI 签发的");
    }
    if c["aud"] != aud && !c["aud"].as_array().is_some_and(|a| a.iter().any(|x| x == aud)) {
        return Err("ID 令牌不是发给这台机器的");
    }
    if c["exp"].as_f64().unwrap_or(0.0) + 60.0 < now as f64 {
        return Err("ID 令牌过期了");
    }
    if c["nonce"] != nonce {
        return Err("ID 令牌和这次登录对不上");
    }
    c["sub"].as_str().filter(|s| !s.is_empty()).map(str::to_string).ok_or("ID 令牌里没有账号")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_ids_look_right() {
        let a = host_id();
        assert!(a.starts_with("urn:uuid:") && a.len() == 45 && a.as_bytes()[23] == b'4', "{a}");
        assert_ne!(a, host_id());
    }

    #[test]
    fn unsigned_tokens_are_refused() {
        let part = |v: Value| B64.encode(v.to_string());
        let c = part(json!({"iss": "i", "aud": "a", "exp": 9e9, "nonce": "n", "sub": "s"}));
        let none = format!("{}.{c}.", part(json!({"alg": "none"})));
        assert!(check_id_token(&none, &json!({"keys": []}), "i", "a", "n", 1).unwrap_err().contains("算法"));
        let fake = format!("{}.{c}.{}", part(json!({"alg": "RS256"})), B64.encode("x"));
        assert!(
            check_id_token(&fake, &json!({"keys": [{"kty": "RSA", "n": "AQAB", "e": "AQAB"}]}), "i", "a", "n", 1)
                .unwrap_err()
                .contains("签名")
        );
        assert!(check_id_token("", &Value::Null, "i", "a", "n", 1).is_err());
    }
}
