//! 量进程用的系统查询：单调时钟、内存、线程数、打开的文件数（F1 的口径）。查不到返回 `None`，不当 0。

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
