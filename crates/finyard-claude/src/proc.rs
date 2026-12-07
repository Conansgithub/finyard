//! 起 `claude` 要的零碎（Q6）：登录 shell 的 `PATH`、找可执行文件、去掉的环境变量、记后代、收掉一棵树。
//! 发信号、核对身份、先冻后杀都用 `finyard-core` 的 `reap`，不另写一份。
use finyard_core::reap::{self, Ident, Look};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 问一次登录 shell 的 `PATH`：`$SHELL -l -i -c 'printf ...'`，标准输入接 `/dev/null`，最多等 `wait`。
/// 拿不到返回 `None`（调用方用自己的 `PATH`）。
pub fn login_path(wait: Duration) -> Option<String> {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty())?;
    login_path_with(Path::new(&shell), wait, &AtomicBool::new(false))
}

/// 登录 shell 的输出最多留这么多。
const PATH_OUT_MAX: usize = 1 << 20;

/// 同上，`cancel` 变真就马上不问了（插件收到 `bye`）。
/// 读管道也算在 `wait` 里：shell 的后台命令拿着标准输出不关，也不会一直等。
/// 返回之前收掉这一组：shell 自己、它在同一组里起的后台命令（审查 p3 第 6、12 条，p2 第 18 条）。
pub fn login_path_with(shell: &Path, wait: Duration, cancel: &AtomicBool) -> Option<String> {
    const MARK: &str = "__FINYARD_PATH__";
    let mut child = Command::new(shell)
        .args(["-l", "-i", "-c", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // 自己一组：收的时候连它起的一起收
        .process_group(0)
        .spawn()
        .ok()?;
    let pid = child.id() as i32;
    let mut out = child.stdout.take()?;
    let end = Instant::now() + wait;
    let mut buf: Vec<u8> = vec![];
    let mut got = None;
    loop {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= end {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: out.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: 一个有效的 pollfd。
        let r = unsafe { libc::poll(&mut pfd, 1, 20) };
        if r <= 0 {
            continue;
        }
        let mut chunk = [0u8; 8192];
        match out.read(&mut chunk) {
            Ok(0) => break,
            Ok(k) => buf.extend_from_slice(&chunk[..k]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        let s = String::from_utf8_lossy(&buf);
        match s.find(MARK) {
            Some(a) => {
                let a = a + MARK.len();
                if let Some(b) = s[a..].find(MARK) {
                    got = Some(s[a..a + b].to_string());
                    break;
                }
                if buf.len() > PATH_OUT_MAX {
                    break;
                }
            }
            // 启动脚本输出很多：只留末尾一点，够认出记号
            None if buf.len() > PATH_OUT_MAX => {
                buf.drain(..buf.len() - MARK.len());
            }
            None => {}
        }
    }
    drop(out);
    // 拿到了，shell 一般马上退：最多再等到截止，每 20 毫秒看一次取消（审查 r2 q2 第 7 条、q3 第 1 条）。
    // 到点了或者取消了，不等
    if got.is_some() {
        while !cancel.load(Ordering::SeqCst) && Instant::now() < end {
            if reap::exited_by(pid, (Instant::now() + Duration::from_millis(20)).min(end)) {
                break;
            }
        }
    }
    // 还没回收，组号就是它的进程号，不会被别人占：整组收掉，后台命令一起
    reap::sigpg(pid, libc::SIGKILL);
    let _ = child.wait();
    got.filter(|p| !p.is_empty())
}

use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};

/// 在 `path` 里找 `name`。相对的目录按插件现在的目录算，返回绝对路径：
/// 起 claude 时会换到对话的文件夹，相对路径会指到别处（审查 p3 第 17 条）。
pub fn find_in_path(name: &str, path: &str) -> Option<PathBuf> {
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| absolute(&Path::new(d).join(name)))
        .find(|p| is_exec(p))
}

/// 相对路径按插件现在的目录变成绝对的。
pub fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    std::env::current_dir().map_or_else(|_| p.to_path_buf(), |d| d.join(p))
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 起 `claude` 时去掉的环境变量。
pub fn dropped_env(k: &str) -> bool {
    k.starts_with("ORCA_") || k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") || k.starts_with("FINYARD_")
}

/// 记下的后代，和找的时候有没有出岔子。
pub struct Desc {
    pub ids: Vec<Ident>,
    /// 列进程失败、或者到了截止没找完（审查 p3 第 16 条）
    pub incomplete: Option<String>,
}

/// 一层层找 `pid` 的后代，核对启动时间不早于父进程。
/// 每展开一个父进程，列完孩子再核对一次它的身份：中途退了、进程号被别人占了，就不认它列出来的孩子（审查 p3 第 7 条）。
pub fn descendants(root: &Ident) -> Desc {
    let mut out = vec![];
    let mut todo = vec![*root];
    let mut incomplete = None;
    let deadline = Some(Instant::now() + Duration::from_millis(500));
    while let Some(p) = todo.pop() {
        let kids = match reap::children(p.pid, deadline) {
            Ok(k) => k,
            Err(e) => {
                incomplete = Some(format!("列进程 {} 的孩子失败：{e:?}", p.pid));
                continue;
            }
        };
        if !matches!(reap::look(p.pid), Look::Found(now) if now.start_us == p.start_us) {
            continue;
        }
        for c in kids {
            if let Look::Found(id) = reap::look(c)
                && id.ppid == p.pid
                && id.start_us >= p.start_us
                && !out.iter().any(|o: &Ident| o.pid == id.pid)
            {
                out.push(id);
                todo.push(id);
            }
        }
    }
    Desc { ids: out, incomplete }
}

/// `claude` 退了以后：记下的后代还活着、身份对得上的，`SIGKILL`。返回（杀了几个，发信号失败的说明）。
pub fn kill_leftovers(saved: &[Ident]) -> (usize, Vec<String>) {
    let mut killed = 0;
    let mut failed = vec![];
    for id in saved {
        match reap::sig_checked(id, libc::SIGKILL) {
            reap::Sent::Ok => killed += 1,
            reap::Sent::NoSuch => {}
            r => failed.push(format!("{}：{r:?}", id.pid)),
        }
    }
    (killed, failed)
}

/// 收掉 `claude` 的一棵树：先冻后杀，照 D5，根是这一个 `claude`（`reap_all` 也按父子找后代）。
pub fn reap_tree(root: &Ident) -> reap::Report {
    reap::reap_all(&[*root], Instant::now() + Duration::from_secs(1))
}

/// 新的 uuid（第 4 版，随机）。
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    // SAFETY: 缓冲有效，长度如实给出。
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape() {
        let u = uuid4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert_ne!(u, uuid4());
    }

    #[test]
    fn finds_sh() {
        assert!(find_in_path("sh", "/nope:/bin").is_some());
        assert!(find_in_path("no-such-thing-fy", "/bin:/usr/bin").is_none());
        assert!(dropped_env("CLAUDE_CODE_X") && dropped_env("ORCA_A") && dropped_env("FINYARD_DATA_DIR") && !dropped_env("PATH"));
    }

    /// 审查 p3 第 7 条：父进程的进程号被别的进程占了（这里用启动时间对不上的身份来演），不认它列出来的孩子。
    #[test]
    fn descendants_skip_reused_parent() {
        let mut c = Command::new("/bin/sh").args(["-c", "/bin/sleep 30 & wait"]).spawn().unwrap();
        let t = Instant::now();
        let real = loop {
            if let Look::Found(id) = reap::look(c.id() as i32)
                && !descendants(&id).ids.is_empty()
            {
                break id;
            }
            assert!(t.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(20));
        };
        let kids = descendants(&real).ids;
        // 同一个进程号、更早的启动时间：像是原来那个父进程退了，进程号给了现在这个 sh
        let old = Ident {
            start_us: real.start_us - 1_000_000,
            ..real
        };
        assert!(descendants(&old).ids.is_empty(), "不认别人的孩子");
        let rep = reap_tree(&real);
        assert!(rep.killed >= 2, "{}", rep.line());
        c.wait().unwrap();
        for k in kids {
            let t = Instant::now();
            while matches!(reap::look(k.pid), Look::Found(x) if x.start_us == k.start_us) {
                assert!(t.elapsed() < Duration::from_secs(2));
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// 审查 p3 第 17 条：PATH 里相对的目录，找到的也是绝对路径。
    #[test]
    fn relative_path_entry_is_made_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let d = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-rel-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("fyc-rel-x");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // 从现在的目录走到 d 的相对路径
        let up = "../".repeat(cwd.components().count() - 1);
        let rel = format!("{up}{}", d.strip_prefix("/").unwrap().display());
        let got = find_in_path("fyc-rel-x", &rel).unwrap();
        assert!(got.is_absolute(), "{}", got.display());
        assert_eq!(got.canonicalize().unwrap(), exe);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tree_is_reaped_with_setsid_child() {
        // sh 起一个 setsid 的 sleep：按进程组找不到，按父子找得到
        let mut c = Command::new("/bin/sh")
            .args(["-c", "/usr/bin/perl -e 'use POSIX; setsid(); sleep 30' & wait"])
            .spawn()
            .unwrap();
        let t = Instant::now();
        let root = loop {
            if let Look::Found(id) = reap::look(c.id() as i32)
                && !descendants(&id).ids.is_empty()
            {
                break id;
            }
            assert!(t.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(20));
        };
        let kids = descendants(&root).ids;
        let rep = reap_tree(&root);
        assert!(rep.killed >= 2, "{}", rep.line());
        c.wait().unwrap();
        let t = Instant::now();
        while kids.iter().any(|k| matches!(reap::look(k.pid), Look::Found(x) if x.start_us == k.start_us)) {
            assert!(t.elapsed() < Duration::from_secs(2), "后代还在");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
