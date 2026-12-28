//! 跑一个外部命令等它完：有时限、输出有上限。`host.worktree` 调 `git`、外部记忆挂载口调钩子都用它。

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 命令自己退了以后，再等它的输出管道读到头多久。还没到头就是它留下的子进程拿着管道：整组杀掉，不陪着等。
const DRAIN: Duration = Duration::from_secs(1);

pub(crate) enum RunError {
    /// 起不来
    Spawn(std::io::Error),
    /// 到点没完，已经连它的子进程一起杀掉
    Timeout,
    /// 等它时出错
    Wait(std::io::Error),
}

pub(crate) struct Output {
    pub status: ExitStatus,
    /// 最多 `out_max + 1` 字节：比 `out_max` 长就是超了
    pub stdout: Vec<u8>,
    /// 最多 8 KiB
    pub stderr: Vec<u8>,
}

/// 一个输出管道，另开线程读到头：只留前面 `max + 1` 字节，多的读了丢掉，子进程不会因为管道满了卡住。
struct Pipe {
    buf: Arc<Mutex<Vec<u8>>>,
    /// 那一头断开就是读到头了
    eof: Receiver<()>,
}

impl Pipe {
    fn read(r: Option<impl Read + Send + 'static>, max: usize) -> Pipe {
        let (tx, eof) = channel();
        let buf = Arc::new(Mutex::new(vec![]));
        let kept = buf.clone();
        std::thread::spawn(move || {
            let _tx = tx;
            let Some(mut r) = r else { return };
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        let mut b = kept.lock().unwrap_or_else(|e| e.into_inner());
                        let room = (max + 1).saturating_sub(b.len());
                        b.extend_from_slice(&chunk[..n.min(room)]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Pipe { buf, eof }
    }

    /// 到 `end` 以前读到头了没有。
    fn done_by(&self, end: Instant) -> bool {
        self.eof.recv_timeout(end.saturating_duration_since(Instant::now())) == Err(RecvTimeoutError::Disconnected)
    }

    fn take(self) -> Vec<u8> {
        std::mem::take(&mut *self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// 子进程退了没有。只看，不收尸：收了以后它的号可能马上给别人用，再按组号发信号就会打错。
fn exited(pid: i32) -> std::io::Result<bool> {
    // SAFETY: siginfo_t 全是整数和指针，全零合法；指针有效；带了 WNOHANG，不会停住。
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut si, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(si.si_pid == pid)
}

/// 跑 `c`，把 `input` 写进它的标准输入（没有就给 `/dev/null`），等它退出。
///
/// 它自己一个进程组，`git` 的钩子、过滤器这类它再起的子进程都在里面：
/// - 到 `timeout` 还没退出：整组杀掉，回 [`RunError::Timeout`]；
/// - 它退了、组里还有子进程拿着输出管道不放（[`DRAIN`] 以后还没读到头）：整组杀掉，照常回它的结果。
///   输出已经改到别处去的后台进程不碍事，不动它。
///
/// 自己另开会话（`setsid`）离开这一组的收不到，但是也不等它：到点照回，只是读它那个管道的线程要到它退了才收。
pub(crate) fn run(mut c: Command, input: Option<Vec<u8>>, timeout: Duration, out_max: usize) -> Result<Output, RunError> {
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = c.spawn().map_err(RunError::Spawn)?;
    let pid = child.id() as i32;
    let out = Pipe::read(child.stdout.take(), out_max);
    let err = Pipe::read(child.stderr.take(), 8 * 1024);
    // 写标准输入也另开线程：对方不读时不卡住这里的计时
    if let (Some(mut w), Some(data)) = (child.stdin.take(), input) {
        std::thread::spawn(move || {
            let _ = w.write_all(&data);
        });
    }
    let end = Instant::now() + timeout;
    let done = loop {
        match exited(pid) {
            Ok(false) if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
            r => break r,
        }
    };
    let drained = || {
        let end = Instant::now() + DRAIN;
        out.done_by(end) && err.done_by(end)
    };
    // 整组杀都在收尸（`wait`）以前：这时组号一定还是它的
    if !matches!(done, Ok(true)) || !drained() {
        crate::reap::sigpg(pid, libc::SIGKILL);
    }
    let status = child.wait().map_err(RunError::Wait)?;
    if !done.map_err(RunError::Wait)? {
        return Err(RunError::Timeout);
    }
    // 刚才整组杀了的，把已经写进管道的读完；早就读到头的当场回来
    drained();
    Ok(Output {
        status,
        stdout: out.take(),
        stderr: err.take(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reap::{Look, look};

    fn sh(script: &str, timeout: Duration, out_max: usize) -> (Result<Output, RunError>, Duration) {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        let t0 = Instant::now();
        let r = run(c, None, timeout, out_max);
        (r, t0.elapsed())
    }

    fn text(r: Result<Output, RunError>) -> String {
        match r {
            Ok(o) => {
                assert!(o.status.success());
                String::from_utf8(o.stdout).unwrap()
            }
            Err(_) => panic!("没跑成"),
        }
    }

    /// 2 秒以内没了（被收养以后由系统收尸，要一点时间）。
    fn gone(pid: i32) -> bool {
        (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            look(pid) == Look::Gone
        })
    }

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn plain_input_and_cap() {
        let mut c = Command::new("/bin/cat");
        let r = run(c, Some("一行\n".into()), LONG, 100);
        assert_eq!(text(r), "一行\n");
        // 超了的只留 out_max + 1 字节，多的读掉，不卡住
        assert_eq!(text(sh("head -c 1000000 /dev/zero | tr '\\0' a", LONG, 10).0), "a".repeat(11));
        c = Command::new("/nonexistent-finyard/x");
        assert!(matches!(run(c, None, LONG, 10), Err(RunError::Spawn(_))));
        let r = sh("echo no >&2; exit 3", LONG, 10).0.ok().unwrap();
        assert_eq!((r.status.code(), r.stderr.as_slice()), (Some(3), b"no\n".as_slice()));
    }

    /// 超时：不只杀它自己，它起的子进程（拿着输出管道的）也一起没了。
    #[test]
    fn timeout_kills_the_whole_group() {
        let f = std::env::temp_dir().join(format!("fy-cmd-{}", std::process::id()));
        let (r, took) = sh(&format!("sleep 300 & echo $! > '{}'; wait", f.display()), Duration::from_millis(500), 100);
        assert!(matches!(r, Err(RunError::Timeout)) && took < Duration::from_secs(5), "{took:?}");
        let kid: i32 = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
        assert!(gone(kid), "子进程 {kid} 还在");
        std::fs::remove_file(&f).unwrap();
    }

    /// 命令自己退了，留下的子进程拿着输出管道：不陪它等，结果照回，子进程收掉。
    #[test]
    fn leftover_child_holding_the_pipe_does_not_block() {
        let (r, took) = sh("sleep 300 & echo $!", LONG, 100);
        let kid: i32 = text(r).trim().parse().unwrap();
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(gone(kid), "子进程 {kid} 还在");
    }

    /// 输出改到别处去的后台进程不碍事：当场回，不动它。
    #[test]
    fn detached_background_child_is_left_alone() {
        let (r, took) = sh("sleep 300 >/dev/null 2>&1 & echo $!", LONG, 100);
        let kid: i32 = text(r).trim().parse().unwrap();
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(matches!(look(kid), Look::Found(_)), "不该动它");
        crate::reap::sig(kid, libc::SIGKILL);
        assert!(gone(kid));
    }

    /// 离开了这一组（`setsid`）又拿着管道的：收不到它，但是也不会一直等。
    #[test]
    fn escaped_child_holding_the_pipe_does_not_block() {
        let (r, took) = sh(
            "/usr/bin/perl -e 'use POSIX; $|=1; setsid(); print \"$$\\n\"; sleep 300' & sleep 1; echo done",
            LONG,
            100,
        );
        let out = text(r);
        assert!(took < Duration::from_secs(15) && out.ends_with("done\n"), "{took:?} {out:?}");
        let kid: i32 = out.lines().next().unwrap().parse().unwrap();
        crate::reap::sig(kid, libc::SIGKILL);
        assert!(gone(kid));
    }
}
