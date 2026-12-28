//! 一个会话：转交来的那条连接的一头，加上这台主机连接上的一个 shell。
//! 一个 tokio 任务管：连接里读到的字，在问的时候交给行编辑，接着 shell 的时候写给 shell，都没有（在登录、在重连）就丢掉；
//! shell 的输出写进连接。连接读到结尾（使用方关了、没了）：关掉 shell（先挂断再关），告诉这台主机的连接。
//! 往 shell 写在单独的任务里，中间是有界的队列：远端不读时只停下读连接，照旧读 shell 的输出。
use crate::ssh::{Shell, ShellEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroize;

/// 主机的连接交给会话的。
pub enum Cmd {
    /// 往终端里写一段字（问答的提示、「连接断了」）。
    Say(String),
    /// 问一句：`echo` 为假时不回显（密码、口令）。回车交 `Some(答案)`；Ctrl+C、空行上的 Ctrl+D 交 `None`。
    Ask {
        prompt: String,
        echo: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    /// shell 开好了：之后打的字给它。第二项：这条连接登录成的第几代（结束时原样报回去，旧代的不算数）。
    Attach(Shell, u64),
    /// 连接断了：丢掉 shell（远端已经没了），打的字丢掉，等重连。
    Detach,
    Resize(u32, u32),
    /// 写完这段字，关掉连接，结束。
    Close(String),
}

/// 会话交给主机的连接的。
pub enum Ev {
    /// 连接读到结尾了（使用方关了），会话结束。
    Gone(String),
    /// shell 结束了。第二项：服务器报过退出（`exit`、被信号杀）；没报过就是连接出了事。第三项：`Attach` 时的那一代。
    ShellEnded(String, bool, u64),
}

/// 远端给的字（键盘问答的名字、说明、问题，错误）写进终端前：去掉控制字符（换行换成回车换行），最多 1024 个字。
pub fn clean(s: &str) -> String {
    const MAX: usize = 1024;
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i == MAX {
            out.push('…');
            break;
        }
        match c {
            '\n' => out.push_str("\r\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// 一行的编辑（像命令行的 `ssh` 问密码）：可见的回显，密码不回显；退格删一个字；回车交；
/// Ctrl+C、空行上的 Ctrl+D 取消；转义序列（方向键这类）丢掉；一行最多 1024 字节。
#[derive(Default)]
pub struct Line {
    buf: Vec<u8>,
    /// 在一个转义序列里：0 不在，1 刚看到 ESC，2 在 `ESC [` 后面，3 在 `ESC ]`、`ESC P` 这类字符串里（到 BEL 或 `ESC \\`），
    /// 4 字符串里刚看到 ESC。终端自动回的（颜色查询的回答这类）整段丢掉，不混进答案
    esc: u8,
}

pub enum Edit {
    /// 还没完；要回显的字
    More(Vec<u8>),
    Done(String),
    Cancel,
}

impl Line {
    pub fn feed(&mut self, bytes: &[u8], echo: bool) -> (Edit, usize) {
        let mut out = vec![];
        for (i, &b) in bytes.iter().enumerate() {
            match (self.esc, b) {
                (1, b'[' | b'O') => self.esc = 2,
                (1, b']' | b'P' | b'_' | b'^' | b'X') => self.esc = 3,
                (1, _) => self.esc = 0,
                (2, 0x40..=0x7e) => self.esc = 0,
                (2, _) => {}
                (3, 0x07) => self.esc = 0,
                (3, 0x1b) => self.esc = 4,
                (3, _) => {}
                (4, b'\\') => self.esc = 0,
                (4, _) => self.esc = 3,
                (_, 0x1b) => self.esc = 1,
                (_, b'\r' | b'\n') => {
                    let s = String::from_utf8_lossy(&self.buf).into_owned();
                    self.buf.zeroize();
                    return (Edit::Done(s), i + 1);
                }
                (_, 0x03) => return (Edit::Cancel, i + 1),
                (_, 0x04) if self.buf.is_empty() => return (Edit::Cancel, i + 1),
                (_, 0x7f | 0x08) => {
                    // 删一个字（UTF-8 的续字节一起删）
                    let mut n = 0;
                    while let Some(c) = self.buf.pop() {
                        n += 1;
                        if c & 0xc0 != 0x80 {
                            break;
                        }
                    }
                    if echo && n > 0 {
                        out.extend_from_slice(b"\x08 \x08");
                    }
                }
                (_, c) if (c >= 0x20 || c == b'\t') && self.buf.len() < 1024 => {
                    self.buf.push(c);
                    if echo {
                        out.push(c);
                    }
                }
                _ => {}
            }
        }
        (Edit::More(out), bytes.len())
    }
}

/// 打到一半的密码：丢掉时清零。
impl Drop for Line {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

/// 本地的话（问、提示、断线）：远端写过字的，前面加复位：CAN 打断半截的转义序列，字色、属性复原，光标显出来。
fn local(remote_wrote: &mut bool, s: &str) -> String {
    if s.is_empty() || !std::mem::take(remote_wrote) {
        return s.to_string();
    }
    format!("{RESET}{s}")
}

/// 复位终端解析的那几个字节（`local`）
pub const RESET: &str = "\x18\x1b[0m\x1b[?25h";

/// 往 shell 写的任务：队列最多 16 段（每段最多 32 KiB）。丢掉它就停掉任务。
struct Writer {
    tx: mpsc::Sender<Vec<u8>>,
    task: tokio::task::AbortHandle,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn spawn_writer(sh: &Shell) -> Writer {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
    let mut w = sh.writer();
    let task = tokio::spawn(async move {
        while let Some(b) = rx.recv().await {
            if w.write_all(&b).await.is_err() {
                break;
            }
        }
    })
    .abort_handle();
    Writer { tx, task }
}

/// 连接的读那一头关了没有（使用方关了）：看就绪状态里的「读的一头关了」（kqueue 的 EV_EOF），不读、不耽误排着没读的字。
async fn peer_gone(conn: &UnixStream) -> bool {
    matches!(
        tokio::time::timeout(std::time::Duration::ZERO, conn.ready(tokio::io::Interest::READABLE)).await,
        Ok(Ok(r)) if r.is_read_closed()
    )
}

/// 会话的任务。`conn` 是转交来的连接（已经设成不等的）。结束时 `conn` 关掉。
pub async fn run(sid: String, conn: std::os::unix::net::UnixStream, mut rx: mpsc::UnboundedReceiver<Cmd>, ev: mpsc::UnboundedSender<Ev>) {
    let Ok(mut conn) = conn.set_nonblocking(true).and_then(|()| UnixStream::from_std(conn)) else {
        let _ = ev.send(Ev::Gone(sid));
        return;
    };
    let mut shell: Option<Shell> = None;
    // 接着的 shell 是这条连接的第几代
    let mut era = 0;
    let mut writer: Option<Writer> = None;
    let mut exited = false;
    let mut ask: Option<(bool, oneshot::Sender<Option<String>>, Line)> = None;
    // 没有 shell 时收到的最新行列：接上 shell 时补发
    let mut want: Option<(u32, u32)> = None;
    // 上一问是回车结束的：下一段开头的换行是同一下回车的（`\r\n`），丢掉，不当成下一问的空答案
    let mut after_cr = false;
    // 写过远端的字：之后写本地的话（问、断线）前先复位终端的解析（远端留下半截转义序列、隐藏的字色，第 11 条）
    let mut remote_wrote = false;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        // 往 shell 写的队列满了（远端不读）：先不读连接，等队列有空
        let full = ask.is_none() && writer.as_ref().is_some_and(|w| w.tx.capacity() == 0);
        let wait = writer.as_ref().map(|w| w.tx.clone()).filter(|_| full);
        tokio::select! {
            Ok(p) = async move { wait.expect("满了才等").reserve_owned().await }, if full => drop(p),
            // 满着不读连接的时候，使用方关了也要看得到（远端一直不读，关那一块也要 1 秒内收掉远端的 shell，第 6 条）
            () = tokio::time::sleep(std::time::Duration::from_millis(500)), if full => {
                if peer_gone(&conn).await {
                    eprintln!("finyard-ssh：{sid} 往 shell 写的满着，使用方关了连接");
                    break;
                }
            }
            n = conn.read(&mut buf), if !full => {
                let n = match n {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut rest = &buf[..n];
                if std::mem::take(&mut after_cr) && rest.first() == Some(&b'\n') {
                    rest = &rest[1..];
                }
                let mut asked = false;
                while !rest.is_empty() {
                    if let Some((echo, _, line)) = ask.as_mut() {
                        asked = true;
                        let (e, used) = line.feed(rest, *echo);
                        let last = rest[used - 1];
                        rest = &rest[used..];
                        match e {
                            Edit::More(out) => {
                                if !out.is_empty() && conn.write_all(&out).await.is_err() {
                                    break;
                                }
                            }
                            Edit::Done(s) => {
                                let _ = conn.write_all(b"\r\n").await;
                                let (_, reply, _) = ask.take().expect("在问");
                                let _ = reply.send(Some(s));
                                if last == b'\r' {
                                    match rest.first() {
                                        Some(b'\n') => rest = &rest[1..],
                                        Some(_) => {}
                                        None => after_cr = true,
                                    }
                                }
                            }
                            Edit::Cancel => {
                                let _ = conn.write_all(b"\r\n").await;
                                let (_, reply, _) = ask.take().expect("在问");
                                let _ = reply.send(None);
                            }
                        }
                    } else {
                        // 接着 shell 就给它；在登录、在重连的时候（不在问）打的字丢掉（免得重连上以后执行旧的输入）
                        let gone = match &writer {
                            Some(w) => match w.tx.try_send(rest.to_vec()) {
                                Ok(()) => false,
                                // 只在刚答完一问、同一段里还有字时会满：等一下
                                Err(mpsc::error::TrySendError::Full(b)) => w.tx.send(b).await.is_err(),
                                Err(mpsc::error::TrySendError::Closed(_)) => true,
                            },
                            None => false,
                        };
                        if gone {
                            // 写的任务没了（通道断了）：读 shell 那头会报结束，这里只丢掉
                            writer = None;
                        }
                        rest = &[];
                    }
                }
                if asked {
                    // 读进来的密码、口令不留在缓冲里
                    buf[..n].zeroize();
                }
            }
            e = async { shell.as_mut().expect("有 shell 才等").read().await }, if shell.is_some() => {
                match e {
                    ShellEvent::Data(d) => {
                        remote_wrote = true;
                        if conn.write_all(&d).await.is_err() {
                            break;
                        }
                    }
                    ShellEvent::Exit => exited = true,
                    ShellEvent::Closed => {
                        shell = None;
                        writer = None;
                        let _ = ev.send(Ev::ShellEnded(sid.clone(), std::mem::take(&mut exited), era));
                    }
                }
            }
            c = rx.recv() => {
                match c {
                    Some(Cmd::Say(s)) => {
                        if conn.write_all(local(&mut remote_wrote, &s).as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Cmd::Ask { prompt, echo, reply }) => {
                        if conn.write_all(local(&mut remote_wrote, &prompt).as_bytes()).await.is_err() {
                            break;
                        }
                        ask = Some((echo, reply, Line::default()));
                    }
                    Some(Cmd::Attach(sh, g)) => {
                        exited = false;
                        era = g;
                        writer = Some(spawn_writer(&sh));
                        if let Some((c, r)) = want.take()
                            && let Err(e) = sh.resize(c, r).await
                        {
                            eprintln!("finyard-ssh：{sid} 接上 shell 时改大小没成：{e}");
                        }
                        if let Some(old) = shell.replace(sh) {
                            let _ = old.close().await;
                        }
                    }
                    Some(Cmd::Detach) => {
                        shell = None;
                        writer = None;
                    }
                    Some(Cmd::Resize(c, r)) => match &shell {
                        Some(sh) => {
                            if let Err(e) = sh.resize(c, r).await {
                                eprintln!("finyard-ssh：{sid} 改大小没成：{e}");
                            }
                        }
                        None => want = Some((c, r)),
                    },
                    Some(Cmd::Close(s)) => {
                        let _ = conn.write_all(local(&mut remote_wrote, &s).as_bytes()).await;
                        break;
                    }
                    None => break,
                }
            }
        }
    }
    // 远端的 shell 明确关掉（先挂断），不能只丢本地的对象（V3「交付以后，一边没了」）
    drop(writer);
    if let Some(sh) = shell.take() {
        let _ = sh.close().await;
    }
    drop(ask);
    drop(conn);
    let _ = ev.send(Ev::Gone(sid));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(l: &mut Line, s: &[u8], echo: bool) -> (Edit, usize) {
        l.feed(s, echo)
    }

    #[test]
    fn line_editing() {
        let mut l = Line::default();
        // 打「你好」再退一个，方向键丢掉，回车
        let (e, _) = feed(&mut l, "你好".as_bytes(), true);
        assert!(matches!(e, Edit::More(ref o) if o == "你好".as_bytes()));
        let (e, _) = feed(&mut l, b"\x7f\x1b[Dx", true);
        assert!(matches!(e, Edit::More(ref o) if o == b"\x08 \x08x"));
        let (e, used) = feed(&mut l, b"\rmore", true);
        assert!(matches!(e, Edit::Done(ref s) if s == "你x"));
        assert_eq!(used, 1);
        // 不回显
        let (e, _) = feed(&mut l, b"pw", false);
        assert!(matches!(e, Edit::More(ref o) if o.is_empty()));
        assert!(matches!(feed(&mut l, b"\n", false).0, Edit::Done(ref s) if s == "pw"));
        // Ctrl+C；空行上的 Ctrl+D；有字时的 Ctrl+D 不算
        assert!(matches!(feed(&mut l, b"ab\x03", true).0, Edit::Cancel));
        let mut l = Line::default();
        assert!(matches!(feed(&mut l, b"\x04", true).0, Edit::Cancel));
        let mut l = Line::default();
        assert!(matches!(feed(&mut l, b"a\x04\r", true).0, Edit::Done(ref s) if s == "a"));
        // 终端自动回的字符串（OSC 颜色回答、DCS）整段丢掉，BEL 或 ESC \\ 结尾
        let mut l = Line::default();
        assert!(matches!(feed(&mut l, b"\x1b]11;rgb:ffff/ffff/ffff\x07a\x1bP1$r0m\x1b\\b\r", true).0, Edit::Done(ref s) if s == "ab"));
        // 一行最多 1024 字节
        let mut l = Line::default();
        let long = vec![b'a'; 2000];
        let _ = feed(&mut l, &long, false);
        assert!(matches!(feed(&mut l, b"\r", false).0, Edit::Done(ref s) if s.len() == 1024));
    }

    /// 使用方关了、连接里还有没读的字：不读也看得出关了（`peer_gone`）
    #[test]
    fn peer_gone_with_unread_data() {
        use std::io::Write;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
            a.set_nonblocking(true).unwrap();
            let a = UnixStream::from_std(a).unwrap();
            b.write_all(&[b'x'; 1000]).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(!peer_gone(&a).await, "还开着");
            drop(b);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(peer_gone(&a).await, "关了");
        });
    }

    #[test]
    fn clean_remote_text() {
        assert_eq!(clean("a\x1b[2Kb\x07\nc\r\u{9b}d"), "a[2Kb\r\ncd");
        let long = "字".repeat(2000);
        assert_eq!(clean(&long).chars().count(), 1025);
    }
}
