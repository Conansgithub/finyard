//! 用 ChatGPT 账号登录：假的授权服务器、假的浏览器，整条流程走一遍。不联网。
//! 假服务器照 OpenAI 公开文档的规矩办：核对 PKCE、`redirect_uri`、编号，签真的 RS256 令牌，刷新令牌用一次就作废。
mod common;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::server::*;
use common::*;
use finyard_freehand::auth::{Browse, Fail, Keys};
use finyard_freehand::config::Config;
use finyard_freehand::http::{Client, form, parse_form};
use finyard_freehand::redact::Secrets;
use finyard_freehand::stop::Stop;
use finyard_freehand::wire::{Key, Proto};
use ring::rand::SystemRandom;
use ring::rsa::{KeyPair, PublicKeyComponents};
use ring::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use rustls::pki_types::{PrivatePkcs8KeyDer, pem::PemObject};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type Form = BTreeMap<String, String>;

fn signer() -> &'static KeyPair {
    static KEY: OnceLock<KeyPair> = OnceLock::new();
    KEY.get_or_init(|| {
        let o = std::process::Command::new("/usr/bin/openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
            .output()
            .unwrap();
        KeyPair::from_pkcs8(PrivatePkcs8KeyDer::from_pem_slice(&o.stdout).unwrap().secret_pkcs8_der()).unwrap()
    })
}

fn jwt(claims: &Value) -> String {
    let head = B64.encode(json!({"alg": "RS256", "kid": "k1", "typ": "JWT"}).to_string());
    let body = format!("{head}.{}", B64.encode(claims.to_string()));
    let mut sig = vec![0; signer().public().modulus_len()];
    signer().sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), body.as_bytes(), &mut sig).unwrap();
    format!("{body}.{}", B64.encode(sig))
}

/// 授权服务器记着的。
#[derive(Default)]
struct Auth {
    /// 浏览器带来的授权请求
    asked: Form,
    /// 还能用的刷新令牌，和一共发过几个
    refresh: String,
    issued: usize,
    /// 给 ID 令牌动的手脚
    claims: Value,
    scope: Option<&'static str>,
    revoked: Vec<String>,
}

struct Fake {
    s: Server,
    st: Arc<Mutex<Auth>>,
    refreshes: Arc<AtomicUsize>,
}

const DIRECT: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

fn fake() -> Fake {
    let st: Arc<Mutex<Auth>> = Arc::default();
    let refreshes: Arc<AtomicUsize> = Arc::default();
    let (s2, r2) = (st.clone(), refreshes.clone());
    let s = Server::handler(move |g| {
        let iss = format!("http://{}", g.header("host").unwrap());
        let mut st = s2.lock().unwrap();
        let bad = |code: &str| Act::Http(400, vec![], json!({ "error": code }).to_string());
        let f: Form = parse_form(&g.body).into_iter().collect();
        match g.path.as_str() {
            "/.well-known/jwks.json" => {
                let k: PublicKeyComponents<Vec<u8>> = signer().public_key().into();
                Act::Http(
                    200,
                    vec![],
                    json!({"keys": [{"kty": "EC", "kid": "k0"}, {"kty": "RSA", "kid": "k1", "alg": "RS256", "n": B64.encode(k.n), "e": B64.encode(k.e)}]})
                        .to_string(),
                )
            }
            "/api/accounts/oauth/token" => {
                assert_eq!((f["resource"].as_str(), g.header("authorization")), ("https://api.openai.com/v1", None));
                if f["grant_type"] == "refresh_token" {
                    r2.fetch_add(1, Ordering::SeqCst);
                    // 慢一点：几个一起来的真的会撞上
                    std::thread::sleep(Duration::from_millis(100));
                    if f["refresh_token"] != st.refresh || f["client_id"] != "oaiapp_1" {
                        return bad("refresh_token_reused");
                    }
                } else {
                    let a = st.asked.clone();
                    let hash = B64.encode(ring::digest::digest(&ring::digest::SHA256, f["code_verifier"].as_bytes()));
                    if f["code"] != "the-code" || hash != a["code_challenge"] || f["redirect_uri"] != a["redirect_uri"] || f["client_id"] != "oaiapp_1" {
                        return bad("invalid_grant");
                    }
                }
                st.issued += 1;
                st.refresh = format!("refresh-token-{}", st.issued);
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                let mut c = json!({"iss": iss, "aud": "oaiapp_1", "sub": "user-1", "exp": now + 600, "nonce": st.asked.get("nonce")});
                for (k, v) in st.claims.as_object().into_iter().flatten() {
                    c[k] = v.clone();
                }
                let r = json!({"access_token": format!("access-token-{}", st.issued), "refresh_token": st.refresh, "id_token": jwt(&c),
                    "token_type": "Bearer", "expires_in": 3600, "scope": st.scope.unwrap_or(DIRECT)});
                Act::Http(200, vec![], r.to_string())
            }
            "/api/accounts/oauth/revoke" => {
                st.revoked.push(f["token"].clone());
                Act::Http(200, vec![], String::new())
            }
            p => panic!("不该来 {p}"),
        }
    });
    Fake { s, st, refreshes }
}

fn get(url: &str) -> String {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut s = TcpStream::connect(host).unwrap();
    write!(s, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

impl Fake {
    /// 假浏览器：核对授权页的地址，人点了以后照 `answer` 带着参数跳回去。
    fn browser(&self, answer: impl Fn(&Form) -> Vec<(&'static str, String)> + Send + Sync + 'static) -> Browse {
        let (st, base) = (self.st.clone(), self.s.url.clone());
        let answer = Arc::new(answer);
        Arc::new(move |url| {
            let q = url.strip_prefix(&format!("{base}/api/accounts/authorize?")).expect("只打开授权页");
            let f: Form = parse_form(q).into_iter().collect();
            st.lock().unwrap().asked = f.clone();
            let answer = answer.clone();
            std::thread::spawn(move || {
                let back = answer(&f);
                let pairs: Vec<(&str, &str)> = back.iter().map(|(k, v)| (*k, v.as_str())).collect();
                get(&format!("{}?{}", f["redirect_uri"], form(&pairs)))
            });
            Ok(())
        })
    }

    /// 点了同意的。
    fn yes(&self) -> Browse {
        self.browser(|f| vec![("code", "the-code".into()), ("state", f["state"].clone()), ("client_id", "oaiapp_1".into())])
    }

    fn cfg(&self, api: &str) -> Value {
        json!({"auth_base": self.s.url, "models": [{"id": "gpt", "protocol": "responses", "api_base": format!("{api}/v1"), "auth": "chatgpt", "max_output_tokens": 9000,
            "context_window": 100_000, "price": {"input": 1, "output": 1}}]})
    }
}

/// 只要钥匙那一块的。
struct K {
    home: std::path::PathBuf,
    keys: Keys,
    secrets: Secrets,
    said: Arc<Mutex<String>>,
}

impl Drop for K {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl K {
    fn new(name: &str, f: &Fake) -> K {
        let home = std::env::temp_dir().join(format!("fyf-login-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        finyard_freehand::files::private_dir(&home).unwrap();
        std::fs::write(home.join("config.json"), f.cfg("http://127.0.0.1:1").to_string()).unwrap();
        let secrets = Secrets::default();
        K {
            keys: Keys::new(&home, &f.s.url, secrets.clone()),
            home,
            secrets,
            said: Arc::default(),
        }
    }

    fn login(&self, b: &Browse, other: bool) -> Result<(), Fail> {
        let said = self.said.clone();
        self.keys
            .login(&Client::default(), &Stop::default(), b, other, &move |t| said.lock().unwrap().push_str(t))
    }

    fn why(&self, b: &Browse) -> String {
        match self.login(b, false) {
            Err(Fail::Need(s)) => s,
            r => panic!("该没登录成的：{r:?}"),
        }
    }

    fn saved(&self) -> Value {
        std::fs::read(self.home.join("chatgpt.json")).map_or(Value::Null, |b| serde_json::from_slice(&b).unwrap())
    }

    fn edit(&self, k: &str, v: Value) {
        let mut s = self.saved();
        s[k] = v;
        finyard_freehand::files::write_private(&self.home.join("chatgpt.json"), s.to_string().as_bytes()).unwrap();
    }

    /// 现在用哪把钥匙。`old` 是刚被拒了的。
    fn key(&self, old: Option<&str>) -> Result<Key, Fail> {
        let c = Config::load(&self.home, &|_| None).unwrap();
        self.keys.key_for(&c.routes[0], &|_| None, &Client::default(), &Stop::default(), old)
    }
}

fn plan(t: &str) -> Result<Key, Fail> {
    Ok(Key::Plan(t.into()))
}

/// 在对话里 `/login`，然后用订阅说话：请求带着访问令牌，工具放在组里，不发订阅不认的参数，不算钱；`/logout` 作废。
#[test]
fn login_then_talk_then_logout() {
    let f = fake();
    let p = Proto::Responses;
    let call = reply(p, "", &[("a", "bash", json!({"command": "echo hi"}))]).replace(r#""name":"bash""#, r#""name":"bash","namespace":"finyard""#);
    let api = Server::script(vec![Act::Sse(call), say(p, "好")]);
    let mut t = T::browsing("login", f.cfg(&api.url), f.yes());
    assert!(t.failed("你好").contains("/login"), "还没登录的说清楚怎么办");
    assert_eq!(api.got().len(), 0);
    t.ok("/login");
    let said = t.said().concat();
    assert!(
        said.contains(&format!("{}/api/accounts/authorize?", f.s.url)) && said.contains("登录好了"),
        "{said}"
    );
    let a = f.st.lock().unwrap().asked.clone();
    for (k, v) in [
        ("client_id", "dynamic_agent_client"),
        ("agent_name_hint", "Finyard"),
        ("response_type", "code"),
        ("scope", DIRECT),
        ("resource", "https://api.openai.com/v1"),
        ("code_challenge_method", "S256"),
    ] {
        assert_eq!(a[k], v, "{k}");
    }
    assert!(a["redirect_uri"].starts_with("http://127.0.0.1:") && a["redirect_uri"].ends_with("/auth/callback"));
    assert!(a["state"].len() >= 43 && a["nonce"].len() >= 43 && a["ext_agent_host_id"].starts_with("urn:uuid:"));
    let file = t.home().join("chatgpt.json");
    assert_eq!((mode(&file), mode(&t.home())), (0o600, 0o700));
    let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!((&saved["client_id"], &saved["access_token"]), (&json!("oaiapp_1"), &json!("access-token-1")));

    let e = t.ok("你好");
    let got = api.got();
    assert_eq!(got[0].header("authorization"), Some("Bearer access-token-1"));
    let b = got[1].json();
    assert!(b.get("max_output_tokens").is_none() && b["store"] == false && b["stream"] == true);
    assert_eq!((b["tools"].as_array().unwrap().len(), &b["tools"][0]["type"]), (1, &json!("namespace")));
    assert_eq!(b["tools"][0]["tools"][0]["name"], "bash");
    let call = b["input"].as_array().unwrap().iter().find(|i| i["type"] == "function_call").unwrap().clone();
    assert_eq!((&call["namespace"], &b["tools"][0]["name"]), (&json!("finyard"), &json!("finyard")));
    assert_eq!((e.cost, e.usage.input), (None, 2000), "订阅不按 token 算钱");

    // 令牌只在那一个文件里：界面、日志、会话目录里都没有
    let seen = t.seen(|s| format!("{:?}{:?}{:?}", s.texts, s.steps, s.logs));
    for secret in ["access-token-1", "refresh-token-1"] {
        assert!(!seen.contains(secret), "{seen}");
        assert_eq!(files_with(&t.dir, secret), std::slice::from_ref(&file));
    }
    t.ok("/logout");
    assert_eq!(f.st.lock().unwrap().revoked, ["refresh-token-1"]);
    assert_eq!(files_with(&t.dir, "token-1"), Vec::<std::path::PathBuf>::new());
    assert!(t.failed("在吗").contains("/login"));
}

/// 访问令牌被拒：换一个新的再发，只换一次；换了还拒，说出来。
#[test]
fn a_refused_token_is_renewed_once() {
    let f = fake();
    let p = Proto::Responses;
    let api = Server::script(vec![fail(401, "expired"), say(p, "好"), fail(401, "nope"), fail(401, "nope")]);
    let mut t = T::browsing("renew", f.cfg(&api.url), f.yes());
    t.ok("/login");
    t.ok("你好");
    let auth = |n: usize| api.got()[n].header("authorization").unwrap().to_string();
    assert_eq!((auth(0), auth(1)), ("Bearer access-token-1".into(), "Bearer access-token-2".into()));
    assert!(t.failed("再来").contains("nope"));
    assert_eq!((api.got().len(), f.refreshes.load(Ordering::SeqCst)), (4, 2));
    // 额度用完了：不换令牌、不重试，原样说出来
    api.add([code(429, "subscription_sharing_usage_limit_exceeded")]);
    assert!(t.failed("再来").contains("subscription_sharing_usage_limit_exceeded"));
    assert_eq!(api.got().len(), 5);
}

/// 刷新令牌用一次就换：到期了几个会话一起要，只换一次，大家用同一个新的。
#[test]
fn refresh_happens_once_for_everyone() {
    let f = fake();
    let k = K::new("refresh", &f);
    k.login(&f.yes(), false).unwrap();
    assert_eq!(k.key(None), plan("access-token-1"));
    assert_eq!(f.refreshes.load(Ordering::SeqCst), 0, "没到期不换");
    k.edit("expires_at", 1.into());
    let all: Vec<Result<Key, Fail>> = std::thread::scope(|s| {
        let h: Vec<_> = (0..6).map(|_| s.spawn(|| k.key(None))).collect();
        h.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(all.iter().all(|r| *r == plan("access-token-2")), "{}", all.len());
    assert_eq!(f.refreshes.load(Ordering::SeqCst), 1);
    let s = k.saved();
    assert_eq!((&s["refresh_token"], mode(&k.home.join("chatgpt.json"))), (&json!("refresh-token-2"), 0o600));
    // 对方说这个登录不管用了：清掉，编号留着，请人重新登录
    k.edit("expires_at", 1.into());
    k.edit("refresh_token", "stolen-and-used".into());
    assert!(matches!(k.key(None), Err(Fail::Need(s)) if s.contains("重新登录")));
    let s = k.saved();
    assert_eq!((&s["access_token"], &s["client_id"]), (&json!(""), &json!("oaiapp_1")));
    k.login(&f.yes(), false).unwrap();
    let a = f.st.lock().unwrap().asked.clone();
    assert!(a["client_id"] == "oaiapp_1" && !a.contains_key("agent_name_hint"), "用发过的编号：{a:?}");
    assert_eq!(k.secrets.scrub("x access-token-3 y"), "x [redacted] y");
}

/// 碰巧（或者有意）打到这个端口的请求不算数，接着等真的那个；不是 GET、别的路径也一样。
#[test]
fn a_stray_callback_is_ignored() {
    let f = fake();
    let k = K::new("stray", &f);
    let pages = Arc::new(Mutex::new(vec![]));
    let p2 = pages.clone();
    let b = f.browser(move |q| {
        let to = &q["redirect_uri"];
        let mut p = p2.lock().unwrap();
        p.push(get(&format!("{to}?code=evil&state=wrong&client_id=x")));
        p.push(get(&format!("{to}?code=evil")));
        p.push(get(&to.replace("/auth/callback", "/favicon.ico")));
        vec![("code", "the-code".into()), ("state", q["state"].clone()), ("client_id", "oaiapp_1".into())]
    });
    k.login(&b, false).unwrap();
    let p = pages.lock().unwrap();
    assert!(
        p[0].starts_with("HTTP/1.1 400") && p[1].starts_with("HTTP/1.1 400") && p[2].starts_with("HTTP/1.1 404"),
        "{p:?}"
    );
    assert!(p.iter().all(|x| !x.contains("evil")), "不把别人给的字印在页面上");
}

/// 不同意、少了编号、签名和内容对不上、没给权限：都不算登录，一个令牌都不存。
#[test]
fn bad_logins_save_nothing() {
    let f = fake();
    let k = K::new("bad", &f);
    let with = |more: Vec<(&'static str, &'static str)>| {
        f.browser(move |q| {
            let mut v = vec![("state", q["state"].clone())];
            v.extend(more.iter().map(|(k, v)| (*k, v.to_string())));
            v
        })
    };
    assert!(k.why(&with(vec![("error", "access_denied")])).contains("没有同意"));
    assert!(k.why(&with(vec![("code", "the-code")])).contains("编号"));
    assert!(k.why(&with(vec![("code", "the-code"), ("client_id", "dynamic_agent_client")])).contains("编号"));
    assert!(k.why(&with(vec![("code", "wrong"), ("client_id", "oaiapp_1")])).contains("invalid_grant"));
    assert!(
        k.why(&with(vec![("code", "the-code"), ("client_id", "oaiapp_1"), ("iss", "https://evil.example")]))
            .contains("不是 OpenAI")
    );
    for (claims, want) in [
        (json!({"nonce": "other"}), "对不上"),
        (json!({"aud": "someone-else"}), "不是发给"),
        (json!({"iss": "https://evil.example"}), "不是 OpenAI"),
        (json!({"exp": 1}), "过期"),
        (json!({"sub": ""}), "没有账号"),
    ] {
        f.st.lock().unwrap().claims = claims.clone();
        let why = k.why(&f.yes());
        assert!(why.contains(want), "{claims} → {why}");
    }
    f.st.lock().unwrap().claims = Value::Null;
    f.st.lock().unwrap().scope = Some("openid profile email");
    assert!(k.why(&f.yes()).contains("订阅"));
    let s = k.saved();
    assert_eq!((&s["access_token"], &s["client_id"]), (&json!(""), &json!("")), "{s}");
    // 换了账号：平常的登录不换，`/login new` 才换
    f.st.lock().unwrap().scope = None;
    k.login(&f.yes(), false).unwrap();
    f.st.lock().unwrap().claims = json!({"sub": "user-2"});
    assert!(k.why(&f.yes()).contains("另一个"));
    assert_eq!(k.saved()["subject"], "user-1");
    k.login(&f.yes(), true).unwrap();
    assert_eq!(k.saved()["subject"], "user-2");
}

/// 打不开浏览器：地址给人自己打开；等的时候叫停，马上回来。退出登录时对方不在：本机的照样清掉，说一声没确认。
#[test]
fn no_browser_stop_and_offline_logout() {
    let f = fake();
    let k = K::new("nobrowser", &f);
    let stop = Stop::default();
    let none: Browse = Arc::new(|_| Err(std::io::ErrorKind::NotFound.into()));
    let s2 = stop.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s2.set();
    });
    let said = Mutex::new(String::new());
    let at = Instant::now();
    let r = k.keys.login(&Client::default(), &stop, &none, false, &|t| said.lock().unwrap().push_str(t));
    assert_eq!(r, Err(Fail::Stopped));
    assert!(at.elapsed() < Duration::from_secs(3) && said.lock().unwrap().contains("打不开浏览器"));
    h.join().unwrap();
    k.login(&f.yes(), false).unwrap();
    drop(f);
    assert_eq!(k.keys.logout(&Client::default(), &Stop::default()), Ok(false));
    assert_eq!((&k.saved()["access_token"], &k.saved()["refresh_token"]), (&json!(""), &json!("")));
}
