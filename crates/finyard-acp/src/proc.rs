//! 起外部代理要的零碎：登录 shell 的 `PATH`、找可执行文件、去掉的环境变量、记后代、收掉一棵树、现在在哪个分支。
//! 发信号、核对身份、先冻后杀都用 `finyard-core` 的 `reap`，不另写一份。
use finyard_core::reap::{self, Ident, Look};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 登录 shell 的输出最多留这么多。
const PATH_OUT_MAX: usize = 1 << 20;

/// 起子进程、建管道都在这里面做，一次一个。建好管道到标上「不传给子进程」之间有个空当（macOS 没有一步做完的办法），
/// 这时别的线程起的子进程会把管道那头带走：这边关了，对面也读不到头。代理的停、守护都靠读到头。
pub fn alone<T>(f: impl FnOnce() -> T) -> T {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// 问一次登录 shell 的 `PATH`：`$SHELL -l -i -c 'printf …'`，标准输入接 `/dev/null`，最多等 `wait`。
/// 拿不到返回 `None`（调用方用自己的 `PATH`）。`cancel` 变真就马上不问了（插件收到 `bye`）。
/// 读管道也算在 `wait` 里：shell 的后台命令拿着标准输出不关，也不会一直等。
/// 返回之前收掉这一组：shell 自己、它在同一组里起的后台命令。
pub fn login_path_with(shell: &Path, wait: Duration, cancel: &AtomicBool) -> Option<String> {
    const MARK: &str = "__FINYARD_PATH__";
    let mut cmd = Command::new(shell);
    cmd.args(["-l", "-i", "-c", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // 自己一组：收的时候连它起的一起收
        .process_group(0);
    let mut child = alone(|| cmd.spawn()).ok()?;
    let pid = child.id() as i32;
    let mut out = child.stdout.take()?;
    let end = Instant::now() + wait;
    let mut buf: Vec<u8> = vec![];
    let mut got = None;
    while !cancel.load(Ordering::SeqCst) && Instant::now() < end {
        let mut pfd = libc::pollfd {
            fd: out.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: 一个有效的 pollfd。
        if unsafe { libc::poll(&mut pfd, 1, 20) } <= 0 {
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
    // 拿到了，shell 一般马上退：最多再等到截止，每 20 毫秒看一次取消。到点了或者取消了，不等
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

/// 在 `path` 里找 `name`。相对的目录按插件现在的目录算，返回绝对路径：
/// 起代理时会换到会话的文件夹，相对路径会指到别处。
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

pub fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 起外部代理时去掉的环境变量：别的宿主、本程序、外层 Claude Code 留下的，会让代理以为自己跑在它们里面。
pub fn dropped_env(k: &str) -> bool {
    k.starts_with("ORCA_") || k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") || k.starts_with("FINYARD_")
}

/// 一层层找 `root` 的后代，核对启动时间不早于父进程。`root` 是组长的，还在它那一组里的也算：
/// 父进程先退了，按父子就找不到。最多找半秒。
/// 每展开一个父进程，列完孩子再核对一次它的身份：中途退了、进程号被别人占了，就不认它列出来的孩子。
/// 第二个返回值：有没有没找全。
pub fn descendants(root: &Ident) -> (Vec<Ident>, bool) {
    let mut out: Vec<Ident> = vec![];
    let mut todo = vec![*root];
    let mut partial = false;
    let deadline = Some(Instant::now() + Duration::from_millis(500));
    match reap::pgrp_members(root.pid, deadline) {
        // 退了、还没回收的查不到身份，组还是它的。进程号换了人才不认
        Ok(v) if !matches!(reap::look(root.pid), Look::Found(now) if now.start_us != root.start_us) => {
            for p in v.into_iter().filter(|p| *p != root.pid) {
                if let Look::Found(id) = reap::look(p)
                    && id.pgid == root.pid
                    && id.start_us >= root.start_us
                {
                    out.push(id);
                    todo.push(id);
                }
            }
        }
        Ok(_) => {}
        Err(_) => partial = true,
    }
    while let Some(p) = todo.pop() {
        let Ok(kids) = reap::children(p.pid, deadline) else {
            partial = true;
            continue;
        };
        if !same(&p) {
            continue;
        }
        for c in kids {
            if let Look::Found(id) = reap::look(c)
                && id.ppid == p.pid
                && id.start_us >= p.start_us
                && !out.iter().any(|o| o.pid == id.pid)
            {
                out.push(id);
                todo.push(id);
            }
        }
    }
    (out, partial)
}

/// 这个进程号现在还是不是原来那个进程。
pub fn same(id: &Ident) -> bool {
    matches!(reap::look(id.pid), Look::Found(now) if now.start_us == id.start_us)
}

/// 收掉这些根和它们的后代：先冻后杀，最多扫到 `end`。
pub fn reap_trees(roots: &[Ident], end: Instant) -> reap::Report {
    reap::reap_all(roots, end)
}

/// 这个文件夹现在在哪个 git 分支。只读 `HEAD` 文件，不起 `git`。不在仓库里、游离状态、读不懂都是 `None`。
pub fn branch_of(cwd: &Path) -> Option<String> {
    let small = |p: &Path| -> Option<String> {
        let mut s = String::new();
        std::fs::File::open(p).ok()?.take(4096).read_to_string(&mut s).ok()?;
        Some(s)
    };
    let dot = cwd.ancestors().map(|d| d.join(".git")).find(|p| p.exists())?;
    // 工作区里的 .git 是一个文件，写着真正的目录在哪
    let dir = if dot.is_dir() {
        dot
    } else {
        dot.parent()?.join(small(&dot)?.strip_prefix("gitdir:")?.trim())
    };
    let head = small(&dir.join("HEAD"))?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|b| !b.is_empty() && b.len() <= 256 && !b.chars().any(char::is_control))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fya-proc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn finds_sh_and_drops_host_env() {
        assert!(find_in_path("sh", "/nope:/bin").is_some());
        assert!(find_in_path("no-such-thing-fy", "/bin:/usr/bin").is_none());
        for k in ["ORCA_A", "FINYARD_DATA_DIR", "FINYARD_COORD_TOKEN", "CLAUDECODE", "CLAUDE_CODE_X"] {
            assert!(dropped_env(k), "{k}");
        }
        for k in ["PATH", "HOME", "CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY"] {
            assert!(!dropped_env(k), "{k}");
        }
    }

    /// `PATH` 里相对的目录，找到的也是绝对路径。
    #[test]
    fn relative_path_entry_is_made_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let d = tmp("rel");
        let exe = d.join("fya-rel-x");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        let got = find_in_path("fya-rel-x", &format!("{up}{}", d.strip_prefix("/").unwrap().display())).unwrap();
        assert!(got.is_absolute(), "{}", got.display());
        assert_eq!(got.canonicalize().unwrap(), exe);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 登录 shell：两个记号之间的才是 `PATH`；启动脚本自己打印的字不混进来；挂住的到点就不等。
    #[test]
    fn login_path_is_read_between_marks() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("login");
        let sh = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let ok = sh("ok", "echo 欢迎; PATH=/a/bin:/b/bin; eval \"$4\"");
        let no = AtomicBool::new(false);
        assert_eq!(login_path_with(&ok, Duration::from_secs(5), &no).as_deref(), Some("/a/bin:/b/bin"));
        let hang = sh("hang", "/bin/sleep 30");
        let t = Instant::now();
        assert_eq!(login_path_with(&hang, Duration::from_millis(200), &no), None);
        assert_eq!(login_path_with(&hang, Duration::from_secs(30), &AtomicBool::new(true)), None);
        assert!(t.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `setsid` 出去的后代按父子关系也找得到、收得掉；父进程的进程号被别人占了时不认它的孩子。
    #[test]
    fn tree_is_reaped_with_setsid_child() {
        let mut c = Command::new("/bin/sh")
            .args(["-c", "/usr/bin/perl -e 'use POSIX; setsid(); sleep 30' & wait"])
            .spawn()
            .unwrap();
        let t = Instant::now();
        let root = loop {
            if let Look::Found(id) = reap::look(c.id() as i32)
                && !descendants(&id).0.is_empty()
            {
                break id;
            }
            assert!(t.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(20));
        };
        let older = Ident {
            start_us: root.start_us - 1_000_000,
            ..root
        };
        assert!(descendants(&older).0.is_empty(), "不认别人的孩子");
        let kids = descendants(&root).0;
        let rep = reap_trees(&[root], Instant::now() + Duration::from_secs(1));
        assert!(rep.killed >= 2, "{}", rep.line());
        c.wait().unwrap();
        let t = Instant::now();
        while kids.iter().any(same) {
            assert!(t.elapsed() < Duration::from_secs(2), "后代还在");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn branch_from_repo_and_linked_worktree() {
        let d = tmp("branch");
        std::fs::create_dir_all(d.join("repo/.git/worktrees/w")).unwrap();
        std::fs::create_dir_all(d.join("repo/src")).unwrap();
        std::fs::create_dir_all(d.join("w/sub")).unwrap();
        std::fs::write(d.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(d.join("repo/.git/worktrees/w/HEAD"), "ref: refs/heads/task/a\n").unwrap();
        std::fs::write(d.join("w/.git"), "gitdir: ../repo/.git/worktrees/w\n").unwrap();
        assert_eq!(branch_of(&d.join("repo/src")).as_deref(), Some("main"));
        assert_eq!(branch_of(&d.join("w/sub")).as_deref(), Some("task/a"));
        std::fs::write(d.join("repo/.git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(branch_of(&d.join("repo")), None, "游离状态没有分支");
        let _ = std::fs::remove_dir_all(&d);
    }
}
