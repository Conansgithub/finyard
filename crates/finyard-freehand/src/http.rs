//! 一个够用的 HTTP/1.1 客户端：发一个请求，边收边读回答，随时能掐断。
//!
//! 不跟跳转（带着密钥的请求不该被引到别处），一个请求一条连接，不压缩。明文只该用在本机、内网的网关上，读设置时把关。
use crate::stop::{Stop, lock};
use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// 连一个地址最多等多久；找地址加上挨个试，一共最多等多久。
const CONNECT_ONE: Duration = Duration::from_secs(8);
const CONNECT_ALL: Duration = Duration::from_secs(30);
/// 这么久一个字节都没来，算断了。模型想得久的时候也会有几分钟没动静。
const QUIET: Duration = Duration::from_secs(600);
const WRITE: Duration = Duration::from_secs(60);
/// 回答的头最多这么大。
const HEAD_MAX: u64 = 64 * 1024;
/// 一次读完的回答（出错的说明、取令牌的回包）最多留这么多。
pub const TEXT_MAX: u64 = 1024 * 1024;
/// SSE 一件事最多这么大：收尾那一件带着整个回答。
const EVENT_MAX: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// 被叫停了
    Stopped,
    /// 没做成，可以再试：连不上、半路断了
    Net(String),
    /// 地址、代理写得不对，再试也没用
    Bad(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Stopped => f.write_str("停下了"),
            Fail::Net(s) | Fail::Bad(s) => f.write_str(s),
        }
    }
}

/// 拆开的地址。只认 `http`、`https`，不收写在地址里的用户名密码。
#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub tls: bool,
    /// 不带方括号
    pub host: String,
    pub port: u16,
    /// 从 `/` 开始，带着 `?` 后面的
    pub path: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url, String> {
        let bad = |why: &str| format!("地址 {} {why}", crate::cut(s, 200));
        if s.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(bad("里有空白或者控制字符"));
        }
        let (tls, rest) = match (s.strip_prefix("https://"), s.strip_prefix("http://")) {
            (Some(r), _) => (true, r),
            (_, Some(r)) => (false, r),
            _ => return Err(bad("要以 https:// 或 http:// 开头")),
        };
        let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (auth, tail) = rest.split_at(cut);
        if auth.contains('@') {
            return Err(bad("里不能写用户名、密码"));
        }
        let (host, port) = split_port(auth).ok_or_else(|| bad("的主机或端口写得不对"))?;
        let tail = tail.split('#').next().unwrap_or("");
        Ok(Url {
            tls,
            host,
            port: port.unwrap_or(if tls { 443 } else { 80 }),
            path: if tail.starts_with('/') { tail.to_string() } else { format!("/{tail}") },
        })
    }

    /// 是不是这台机器自己。
    pub fn is_loopback(&self) -> bool {
        self.host == "localhost" || self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// 本机，或者内网里的：带着钥匙的明文请求只许去这些地方。
    pub fn is_near(&self) -> bool {
        self.is_loopback()
            || match self.host.parse::<IpAddr>() {
                // 100.64.0.0/10 是自己组的虚拟网常用的
                Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local() || ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
                Ok(IpAddr::V6(ip)) => ip.is_unique_local() || ip.is_unicast_link_local(),
                Err(_) => !self.host.contains('.') || self.host.ends_with(".local"),
            }
    }

    fn authority(&self, always_port: bool) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if !always_port && self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn split_port(auth: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = match auth.strip_prefix('[') {
        Some(r) => {
            let (h, rest) = r.split_once(']')?;
            (h, rest.strip_prefix(':').or(rest.is_empty().then_some("")))
        }
        None => match auth.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (auth, Some("")),
        },
    };
    let port = match port? {
        "" => None,
        p => Some(p.parse().ok()?),
    };
    (!host.is_empty()).then(|| (host.to_ascii_lowercase(), port))
}

/// 查询串、表单里的一个值。
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

/// 查询串拆成一对一对。`+` 是空格。写坏的百分号照原样留着。
pub fn parse_form(s: &str) -> Vec<(String, String)> {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let plain = |s: &str| {
        let b = s.as_bytes();
        let mut out = vec![];
        let mut i = 0;
        while i < b.len() {
            match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
                (b'%', Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 2;
                }
                (b'+', ..) => out.push(b' '),
                (c, ..) => out.push(c),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .map(|(k, v)| (plain(k), plain(v)))
        .collect()
}

/// 发请求的那一头。一轮里共用一个：系统的根证书只读一次，这一轮完了、没有别人用就放掉。
#[derive(Clone, Default)]
pub struct Client {
    tls: Arc<Mutex<Option<Arc<ClientConfig>>>>,
    /// `http://主机:端口`，只给 https 的外面的地址用
    proxy: Option<String>,
}

pub struct Req<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

impl Client {
    pub fn new(proxy: Option<String>) -> Client {
        Client { tls: Arc::default(), proxy }
    }

    /// 用指定的 TLS 设置（检查时用自己签的证书）。
    pub fn with_tls(cfg: Arc<ClientConfig>) -> Client {
        Client {
            tls: Arc::new(Mutex::new(Some(cfg))),
            proxy: None,
        }
    }

    /// 放掉根证书，下一次用到再读。
    pub fn rest(&self) {
        lock(&self.tls).take();
    }

    fn tls(&self) -> Result<Arc<ClientConfig>, Fail> {
        // 几个会话同时在用的是同一份
        static SHARED: Mutex<Weak<ClientConfig>> = Mutex::new(Weak::new());
        let mut mine = lock(&self.tls);
        if let Some(c) = &*mine {
            return Ok(c.clone());
        }
        let mut shared = lock(&SHARED);
        let cfg = match shared.upgrade() {
            Some(c) => c,
            None => {
                let mut roots = RootCertStore::empty();
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                if roots.is_empty() {
                    return Err(Fail::Bad("读不到系统的根证书，没法核对对方是谁".into()));
                }
                let c = Arc::new(client_config(roots));
                *shared = Arc::downgrade(&c);
                c
            }
        };
        *mine = Some(cfg.clone());
        Ok(cfg)
    }

    /// 发出去，读完回答的头就回来，正文边读边给。
    pub fn send(&self, req: &Req, stop: &Stop) -> Result<Resp, Fail> {
        let url = Url::parse(req.url).map_err(Fail::Bad)?;
        let r = self.send_to(&url, req, stop);
        if r.is_err() {
            stop.release();
            if stop.on() {
                return Err(Fail::Stopped);
            }
        }
        r
    }

    fn send_to(&self, url: &Url, req: &Req, stop: &Stop) -> Result<Resp, Fail> {
        let net = |e: io::Error| Fail::Net(format!("和 {} 的连接断了：{e}", url.host));
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: finyard-freehand/{}\r\n",
            req.method,
            url.path,
            url.authority(false),
            env!("CARGO_PKG_VERSION")
        );
        for (k, v) in req.headers {
            // 密钥里混进换行，会变成另一个头
            if v.bytes().any(|b| b < b' ' && b != b'\t' || b == 0x7f) {
                return Err(Fail::Bad(format!("请求头 {k} 的值里有控制字符（密钥多复制了一个换行？）")));
            }
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if !req.body.is_empty() || req.method == "POST" {
            head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
        }
        head.push_str("\r\n");
        let proxy = self.proxy.as_deref().filter(|_| url.tls && !url.is_loopback());
        let sock = match proxy {
            Some(p) => self.tunnel(p, url, stop)?,
            None => connect(&url.host, url.port, stop)?,
        };
        let mut io: Box<dyn Wire> = if url.tls {
            let name = ServerName::try_from(url.host.clone()).map_err(|_| Fail::Bad(format!("主机名 {} 写得不对", url.host)))?;
            let conn = ClientConnection::new(self.tls()?, name).map_err(|e| Fail::Bad(format!("开不了 TLS：{e}")))?;
            Box::new(StreamOwned::new(conn, sock))
        } else {
            Box::new(sock)
        };
        // 对方没收完就回了错（太大、没登录）：写会失败，回答还是读得到，先读读看
        let wrote = io.write_all(head.as_bytes()).and_then(|()| io.write_all(req.body)).and_then(|()| io.flush());
        let mut r = BufReader::with_capacity(16 * 1024, io);
        let head = read_head(&mut r).map_err(|e| net(wrote.err().unwrap_or(e)))?;
        let left = head.left();
        Ok(Resp {
            status: head.status,
            headers: head.headers,
            body: Body { r, left, stop: stop.clone() },
        })
    }

    /// 经 HTTP 代理打一条通道。
    fn tunnel(&self, proxy: &str, url: &Url, stop: &Stop) -> Result<TcpStream, Fail> {
        let bad = || Fail::Bad("代理要写成 http://主机:端口".into());
        // 用户名密码只在代理的地址里认
        let rest = proxy.strip_prefix("http://").ok_or_else(bad)?;
        let (user, host) = rest.rsplit_once('@').map_or((None, rest), |(u, h)| (Some(u), h));
        let (host, port) = split_port(host.trim_end_matches('/')).ok_or_else(bad)?;
        let mut s = connect(&host, port.unwrap_or(80), stop)?;
        let to = url.authority(true);
        let mut head = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n");
        if let Some(u) = user {
            let (_, u) = parse_form(&format!("u={}", u.replace('+', "%2B"))).remove(0);
            head.push_str(&format!(
                "Proxy-Authorization: Basic {}\r\n",
                base64::engine::general_purpose::STANDARD.encode(u)
            ));
        }
        head.push_str("\r\n");
        let lost = |e: io::Error| Fail::Net(format!("代理 {host} 没接通：{e}"));
        s.write_all(head.as_bytes()).map_err(lost)?;
        // 一个字节一个字节读到空行为止：后面的是 TLS 的，不能多读
        let mut got = vec![];
        let mut b = [0u8];
        while !got.ends_with(b"\r\n\r\n") {
            if got.len() as u64 > HEAD_MAX {
                return Err(bad());
            }
            s.read_exact(&mut b).map_err(lost)?;
            got.push(b[0]);
        }
        let head = read_head(&mut &got[..]).map_err(lost)?;
        match head.status {
            200..=299 => Ok(s),
            407 => Err(Fail::Bad(format!("代理 {host} 要用户名密码"))),
            n => Err(Fail::Net(format!("代理 {host} 不给接：{n}"))),
        }
    }
}

/// 用 ring：锁文件里本来就有它。rustls 标它过时，是因为它没有抗量子的密钥交换；有的那一个（`aws-lc-rs`）
/// 要带上一大份 C 代码和另一种许可证，这里不值得。
#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// 用这些根证书的 TLS 设置。
pub fn client_config(roots: RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .expect("ring 支持默认的协议版本")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

trait Wire: Read + Write + Send {}
impl<T: Read + Write + Send> Wire for T {}

/// 查地址、连接都在另一个线程上：系统的查地址掐不断，叫停时这边马上回，那个线程自己到点退。
fn connect(host: &str, port: u16, stop: &Stop) -> Result<TcpStream, Fail> {
    let slot: Arc<Mutex<Option<Result<TcpStream, String>>>> = Arc::default();
    let (to, wake, name) = (slot.clone(), stop.clone(), host.to_string());
    std::thread::Builder::new()
        .name("freehand-connect".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let r = (|| {
                let addrs = (name.as_str(), port).to_socket_addrs().map_err(|e| format!("找不到 {name}：{e}"))?;
                let mut last = format!("{name} 没有地址");
                for a in addrs {
                    match TcpStream::connect_timeout(&a, CONNECT_ONE) {
                        Ok(s) => return Ok(s),
                        Err(e) => last = format!("连不上 {name}:{port}：{e}"),
                    }
                }
                Err(last)
            })();
            *lock(&to) = Some(r);
            wake.wake();
        })
        .map_err(|e| Fail::Net(format!("起不了线程：{e}")))?;
    let s = match stop.wait(Some(Instant::now() + CONNECT_ALL), || lock(&slot).take()) {
        Some(r) => r.map_err(Fail::Net)?,
        None if stop.on() => return Err(Fail::Stopped),
        None => return Err(Fail::Net(format!("连 {host} 等得太久"))),
    };
    let set = || {
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(QUIET))?;
        s.set_write_timeout(Some(WRITE))?;
        stop.hold(&s)
    };
    set().map_err(|e| Fail::Net(format!("连接 {host} 用不了：{e}")))?;
    Ok(s)
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

impl Head {
    fn get(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }

    fn left(&self) -> Left {
        if self.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            return Left::Chunk(0);
        }
        match self.get("content-length").and_then(|v| v.trim().parse().ok()) {
            _ if matches!(self.status, 204 | 304) => Left::Size(0),
            Some(n) => Left::Size(n),
            None => Left::Close,
        }
    }
}

fn find<'a>(h: &'a [(String, String)], name: &str) -> Option<&'a str> {
    h.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn odd(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s.to_string())
}

/// 读一行（不带行尾），`max` 是还能读多少。
fn read_line(r: &mut impl BufRead, max: &mut u64) -> io::Result<String> {
    let mut line = vec![];
    let n = r.by_ref().take(*max).read_until(b'\n', &mut line)? as u64;
    *max -= n;
    if !line.ends_with(b"\n") {
        return Err(if n == 0 && *max > 0 {
            io::ErrorKind::UnexpectedEof.into()
        } else {
            odd("回答的头不完整或者太长")
        });
    }
    while line.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
        line.pop();
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// 读回答的头，跳过 `100 Continue` 这类中间的。
fn read_head(r: &mut impl BufRead) -> io::Result<Head> {
    let mut max = HEAD_MAX;
    loop {
        let first = read_line(r, &mut max)?;
        let status: u16 = first
            .strip_prefix("HTTP/1.")
            .and_then(|s| s.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| odd("对方回的不是 HTTP/1.1"))?;
        let mut headers = vec![];
        loop {
            let l = read_line(r, &mut max)?;
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        if !(100..200).contains(&status) {
            return Ok(Head { status, headers });
        }
    }
}

enum Left {
    Size(u64),
    /// 这一块还剩多少，0 是该读下一块的长度了
    Chunk(u64),
    Close,
    End,
}

/// 回答的正文。读到头、丢掉时松开连接。
pub struct Body {
    r: BufReader<Box<dyn Wire>>,
    left: Left,
    stop: Stop,
}

impl Drop for Body {
    fn drop(&mut self) {
        self.stop.release();
    }
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Left::Chunk(0) = self.left {
            let mut max = 1024;
            let l = read_line(&mut self.r, &mut max)?;
            let n = u64::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16).map_err(|_| odd("分块的长度看不懂"))?;
            if n == 0 {
                // 后面可能还有尾巴，用不着
                self.left = Left::End;
            } else {
                self.left = Left::Chunk(n);
            }
        }
        let max = match self.left {
            Left::End | Left::Size(0) => return Ok(0),
            Left::Size(n) | Left::Chunk(n) => buf.len().min(usize::try_from(n).unwrap_or(usize::MAX)),
            Left::Close => buf.len(),
        };
        let n = match self.r.read(&mut buf[..max]) {
            // 有的服务器不说再见就关
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && matches!(self.left, Left::Close) => 0,
            r => r?,
        };
        match &mut self.left {
            Left::Close if n == 0 => self.left = Left::End,
            Left::Size(_) | Left::Chunk(_) if n == 0 && max > 0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            Left::Size(k) => *k -= n as u64,
            Left::Chunk(k) => {
                *k -= n as u64;
                if *k == 0 {
                    let mut max = 2;
                    if !read_line(&mut self.r, &mut max)?.is_empty() {
                        return Err(odd("分块的结尾不对"));
                    }
                }
            }
            _ => {}
        }
        Ok(n)
    }
}

pub struct Resp {
    pub status: u16,
    headers: Vec<(String, String)>,
    body: Body,
}

impl Resp {
    /// 名字用小写。
    pub fn header(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }

    /// 读完整个正文，最多 [`TEXT_MAX`]。
    pub fn text(self) -> Result<String, Fail> {
        let stop = self.body.stop.clone();
        let mut b = vec![];
        self.body.take(TEXT_MAX).read_to_end(&mut b).map_err(|e| lost(&stop, &e))?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    pub fn events(self) -> Events {
        Events {
            stop: self.body.stop.clone(),
            r: BufReader::with_capacity(8 * 1024, self.body),
            line: vec![],
        }
    }
}

fn lost(stop: &Stop, e: &io::Error) -> Fail {
    if stop.on() {
        return Fail::Stopped;
    }
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Fail::Net("对方太久没有动静".into()),
        io::ErrorKind::InvalidData => Fail::Net(format!("回答看不懂：{e}")),
        _ => Fail::Net(format!("回答没收完就断了：{e}")),
    }
}

/// SSE：一件一件地读 `data`。`event:` 那一行不看，三家都把类型写在数据里。
pub struct Events {
    r: BufReader<Body>,
    stop: Stop,
    line: Vec<u8>,
}

impl Events {
    /// 下一件。`None` 是对方关了。
    pub fn event(&mut self) -> Result<Option<String>, Fail> {
        let mut data: Vec<u8> = vec![];
        let mut any = false;
        loop {
            self.line.clear();
            let n = (&mut self.r)
                .take(EVENT_MAX as u64)
                .read_until(b'\n', &mut self.line)
                .map_err(|e| lost(&self.stop, &e))?;
            if self.stop.on() {
                return Err(Fail::Stopped);
            }
            // 读满了还没到行尾：再读就是把一行拆成两行了
            if n == EVENT_MAX && !self.line.ends_with(b"\n") {
                return Err(Fail::Net("回答里有一件太大".into()));
            }
            // 没有空行收尾的最后一件不算：不知道完没完
            if n == 0 {
                return Ok(None);
            }
            while self.line.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
                self.line.pop();
            }
            if self.line.is_empty() {
                if any {
                    return Ok(Some(String::from_utf8_lossy(&data).into_owned()));
                }
                continue;
            }
            if let Some(v) = self.line.strip_prefix(b"data:") {
                if data.len() + v.len() > EVENT_MAX {
                    return Err(Fail::Net("回答里有一件太大".into()));
                }
                if any {
                    data.push(b'\n');
                }
                data.extend_from_slice(v.strip_prefix(b" ").unwrap_or(v));
                any = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// 收一个请求、回这些字节的服务器。
    fn serve(reply: &'static [u8]) -> (String, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/x?a=b", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let got = read_req(&mut s);
            s.write_all(reply).unwrap();
            got
        });
        (url, h)
    }

    fn read_req(s: &mut impl Read) -> String {
        let mut got = vec![];
        let mut b = [0u8; 1024];
        loop {
            let n = s.read(&mut b).unwrap();
            got.extend_from_slice(&b[..n]);
            let t = String::from_utf8_lossy(&got);
            if n == 0
                || t.split_once("\r\n\r\n").is_some_and(|(h, body)| {
                    let want = h.lines().find_map(|l| l.strip_prefix("Content-Length: ")).map_or(0, |v| v.parse().unwrap());
                    body.len() >= want
                })
            {
                return t.into_owned();
            }
        }
    }

    fn post(c: &Client, url: &str, stop: &Stop) -> Result<Resp, Fail> {
        c.send(
            &Req {
                method: "POST",
                url,
                headers: &[("X-A".into(), "1".into())],
                body: b"hello",
            },
            stop,
        )
    }

    #[test]
    fn urls() {
        let u = Url::parse("https://api.example.com/v1").unwrap();
        assert_eq!((u.tls, u.host.as_str(), u.port, u.path.as_str()), (true, "api.example.com", 443, "/v1"));
        let u = Url::parse("http://[::1]:8080").unwrap();
        assert!(u.is_loopback() && u.port == 8080 && u.path == "/" && u.authority(false) == "[::1]:8080");
        assert!(Url::parse("http://127.0.0.1:1/x?y#z").unwrap().path == "/x?y");
        for bad in [
            "ftp://a",
            "https://",
            "https://u:p@h/",
            "https://a b/",
            "https://h:99999/",
            "https://h\r\nX: 1/",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
        assert!(!Url::parse("http://localhost.evil.example/").unwrap().is_loopback());
        let near = |s: &str| Url::parse(&format!("http://{s}/")).unwrap().is_near();
        for s in [
            "localhost",
            "127.0.0.1:1",
            "[::1]",
            "192.168.1.5:8080",
            "10.0.0.2",
            "100.100.1.1",
            "gateway",
            "mini.local",
            "[fd00::1]",
        ] {
            assert!(near(s), "{s}");
        }
        for s in ["example.com", "8.8.8.8", "100.128.0.1", "172.32.0.1", "local.example", "[2001:db8::1]"] {
            assert!(!near(s), "{s}");
        }
        let f = form(&[("a b", "c&d=é+")]);
        assert_eq!(f, "a%20b=c%26d%3D%C3%A9%2B");
        assert_eq!(parse_form(&f), [("a b".to_string(), "c&d=é+".to_string())]);
        assert_eq!(parse_form("a=x+y&b=%zz"), [("a".into(), "x y".into()), ("b".into(), "%zz".into())]);
    }

    #[test]
    fn sized_chunked_and_closed_bodies() {
        let c = Client::default();
        for reply in [
            &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Slow\r\nRetry-After: 7\r\nContent-Length: 5\r\n\r\nhelloEXTRA"[..],
            b"HTTP/1.1 429 Slow\r\nretry-after: 7\r\nTransfer-Encoding: chunked\r\n\r\n2;x=y\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n",
            b"HTTP/1.1 429 Slow\r\nRetry-After: 7\r\n\r\nhello",
        ] {
            let (url, h) = serve(reply);
            let r = post(&c, &url, &Stop::default()).unwrap();
            assert_eq!((r.status, r.header("retry-after")), (429, Some("7")));
            assert_eq!(r.text().unwrap(), "hello");
            let got = h.join().unwrap();
            assert!(got.starts_with("POST /v1/x?a=b HTTP/1.1\r\nHost: 127.0.0.1:"), "{got}");
            assert!(got.contains("\r\nX-A: 1\r\n") && got.ends_with("\r\n\r\nhello"), "{got}");
        }
        // 没收够就断了：不能当成收完了
        for reply in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhello"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nhello",
            b"HTTP/1.1 200",
            b"",
        ] {
            let (url, _h) = serve(reply);
            let r = post(&c, &url, &Stop::default()).and_then(Resp::text);
            assert!(matches!(r, Err(Fail::Net(_))), "{r:?}");
        }
    }

    #[test]
    fn events_are_joined_and_unfinished_ones_dropped() {
        let (url, _h) = serve(b"HTTP/1.1 200 OK\r\n\r\n: hi\n\nevent: a\ndata: {\"a\":1}\r\n\r\ndata: x\ndata:y\n\ndata: cut");
        let mut e = post(&Client::default(), &url, &Stop::default()).unwrap().events();
        assert_eq!(e.event().unwrap().as_deref(), Some("{\"a\":1}"));
        assert_eq!(e.event().unwrap().as_deref(), Some("x\ny"));
        assert_eq!(e.event().unwrap(), None);
    }

    /// 一个字的几个字节分在几块里到：拼齐了再认，不出乱码。
    #[test]
    fn letters_split_across_chunks_survive() {
        let said = "data: {\"t\":\"说到一半，é、😀\"}\n\ndata: 完\n\n";
        for size in [1, 2, 3, 5] {
            let mut b = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for c in said.as_bytes().chunks(size) {
                b.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
                b.extend_from_slice(c);
                b.extend_from_slice(b"\r\n");
            }
            b.extend_from_slice(b"0\r\n\r\n");
            let (url, _h) = serve(b.leak());
            let mut e = post(&Client::default(), &url, &Stop::default()).unwrap().events();
            assert_eq!(e.event().unwrap().as_deref(), Some("{\"t\":\"说到一半，é、😀\"}"), "一块 {size} 个字节");
            assert_eq!(e.event().unwrap().as_deref(), Some("完"));
            assert_eq!(e.event().unwrap(), None);
        }
    }

    /// 一行长得没有头：报错，不能截一段当成整的。
    #[test]
    fn an_endless_line_is_an_error() {
        let mut b = b"HTTP/1.1 200 OK\r\n\r\ndata: ok\n\ndata: ".to_vec();
        b.resize(b.len() + EVENT_MAX, b'x');
        b.extend_from_slice(b"\n\n");
        let (url, _h) = serve(b.leak());
        let mut e = post(&Client::default(), &url, &Stop::default()).unwrap().events();
        assert_eq!(e.event().unwrap().as_deref(), Some("ok"));
        let r = e.event().map(|d| d.map(|d| d.len()));
        assert!(matches!(&r, Err(Fail::Net(w)) if w.contains("太大")), "{r:?}");
    }

    /// 叫停马上醒：在连、在等回答、在读到一半，都不等对方。
    #[test]
    fn stop_cuts_a_quiet_connection() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        for reply in [&b""[..], b"HTTP/1.1 200 OK\r\n\r\ndata: 1\n\n"] {
            let stop = Stop::default();
            let (s2, url) = (stop.clone(), url.clone());
            let h = std::thread::spawn(move || {
                let mut e = post(&Client::default(), &url, &s2)?.events();
                while e.event()?.is_some() {}
                Ok(())
            });
            let (mut s, _) = l.accept().unwrap();
            read_req(&mut s);
            s.write_all(reply).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let t = Instant::now();
            stop.set();
            assert_eq!(h.join().unwrap(), Err(Fail::Stopped));
            assert!(t.elapsed() < Duration::from_secs(2));
        }
        let stop = Stop::default();
        stop.set();
        assert!(matches!(post(&Client::default(), &url, &stop), Err(Fail::Stopped)));
    }

    #[test]
    fn headers_cannot_be_split() {
        let r = Client::default().send(
            &Req {
                method: "GET",
                url: "http://127.0.0.1:1/",
                headers: &[("Authorization".into(), "Bearer a\nX: 1".into())],
                body: b"",
            },
            &Stop::default(),
        );
        assert!(matches!(&r, Err(Fail::Bad(e)) if !e.contains("Bearer")), "{:?}", r.err());
    }

    /// 真的走一遍 TLS：认得的证书接得上，不认得的不接；经代理也行。
    #[test]
    fn tls_checks_the_certificate() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let dir = std::env::temp_dir().join(format!("fyf-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (key, crt) = (dir.join("k.pem"), dir.join("c.pem"));
        let ok = std::process::Command::new("/usr/bin/openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=fake.test"])
            .args(["-addext", "subjectAltName=DNS:fake.test", "-keyout"])
            .arg(&key)
            .arg("-out")
            .arg(&crt)
            .output()
            .unwrap();
        assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        let cert = CertificateDer::from_pem_file(&crt).unwrap();
        let server = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], PrivateKeyDer::from_pem_file(&key).unwrap())
                .unwrap(),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // 假代理：接 CONNECT，然后自己当那台服务器
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://u%40:p@{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = vec![];
            for _ in 0..2 {
                let (mut s, _) = l.accept().unwrap();
                seen.push(read_req(&mut s));
                s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
                let mut t = StreamOwned::new(rustls::ServerConnection::new(server.clone()).unwrap(), s);
                // 收完再关，不然对方看到的是连接被重置
                let (mut got, mut b) = (vec![], [0u8; 4096]);
                while !got.ends_with(b"hello") {
                    match t.read(&mut b) {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => break,
                    }
                }
                if !got.is_empty() {
                    // 不说再见就关：靠关连接收尾的正文也要收得到
                    let _ = t.write_all(b"HTTP/1.1 200 OK\r\n\r\nsecret");
                    let _ = t.flush();
                }
            }
            seen
        });
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut c = Client::with_tls(Arc::new(client_config(roots)));
        c.proxy = Some(proxy.clone());
        let r = post(&c, "https://fake.test/x", &Stop::default()).unwrap();
        assert_eq!(r.text().unwrap(), "secret");
        // 系统的根证书不认它
        let r = post(&Client::new(Some(proxy)), "https://fake.test/x", &Stop::default());
        assert!(matches!(&r, Err(Fail::Net(e)) if e.contains("certificate")), "{:?}", r.err());
        let seen = h.join().unwrap();
        assert!(
            seen[0].starts_with("CONNECT fake.test:443 HTTP/1.1\r\n") && seen[0].contains("Basic dUA6cA=="),
            "{}",
            seen[0]
        );
    }
}
