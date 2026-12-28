//! 递描述符的通道：一条数据报 = 一条完整的 JSON 消息（不带换行）+ 恰好一个描述符（`SCM_RIGHTS`）。
//! 主程序起插件时建一对，插件那头放在 3 号，环境变量 `FINYARD_CHAN=3`。主程序那头只发不收，插件那头只收。
//! 主程序和小库共用这里的收发；插件作者不用直接调，小库收了交给处理函数（[`crate::Ctx::take_fd`]）。
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// 一条最多这么长（JSON 的字节数）。
pub const MAX: usize = 8 * 1024;
/// 有这个环境变量、值是 `3`：3 号是通道。
pub const ENV: &str = "FINYARD_CHAN";
/// 两头的缓冲（主程序那头发送、插件那头接收）。
const BUF: libc::c_int = 256 * 1024;
/// 一次最多收这么多个描述符（多了算坏的，全关）。
const MAX_FDS: usize = 4;

fn last() -> io::Error {
    io::Error::last_os_error()
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(last()) } else { Ok(r) }
}

/// 挪到 3 号以上（0、1、2 空着时 `socketpair` 会给到那里，子进程里会被标准输入输出盖掉），带「执行时关闭」。
fn lift(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fd 是刚建的、只归这里管。
    unsafe {
        let fd = if fd < 3 {
            let n = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
            libc::close(fd);
            check(n)?
        } else {
            fd
        };
        let own = OwnedFd::from_raw_fd(fd);
        check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        Ok(own)
    }
}

fn setopt(fd: RawFd, opt: libc::c_int, v: libc::c_int) -> io::Result<()> {
    // SAFETY: 传一个 int 的选项值。
    check(unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&v as *const libc::c_int).cast(), size_of::<libc::c_int>() as u32) }).map(|_| ())
}

/// 主程序起插件前建的一对：（主程序那头，插件那头）。两头都带「执行时关闭」、都在 3 号以上。
/// 主程序那头：发送缓冲 256 KiB，不等，不读（`shutdown(SHUT_RD)`），对方关了不发 SIGPIPE。插件那头：接收缓冲 256 KiB。
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut sv = [0; 2];
    // SAFETY: sv 是两个 int。
    check(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sv.as_mut_ptr()) })?;
    // 先都包起来：后面哪一步失败，两头都关
    let a = lift(sv[0]);
    let b = lift(sv[1]);
    let (host, plug) = (a?, b?);
    let h = host.as_raw_fd();
    setopt(h, libc::SO_SNDBUF, BUF)?;
    setopt(h, libc::SO_NOSIGPIPE, 1)?;
    // SAFETY: 只改这个描述符的标志。
    unsafe {
        let fl = check(libc::fcntl(h, libc::F_GETFL))?;
        check(libc::fcntl(h, libc::F_SETFL, fl | libc::O_NONBLOCK))?;
        check(libc::shutdown(h, libc::SHUT_RD))?;
    }
    setopt(plug.as_raw_fd(), libc::SO_RCVBUF, BUF)?;
    Ok((host, plug))
}

/// 转交连接用的一对：本机的字节流套接字，两头都带「执行时关闭」、都在 3 号以上，
/// 写给已经关了的一头只回错误、不发 SIGPIPE（不靠插件自己忽略这个信号）。
pub fn stream_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut sv = [0; 2];
    // SAFETY: sv 是两个 int。
    check(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) })?;
    let a = lift(sv[0]);
    let b = lift(sv[1]);
    let (a, b) = (a?, b?);
    setopt(a.as_raw_fd(), libc::SO_NOSIGPIPE, 1)?;
    setopt(b.as_raw_fd(), libc::SO_NOSIGPIPE, 1)?;
    Ok((a, b))
}

/// `fd` 是本机（`AF_UNIX`）的数据报套接字。
pub fn is_local_dgram(fd: RawFd) -> bool {
    let mut ty: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: 读一个 int 的选项、一个地址进有效的缓冲。
    unsafe {
        if libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&mut ty as *mut libc::c_int).cast(), &mut len) < 0 || ty != libc::SOCK_DGRAM {
            return false;
        }
        let mut addr: libc::sockaddr_storage = std::mem::zeroed();
        let mut alen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        libc::getsockname(fd, (&mut addr as *mut libc::sockaddr_storage).cast(), &mut alen) == 0 && addr.ss_family as libc::c_int == libc::AF_UNIX
    }
}

/// 控制区：够放 [`MAX_FDS`] 个描述符，按 `cmsghdr` 对齐。
#[repr(C, align(8))]
struct Cbuf([u8; 64]);

/// 递一条：`msg` 是一条 JSON（不带换行）。成功就是消息和描述符都进了对方的内核缓冲；不等，失败当场返回，
/// 什么都没递过去（`EAGAIN`、`ENOBUFS`：对方不读；`EPIPE`、`ECONNREFUSED`：对方关了；`EMSGSIZE`：太长）。
pub fn send(chan: BorrowedFd, msg: &[u8], fd: BorrowedFd) -> io::Result<()> {
    if msg.len() > MAX {
        return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
    }
    let mut iov = libc::iovec {
        iov_base: msg.as_ptr() as *mut libc::c_void,
        iov_len: msg.len(),
    };
    let mut cbuf = Cbuf([0; 64]);
    // SAFETY: 控制区够大、对齐；只写一个 SCM_RIGHTS。
    unsafe {
        let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
        let mut m: libc::msghdr = std::mem::zeroed();
        m.msg_iov = &mut iov;
        m.msg_iovlen = 1;
        m.msg_control = cbuf.0.as_mut_ptr().cast();
        m.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&m);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
        loop {
            if libc::sendmsg(chan.as_raw_fd(), &m, 0) >= 0 {
                return Ok(());
            }
            let e = last();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }
}

/// 收到的一条。`bad` 不是 `None` 时这一条不能用：调用方丢掉，`fds` 随之全关。
pub struct Got {
    pub data: Vec<u8>,
    pub fds: Vec<OwnedFd>,
    pub bad: Option<&'static str>,
}

/// 收一条，会等。收到描述符马上设「执行时关闭」（macOS 没有 `MSG_CMSG_CLOEXEC`；`hook` 是测试钩子，
/// 在设之前调，参数是收到的号）。`Ok(None)`：读到 0 字节又没有描述符（对方关了）。
pub fn recv(chan: RawFd, hook: Option<fn(RawFd)>) -> io::Result<Option<Got>> {
    let mut data = vec![0u8; MAX];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    let mut cbuf = Cbuf([0; 64]);
    // SAFETY: 缓冲有效；控制区按 CMSG_* 走，只读内核填的那一段。
    unsafe {
        let mut m: libc::msghdr = std::mem::zeroed();
        m.msg_iov = &mut iov;
        m.msg_iovlen = 1;
        m.msg_control = cbuf.0.as_mut_ptr().cast();
        m.msg_controllen = libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) as _;
        let n = loop {
            let n = libc::recvmsg(chan, &mut m, 0);
            if n >= 0 {
                break n as usize;
            }
            let e = last();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        };
        let mut raw = vec![];
        let mut bad = None;
        let mut c = libc::CMSG_FIRSTHDR(&m);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let p = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..len / size_of::<RawFd>() {
                    raw.push(std::ptr::read_unaligned(p.add(i)));
                }
            } else {
                bad = Some("控制消息不是 SCM_RIGHTS");
            }
            c = libc::CMSG_NXTHDR(&m, c);
        }
        if let Some(h) = hook {
            for &fd in &raw {
                h(fd);
            }
        }
        let mut fds = Vec::with_capacity(raw.len());
        for fd in raw {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                bad = Some("设「执行时关闭」失败");
            }
            fds.push(OwnedFd::from_raw_fd(fd));
        }
        if n == 0 && fds.is_empty() && bad.is_none() && m.msg_flags & libc::MSG_CTRUNC == 0 {
            return Ok(None);
        }
        if m.msg_flags & libc::MSG_TRUNC != 0 {
            bad = Some("消息被截断");
        } else if m.msg_flags & libc::MSG_CTRUNC != 0 {
            bad = Some("描述符被截断");
        } else if bad.is_none() && fds.len() != 1 {
            bad = Some("描述符不是恰好一个");
        }
        data.truncate(n);
        Ok(Some(Got { data, fds, bad }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsFd;

    /// 递一个管道的写端过去、发的这边关掉自己的：收的那边关了，读端就读到结尾。
    fn eof_soon(r: &mut std::io::PipeReader) -> bool {
        // SAFETY: 设非阻塞再读。
        unsafe {
            let fl = libc::fcntl(r.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(r.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        let mut b = [0u8; 16];
        for _ in 0..100 {
            match r.read(&mut b) {
                Ok(0) => return true,
                Ok(_) => return false,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        false
    }

    #[test]
    fn pair_is_cloexec_above_2_and_round_trips() {
        let (h, p) = pair().unwrap();
        for fd in [h.as_raw_fd(), p.as_raw_fd()] {
            assert!(fd > 2);
            assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
            assert!(is_local_dgram(fd));
        }
        let (mut r, w) = std::io::pipe().unwrap();
        send(h.as_fd(), br#"{"t":"reply","id":1,"ok":{}}"#, w.as_fd()).unwrap();
        drop(w);
        let g = recv(p.as_raw_fd(), None).unwrap().unwrap();
        assert!(g.bad.is_none());
        assert_eq!(g.data, br#"{"t":"reply","id":1,"ok":{}}"#);
        assert!(unsafe { libc::fcntl(g.fds[0].as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
        drop(g);
        assert!(eof_soon(&mut r), "收到的描述符没关");
        // 太长的当场失败
        let (_r2, w2) = std::io::pipe().unwrap();
        let e = send(h.as_fd(), &vec![b'x'; MAX + 1], w2.as_fd()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EMSGSIZE));
        // 主程序那头不收：插件往回写失败
        assert!(unsafe { libc::send(p.as_raw_fd(), b"x".as_ptr().cast(), 1, 0) } < 0);
        let (s, _) = (std::fs::File::open("/dev/null").unwrap(), ());
        assert!(!is_local_dgram(s.as_raw_fd()));
    }
}
