//! 代理通道的端点：一个本机 Unix 套接字。协调工具桥（`finyard-mcp`）每调一个工具连一次：
//!
//! ```text
//! 桥 → {"token":"fyc1.…","tool":"ask","args":{…}}\n
//! 桥 ← {"ok":{…}}\n   或者   {"err":{"code":"denied","text":"…"}}\n
//! ```
//!
//! 是谁只看令牌（[`super::token`]）。这个套接字上没有别的命令：人通道（`host.needs`）不经过这里，代理连上来也够不着。
//! 套接字 `0600`、放在只有自己能进的目录里；连上来的不是同一个用户直接断开。
//! 跟着 [`super::Coord`] 起、跟着它收（[`Listener`] 的 `Drop`）。

use super::{Inbound, Post, err};
use finyard_plugin::proto::CallError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

/// 端点的写法：`unix:<路径>`。
pub const SCHEME: &str = "unix:";
/// 一个请求最多多少字节（工具参数最长的约 100 KiB）。
pub const REQUEST_MAX: u64 = 256 * 1024;
/// 同时最多接几个。再来的当场回 `busy`。
const CONNS_MAX: usize = 32;
/// 收一个请求、写一个回包各等多久；等插件表线程办完最多多久。
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// `sockaddr_un` 的路径最多 103 字节（加结尾的 0 一共 104）。
const PATH_MAX: usize = 103;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    token: String,
    tool: String,
    #[serde(default)]
    args: Value,
}

pub struct Listener {
    path: PathBuf,
    /// 丢掉它，监听线程就醒来退出
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

/// 套接字放哪：`<根>/coord/agent.sock`；根太长放不下，就放系统临时目录里自己的一个文件夹，名字由根算出来。
fn place(root: &Path) -> io::Result<PathBuf> {
    let fits = |p: &Path| p.as_os_str().as_bytes().len() <= PATH_MAX;
    let p = root.join("coord/agent.sock");
    if fits(&p) {
        super::store::private_dir(p.parent().expect("有上一级"))?;
        return Ok(p);
    }
    // SAFETY: geteuid 没有参数，不会失败。
    let dir = Path::new("/tmp").join(format!("finyard-{}", unsafe { libc::geteuid() }));
    super::store::private_dir(&dir)?;
    let id = crate::worktree::wt_id(root);
    let p = dir.join(OsStr::new(&format!("{}.sock", id.trim_start_matches("wt-"))));
    if fits(&p) { Ok(p) } else { Err(io::Error::other("套接字的路径太长")) }
}

/// 连上来的是不是同一个用户。
fn same_user(s: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: 句柄有效，两个输出位置有效。
    unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::geteuid() }
}

impl Listener {
    /// 起监听。同一个根只有一个主程序（单实例锁），留在那里的套接字是上次没收掉的，删掉重建；不是套接字的不碰。
    pub fn start(root: &Path, post: Post) -> io::Result<Listener> {
        let path = place(root)?;
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::Error::other(format!("{} 不是套接字", path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let l = UnixListener::bind(&path)?;
        // 从这里起不管哪一步没成，都由 Drop 把套接字文件删掉
        let mut me = Listener {
            path,
            stop: None,
            thread: None,
        };
        fs::set_permissions(&me.path, fs::Permissions::from_mode(0o600))?;
        l.set_nonblocking(true)?;
        let (stop, stopped) = UnixStream::pair()?;
        let thread = std::thread::Builder::new()
            .name("finyard-coord".into())
            .stack_size(128 * 1024)
            .spawn(move || accept(&l, &stopped, &post))?;
        (me.stop, me.thread) = (Some(stop), Some(thread));
        Ok(me)
    }

    pub fn endpoint(&self) -> String {
        format!("{SCHEME}{}", self.path.display())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn accept(l: &UnixListener, stopped: &UnixStream, post: &Post) {
    let live = Arc::new(AtomicUsize::new(0));
    loop {
        let fd = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut p = [fd(l.as_raw_fd()), fd(stopped.as_raw_fd())];
        // SAFETY: 数组有效，长度如实给出。
        let n = unsafe { libc::poll(p.as_mut_ptr(), 2, -1) };
        if p[1].revents != 0 {
            return;
        }
        if n < 0 {
            continue; // 被信号打断
        }
        let s = match l.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                // 描述符用光这类：歇一下再来，不空转
                crate::log::log(&format!("协调：接不了代理通道的连接：{e}"));
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        if !same_user(&s) || s.set_nonblocking(false).is_err() {
            continue;
        }
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        if live.fetch_add(1, Ordering::SeqCst) >= CONNS_MAX {
            live.fetch_sub(1, Ordering::SeqCst);
            answer(&s, Err(err("busy", "同时在调协调工具的太多，等一下再试")));
            continue;
        }
        let (post, l2) = (post.clone(), live.clone());
        let r = std::thread::Builder::new()
            .name("finyard-coord-call".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let r = call(&s, &post);
                answer(&s, r);
                l2.fetch_sub(1, Ordering::SeqCst);
            });
        if r.is_err() {
            live.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn call(s: &UnixStream, post: &Post) -> Result<Value, CallError> {
    let mut line = vec![];
    let read = BufReader::new(s).take(REQUEST_MAX + 1).read_until(b'\n', &mut line);
    if read.is_err() || line.len() as u64 > REQUEST_MAX {
        return Err(err("bad_request", format!("请求要在 5 秒内写完，一行、最多 {REQUEST_MAX} 字节")));
    }
    // 出错的原因不带原文：里面有令牌
    let r: Request = serde_json::from_slice(&line).map_err(|_| err("bad_request", "请求不是要的样子"))?;
    let (tx, rx) = mpsc::channel();
    post(Inbound::Agent {
        token: r.token,
        tool: r.tool,
        args: r.args,
        reply: Box::new(move |r| {
            let _ = tx.send(r);
        }),
    });
    match rx.recv_timeout(CALL_TIMEOUT) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(err("timeout", "主程序 10 秒没回，不知道办了没有")),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(err("closed", "主程序正在退出")),
    }
}

fn answer(mut s: &UnixStream, r: Result<Value, CallError>) {
    let v = match r {
        Ok(v) => json!({ "ok": v }),
        Err(e) => json!({ "err": e }),
    };
    let _ = s.write_all(format!("{v}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::time::Instant;

    fn tmp(name: &str) -> PathBuf {
        let d = Path::new("/tmp").join(format!("fy-listen-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn echo() -> Post {
        Arc::new(|m| {
            if let Inbound::Agent { token, tool, args, reply } = m {
                match token.as_str() {
                    "drop" => drop(reply),
                    _ => reply(Ok(json!({"tool": tool, "args": args}))),
                }
            }
        })
    }

    fn ask(l: &Listener, line: &str) -> Value {
        let mut s = UnixStream::connect(l.endpoint().strip_prefix(SCHEME).unwrap()).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        let mut out = String::new();
        BufReader::new(&s).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    }

    /// 起、答、收：权限 0600；上次留下的套接字换掉；收了以后线程退了、文件没了。
    #[test]
    fn serves_and_cleans_up() {
        let root = tmp("serve");
        let l = Listener::start(&root, echo()).unwrap();
        let p = root.join("coord/agent.sock");
        assert_eq!(l.endpoint(), format!("unix:{}", p.display()));
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(root.join("coord")).unwrap().mode() & 0o777, 0o700);
        let v = ask(&l, "{\"token\":\"t\",\"tool\":\"ask\",\"args\":{\"q\":1}}\n");
        assert_eq!(v, json!({"ok": {"tool": "ask", "args": {"q": 1}}}));
        for (bad, code) in [
            ("not json\n", "bad_request"),
            ("{\"tool\":\"ask\"}\n", "bad_request"),
            ("{\"token\":\"t\",\"tool\":\"ask\",\"args\":{},\"human\":true}\n", "bad_request"),
            ("{\"token\":\"drop\",\"tool\":\"ask\"}\n", "closed"),
        ] {
            let v = ask(&l, bad);
            assert_eq!(v["err"]["code"], code, "{bad}");
            assert!(!v.to_string().contains("token"), "{v}");
        }
        let t0 = Instant::now();
        drop(l);
        assert!(t0.elapsed() < Duration::from_secs(1) && !p.exists());
        // 被强杀留下的
        drop(UnixListener::bind(&p).unwrap());
        assert!(p.exists());
        let l = Listener::start(&root, echo()).unwrap();
        assert!(ask(&l, "{\"token\":\"t\",\"tool\":\"x\"}\n")["ok"].is_object());
        drop(l);
        // 不是套接字的不删
        fs::write(&p, "keep").unwrap();
        assert!(Listener::start(&root, echo()).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"keep");
        fs::remove_dir_all(&root).unwrap();
    }

    /// 根的路径太长：换到 /tmp 下自己的文件夹，两个根不撞。
    #[test]
    fn long_roots_fall_back() {
        let root = tmp("long");
        let deep = |n: &str| {
            let d = root.join(format!("{n}{}", "x".repeat(100)));
            fs::create_dir_all(&d).unwrap();
            d
        };
        let (a, b) = (Listener::start(&deep("a"), echo()).unwrap(), Listener::start(&deep("b"), echo()).unwrap());
        assert!(a.endpoint() != b.endpoint() && a.endpoint().starts_with("unix:/tmp/finyard-"));
        assert!(ask(&a, "{\"token\":\"t\",\"tool\":\"x\"}\n")["ok"].is_object());
        let p = a.path.clone();
        drop((a, b));
        assert!(!p.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// 连上来不说话的占满了：新来的当场回 `busy`，不排队、不多起线程。
    #[test]
    fn idle_connections_are_bounded() {
        let root = tmp("busy");
        let l = Listener::start(&root, echo()).unwrap();
        let p = l.endpoint().strip_prefix(SCHEME).unwrap().to_string();
        let idle: Vec<UnixStream> = (0..CONNS_MAX).map(|_| UnixStream::connect(&p).unwrap()).collect();
        let v = ask(&l, "{\"token\":\"t\",\"tool\":\"x\"}\n");
        assert_eq!(v["err"]["code"], "busy");
        drop(idle);
        let end = Instant::now() + Duration::from_secs(5);
        while ask(&l, "{\"token\":\"t\",\"tool\":\"x\"}\n")["ok"].is_null() {
            assert!(Instant::now() < end, "断开以后没让出来");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(l);
        fs::remove_dir_all(&root).unwrap();
    }
}
