//! 伪终端、起 shell、查进程。照原型 4 `termcore` 的 `spawn_shell` 改。
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// 起来的 shell：主端、进程号（也是它的会话号、组号：子进程里 `setsid` 过）。
pub struct Shell {
    pub master: OwnedFd,
    pub pid: i32,
}

/// 用哪个 shell：`$SHELL`；没有就查账户；还没有用 `/bin/zsh`。
pub fn shell_path() -> PathBuf {
    if let Some(s) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) {
        return s.into();
    }
    // SAFETY: getpwuid 返回静态区里的结构，马上拷出来；只在这个线程里用。
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_shell.is_null() {
            let s = std::ffi::CStr::from_ptr((*pw).pw_shell).to_bytes();
            if !s.is_empty() {
                return PathBuf::from(std::ffi::OsStr::from_bytes(s));
            }
        }
    }
    "/bin/zsh".into()
}

/// 给 shell 的环境变量：继承插件的；去掉 `ORCA_*`、`CLAUDECODE`、`CLAUDE_CODE_*`、`FINYARD_*`；设上终端那几个。
pub fn shell_env() -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            let k = k.to_string_lossy();
            !(k.starts_with("ORCA_") || k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") || k.starts_with("FINYARD_"))
        })
        .collect();
    let has_locale = env.iter().any(|(k, _)| k == "LANG" || k.to_string_lossy().starts_with("LC_"));
    // PWD 是 finyard 自己起来时的目录，不是 shell 的：`spawn` 按它真去的目录再设
    env.retain(|(k, _)| k != "TERM" && k != "COLORTERM" && k != "TERM_PROGRAM" && k != "PWD" && k != "OLDPWD");
    for (k, v) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor"), ("TERM_PROGRAM", "finyard")] {
        env.push((k.into(), v.into()));
    }
    if !has_locale {
        env.push(("LC_CTYPE".into(), "UTF-8".into()));
    }
    env
}

fn cstr(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "带 NUL"))
}

/// 开伪终端、起 shell（`-l`）。`cwd` 是要去的文件夹（不在了就去家目录）。
/// 子进程里：`setsid`、从端设成控制终端、0 1 2 接从端、关掉 3 号以后漏进来的描述符，再 exec。
/// fork 之后、exec 之前只调异步信号安全的函数（参数、环境都在 fork 之前备好）。
pub fn spawn(shell: &Path, cwd: &Path, rows: u16, cols: u16) -> io::Result<Shell> {
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut m, mut s) = (0, 0);
    // SAFETY: openpty 写进两个本地整数；winsize 是本地结构。
    if unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty 刚给的两个描述符，只归这里。
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: 只设「执行时关闭」。
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // 参数、环境、目录在 fork 之前备好
    let prog = cstr(shell.as_os_str().as_bytes())?;
    let name = shell.file_name().map_or(b"sh".to_vec(), |n| n.as_bytes().to_vec());
    let argv0 = cstr(&name)?;
    let dash_l = cstr(b"-l")?;
    let argv = [argv0.as_ptr(), dash_l.as_ptr(), std::ptr::null()];
    let mut envs: Vec<CString> = vec![];
    // shell 起来时认 PWD（指到同一个目录才认）：`pwd` 出的是这里写的样子（/tmp），不是真实路径（/private/tmp）
    for (k, v) in shell_env().into_iter().chain([("PWD".into(), cwd.as_os_str().to_owned())]) {
        let mut kv = k.as_bytes().to_vec();
        kv.push(b'=');
        kv.extend_from_slice(v.as_bytes());
        envs.push(cstr(&kv)?);
    }
    let mut envp: Vec<*const libc::c_char> = envs.iter().map(|e| e.as_ptr()).collect();
    envp.push(std::ptr::null());
    let dir = cstr(cwd.as_os_str().as_bytes())?;
    let home = std::env::var_os("HOME").map(|h| cstr(h.as_bytes())).transpose()?;
    // 子进程 exec 失败时经这条管道把 errno 交回来（带「执行时关闭」：exec 成功就自己关了）
    let mut p = [0; 2];
    // SAFETY: pipe 写进本地数组。
    if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 刚建的管道两头，只归这里。
    let (err_r, err_w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
    for fd in [err_r.as_raw_fd(), err_w.as_raw_fd()] {
        // SAFETY: 只设「执行时关闭」。
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let (sfd, wfd) = (slave.as_raw_fd(), err_w.as_raw_fd());
    // SAFETY: fork 以后子进程里只调异步信号安全的系统调用（setsid、ioctl、dup2、close、chdir、fcntl、execve、write、_exit），
    // 用到的内存都在 fork 之前备好。
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: 见上。
        unsafe {
            let fail = |w: RawFd| -> ! {
                let e = *libc::__error();
                libc::write(w, (&e as *const i32).cast(), 4);
                libc::_exit(127);
            };
            if libc::setsid() < 0 {
                fail(wfd);
            }
            if libc::ioctl(sfd, libc::TIOCSCTTY as _, 0) < 0 {
                fail(wfd);
            }
            for t in 0..3 {
                if libc::dup2(sfd, t) < 0 {
                    fail(wfd);
                }
            }
            if libc::chdir(dir.as_ptr()) != 0 {
                // 刚被删了：去家目录
                if let Some(h) = &home {
                    libc::chdir(h.as_ptr());
                }
            }
            // 3 号以后的：报错的那一头挪到 3 号（带「执行时关闭」），别的全关（V1 的空当）
            if libc::dup2(wfd, 3) < 0 {
                fail(wfd);
            }
            libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC);
            close_from(4);
            libc::execve(prog.as_ptr(), argv.as_ptr(), envp.as_ptr());
            fail(3);
        }
    }
    drop(slave);
    drop(err_w);
    // exec 成功：管道读到结尾；失败：读到 errno
    let mut e = [0u8; 4];
    // SAFETY: 读进本地数组。
    let n = loop {
        let n = unsafe { libc::read(err_r.as_raw_fd(), e.as_mut_ptr().cast(), 4) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break n;
    };
    if n == 4 {
        let mut st = 0;
        // SAFETY: 收掉刚才失败的孩子。
        unsafe { libc::waitpid(pid, &mut st, 0) };
        return Err(io::Error::from_raw_os_error(i32::from_ne_bytes(e)));
    }
    // SAFETY: 主端设成不等的读写。
    unsafe {
        let fl = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(master.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    Ok(Shell { master, pid })
}

/// 子进程里关掉 `from` 号以后的全部描述符（异步信号安全：只用 getdtablesize、close）。
unsafe fn close_from(from: RawFd) {
    // SAFETY: 调用方在 fork 之后的子进程里。
    unsafe {
        let max = libc::getdtablesize().max(256);
        for fd in from..max {
            libc::close(fd);
        }
    }
}

pub fn set_size(master: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: 主端还开着；winsize 是本地结构。
    unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &ws) };
}

/// 终端前台的进程组；查失败（或测试钩子让它失败）是 `None`。
pub fn foreground(master: RawFd) -> Option<i32> {
    if cfg!(feature = "testhooks") && std::env::var_os("FINYARD_TERM_TEST_PGRP_FAIL").is_some() {
        return None;
    }
    // SAFETY: 只查。
    let g = unsafe { libc::tcgetpgrp(master) };
    (g > 0).then_some(g)
}

/// 组 `g` 里的进程号（`proc_listpids` 按组）。
pub fn group_members(g: i32) -> Vec<i32> {
    const PROC_PGRP_ONLY: u32 = 2;
    let mut buf = vec![0i32; 512];
    // SAFETY: 缓冲按字节数给。
    let n = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, g as u32, buf.as_mut_ptr().cast(), (buf.len() * 4) as i32) };
    if n <= 0 {
        return vec![];
    }
    buf.truncate(n as usize / 4);
    buf.retain(|p| *p > 0);
    buf
}

/// 进程的会话号；查不到是 `None`。
pub fn session_of(pid: i32) -> Option<i32> {
    // SAFETY: 只查。
    let s = unsafe { libc::getsid(pid) };
    (s >= 0).then_some(s)
}

/// 进程的程序名（`proc_name`）。
pub fn name_of(pid: i32) -> Option<String> {
    let mut b = [0u8; 256];
    // SAFETY: 缓冲按字节数给。
    let n = unsafe { libc::proc_name(pid, b.as_mut_ptr().cast(), b.len() as u32) };
    if n > 0 {
        return Some(String::from_utf8_lossy(&b[..n as usize]).into_owned());
    }
    // 别的用户的进程（`top` 是 setuid root）proc_name 读不到；短信息谁的都能读（16 字以内）
    let mut s: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as i32;
    // SAFETY: 结构按大小给。
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO, 0, (&mut s as *mut libc::proc_bsdshortinfo).cast(), size) };
    if n != size {
        return None;
    }
    // 不满 16 字时以 NUL 结尾，满了就是整个数组
    let c: Vec<u8> = s.pbsi_comm.iter().take_while(|&&x| x != 0).map(|&x| x as u8).collect();
    (!c.is_empty()).then(|| String::from_utf8_lossy(&c).into_owned())
}

/// 进程的当前文件夹（`proc_pidinfo` 的 `PROC_PIDVNODEPATHINFO`）。
pub fn cwd_of(pid: i32) -> Option<PathBuf> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: 结构按大小给。
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&mut info as *mut libc::proc_vnodepathinfo).cast(), size) };
    if n != size {
        return None;
    }
    // SAFETY: vip_path 是以 NUL 结尾的定长数组。
    let p = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
    let b = p.to_bytes();
    (!b.is_empty()).then(|| user_path(PathBuf::from(std::ffi::OsStr::from_bytes(b))))
}

/// 系统查到的是真实路径。macOS 的 /tmp、/var、/etc 是指到 /private 下的符号链接，用户看到、打的是 /tmp/x：
/// 去掉 /private 以后还指到同一个地方，就用短的。
// shortcut: 只认 /private 这一种；用户自己做的符号链接（比如 ~/code 指到别的盘）恢复出来是真实路径。要全对得读 shell 报的 OSC 7（vte 不解析，得自己扫）
fn user_path(p: PathBuf) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("/private") {
        let short = Path::new("/").join(rest);
        if short.canonicalize().is_ok_and(|c| c == p) {
            return short;
        }
    }
    p
}

/// 不等地查孩子退了没有：退了返回状态。
pub fn try_wait(pid: i32) -> Option<i32> {
    let mut st = 0;
    // SAFETY: 只收自己的孩子。
    let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
    (r == pid).then_some(st)
}

/// 退出状态写成人看的：「退出码 N」或「被信号 N 结束」。
pub fn describe(st: i32) -> String {
    if libc::WIFEXITED(st) {
        format!("退出码 {}", libc::WEXITSTATUS(st))
    } else if libc::WIFSIGNALED(st) {
        format!("被信号 {} 结束", libc::WTERMSIG(st))
    } else {
        format!("状态 {st}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(fd: RawFd, until: &str, ms: u64) -> String {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let mut out = vec![];
        while std::time::Instant::now() < end {
            let mut b = [0u8; 4096];
            // SAFETY: 读进本地数组。
            let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) };
            if n > 0 {
                out.extend_from_slice(&b[..n as usize]);
                if String::from_utf8_lossy(&out).contains(until) {
                    break;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// 父进程里不带「执行时关闭」的描述符，shell 里看不到（Z1「怎么测」单元测试）。
    #[test]
    fn leaked_fd_not_in_shell() {
        let f = std::fs::File::open("/dev/null").unwrap();
        let raw = f.as_raw_fd();
        // SAFETY: 去掉「执行时关闭」，模拟别的线程刚开、还没来得及设的描述符。
        unsafe { libc::fcntl(raw, libc::F_SETFD, 0) };
        let sh = spawn(Path::new("/bin/sh"), Path::new("/"), 24, 80).unwrap();
        let cmd = format!("ls /dev/fd/{raw} >/dev/null 2>&1 && echo FD_YES || echo FD_NO; exit\n");
        // SAFETY: 写进主端。
        unsafe { libc::write(sh.master.as_raw_fd(), cmd.as_ptr().cast(), cmd.len()) };
        let out = read_all(sh.master.as_raw_fd(), "FD_", 3000);
        assert!(out.contains("FD_NO"), "{out}");
        let _ = try_wait(sh.pid);
    }

    /// `$SHELL` 指向不存在的程序：报错，不当成功。
    #[test]
    fn missing_shell_is_error() {
        let r = spawn(Path::new("/nonexistent/shell"), Path::new("/"), 24, 80);
        assert!(r.is_err());
    }

    #[test]
    fn name_of_other_users_process() {
        // 1 号是 root 的 launchd：proc_name 读不到时走短信息
        assert_eq!(name_of(1).as_deref(), Some("launchd"));
        assert!(name_of(std::process::id() as i32).is_some());
    }

    #[test]
    fn private_paths_shown_short() {
        let t = PathBuf::from("/private/tmp");
        assert_eq!(user_path(t), PathBuf::from("/tmp"));
        assert_eq!(user_path(PathBuf::from("/private/var/db")), PathBuf::from("/var/db"));
        // 不是 /private 下的、去掉以后指到别处的：不动
        assert_eq!(user_path(PathBuf::from("/usr/bin")), PathBuf::from("/usr/bin"));
        assert_eq!(user_path(PathBuf::from("/private")), PathBuf::from("/private"));
    }

    #[test]
    fn env_is_cleaned() {
        // SAFETY: 测试线程里设环境变量，只这一项测试看。
        unsafe { std::env::set_var("FINYARD_SECRET_X", "1") };
        let e = shell_env();
        assert!(!e.iter().any(|(k, _)| k == "FINYARD_SECRET_X"));
        assert!(e.iter().any(|(k, v)| k == "TERM" && v == "xterm-256color"));
        assert!(e.iter().any(|(k, v)| k == "TERM_PROGRAM" && v == "finyard"));
    }
}
