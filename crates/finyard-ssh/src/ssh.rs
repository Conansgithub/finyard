//! SSH 连接：russh 客户端、三种登录（密码、私钥、ssh-agent）、核对主机指纹、带 PTY 的 shell 通道、经跳板连。
//! 支持密码、私钥、ssh-agent 三种认证，主机指纹校验，带 PTY 的 shell 通道与跳板转发。
//! 主机指纹未知或不匹配时交给上层的 [`Ask`] 问（问在终端里）；键盘问答（两步验证这类）每一问都交给上层。
//!
//! 秘密只用 [`Secret`] 传：打印时只显示 `***`，丢掉时清零；这里从不记秘密。
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::known::{self, Verdict};
use russh::client::{self, Handle, KeyboardInteractiveAuthResponse, Msg};
use russh::keys::agent::client::AgentClient;
use russh::keys::{Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, MethodKind};
use zeroize::Zeroize;

/// 连接目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}:{}", self.user, self.host, self.port)
    }
}

/// 内存里的密码或口令：`Debug` 只显示 `***`，丢掉时清零。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Clone, Debug)]
pub enum Auth {
    /// 服务器不收 password 方式时，改用键盘问答，第一问（不回显的）答这个密码，之后的问上层。
    Password(Secret),
    Key {
        path: PathBuf,
        passphrase: Option<Secret>,
    },
    /// 用 `SSH_AUTH_SOCK` 指向的 agent。
    Agent,
}

/// `own` 可读写（finyard 里新信任的），`read_only`（`~/.ssh/known_hosts`）只读。
#[derive(Clone, Debug)]
pub struct KnownHosts {
    pub own: PathBuf,
    pub read_only: Vec<PathBuf>,
}

/// 不认识的主机：（目标、钥匙的算法、SHA256 指纹）→ 信不信。在阻塞线程池里调，可以一直等人答。
pub type ConfirmHostKey = Arc<dyn Fn(&Target, &str, &str) -> bool + Send + Sync>;

/// 键盘问答的一问：（服务器给的名字、说明、问题、回显不回显）→ 答案；`None` 是人取消了。
pub type AskFut<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Option<Secret>> + Send + 'a>>;
pub trait Ask: Send {
    fn ask<'a>(&'a mut self, name: &'a str, instructions: &'a str, prompt: &'a str, echo: bool) -> AskFut<'a>;
}

#[derive(Debug)]
pub enum Error {
    Ssh(russh::Error),
    Keys(russh::keys::Error),
    /// 某个 known_hosts 文件记的钥匙和服务器给的不一样：可能有人冒充，不连。
    HostKeyChanged {
        file: PathBuf,
        line: usize,
    },
    /// 服务器给的钥匙在 known_hosts 里标了 `@revoked`。
    HostKeyRevoked {
        file: PathBuf,
        line: usize,
    },
    /// known_hosts 文件在却读不了：核对不了，不连。
    KnownHostsUnreadable {
        file: PathBuf,
        why: String,
    },
    /// known_hosts 给这台配了主机证书（`@cert-authority`）：这一版不认，不连。
    HostCert {
        file: PathBuf,
        line: usize,
    },
    /// 记不进 finyard 自己的 known_hosts：不连（不然下次又当第一次）。
    KnownHostsWrite(String),
    /// 服务器不给开 PTY 或者 shell，或者 10 秒没回。
    ShellRefused(String),
    HostKeyRejected,
    AuthFailed,
    PassphraseRequired,
    BadPassphrase,
    KeyFile(String),
    Agent(String),
    /// 跳板连不到下一跳。
    Jump(String),
    /// 问的时候人取消了（Ctrl+C）。
    Cancelled,
}

impl Error {
    /// 网络类错误（连接失败、重置、断开、超时、跳板不可达）：仅这类错误触发自动重连。
    /// 协商失败或服务端拒绝开通道等协议错误不自动重连。
    pub fn is_net(&self) -> bool {
        use russh::Error as R;
        match self {
            Self::Jump(_) => true,
            Self::Ssh(e) => matches!(
                e,
                R::IO(_)
                    | R::Disconnect
                    | R::HUP
                    | R::ConnectionTimeout
                    | R::KeepaliveTimeout
                    | R::InactivityTimeout
                    | R::SendError
                    | R::RecvError
                    | R::Elapsed(_)
            ),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ssh(e) => write!(f, "{e}"),
            Self::Keys(e) => write!(f, "钥匙不对：{e}"),
            Self::HostKeyChanged { file, line } => write!(f, "指纹和 {} 第 {line} 行记的不一样", file.display()),
            Self::HostKeyRevoked { file, line } => write!(f, "服务器的钥匙在 {} 第 {line} 行标了作废（@revoked）", file.display()),
            Self::KnownHostsUnreadable { file, why } => write!(f, "读不了 {}（{why}），核对不了指纹", file.display()),
            Self::HostCert { file, line } => write!(
                f,
                "{} 第 {line} 行给这台配了主机证书（@cert-authority），这一版还不认主机证书，没连",
                file.display()
            ),
            Self::KnownHostsWrite(e) => write!(f, "记不进 known_hosts：{e}"),
            Self::ShellRefused(why) => write!(f, "服务器没给开 shell：{why}"),
            Self::HostKeyRejected => write!(f, "没信任这台主机"),
            Self::AuthFailed => write!(f, "登录没过：用户名、密码或钥匙不对"),
            Self::PassphraseRequired => write!(f, "私钥有口令"),
            Self::BadPassphrase => write!(f, "私钥的口令不对"),
            Self::KeyFile(e) => write!(f, "读不了私钥：{e}"),
            Self::Agent(e) => write!(f, "ssh-agent：{e}"),
            Self::Jump(e) => write!(f, "跳板：{e}"),
            Self::Cancelled => write!(f, "取消了"),
        }
    }
}

impl std::error::Error for Error {}

impl From<russh::Error> for Error {
    fn from(e: russh::Error) -> Self {
        Self::Ssh(e)
    }
}

impl From<russh::keys::Error> for Error {
    fn from(e: russh::keys::Error) -> Self {
        Self::Keys(e)
    }
}

struct Client {
    target: Target,
    known_hosts: KnownHosts,
    confirm: ConfirmHostKey,
    /// 目标的连接结束前留着跳板，免得只剩通道时跳板的连接先关了。
    _jump: Option<Remote>,
}

impl Client {
    /// 查所有 known_hosts 文件（规矩见 `known.rs`）：信任返回真，不认识返回假，别的拒连。
    /// 读文件在阻塞线程池里：慢的文件不挡这个线程上别的连接。
    async fn known(&self, key: &russh::keys::PublicKey) -> Result<bool, Error> {
        let files: Vec<PathBuf> = std::iter::once(&self.known_hosts.own).chain(&self.known_hosts.read_only).cloned().collect();
        let (host, port, key) = (self.target.host.clone(), self.target.port, key.clone());
        let v = tokio::task::spawn_blocking(move || {
            let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
            known::check(&files, &host, port, &key)
        })
        .await
        .map_err(|e| Error::KnownHostsWrite(e.to_string()))?;
        match v {
            Verdict::Trusted => Ok(true),
            Verdict::Unknown => Ok(false),
            Verdict::Changed { file, line } => Err(Error::HostKeyChanged { file, line }),
            Verdict::Revoked { file, line } => Err(Error::HostKeyRevoked { file, line }),
            Verdict::Unreadable { file, why } => Err(Error::KnownHostsUnreadable { file, why }),
            Verdict::CertAuthority { file, line } => Err(Error::HostCert { file, line }),
        }
    }
}

impl client::Handler for Client {
    type Error = Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Error> {
        // shortcut: 不认主机证书（@cert-authority），遇到就拒连；有人要再做。
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Err(Error::HostKeyRejected);
        };
        if self.known(key).await? {
            return Ok(true);
        }
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let algorithm = key.algorithm().to_string();
        let (confirm, target) = (Arc::clone(&self.confirm), self.target.clone());
        let trusted = tokio::task::spawn_blocking(move || confirm(&target, &algorithm, &fingerprint))
            .await
            .unwrap_or(false);
        if !trusted {
            return Err(Error::HostKeyRejected);
        }
        // 几块终端同时连同一台新主机时，别的可能已经记过了。写进去、落盘了才接着登录
        if !self.known(key).await? {
            let (path, host, port, key) = (self.known_hosts.own.clone(), self.target.host.clone(), self.target.port, key.clone());
            tokio::task::spawn_blocking(move || known::learn(&path, &host, port, &key))
                .await
                .map_err(|e| Error::KnownHostsWrite(e.to_string()))?
                .map_err(|e| Error::KnownHostsWrite(e.to_string()))?;
        }
        Ok(true)
    }
}

/// 登录过、开了 PTY 的 shell 通道。
pub struct Shell {
    channel: Channel<Msg>,
    /// 等服务器回「开好了」时先到的输出
    early: std::collections::VecDeque<Vec<u8>>,
}

/// 登录过的连接的句柄，用来在同一条连接上再开 shell。所有句柄都丢了连接才关。
#[derive(Clone)]
pub struct Remote(Arc<Handle<Client>>);

pub enum ShellEvent {
    Data(Vec<u8>),
    Exit,
    Closed,
}

/// 连上了、核对过主机指纹、还没登录的连接。登录不过可以在同一条连接上再试（服务器的 MaxAuthTries 为限）。
pub struct Connection {
    session: Handle<Client>,
    user: String,
}

/// 怎么到目标。
#[derive(Clone)]
pub enum Route {
    Direct,
    /// 经一条登录过的跳板连接，开 direct-tcpip 通道到目标，在通道上跑 SSH。
    Jump(Remote),
}

/// 按 `route` 连到 `target`、核对主机指纹。
pub async fn connect_via(target: &Target, route: Route, known_hosts: KnownHosts, confirm: ConfirmHostKey) -> Result<Connection, Error> {
    let config = Arc::new(client::Config {
        // 30 秒一次保活，russh 数到超过 3 次没回才断（约 2 分钟），交给上层重连
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    });
    let handler = Client {
        target: target.clone(),
        known_hosts,
        confirm,
        _jump: match &route {
            Route::Jump(remote) => Some(remote.clone()),
            Route::Direct => None,
        },
    };
    let session = match route {
        // 拨号（含查地址）15 秒截止：连不上的地址不让等着的几块终端干等系统的超时。
        // 握手不设截止：里面有问人信不信指纹
        Route::Direct => {
            let stream = tokio::time::timeout(Duration::from_secs(15), tokio::net::TcpStream::connect((target.host.as_str(), target.port)))
                .await
                .map_err(|_| Error::Ssh(russh::Error::ConnectionTimeout))?
                .map_err(|e| Error::Ssh(russh::Error::IO(e)))?;
            let _ = stream.set_nodelay(true);
            client::connect_stream(config, stream, handler).await?
        }
        Route::Jump(remote) => {
            let stream = tokio::time::timeout(Duration::from_secs(15), remote.open_direct_tcpip(&target.host, target.port))
                .await
                .map_err(|_| Error::Jump(format!("连 {}:{} 超时", target.host, target.port)))?
                .map_err(|_| Error::Jump(format!("连不上 {}:{}", target.host, target.port)))?;
            client::connect_stream(config, stream, handler).await?
        }
    };
    Ok(Connection {
        session,
        user: target.user.clone(),
    })
}

impl Connection {
    pub async fn authenticate(&mut self, auth: &Auth, ask: &mut dyn Ask) -> Result<(), Error> {
        let (session, user) = (&mut self.session, self.user.as_str());
        let ok = match auth {
            Auth::Password(password) => auth_password(session, user, password, ask).await?,
            Auth::Key { path, passphrase } => auth_key(session, user, path, passphrase.as_ref(), ask).await?,
            Auth::Agent => auth_agent(session, user, ask).await?,
        };
        if ok { Ok(()) } else { Err(Error::AuthFailed) }
    }

    pub fn into_remote(self) -> Remote {
        Remote(Arc::new(self.session))
    }
}

impl Remote {
    /// 在这条连接上开一个 shell（不用再登录）：要 `xterm-256color` 的 PTY，起 shell。两步都要服务器回答，
    /// 合起来 10 秒截止；不给、到点：关掉通道，回 [`Error::ShellRefused`]。
    /// 开通道本身也算在 10 秒里；没成时关通道 2 秒截止。
    pub async fn open_shell(&self, cols: u32, rows: u32) -> Result<Shell, Error> {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        let late = || Error::ShellRefused("10 秒没回".into());
        // shortcut: 服务器 10 秒以后才答应开的通道，russh 那边没人收，留到这条连接断；真碰到再给它找收尾的
        let mut channel = tokio::time::timeout_at(end, self.0.channel_open_session()).await.map_err(|_| late())??;
        let mut early = std::collections::VecDeque::new();
        let steps = async {
            channel.request_pty(true, "xterm-256color", cols, rows, 0, 0, &[]).await?;
            answered(&mut channel, &mut early, "PTY").await?;
            channel.request_shell(true).await?;
            answered(&mut channel, &mut early, "shell").await
        };
        let r = match tokio::time::timeout_at(end, steps).await {
            Ok(r) => r,
            Err(_) => Err(late()),
        };
        if let Err(e) = r {
            let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
            return Err(e);
        }
        Ok(Shell { channel, early })
    }

    /// 连接已经断了（整条连接，不是某个通道）。
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// 开一条 direct-tcpip 通道到 `host:port`（从服务器那边看的地址），跳板用。
    pub async fn open_direct_tcpip(&self, host: &str, port: u16) -> Result<russh::ChannelStream<Msg>, Error> {
        let channel = self.0.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0).await?;
        Ok(channel.into_stream())
    }

    /// 断开整条连接（空着到点了）。
    pub async fn disconnect(&self) {
        let _ = self.0.disconnect(russh::Disconnect::ByApplication, "", "").await;
    }
}

/// 等服务器回一个请求：`Success` 成，`Failure` 不给；先到的输出留着。
async fn answered(channel: &mut Channel<Msg>, early: &mut std::collections::VecDeque<Vec<u8>>, what: &str) -> Result<(), Error> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => return Err(Error::ShellRefused(format!("不给开 {what}"))),
            Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => early.push_back(data.to_vec()),
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => return Err(Error::ShellRefused("通道关了".into())),
            Some(_) => {}
        }
    }
}

async fn auth_password(session: &mut Handle<Client>, user: &str, password: &Secret, ask: &mut dyn Ask) -> Result<bool, Error> {
    let cached = match session.authenticate_password(user, password.expose()).await? {
        client::AuthResult::Success => return Ok(true),
        client::AuthResult::Failure { remaining_methods, .. } if !remaining_methods.contains(&MethodKind::KeyboardInteractive) => return Ok(false),
        // 密码过了还要别的（两步验证）：接着键盘问答，每一问都问人
        client::AuthResult::Failure { partial_success: true, .. } => None,
        // 服务器收 password 方式却不过，就是密码错：不再走键盘问答，免得多记一次失败
        client::AuthResult::Failure { remaining_methods, .. } if remaining_methods.contains(&MethodKind::Password) => return Ok(false),
        // 不收 password 方式：改走键盘问答，第一问答这个密码
        client::AuthResult::Failure { .. } => Some(password),
    };
    keyboard(session, user, cached, ask).await
}

/// 公钥方式的结果：过了；部分成功（还要两步验证这类）接着键盘问答，每一问都问人。
async fn after_key(session: &mut Handle<Client>, user: &str, r: client::AuthResult, ask: &mut dyn Ask) -> Result<bool, Error> {
    match r {
        client::AuthResult::Success => Ok(true),
        client::AuthResult::Failure {
            partial_success: true,
            remaining_methods,
        } if remaining_methods.contains(&MethodKind::KeyboardInteractive) => keyboard(session, user, None, ask).await,
        client::AuthResult::Failure { .. } => Ok(false),
    }
}

/// 键盘问答。`cached`：第一问只有一问、不回显时（一般是 Password:）答它；别的都原样问人。轮数有上限。
async fn keyboard(session: &mut Handle<Client>, user: &str, cached: Option<&Secret>, ask: &mut dyn Ask) -> Result<bool, Error> {
    let mut reply = session.authenticate_keyboard_interactive_start(user, None).await?;
    let mut cached = cached;
    for round in 0..8 {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { name, instructions, prompts } => {
                // 中途取消（`?` 提前返回）也清零已经答了的
                let mut answers = zeroize::Zeroizing::new(Vec::with_capacity(prompts.len()));
                match cached.take() {
                    Some(pw) if round == 0 && prompts.len() == 1 && !prompts[0].echo => answers.push(pw.expose().to_owned()),
                    _ => {
                        for p in &prompts {
                            let a = ask.ask(&name, &instructions, &p.prompt, p.echo).await.ok_or(Error::Cancelled)?;
                            answers.push(a.expose().to_owned());
                        }
                    }
                }
                let r = session.authenticate_keyboard_interactive_respond(answers.to_vec()).await;
                drop(answers);
                reply = r?;
            }
        }
    }
    Ok(false)
}

async fn auth_key(session: &mut Handle<Client>, user: &str, path: &Path, passphrase: Option<&Secret>, ask: &mut dyn Ask) -> Result<bool, Error> {
    // 读文件、解口令（口令的密钥派生要算一会儿）在阻塞线程池里，不挡这个线程上别的连接；只读普通文件、最多 1 MiB（第 12 条）
    let (p, pass) = (path.to_path_buf(), passphrase.cloned());
    let key = tokio::task::spawn_blocking(move || {
        let text = zeroize::Zeroizing::new(known::read_regular(&p, 1 << 20).map_err(|e| Error::KeyFile(format!("{}：{e}", p.display())))?);
        russh::keys::decode_secret_key(&text, pass.as_ref().map(Secret::expose)).map_err(|e| match e {
            russh::keys::Error::KeyIsEncrypted => Error::PassphraseRequired,
            _ if pass.is_some() => Error::BadPassphrase,
            e => Error::KeyFile(e.to_string()),
        })
    })
    .await
    .map_err(|e| Error::KeyFile(e.to_string()))??;
    let hash = session.best_supported_rsa_hash().await?.flatten();
    let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
    let r = session.authenticate_publickey(user, key).await?;
    after_key(session, user, r, ask).await
}

async fn auth_agent(session: &mut Handle<Client>, user: &str, ask: &mut dyn Ask) -> Result<bool, Error> {
    let mut agent = AgentClient::connect_env()
        .await
        .map_err(|e| Error::Agent(format!("连不上 agent（SSH_AUTH_SOCK）：{e}")))?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| Error::Agent(format!("读不出 agent 里的钥匙：{e}")))?;
    if identities.is_empty() {
        return Err(Error::Agent("agent 里没有钥匙，先用 ssh-add 加一把".into()));
    }
    let rsa_hash = session.best_supported_rsa_hash().await?.flatten();
    for identity in identities {
        let key = identity.public_key().into_owned();
        let hash = matches!(key.algorithm(), Algorithm::Rsa { .. }).then_some(rsa_hash).flatten();
        let result = session
            .authenticate_publickey_with(user, key, hash, &mut agent)
            .await
            .map_err(|e| Error::Agent(e.to_string()))?;
        if let client::AuthResult::Failure { partial_success: false, .. } = result {
            continue;
        }
        return after_key(session, user, result, ask).await;
    }
    Ok(false)
}

impl Shell {
    /// 等远端的下一段输出（取消安全，可以放进 `select!`）。
    pub async fn read(&mut self) -> ShellEvent {
        if let Some(d) = self.early.pop_front() {
            return ShellEvent::Data(d);
        }
        loop {
            match self.channel.wait().await {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => return ShellEvent::Data(data.to_vec()),
                Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::ExitSignal { .. }) => return ShellEvent::Exit,
                // OpenSSH 先发 EOF，再发退出码，最后关通道：EOF 不算完，等退出码和关
                Some(ChannelMsg::Close) | None => return ShellEvent::Closed,
                Some(_) => {}
            }
        }
    }

    /// 往 shell 写的一头，可以放进单独的任务。
    pub fn writer(&self) -> impl tokio::io::AsyncWrite + Send + Unpin + 'static {
        Box::pin(self.channel.make_writer())
    }

    /// 关掉这个 shell，远端的 shell 退出。只丢掉 `Shell` 不会关通道：连接还在时远端的 shell 一直留着。
    /// 先发挂断（SSH 的 signal 请求）：远端不读、还有数据没发出去时，关闭要等数据发完，可能一直等不到。2 秒截止。
    pub async fn close(&self) -> Result<(), Error> {
        let steps = async {
            let _ = self.channel.signal(russh::Sig::HUP).await;
            self.channel.close().await
        };
        match tokio::time::timeout(Duration::from_secs(2), steps).await {
            Ok(r) => Ok(r?),
            Err(_) => Err(Error::ShellRefused("关 shell 2 秒没完".into())),
        }
    }

    pub async fn resize(&self, cols: u32, rows: u32) -> Result<(), Error> {
        Ok(self.channel.window_change(cols, rows, 0, 0).await?)
    }
}
