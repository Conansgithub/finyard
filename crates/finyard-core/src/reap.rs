//! 进程身份、发信号、先冻后杀（D5）。主程序和看门进程用的是这同一份代码。
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const PROC_PGRP_ONLY: u32 = 2;
const PROC_PPID_ONLY: u32 = 6;

/// 进程身份：进程号 + 启动时间（微秒）。exec 不改启动时间，所以闸门前后是同一个身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ident {
    pub pid: i32,
    pub start_us: u64,
    pub pgid: i32,
    pub ppid: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Look {
    Found(Ident),
    /// 不存在（ESRCH）
    Gone,
    /// 别的错误（如 EPERM）：没法验证
    Unknown(i32),
}

const SZOMB: u32 = 5;

fn bsdinfo(pid: i32) -> Result<libc::proc_bsdinfo, i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: 缓冲大小和 size 一致。
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    if n == size {
        Ok(info)
    } else {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    }
}

pub fn look(pid: i32) -> Look {
    match bsdinfo(pid) {
        Ok(info) => Look::Found(Ident {
            pid,
            start_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            pgid: info.pbi_pgid as i32,
            ppid: info.pbi_ppid as i32,
        }),
        Err(libc::ESRCH) => Look::Gone,
        Err(e) => Look::Unknown(e),
    }
}

/// 只给检查用的钩子（F4「清理的截止管到一轮里面」）：让列进程变慢、让缓冲从很小开始加倍。
struct Hooks {
    slow: Duration,
    cap0: usize,
}

fn hooks() -> &'static Hooks {
    static H: OnceLock<Hooks> = OnceLock::new();
    H.get_or_init(|| {
        let n = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Hooks {
            slow: Duration::from_millis(n("FINYARD_TEST_LIST_SLOW_MS").unwrap_or(0)),
            cap0: n("FINYARD_TEST_LIST_CAP").unwrap_or(256).max(1) as usize,
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum ListErr {
    Os(i32),
    Deadline,
}

/// `proc_listpids`：缓冲填满就加倍重试，直到装得下；每次重试前看截止（REVIEW-3 第 2 条）。
fn listpids(kind: u32, arg: u32, deadline: Option<Instant>) -> Result<Vec<i32>, ListErr> {
    let h = hooks();
    let mut cap = h.cap0;
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(ListErr::Deadline);
        }
        if !h.slow.is_zero() {
            std::thread::sleep(h.slow);
        }
        let mut buf = vec![0i32; cap];
        // SAFETY: 缓冲的字节数如实给出。返回值是字节数（libproc.c）。
        let n = unsafe { libc::proc_listpids(kind, arg, buf.as_mut_ptr().cast(), (cap * 4) as i32) };
        if n < 0 {
            return Err(ListErr::Os(io::Error::last_os_error().raw_os_error().unwrap_or(0)));
        }
        let n = n as usize / 4;
        if n < cap {
            buf.truncate(n);
            buf.retain(|&p| p > 0);
            return Ok(buf);
        }
        cap *= 2;
    }
}

pub fn children(pid: i32, deadline: Option<Instant>) -> Result<Vec<i32>, ListErr> {
    listpids(PROC_PPID_ONLY, pid as u32, deadline)
}

pub fn pgrp_members(pgid: i32, deadline: Option<Instant>) -> Result<Vec<i32>, ListErr> {
    listpids(PROC_PGRP_ONLY, pgid as u32, deadline)
}

/// 组里是不是只剩僵尸（或已经空了）。列不出来、有成员查不了：None。
fn only_zombies(g: i32) -> Option<bool> {
    for p in pgrp_members(g, None).ok()? {
        match bsdinfo(p) {
            Ok(i) if i.pbi_status != SZOMB => return Some(false),
            Ok(_) | Err(libc::ESRCH) => {}
            Err(_) => return None,
        }
    }
    Some(true)
}

/// 发信号的结果。「没权限」不能当成已经死了。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Sent {
    Ok,
    NoSuch,
    Denied,
    Other(i32),
}

fn sent(r: i32) -> Sent {
    if r == 0 {
        return Sent::Ok;
    }
    match io::Error::last_os_error().raw_os_error().unwrap_or(0) {
        libc::ESRCH => Sent::NoSuch,
        libc::EPERM => Sent::Denied,
        e => Sent::Other(e),
    }
}

pub fn sig(pid: i32, s: i32) -> Sent {
    // SAFETY: 只是系统调用。
    sent(unsafe { libc::kill(pid, s) })
}

pub fn sigpg(pgid: i32, s: i32) -> Sent {
    // SAFETY: 同上。
    sent(unsafe { libc::killpg(pgid, s) })
}

/// 核对身份后立刻发：进程号还在、启动时间对得上才发。
pub fn sig_checked(id: &Ident, s: i32) -> Sent {
    match look(id.pid) {
        Look::Found(now) if now.start_us == id.start_us => sig(id.pid, s),
        Look::Found(_) | Look::Gone => Sent::NoSuch,
        Look::Unknown(e) => Sent::Other(e),
    }
}

/// D5 第 5 步：每一种结果分开记。列进程失败、整组信号失败单独计，不当成「没有成员」。
#[derive(Default, Debug, Clone)]
pub struct Report {
    pub stopped: usize,
    pub killed: usize,
    /// 发信号时回 ESRCH，或根号已经不存在
    pub gone: usize,
    pub denied: usize,
    pub other: usize,
    /// 根进程号被启动时间不同的进程占着：这个组不碰
    pub mismatch: usize,
    /// 根进程查询出错：没法验证，这个组不碰
    pub root_unknown: usize,
    pub list_fail: usize,
    pub group_fail: usize,
    pub skipped: usize,
    pub unstable: bool,
    /// 整组信号回 EPERM、查下来只剩僵尸（不算失败）
    pub zombie_group: usize,
    pub ms: u64,
}

impl Report {
    fn count(&mut self, r: Sent) -> bool {
        match r {
            Sent::Ok => return true,
            Sent::NoSuch => self.gone += 1,
            Sent::Denied => self.denied += 1,
            Sent::Other(_) => self.other += 1,
        }
        false
    }

    fn group(&mut self, g: i32, r: Sent) {
        // 实测：组里只剩僵尸时 killpg 回 EPERM。逐个查，全是僵尸或已不在才算清空。
        if r == Sent::Denied && only_zombies(g) == Some(true) {
            self.zombie_group += 1;
        } else if !matches!(r, Sent::Ok | Sent::NoSuch) {
            self.group_fail += 1;
        }
    }

    pub fn line(&self) -> String {
        format!(
            "冻住 {}，杀掉 {}，不存在 {}，没权限 {}，别的错误 {}，根身份不符 {}，没法验证 {}，列进程失败 {}，整组信号失败 {}，只剩僵尸的组 {}，不认领 {}，没扫稳 {}，用时 {} ms",
            self.stopped,
            self.killed,
            self.gone,
            self.denied,
            self.other,
            self.mismatch,
            self.root_unknown,
            self.list_fail,
            self.group_fail,
            self.zombie_group,
            self.skipped,
            u8::from(self.unstable),
            self.ms
        )
    }
}

/// 先冻后杀，一次处理一批根，共用 `deadline` 这一个扫描截止（D5）。
/// 截止管到一轮里面：列进程的加倍重试、逐个处理候选进程都看它，到点按已找到的往下杀。
pub fn reap_all(roots: &[Ident], deadline: Instant) -> Report {
    let t0 = Instant::now();
    let mut rep = Report::default();
    let mut groups: BTreeMap<i32, u64> = BTreeMap::new(); // 已核对的组号 → 根的启动时间
    let mut known: BTreeMap<i32, Ident> = BTreeMap::new(); // 已冻住、身份已核对的进程
    let mut seen: BTreeSet<i32> = BTreeSet::new();
    // 1. 核对每个根
    for root in roots {
        seen.insert(root.pid);
        match look(root.pid) {
            Look::Found(id) if id.start_us == root.start_us => {
                if rep.count(sig(root.pid, libc::SIGSTOP)) {
                    rep.stopped += 1;
                    known.insert(root.pid, *root);
                }
                groups.insert(root.pid, root.start_us);
            }
            Look::Gone => {
                rep.gone += 1;
                groups.insert(root.pid, root.start_us);
            }
            Look::Found(_) => rep.mismatch += 1,
            Look::Unknown(_) => rep.root_unknown += 1,
        }
    }
    // 2. 冻住每个已核对的组
    for &g in groups.keys() {
        let r = sigpg(g, libc::SIGSTOP);
        rep.group(g, r);
    }
    // 3. 一轮一轮往下找
    'scan: loop {
        let mut new: BTreeSet<i32> = BTreeSet::new();
        let mut failed = false;
        let lists = groups
            .keys()
            .map(|&g| pgrp_members(g, Some(deadline)))
            .chain(known.keys().map(|&p| children(p, Some(deadline))));
        for r in lists.collect::<Vec<_>>() {
            match r {
                Ok(v) => new.extend(v.into_iter().filter(|p| !seen.contains(p))),
                Err(ListErr::Deadline) => {
                    rep.unstable = true;
                    break 'scan;
                }
                Err(ListErr::Os(_)) => failed = true,
            }
        }
        if failed {
            rep.list_fail += 1;
        }
        if new.is_empty() && !failed {
            break;
        }
        for p in new {
            if Instant::now() >= deadline {
                rep.unstable = true;
                break 'scan;
            }
            seen.insert(p);
            match look(p) {
                Look::Found(id) => {
                    let via_group = groups.get(&id.pgid).is_some_and(|&s| id.start_us >= s);
                    let via_parent = known.get(&id.ppid).is_some_and(|par| id.start_us >= par.start_us);
                    if !(via_group || via_parent) {
                        rep.skipped += 1;
                        continue;
                    }
                    if rep.count(sig_checked(&id, libc::SIGSTOP)) {
                        rep.stopped += 1;
                        known.insert(p, id);
                    }
                }
                Look::Gone => rep.gone += 1,
                Look::Unknown(_) => rep.other += 1,
            }
        }
        if Instant::now() >= deadline {
            rep.unstable = true;
            break;
        }
    }
    // 4. 逐个核对身份后杀，再杀整组
    for id in known.values() {
        if rep.count(sig_checked(id, libc::SIGKILL)) {
            rep.killed += 1;
        }
    }
    for &g in groups.keys() {
        let r = sigpg(g, libc::SIGKILL);
        rep.group(g, r);
    }
    rep.ms = t0.elapsed().as_millis() as u64;
    rep
}

// ---- 按系统的唯一编号认进程----

const PROC_ALL_PIDS: u32 = 1;

/// 进程的（唯一编号，父亲的唯一编号）。唯一编号在这次开机里不重复、exec 不变；父亲的编号过继给 1 号以后不变，
/// 但过继以后它一 exec 就变成 1 号的，补扫另认父亲的进程版本号（[`uniq_ver`]）。
/// 僵尸、已经没了：`Err(ESRCH)`。和小库的 `proc_uid` 是同一份代码。
pub fn uniq(pid: i32) -> Result<(u64, u64), i32> {
    finyard_plugin::proc_ids(pid)
}

/// （唯一编号，父亲的唯一编号，进程版本号，fork 那一刻父亲的进程版本号），见小库的 `proc_ids_ver`。
pub fn uniq_ver(pid: i32) -> Result<(u64, u64, i32, i32), i32> {
    finyard_plugin::proc_ids_ver(pid)
}

/// 全部进程（补扫用）。
pub fn all_pids(deadline: Option<Instant>) -> Result<Vec<i32>, ListErr> {
    listpids(PROC_ALL_PIDS, 0, deadline)
}

/// 核对编号后立刻发：进程号还在、唯一编号对得上才发。
pub fn sig_uid(pid: i32, uid: u64, s: i32) -> Sent {
    match uniq(pid) {
        Ok((u, _)) if u == uid => sig(pid, s),
        Ok(_) | Err(libc::ESRCH) => Sent::NoSuch,
        Err(e) => Sent::Other(e),
    }
}

/// 这个进程（编号对得上）还活着没有：成了僵尸、查不到、号码换人都算没了。到 `until` 之前每 5 毫秒再查一次
/// （刚发的 SIGKILL 要一点时间才生效），`until` 已过只查一次。
pub fn alive_uid(pid: i32, uid: u64, until: Instant) -> bool {
    loop {
        let same = uniq(pid).is_ok_and(|u| u.0 == uid);
        if !same || bsdinfo(pid).is_ok_and(|i| i.pbi_status == SZOMB) {
            return false;
        }
        if Instant::now() >= until {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 收后代：逐个按唯一编号核对、冻住；按父亲的编号一轮轮找冻住的那些的孩子，核对、冻住；
/// 再逐个核对、杀掉。**不按组发信号。**截止只管「找」，到点不再找新的；最后杀的那一步不受截止管：
/// 已经冻住的每一个都走完（最多 [`REAP_IDS_MAX`] 个），对得上就杀，对不上（号码已经换人）不动。
pub fn reap_ids(ids: &[(i32, u64)], deadline: Instant) -> Report {
    let t0 = Instant::now();
    let mut rep = Report::default();
    let mut frozen: BTreeMap<i32, u64> = BTreeMap::new();
    let mut seen: BTreeSet<i32> = BTreeSet::new();
    let freeze = |rep: &mut Report, frozen: &mut BTreeMap<i32, u64>, pid: i32, uid: u64| {
        if frozen.len() >= REAP_IDS_MAX {
            rep.skipped += 1;
            return;
        }
        if rep.count(sig_uid(pid, uid, libc::SIGSTOP)) {
            rep.stopped += 1;
            frozen.insert(pid, uid);
        }
    };
    for &(pid, uid) in ids {
        seen.insert(pid);
        freeze(&mut rep, &mut frozen, pid, uid);
    }
    let mut parents: Vec<(i32, u64)> = frozen.iter().map(|(&p, &u)| (p, u)).collect();
    'scan: while !parents.is_empty() {
        let mut next = vec![];
        for (ppid, puid) in parents {
            if Instant::now() >= deadline {
                rep.unstable = true;
                break 'scan;
            }
            let kids = match children(ppid, Some(deadline)) {
                Ok(k) => k,
                Err(ListErr::Deadline) => {
                    rep.unstable = true;
                    break 'scan;
                }
                Err(ListErr::Os(_)) => {
                    rep.list_fail += 1;
                    continue;
                }
            };
            for k in kids {
                if !seen.insert(k) {
                    continue;
                }
                match uniq(k) {
                    Ok((u, pu)) if pu == puid => {
                        let before = frozen.len();
                        freeze(&mut rep, &mut frozen, k, u);
                        if frozen.len() > before {
                            next.push((k, u));
                        }
                    }
                    // 号码已经换人（父亲的编号对不上）
                    Ok(_) => rep.skipped += 1,
                    Err(libc::ESRCH) => rep.gone += 1,
                    Err(_) => rep.other += 1,
                }
            }
        }
        parents = next;
    }
    for (&pid, &uid) in &frozen {
        if rep.count(sig_uid(pid, uid, libc::SIGKILL)) {
            rep.killed += 1;
        }
    }
    rep.ms = t0.elapsed().as_millis() as u64;
    rep
}

/// [`reap_ids`] 一次最多冻住这么多个。
pub const REAP_IDS_MAX: usize = 4096;

/// 等到进程退出，不回收（D2）。注册时它已经是僵尸会返回 ESRCH，同样算退出了。
/// 建不起监听（描述符用光等）不是「退出了」：记日志，改成每 20 毫秒查一次它是不是僵尸了。
pub fn wait_exit_no_reap(pid: i32) {
    wait_exit_with(pid, kq_wait_exit)
}

fn wait_exit_with(pid: i32, kq: impl Fn(i32) -> Result<(), i32>) {
    if let Err(e) = kq(pid) {
        crate::log::log(&format!("等进程 {pid} 退出的监听建不起来（错误 {e}），改成定时查"));
        poll_exit(pid);
    }
}

/// 用 kqueue 的 `NOTE_EXIT` 等。等到了、或者注册时已经没了（ESRCH）返回 Ok；建不起来、等的时候出错返回错误号。
fn kq_wait_exit(pid: i32) -> Result<(), i32> {
    let err = || io::Error::last_os_error().raw_os_error().unwrap_or(0);
    // SAFETY: kqueue 和 kevent 的参数都是本函数里的有效值。kqueue 的描述符不会被子进程继承。
    unsafe {
        let kq = libc::kqueue();
        if kq < 0 {
            return Err(err());
        }
        let mut ev: libc::kevent = std::mem::zeroed();
        ev.ident = pid as usize;
        ev.filter = libc::EVFILT_PROC;
        ev.flags = libc::EV_ADD | libc::EV_ONESHOT;
        ev.fflags = libc::NOTE_EXIT;
        let r = if libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 {
            let mut out: libc::kevent = std::mem::zeroed();
            loop {
                if libc::kevent(kq, std::ptr::null(), 0, &mut out, 1, std::ptr::null()) >= 0 {
                    break Ok(());
                }
                match err() {
                    libc::EINTR => continue,
                    e => break Err(e),
                }
            }
        } else {
            match err() {
                libc::ESRCH => Ok(()),
                e => Err(e),
            }
        };
        libc::close(kq);
        r
    }
}

/// 到 `deadline` 之前它退出了没有（成了僵尸或者查不到了），每 5 毫秒查一次，不回收。截止已过只查一次。
pub fn exited_by(pid: i32, deadline: Instant) -> bool {
    loop {
        match bsdinfo(pid) {
            Ok(i) if i.pbi_status == SZOMB => return true,
            Err(libc::ESRCH) => return true,
            _ if Instant::now() >= deadline => return false,
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// 定时查：成了僵尸（或者查不到了）才返回。查不了（别的错误）接着查，不当成退出。
fn poll_exit(pid: i32) {
    loop {
        match bsdinfo(pid) {
            Ok(i) if i.pbi_status == SZOMB => return,
            Err(libc::ESRCH) => return,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 孩子的父亲编号就是父亲的编号；`reap_ids` 收父亲和它的孩子；编号对不上的不碰。
    #[test]
    fn uniq_and_reap_ids() {
        let me = std::process::id() as i32;
        let (my_uid, _) = uniq(me).unwrap();
        let mut a = std::process::Command::new("/bin/sh").args(["-c", "/bin/sleep 60 & wait"]).spawn().unwrap();
        let apid = a.id() as i32;
        let (auid, apuid) = uniq(apid).unwrap();
        assert_eq!(apuid, my_uid);
        let end = Instant::now() + Duration::from_secs(3);
        let kid = loop {
            if let Some(&k) = children(apid, None).unwrap().first() {
                break k;
            }
            assert!(Instant::now() < end, "sleep 没起来");
            std::thread::sleep(Duration::from_millis(10));
        };
        let (kuid, kpuid) = uniq(kid).unwrap();
        assert_eq!(kpuid, auid);
        // 编号对不上：不碰
        let r = reap_ids(&[(apid, auid + 1)], Instant::now() + Duration::from_secs(1));
        assert_eq!((r.stopped, r.killed), (0, 0));
        assert_eq!(sig(apid, 0), Sent::Ok);
        let r = reap_ids(&[(apid, auid)], Instant::now() + Duration::from_secs(1));
        assert_eq!((r.stopped, r.killed), (2, 2), "{}", r.line());
        let _ = a.wait();
        let end = Instant::now() + Duration::from_secs(3);
        while uniq(kid).is_ok_and(|u| u.0 == kuid) {
            assert!(Instant::now() < end, "孙进程没收掉");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn identity_and_signals() {
        let me = std::process::id() as i32;
        let Look::Found(id) = look(me) else { panic!() };
        assert!(id.start_us > 0);
        assert_eq!(sig(me, 0), Sent::Ok);
        assert_eq!(look(99_999_999), Look::Gone);
        assert_eq!(sig(1, 0), Sent::Denied);
        let wrong = Ident {
            start_us: id.start_us + 1,
            ..id
        };
        assert_eq!(sig_checked(&wrong, 0), Sent::NoSuch);
    }

    #[test]
    fn listing_stops_at_deadline() {
        let past = Instant::now() - Duration::from_millis(1);
        assert_eq!(children(1, Some(past)), Err(ListErr::Deadline));
        assert!(children(1, None).unwrap().len() > 1);
    }

    /// 1-6：监听建不起来时改成定时查，活着的进程不当成退出了；退出以后才返回，而且不回收。
    #[test]
    fn exit_poll_waits_for_real_exit() {
        let mut c = std::process::Command::new("/bin/sleep").arg("0.5").spawn().unwrap();
        let pid = c.id() as i32;
        let t = Instant::now();
        // 假装 kqueue() 回了 EMFILE（描述符用光）
        wait_exit_with(pid, |_| Err(libc::EMFILE));
        let d = t.elapsed();
        assert!(d >= Duration::from_millis(400), "活着的进程被当成退出了：{d:?}");
        assert!(d < Duration::from_secs(2), "{d:?}");
        // 没替别人回收：这里回收还拿得到它的退出码（已经回收过会是 ECHILD）
        assert!(c.wait().unwrap().success());
    }

    /// 1-6：kqueue 那条路照常：活着时等，退出后返回；注册时已是僵尸算退出了。
    #[test]
    fn exit_kqueue_waits() {
        let mut c = std::process::Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let t = Instant::now();
        assert_eq!(kq_wait_exit(c.id() as i32), Ok(()));
        assert!(t.elapsed() >= Duration::from_millis(250));
        assert_eq!(kq_wait_exit(c.id() as i32), Ok(()), "僵尸");
        c.wait().unwrap();
    }

    #[test]
    fn mismatched_root_is_left_alone() {
        let mut c = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let Look::Found(id) = look(c.id() as i32) else { panic!() };
        let fake = Ident {
            start_us: id.start_us - 1_000_000,
            ..id
        };
        let rep = reap_all(&[fake], Instant::now() + Duration::from_millis(500));
        assert_eq!((rep.mismatch, rep.stopped, rep.killed), (1, 0, 0), "{}", rep.line());
        assert!(c.try_wait().unwrap().is_none());
        c.kill().unwrap();
        c.wait().unwrap();
    }
}
