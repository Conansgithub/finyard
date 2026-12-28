//! 量进程用的系统查询：单调时钟、内存、线程数、打开的文件数（F1 的口径）、CPU 优先级。查不到返回 `None`，不当 0。

use std::os::unix::process::CommandExt;
use std::process::Command;

/// `CLOCK_MONOTONIC` 的毫秒数，全系统同一个钟，主程序和测试程序能对。
pub fn mono_ms() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts 是有效的输出位置。
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

/// `ri_phys_footprint`，字节。
pub fn footprint(pid: i32) -> Option<u64> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: 按 RUSAGE_INFO_V4 的大小给缓冲。
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut info as *mut _ as *mut libc::rusage_info_t) };
    (r == 0).then_some(info.ri_phys_footprint)
}

pub fn threads(pid: i32) -> Option<i32> {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: 缓冲大小和 size 一致。
    let r = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
    (r == size).then_some(info.pti_threadnum)
}

pub fn fds(pid: i32) -> Option<usize> {
    // 先问要多大，再多给一些，防止两次调用之间又开了文件。
    // SAFETY: 传空缓冲只问大小。
    let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return None;
    }
    let mut buf = vec![0u8; need as usize * 2];
    // SAFETY: 缓冲大小如实给出。
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as i32) };
    (got > 0).then_some(got as usize / libc::PROC_PIDLISTFD_SIZE as usize)
}

/// 外部代理的 nice 值比起它的进程大这么多。
const AGENT_NICE: i32 = 10;

/// `pid` 的 nice 值（-20 到 20，越大排 CPU 时越靠后；0 是自己）。
pub fn nice(pid: i32) -> Option<i32> {
    // -1 也是合法的 nice 值，只能看 errno 认出错：先清掉
    // SAFETY: errno 是这个线程自己的；getpriority 只读。
    let n = unsafe {
        *libc::__error() = 0;
        libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t)
    };
    (std::io::Error::last_os_error().raw_os_error() == Some(0)).then_some(n)
}

/// 让 `cmd` 起来的外部代理排 CPU 时让着主程序：nice 值加 [`AGENT_NICE`]，它以后起的后代都继承。
/// 几个代理一起把 CPU 跑满时，界面线程不用和它们平分。自己这个进程不变。系统不让就照原来的跑，记日志用 [`nice_note`]。
pub fn yield_cpu(cmd: &mut Command) {
    let to = nice(0).unwrap_or(0) + AGENT_NICE;
    // SAFETY: fork 之后、exec 之前只有这一次系统调用。
    unsafe {
        cmd.pre_exec(move || {
            libc::setpriority(libc::PRIO_PROCESS, 0, to);
            Ok(())
        });
    }
}

/// 起来以后写日志用：`pid` 的 nice 值，没降下来的说一声。
pub fn nice_note(pid: i32) -> String {
    match (nice(0), nice(pid)) {
        (Some(me), Some(n)) if n <= me => format!("nice {n}（CPU 优先级没降下来）"),
        (_, Some(n)) => format!("nice {n}"),
        (_, None) => "nice 查不到".into(),
    }
}

fn local_tm(unix_ms: u64) -> Option<libc::tm> {
    let t = (unix_ms / 1000) as libc::time_t;
    // SAFETY: tm 是够大的缓冲，localtime_r 只写它。
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (!unsafe { libc::localtime_r(&t, &mut tm) }.is_null()).then_some(tm)
}

/// 墙上钟的毫秒数（从 1970 年起）在本地是哪一天：(年, 一年里的第几天)。
pub fn local_day(unix_ms: u64) -> (i32, i32) {
    local_tm(unix_ms).map_or((0, 0), |t| (t.tm_year, t.tm_yday))
}

/// 给人看「从几点起」用（E3、C9）：和 `now_unix_ms` 同一天写本地的「时:分」，不是同一天写「月-日 时:分」。
pub fn local_since(unix_ms: u64, now_unix_ms: u64) -> String {
    let Some(tm) = local_tm(unix_ms) else { return String::new() };
    let hm = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
    if local_day(unix_ms) == local_day(now_unix_ms) {
        hm
    } else {
        format!("{:02}-{:02} {hm}", tm.tm_mon + 1, tm.tm_mday)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn queries_on_self() {
        let me = std::process::id() as i32;
        assert!(super::footprint(me).unwrap() > 0);
        assert!(super::threads(me).unwrap() >= 1);
        assert!(super::fds(me).unwrap() >= 3);
        assert!(super::footprint(-5).is_none());
        let a = super::mono_ms();
        assert!(super::mono_ms() >= a);
    }

    /// 真的子进程：它和它起的后代 nice 值都比这边大，这边自己不变。系统不让（要往小里调）也照常起，说得出没降下来。
    #[test]
    fn child_yields_cpu_to_parent() {
        use super::*;
        let me = nice(0).unwrap();
        assert_eq!(nice(std::process::id() as i32), Some(me));
        assert_eq!(nice(-5), None);
        let run = |lower: &dyn Fn(&mut Command)| {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "/bin/ps -o nice= -p $$; /bin/sh -c '/bin/ps -o nice= -p $$; :'; read x"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            lower(&mut c);
            let mut p = c.spawn().unwrap();
            let mut out = std::io::BufRead::lines(std::io::BufReader::new(p.stdout.take().unwrap()));
            let mut num = || out.next().unwrap().unwrap().trim().parse::<i32>().unwrap();
            let seen = [num(), num()];
            let (n, note) = (nice(p.id() as i32).unwrap(), nice_note(p.id() as i32));
            drop(p.stdin.take());
            assert!(p.wait().is_ok());
            assert_eq!(seen, [n, n], "它和它的后代");
            (n, note)
        };
        // 测试自己可能就在 nice 里跑：加到头是 20
        let want = (me + AGENT_NICE).min(20);
        assert_eq!(run(&yield_cpu), (want, format!("nice {want}")));
        assert!(want > me, "测试自己的 nice 已经到头，比不出来");
        assert_eq!(nice(0), Some(me), "自己变了");
        assert_eq!(run(&|_| {}), (me, format!("nice {me}（CPU 优先级没降下来）")));
    }

    #[test]
    fn since_shows_date_when_not_today() {
        let t = 1_800_000_000_000u64;
        let same = super::local_since(t, t);
        assert_eq!((same.len(), &same[2..3]), (5, ":"), "{same}");
        // 隔两天：不管时区、夏令时，一定不是同一天
        for other in [t + 48 * 3_600_000, t - 48 * 3_600_000] {
            let s = super::local_since(t, other);
            assert_eq!(s.len(), 11, "{s}");
            assert_eq!((&s[2..3], &s[5..6], &s[6..]), ("-", " ", same.as_str()), "{s}");
        }
    }
}
