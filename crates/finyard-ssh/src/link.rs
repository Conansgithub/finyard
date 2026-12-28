//! 单主机 SSH 连接管理：由一个 tokio 任务负责该主机的登录（支持沿跳板逐跳登录，
//! 登录问答在首个发起会话内完成）、承载的会话、空闲 60 秒自动断开及仅对网络错误自动重连。
//! 整条跳板链连接成功后才将凭据存入钥匙串；重连退避间隔为 1、2、4、8、16、30 秒。
use crate::SecOp;
use crate::session::{Cmd, Ev, clean};
use crate::ssh::{self, Ask, AskFut, Auth, Error, KnownHosts, Remote, Route, Secret, Target};
use crate::store::{AuthMethod, Host, Kind, expand_tilde};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// 断线重连的等待（秒），用完以后一直按最后一项。
const BACKOFF: [u64; 6] = [1, 2, 4, 8, 16, 30];

/// 交给这台主机的连接的。
pub enum LinkCmd {
    /// 新开一个会话：`conn` 是转交来的连接。`chain` 是现在主机列表里的跳板链（连法和这条连接的一样）。
    Add {
        sid: String,
        conn: std::os::unix::net::UnixStream,
        cols: u32,
        rows: u32,
        chain: Vec<Host>,
    },
    Resize {
        sid: String,
        cols: u32,
        rows: u32,
    },
    /// 主机删了：每个会话写「[主机删了]」后关掉。
    Deleted,
    /// 这台改过了，之后的会话开在新的连接上：这条等会话都没了就断开、结束。
    Retire,
}

/// 连接报给插件主循环的（经主循环的 `every` 收）。
pub enum Report {
    /// 这台登录成了：记 `last_unix_ms`。
    Connected(String),
    /// 这个会话结束了：之后它的 `resize` 回 `not_found`，名额放回去。交来的每个会话都报一次，
    /// 连接结束（主机删了）时还没报的也补报。
    Ended(String),
    /// 人答了「存进钥匙串」的：（登录时那一跳的样子，种类，秘密）。主循环核对过这台没删、没改再存。
    Save(Vec<(Host, Kind, Secret)>),
}

/// 空着的连接最多这么多条，多了先断最早空下来的。
const MAX_IDLE: usize = 8;

/// 所有空着的连接，最早空下来的在前。`kicked` 置上、`Notify` 叫醒：该断了。
#[derive(Clone, Default)]
pub struct Idle(Arc<Mutex<VecDeque<Waiting>>>);

/// 空闲表里的一条：（连接的编号，叫它断的）
type Waiting = (u64, Arc<Kick>);

#[derive(Default)]
pub struct Kick {
    kicked: AtomicBool,
    wake: tokio::sync::Notify,
}

impl Idle {
    fn enter(&self, no: u64, kick: &Arc<Kick>) {
        let mut q = self.0.lock().expect("空闲表");
        kick.kicked.store(false, Ordering::SeqCst);
        q.push_back((no, Arc::clone(kick)));
        while q.len() > MAX_IDLE {
            if let Some((_, k)) = q.pop_front() {
                k.kicked.store(true, Ordering::SeqCst);
                k.wake.notify_one();
            }
        }
    }

    fn leave(&self, no: u64) {
        self.0.lock().expect("空闲表").retain(|(n, _)| *n != no);
    }
}

struct Sess {
    sid: String,
    tx: mpsc::UnboundedSender<Cmd>,
    cols: u32,
    rows: u32,
    /// shell 开好了（或者在开）
    shell: bool,
}

/// 这台主机的整条跳板链和这次运行里记住的登录凭据（只在内存里，重连用）。
struct Creds {
    chain: Vec<Host>,
    known: KnownHosts,
    auths: Vec<Option<Auth>>,
}

pub struct Ctx {
    pub host: String,
    pub known: KnownHosts,
    pub report: std::sync::mpsc::Sender<Report>,
    pub idle: Duration,
    /// 这条连接的编号（空闲表里认它）
    pub no: u64,
    pub idles: Idle,
    /// 钥匙串的读也排在主循环存、删的那个线程上：改了主机以后读不到删之前的旧密码
    pub secrets: std::sync::mpsc::Sender<SecOp>,
}

/// 登录的结果。
type Login = Result<(Remote, Vec<Option<Auth>>, Vec<(Host, Kind, Secret)>), Error>;

/// 开 shell 的结果：（会话，开的时候连接是第几代，结果）
type Opened = (String, u64, Result<ssh::Shell, Error>);

enum St {
    /// 没连着。`retry`：自动重连的时刻；`None` 是还没开始（等第一个会话）。
    Down {
        retry: Option<Instant>,
        attempt: usize,
    },
    /// `attempt`：重连的第几次（第一次连是 0）
    /// 会话都没了就 `task.abort`，连没登录完的连接一起丢。
    Login {
        asker: String,
        done: oneshot::Receiver<Login>,
        attempt: usize,
        task: tokio::task::AbortHandle,
    },
    Up(Remote),
}

pub async fn run(cx: Ctx, mut rx: mpsc::UnboundedReceiver<LinkCmd>) {
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Ev>();
    let mut creds = Creds {
        auths: vec![],
        chain: vec![],
        known: cx.known.clone(),
    };
    let mut sessions: VecDeque<Sess> = VecDeque::new();
    let mut st = St::Down { retry: None, attempt: 0 };
    let mut ever_up = false;
    let mut idle_at: Option<Instant> = None;
    let mut retired = false;
    let kick = Arc::new(Kick::default());
    let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<Opened>();
    let mut name = String::new();
    // 登录成一次加一：旧连接上开的 shell、报的结束不算到新连接上
    let mut era: u64 = 0;
    // 交来、还没报 `Ended` 的会话
    let mut live: HashSet<String> = HashSet::new();
    loop {
        // 该登录了：没连着、有会话、没在等重连的时刻
        if let St::Down { retry: None, attempt } = st
            && !sessions.is_empty()
        {
            st = start_login(&creds, &sessions, &name, attempt, &cx.secrets);
        }
        // 连着：没开 shell 的都开
        if let St::Up(remote) = &st {
            for s in sessions.iter_mut().filter(|s| !s.shell) {
                s.shell = true;
                let (remote, tx, sid, c, r) = (remote.clone(), shell_tx.clone(), s.sid.clone(), s.cols, s.rows);
                let tx2 = s.tx.clone();
                tokio::spawn(async move {
                    if crate::test_hook("FINYARD_SSH_TEST_SLOW_SHELL") {
                        let _ = tx2.send(Cmd::Say("[测试：开 shell 慢 1 秒]\r\n".into()));
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    // 这条连接的任务没了（主机删了）：开好的 shell 当场关
                    if let Err(mpsc::error::SendError((_, _, Ok(sh)))) = tx.send((sid, era, remote.open_shell(c, r).await)) {
                        close_late(sh);
                    }
                });
            }
        }
        // 连着、一个会话都没有：空着 `idle` 再断开。没连着、没有会话：等下一个（任务不结束，免得交来的会话落空）
        if sessions.is_empty() {
            if let St::Login { task, .. } = &st {
                task.abort();
                st = St::Down { retry: None, attempt: 0 };
                creds.auths = vec![None; creds.chain.len()];
            }
            if let St::Down { .. } = st {
                // 没连着、也没有会话了（等重连的、登录没过的）：这次打的密码、口令不再留着（第 8 条）
                st = St::Down { retry: None, attempt: 0 };
                creds.auths = vec![None; creds.chain.len()];
            }
            if retired {
                break;
            }
            if let St::Up(_) = st
                && idle_at.is_none()
            {
                idle_at = Some(Instant::now() + cx.idle);
                cx.idles.enter(cx.no, &kick);
            }
        } else if idle_at.take().is_some() {
            cx.idles.leave(cx.no);
        }
        let retry_at = match &st {
            St::Down { retry: Some(t), .. } => Some(*t),
            _ => None,
        };
        let wake = idle_at.into_iter().chain(retry_at).min();
        tokio::select! {
            c = rx.recv() => match c {
                Some(LinkCmd::Add { sid, conn, cols, rows, chain }) => {
                    // 空着的时候连接断了（没有会话报）：不在死连接上开，马上重新登录（第 8 条）
                    if sessions.is_empty()
                        && let St::Up(r) = &st
                        && r.is_closed()
                    {
                        eprintln!("finyard-ssh：{name} 空着的时候断了，重新登录");
                        st = St::Down { retry: None, attempt: 0 };
                    }
                    // 交到这条的链连法都一样（hub 按连法分）；没连着时换成最新的（名字可能改了），记住的凭据不动
                    if let St::Down { .. } = st {
                        name = chain.last().map(|h| clean(&h.name)).unwrap_or_default();
                        if creds.auths.len() != chain.len() {
                            creds.auths = vec![None; chain.len()];
                        }
                        creds.chain = chain;
                    }
                    let (tx, srx) = mpsc::unbounded_channel();
                    tokio::spawn(crate::session::run(sid.clone(), conn, srx, ev_tx.clone()));
                    if let St::Login { .. } = st {
                        let _ = tx.send(Cmd::Say(format!("等另一块终端登录 {name}…\r\n")));
                    } else if let St::Down { retry: Some(t), .. } = st {
                        let _ = tx.send(Cmd::Say(format!("\x1b[33m[连接断了，{} 秒后重连]\x1b[0m\r\n", secs_until(t))));
                    }
                    live.insert(sid.clone());
                    sessions.push_back(Sess { sid, tx, cols, rows, shell: false });
                }
                Some(LinkCmd::Resize { sid, cols, rows }) => {
                    if let Some(s) = sessions.iter_mut().find(|s| s.sid == sid) {
                        (s.cols, s.rows) = (cols, rows);
                        let _ = s.tx.send(Cmd::Resize(cols, rows));
                    }
                }
                Some(LinkCmd::Retire) => retired = true,
                Some(LinkCmd::Deleted) | None => {
                    for s in sessions.drain(..) {
                        let _ = s.tx.send(Cmd::Close("\r\n\x1b[33m[主机删了]\x1b[0m\r\n".into()));
                    }
                    break;
                }
            },
            Some(e) = ev_rx.recv() => match e {
                Ev::Gone(sid) => {
                    sessions.retain(|s| s.sid != sid);
                    if live.remove(&sid) {
                        let _ = cx.report.send(Report::Ended(sid.clone()));
                    }
                    // 问的那一块没了：这次登录停掉，下一块接着问，不等旧的登录走到下一问
                    if let St::Login { asker, task, attempt, .. } = &st
                        && *asker == sid
                        && !sessions.is_empty()
                    {
                        task.abort();
                        st = St::Down { retry: None, attempt: *attempt };
                        for s in sessions.iter_mut() {
                            s.shell = false;
                        }
                    }
                }
                Ev::ShellEnded(sid, exited, g) => {
                    if let St::Up(r) = &st
                        && g == era
                    {
                        if !r.is_closed() {
                            // 连接还在，只是这个 shell 没了（打了 exit；服务器没报退出就关了这一个通道也一样）：
                            // 只关这个会话，别的不动。连接断的时候 russh 先收掉连接再报各通道结束
                            // （同一个线程上），这里看到的 `is_closed` 是准的
                            if !exited {
                                eprintln!("finyard-ssh：{name} 的 {sid}：服务器没报退出就关了通道");
                            }
                            if let Some(s) = sessions.iter().find(|s| s.sid == sid) {
                                let _ = s.tx.send(Cmd::Close(String::new()));
                            }
                        } else {
                            // 整条连接断了：每个会话等重连
                            st = lost(&mut sessions, 0);
                        }
                    }
                }
            },
            Some((sid, g, r)) = shell_rx.recv() => {
                let up = matches!(st, St::Up(_)) && g == era;
                match (sessions.iter_mut().find(|s| s.sid == sid), r) {
                    (Some(s), Ok(sh)) if up => {
                        if let Err(mpsc::error::SendError(Cmd::Attach(sh, _))) = s.tx.send(Cmd::Attach(sh, era)) {
                            close_late(sh);
                        }
                    }
                    // 会话已经没了、连接已经断了、是旧连接上开的：开好的 shell 马上关（`s_late_shell`）
                    (_, Ok(sh)) => close_late(sh),
                    // 旧连接上开的没成：新连接上已经另开了，不算
                    (_, Err(_)) if g != era => {}
                    (Some(s), Err(e)) => {
                        let closed = matches!(&st, St::Up(r) if r.is_closed());
                        if closed {
                            st = lost(&mut sessions, 0);
                        } else {
                            let _ = s.tx.send(Cmd::Close(format!("\r\n开不了 shell：{e}\r\n")));
                        }
                    }
                    (None, Err(_)) => {}
                }
            }
            r = async {
                match &mut st {
                    St::Login { done, .. } => done.await,
                    _ => std::future::pending().await,
                }
            } => {
                let St::Login { asker, attempt, .. } = std::mem::replace(&mut st, St::Down { retry: None, attempt: 0 }) else { unreachable!() };
                if let Ok(Ok((_, _, save))) = &r
                    && !save.is_empty()
                {
                    let _ = cx.report.send(Report::Save(save.clone()));
                }
                match r.unwrap_or(Err(Error::Cancelled)) {
                    Ok((remote, auths, _)) => {
                        creds.auths = auths;
                        era += 1;
                        if ever_up {
                            for s in &sessions {
                                let _ = s.tx.send(Cmd::Say("\x1b[32m[重新连上了]\x1b[0m\r\n".into()));
                            }
                        }
                        ever_up = true;
                        st = St::Up(remote);
                        let _ = cx.report.send(Report::Connected(cx.host.clone()));
                    }
                    // 重连时网络类的错误：照样等着再试
                    Err(e) if ever_up && e.is_net() => {
                        eprintln!("finyard-ssh：{name} 重连失败：{e}");
                        st = lost(&mut sessions, attempt + 1);
                    }
                    // 问的那个会话取消了、答了不信任、登录没过：它写原因后关掉，下一个接着问
                    Err(e @ (Error::Cancelled | Error::HostKeyRejected | Error::AuthFailed)) => {
                        let msg = match e {
                            Error::Cancelled => "已取消。\r\n".to_string(),
                            Error::HostKeyRejected => "没连。\r\n".to_string(),
                            e => format!("{}\r\n", clean(&e.to_string())),
                        };
                        if let Some(i) = sessions.iter().position(|s| s.sid == asker) {
                            let s = sessions.remove(i).expect("有");
                            let _ = s.tx.send(Cmd::Close(msg));
                        }
                        for s in sessions.iter_mut() {
                            s.shell = false;
                        }
                    }
                    // 别的（第一次就连不上、指纹变了、读不了私钥）：每个会话写原因，关掉
                    Err(e) => {
                        let msg = match &e {
                            Error::HostKeyChanged { file, line } => format!(
                                "{name} 的指纹和 {} 第 {line} 行记的不一样，可能有人冒充这台主机，没连。先用别的办法核对新指纹，确认是服务器换了钥匙，删掉那一行再连。\r\n",
                                file.display()
                            ),
                            e if e.is_net() => format!("连不上：{}\r\n", clean(&e.to_string())),
                            e => format!("没连上：{}\r\n", clean(&e.to_string())),
                        };
                        for s in sessions.drain(..) {
                            let _ = s.tx.send(Cmd::Close(msg.clone()));
                        }
                    }
                }
            }
            () = kick.wake.notified(), if idle_at.is_some() => {
                // 空着的太多，这条最早空下来：现在就断（`kicked` 没置上是旧的叫醒，不算）
                if kick.kicked.swap(false, Ordering::SeqCst) && sessions.is_empty() {
                    idle_at = None;
                    if let St::Up(r) = &st {
                        r.disconnect().await;
                    }
                    creds.auths = vec![None; creds.chain.len()];
                    st = St::Down { retry: None, attempt: 0 };
                }
            }
            _ = sleep_until(wake) => {
                let now = Instant::now();
                if idle_at.is_some_and(|t| now >= t) && sessions.is_empty() {
                    idle_at = None;
                    cx.idles.leave(cx.no);
                    if let St::Up(r) = &st {
                        r.disconnect().await;
                    }
                    // 这次打的密码、口令不再留着：下次连没存的要再问
                    creds.auths = vec![None; creds.chain.len()];
                    st = St::Down { retry: None, attempt: 0 };
                }
                // 到点重连：下一轮开始登录（没有会话了就在下一轮结束）
                if let St::Down { retry: Some(t), attempt } = st
                    && now >= t
                {
                    st = St::Down { retry: None, attempt };
                }
            }
        }
    }
    cx.idles.leave(cx.no);
    if let St::Login { task, .. } = &st {
        task.abort();
    }
    if let St::Up(r) = &st {
        r.disconnect().await;
    }
    for s in sessions.drain(..) {
        let _ = s.tx.send(Cmd::Close(String::new()));
    }
    drop(ev_tx);
    // 之后会话报的 `Gone` 没人收了：还没报的都在这里报，名额放回去
    for sid in live {
        let _ = cx.report.send(Report::Ended(sid));
    }
}

/// 晚到的 shell（会话已经没了）：开好马上关，不挡这条连接的任务。
fn close_late(sh: ssh::Shell) {
    eprintln!("finyard-ssh：晚到的 shell 开好马上关了");
    tokio::spawn(async move {
        let _ = sh.close().await;
    });
}

async fn sleep_until(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

fn secs_until(t: Instant) -> u64 {
    t.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64
}

/// 连接断了：每个会话丢掉 shell、写「连接断了，N 秒后重连」，排一次重连。
fn lost(sessions: &mut VecDeque<Sess>, attempt: usize) -> St {
    let wait = BACKOFF[attempt.min(BACKOFF.len() - 1)];
    for s in sessions.iter_mut() {
        s.shell = false;
        let _ = s.tx.send(Cmd::Detach);
        let _ = s.tx.send(Cmd::Say(format!("\r\n\x1b[33m[连接断了，{wait} 秒后重连]\x1b[0m\r\n")));
    }
    if crate::test_hook("FINYARD_SSH_TEST_FAST_RETRY") {
        return St::Down {
            retry: Some(Instant::now() + Duration::from_millis(200)),
            attempt,
        };
    }
    St::Down {
        retry: Some(Instant::now() + Duration::from_secs(wait)),
        attempt,
    }
}

/// 开始登录：问在第一个会话里，别的写「等另一块终端登录」。
fn start_login(creds: &Creds, sessions: &VecDeque<Sess>, name: &str, attempt: usize, secrets: &std::sync::mpsc::Sender<SecOp>) -> St {
    let Some(first) = sessions.front() else {
        return St::Down { retry: None, attempt };
    };
    for s in sessions.iter().skip(1) {
        let _ = s.tx.send(Cmd::Say(format!("等另一块终端登录 {name}…\r\n")));
    }
    let (done_tx, done) = oneshot::channel();
    let asker = Asker {
        tx: first.tx.clone(),
        hop: String::new(),
    };
    let (chain, known, auths, secrets) = (creds.chain.clone(), creds.known.clone(), creds.auths.clone(), secrets.clone());
    let task = tokio::spawn(async move {
        let _ = done_tx.send(login(chain, known, auths, asker, secrets).await);
    })
    .abort_handle();
    St::Login {
        asker: first.sid.clone(),
        done,
        attempt,
        task,
    }
}

/// 问答都问在这个会话里。
#[derive(Clone)]
struct Asker {
    tx: mpsc::UnboundedSender<Cmd>,
    /// 跳板的那一跳：问题前面加「（跳板 名字）」
    hop: String,
}

impl Asker {
    async fn question(&self, prompt: &str, echo: bool) -> Option<String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Ask {
                // 主机名、地址来自主机列表（导入的、人填的）：也去掉控制字符再写
                prompt: format!("{}{}", clean(&self.hop), clean(prompt)),
                echo,
                reply,
            })
            .ok()?;
        rx.await.ok().flatten()
    }

    fn say(&self, s: &str) {
        let _ = self.tx.send(Cmd::Say(format!("{}{}\r\n", clean(&self.hop), clean(s))));
    }
}

impl Ask for Asker {
    fn ask<'a>(&'a mut self, name: &'a str, instructions: &'a str, prompt: &'a str, echo: bool) -> AskFut<'a> {
        Box::pin(async move {
            // 服务器给的字：去掉控制字符、限长再写
            for line in [name, instructions].into_iter().filter(|l| !l.is_empty()) {
                self.say(&clean(line));
            }
            self.question(&clean(prompt), echo).await.map(Secret::new)
        })
    }
}

/// 沿跳板逐跳连到目标、登录。返回目标的连接、每一跳这次用过的凭据（重连用）、要存进钥匙串的。
async fn login(chain: Vec<Host>, known: KnownHosts, mut auths: Vec<Option<Auth>>, asker: Asker, secrets: std::sync::mpsc::Sender<SecOp>) -> Login {
    let mut route = Route::Direct;
    let mut save = vec![];
    let last = chain.len() - 1;
    for (i, hop) in chain.iter().enumerate() {
        let mut a = asker.clone();
        if i < last {
            a.hop = format!("（跳板 {}）", hop.name);
        }
        a.say(&format!("正在连接 {}（{}）…", hop.name, hop.target()));
        let target = Target {
            host: hop.host.clone(),
            port: hop.port,
            user: hop.user.clone(),
        };
        let mut conn = ssh::connect_via(&target, route, known.clone(), confirm(a.clone(), hop.name.clone())).await?;
        let (auth, to_save) = authenticate(hop, &mut conn, auths[i].clone(), &mut a, &secrets).await?;
        auths[i] = Some(auth);
        if let Some(x) = to_save {
            save.push(x);
        }
        let remote = conn.into_remote();
        if i == last {
            return Ok((remote, auths, save));
        }
        route = Route::Jump(remote);
    }
    unreachable!("跳板链至少有目标自己")
}

/// 不认识的主机：在问的那个会话里问信不信（在阻塞线程池里等人答）。
fn confirm(a: Asker, name: String) -> ssh::ConfirmHostKey {
    Arc::new(move |t, alg, fp| {
        let (reply, rx) = oneshot::channel();
        let prompt = clean(&format!(
            "{}第一次连 {name}（{}:{}），它的指纹是 {fp}（{alg}）。信任它并连接吗？（yes/no）",
            a.hop, t.host, t.port
        ));
        if a.tx.send(Cmd::Ask { prompt, echo: true, reply }).is_err() {
            return false;
        }
        rx.blocking_recv().ok().flatten().is_some_and(|s| s.trim() == "yes")
    })
}

/// 一跳上登录，直到成了、人取消了、错了 3 次。返回这次用的凭据和要存的（人答了「存」的）。
async fn authenticate(
    hop: &Host,
    conn: &mut ssh::Connection,
    known: Option<Auth>,
    a: &mut Asker,
    secrets: &std::sync::mpsc::Sender<SecOp>,
) -> Result<(Auth, Option<(Host, Kind, Secret)>), Error> {
    let what_pw = format!("{}@{} 的密码：", hop.user, hop.host);
    let what_pp = format!("私钥 {} 的口令：", hop.key);
    // 这次运行里已经用过的 → 钥匙串 → 问
    let (mut auth, mut typed) = match known {
        Some(a) => (a, false),
        None => match hop.auth {
            AuthMethod::Agent => (Auth::Agent, false),
            AuthMethod::Password => match keychain(secrets, &hop.id, Kind::Password).await {
                Some(p) => (Auth::Password(p), false),
                None => (Auth::Password(ask_secret(a, &what_pw).await?), true),
            },
            AuthMethod::Key => (
                Auth::Key {
                    path: expand_tilde(&hop.key),
                    passphrase: keychain(secrets, &hop.id, Kind::Passphrase).await,
                },
                false,
            ),
        },
    };
    let mut wrong = 0;
    loop {
        let r = conn.authenticate(&auth, a).await;
        let (kind, why) = match (&r, &auth) {
            (Ok(()), _) => {
                let save = match (&auth, typed) {
                    (Auth::Password(s), true) => Some((Kind::Password, s.clone())),
                    (Auth::Key { passphrase: Some(s), .. }, true) => Some((Kind::Passphrase, s.clone())),
                    _ => None,
                };
                let save = match save {
                    Some((k, s)) => {
                        let yes = a.question("存进钥匙串吗？（y/N）", true).await.is_some_and(|x| matches!(x.trim(), "y" | "Y"));
                        yes.then(|| (hop.clone(), k, s))
                    }
                    None => None,
                };
                return Ok((auth, save));
            }
            (Err(Error::AuthFailed), Auth::Password(_)) => (
                Kind::Password,
                if typed {
                    "密码不对，再试一次。"
                } else {
                    "钥匙串里存的密码不对。"
                },
            ),
            (Err(Error::PassphraseRequired), Auth::Key { .. }) => (Kind::Passphrase, ""),
            (Err(Error::BadPassphrase), Auth::Key { .. }) => (
                Kind::Passphrase,
                if typed {
                    "口令不对，再试一次。"
                } else {
                    "钥匙串里存的口令不对。"
                },
            ),
            (Err(_), _) => return Err(r.unwrap_err()),
        };
        if typed {
            wrong += 1;
            if wrong >= 3 {
                return Err(Error::AuthFailed);
            }
        }
        if !why.is_empty() {
            a.say(why);
        }
        let s = ask_secret(a, if kind == Kind::Password { &what_pw } else { &what_pp }).await?;
        typed = true;
        auth = match auth {
            Auth::Password(_) => Auth::Password(s),
            Auth::Key { path, .. } => Auth::Key { path, passphrase: Some(s) },
            Auth::Agent => Auth::Agent,
        };
    }
}

async fn ask_secret(a: &Asker, prompt: &str) -> Result<Secret, Error> {
    a.question(prompt, false).await.map(Secret::new).ok_or(Error::Cancelled)
}

/// 读钥匙串：排在存、删的那个线程上（`SecOp::Get`）。
async fn keychain(secrets: &std::sync::mpsc::Sender<SecOp>, id: &str, kind: Kind) -> Option<Secret> {
    let (tx, rx) = oneshot::channel();
    secrets.send(SecOp::Get(id.to_owned(), kind, tx)).ok()?;
    rx.await.ok().flatten()
}
