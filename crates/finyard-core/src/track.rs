//! 跟住插件的后代。每一代的「等」线程用它：kqueue 等根和每个后代的 `NOTE_FORK`、`NOTE_EXIT`，
//! 另有一个 `EVFILT_USER` 收命令（`host.procs` 的 `reap`）。表只有这个线程读写。
//!
//! 进程的身份是（进程号，系统的唯一编号）；父子关系只认父亲的唯一编号（`reap::uniq`），过继、进程号重用都认不错。
use crate::reap::{self, Report};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 表里活着的最多这么多个，其中脱离的最多 [`DETACHED_MAX`] 个；退了的另记最多 [`EXITED_MAX`] 条（满了丢最老的）。
pub const LIVE_MAX: usize = 4096;
pub const DETACHED_MAX: usize = 256;
pub const EXITED_MAX: usize = 4096;
/// 一批最多处理这么多个事件，然后看命令。
const BATCH: usize = 256;
/// 补扫每秒最多这么多次。
const RESCANS_PER_SEC: usize = 50;
const CMD_IDENT: usize = 1;

/// 跟的线程往外说的事。
pub(crate) trait Sink {
    /// 一个后代脱离了（父亲退了、它还活着）：向看门进程登记。不等确认。
    fn dreg(&self, pid: i32, uid: u64);
    /// 登记过的脱离的后代确认没了：删登记。
    fn ddone(&self, pid: i32, uid: u64);
    /// 看门进程确认接管了没有。
    fn confirmed(&self, pid: i32, uid: u64) -> bool;
    /// 跟丢、表满、收不掉这类：写日志、`health` 记一次 `track`。
    fn problem(&self, why: &str);
    /// 回 `host.procs` 的调用。
    fn reply(&self, call: u64, r: Result<serde_json::Value, (&'static str, String)>);
}

/// `host.procs` 的 `reap`：收这个进程（`pid`、唯一编号 `uid`）的全部后代，不碰它自己。
pub(crate) struct ReapCmd {
    pub call: u64,
    pub pid: i32,
    pub uid: u64,
}

/// 别的线程交命令进来的口子：放进队列，再用 `NOTE_TRIGGER` 叫醒跟的线程。
/// 跟的线程结束时先把 `kq` 拿掉再关，所以叫醒的时候描述符一定还开着。
#[derive(Default)]
pub(crate) struct Ctl {
    inner: Mutex<(Option<RawFd>, VecDeque<ReapCmd>)>,
}

impl Ctl {
    /// 交一个命令。跟的线程已经结束（这一代结束了）：返回 false。
    pub(crate) fn push(&self, c: ReapCmd) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(kq) = g.0 else { return false };
        g.1.push_back(c);
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        ev.ident = CMD_IDENT;
        ev.filter = libc::EVFILT_USER;
        ev.fflags = libc::NOTE_TRIGGER;
        // SAFETY: kq 在锁里一定还开着（见上）。
        unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        true
    }

    fn take(&self) -> Vec<ReapCmd> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).1.drain(..).collect()
    }

    fn set(&self, kq: Option<RawFd>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).0 = kq;
    }
}

struct Node {
    pid: i32,
    uid: u64,
    puid: u64,
    /// 见过的进程版本号（每次 exec 换新的）。补扫认孩子「fork 那一刻父亲的进程版本号」在不在这里面
    vers: Vec<i32>,
    alive: bool,
    detached: bool,
}

/// 一个进程最多记这么多个进程版本号（exec 很多次的，记最新的）。
const VERS_MAX: usize = 16;

/// 监听的事件：fork、退出、exec（exec 以后进程版本号换了，要重记）。
const WATCH: u32 = libc::NOTE_FORK | libc::NOTE_EXIT | libc::NOTE_EXEC;

/// 这一代结束时收后代的结论（X3 第 7 步）。
#[derive(Debug, Default)]
pub(crate) struct Done {
    pub killed: usize,
    /// 还活着的
    pub left: usize,
    /// 还活着的里面，看门进程确认接管了的
    pub left_watched: usize,
    pub list_fail: usize,
    /// 到 T + 1 秒还有没处理完的事件
    pub late: bool,
}

impl Done {
    pub(crate) fn line(&self) -> String {
        let mut s = format!("后代：收了 {} 个，还剩 {} 个", self.killed, self.left);
        if self.left > 0 {
            s += &format!("（看门进程接管了 {} 个，未接管 {} 个）", self.left_watched, self.left - self.left_watched);
        }
        if self.list_fail > 0 {
            s += &format!("，列进程失败 {} 次", self.list_fail);
        }
        if self.late {
            s += "，1 秒内事件没处理完";
        }
        s
    }
}

/// 测试入口（`FINYARD_TEST_*`，只在测试里设）。
struct Hooks {
    /// 挂根的监听假装失败（`x_track_nowatch`）
    nowatch: bool,
    /// 后代（不是根）的 `NOTE_EXIT` 压这么久再处理（`x_track_kill_host` 的（a）、`x_reap_race`）
    hold_exit: Duration,
    /// 收到后代（不是根）的 `NOTE_FORK` 先停这么久再列子进程（`x_track_late_fork`：这期间父亲退出、孩子过继）
    hold_fork: Duration,
    /// 查到一个新后代的编号以后先停这么久再挂监听（`x_track_late_fork`：这期间它退出）
    hold_add: Duration,
    /// 这一代结束时假装有一个脱离的杀不掉（`x_track_fail`）
    kill_fail: bool,
    /// 办 `reap` 之前先停这么久（`p2p_procs_busy`：让它占着 16 个里的一个）
    hold_reap: Duration,
}

fn hooks() -> &'static Hooks {
    static H: std::sync::OnceLock<Hooks> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        let ms = |k: &str| Duration::from_millis(std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(0));
        Hooks {
            nowatch: std::env::var_os("FINYARD_TEST_TRACK_NOWATCH").is_some(),
            hold_exit: ms("FINYARD_TEST_TRACK_HOLD_EXIT_MS"),
            hold_fork: ms("FINYARD_TEST_TRACK_HOLD_FORK_MS"),
            hold_add: ms("FINYARD_TEST_TRACK_HOLD_ADD_MS"),
            kill_fail: std::env::var_os("FINYARD_TEST_TRACK_KILL_FAIL").is_some(),
            hold_reap: ms("FINYARD_TEST_TRACK_HOLD_REAP_MS"),
        }
    })
}

pub(crate) struct Tracker<'a> {
    kq: OwnedFd,
    /// 取事件的缓冲（[`BATCH`] 个），每批重用
    evs: Vec<libc::kevent>,
    ctl: Arc<Ctl>,
    root: (i32, u64),
    nodes: HashMap<u64, Node>,
    /// 活着的：进程号 → 唯一编号
    by_pid: HashMap<i32, u64>,
    exited: VecDeque<u64>,
    detached: usize,
    rescans: VecDeque<Instant>,
    list_fail: usize,
    root_exit: Option<Instant>,
    sink: &'a dyn Sink,
}

fn kev(ident: usize, filter: i16, flags: u16, fflags: u32, udata: u64) -> libc::kevent {
    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
    ev.ident = ident;
    ev.filter = filter;
    ev.flags = flags;
    ev.fflags = fflags;
    ev.udata = udata as usize as *mut libc::c_void;
    ev
}

impl<'a> Tracker<'a> {
    /// 挂上根（登记成功之后、写 `go` 之前，这时根还是闸门）。挂不上返回原因：调用方降级成第 1 步的等法。
    /// 跟的线程放到「用户交互」档（先验 1b）。
    pub(crate) fn start(root: i32, ctl: Arc<Ctl>, sink: &'a dyn Sink) -> Result<Tracker<'a>, String> {
        // SAFETY: 只改当前线程的档。
        unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
        let (uid, _, ver, _) = reap::uniq_ver(root).map_err(|e| format!("查不到根的编号（错误 {e}）"))?;
        // SAFETY: 新建一个 kqueue；描述符不会被子进程继承。
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(format!("建不起 kqueue：{}", std::io::Error::last_os_error()));
        }
        // SAFETY: 刚建的，只归这里。
        let kq = unsafe { OwnedFd::from_raw_fd(kq) };
        let user = kev(CMD_IDENT, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0, 0);
        let proc_ = kev(root as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_CLEAR, WATCH, uid);
        // SAFETY: 两个有效的 kevent。
        let ok = unsafe {
            libc::kevent(kq.as_raw_fd(), &user, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0
                && !hooks().nowatch
                && libc::kevent(kq.as_raw_fd(), &proc_, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0
        };
        if !ok {
            return Err(format!("挂不上根的监听：{}", std::io::Error::last_os_error()));
        }
        ctl.set(Some(kq.as_raw_fd()));
        let mut t = Tracker {
            kq,
            // SAFETY: 全零是 kevent 的合法值。
            evs: vec![unsafe { std::mem::zeroed() }; BATCH],
            ctl,
            root: (root, uid),
            nodes: HashMap::new(),
            by_pid: HashMap::new(),
            exited: VecDeque::new(),
            detached: 0,
            rescans: VecDeque::new(),
            list_fail: 0,
            root_exit: None,
            sink,
        };
        t.nodes.insert(
            uid,
            Node {
                pid: root,
                uid,
                puid: 0,
                vers: vec![ver],
                alive: true,
                detached: false,
            },
        );
        t.by_pid.insert(root, uid);
        Ok(t)
    }

    /// 等根退出，期间处理事件和命令。返回根退出的那一刻 T（只记一次）。
    pub(crate) fn run(&mut self) -> Instant {
        loop {
            if let Some(t) = self.root_exit {
                return t;
            }
            self.batch(None);
        }
    }

    /// 取一批事件（最多 [`BATCH`] 个）处理，再办命令。`wait`：最多等多久，`None` 一直等。返回这一批有几个事件。
    fn batch(&mut self, wait: Option<Duration>) -> usize {
        let mut evs = std::mem::take(&mut self.evs);
        if evs.len() < BATCH {
            // 套着调的（办 `reap` 时先处理手上的事件）：外面那一批还拿着缓冲，另开一个
            // SAFETY: 全零是 kevent 的合法值。
            evs = vec![unsafe { std::mem::zeroed() }; BATCH];
        }
        let ts = wait.map(|d| libc::timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        });
        let tp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: 缓冲有 BATCH 个。
        let n = unsafe { libc::kevent(self.kq.as_raw_fd(), std::ptr::null(), 0, evs.as_mut_ptr(), BATCH as i32, tp) };
        let n = n.max(0) as usize;
        let r = self.handle(&evs[..n]);
        self.evs = evs;
        r
    }

    fn handle(&mut self, evs: &[libc::kevent]) -> usize {
        let n = evs.len();
        let mut cmd = false;
        for e in evs {
            if e.filter == libc::EVFILT_USER {
                cmd = true;
                continue;
            }
            if e.flags & libc::EV_ERROR != 0 {
                continue;
            }
            let (pid, uid) = (e.ident as i32, e.udata as usize as u64);
            let fork = e.fflags & libc::NOTE_FORK != 0;
            let exit = e.fflags & libc::NOTE_EXIT != 0;
            if fork || e.fflags & libc::NOTE_EXEC != 0 {
                self.note_ver(pid, uid);
            }
            if fork {
                if uid != self.root.1 && !hooks().hold_fork.is_zero() {
                    std::thread::sleep(hooks().hold_fork);
                }
                self.list_kids(pid, uid);
                // 退了、或者列的时候它已经没了：它生前 fork 的可能已经过继给 1 号，从它这边列不到，补扫
                if exit || reap::uniq(pid).map(|u| u.0) != Ok(uid) {
                    self.rescan(uid);
                }
            }
            if exit {
                if uid != self.root.1 && !hooks().hold_exit.is_zero() {
                    std::thread::sleep(hooks().hold_exit);
                }
                self.exited(uid);
            }
        }
        if cmd {
            for c in self.ctl.take() {
                self.reap_cmd(c);
            }
        }
        n
    }

    fn list_kids(&mut self, pid: i32, puid: u64) {
        match reap::children(pid, None) {
            Ok(kids) => {
                for k in kids {
                    if self.by_pid.contains_key(&k) {
                        continue;
                    }
                    // 查不到（已经退了）就没法认，跳过（X4 的两次 fork 空当）；父亲的编号对不上也跳过（号码已经换人）
                    if let Ok((u, pu, ver, _)) = reap::uniq_ver(k)
                        && pu == puid
                    {
                        self.add(k, u, pu, ver);
                    }
                }
            }
            Err(_) => {
                self.list_fail += 1;
                self.sink.problem(&format!("列 {pid} 的子进程失败"));
            }
        }
    }

    /// 记下它现在的进程版本号（它还是它的话）。
    fn note_ver(&mut self, pid: i32, uid: u64) {
        let Ok((u, _, ver, _)) = reap::uniq_ver(pid) else { return };
        if let Some(n) = self.nodes.get_mut(&uid).filter(|_| u == uid)
            && !n.vers.contains(&ver)
        {
            if n.vers.len() >= VERS_MAX {
                n.vers.remove(0);
            }
            n.vers.push(ver);
        }
    }

    /// 补扫：列全部进程，表里没有的、是 `puid` 的孩子的记进来。是不是它的孩子：父亲的编号是它，
    /// 或者 fork 那一刻父亲的进程版本号是它的（过继以后一 exec，父亲的编号就成了 1 号的）。每秒最多 [`RESCANS_PER_SEC`] 次。
    fn rescan(&mut self, puid: u64) {
        let now = Instant::now();
        while self.rescans.front().is_some_and(|&t| now - t >= Duration::from_secs(1)) {
            self.rescans.pop_front();
        }
        if self.rescans.len() >= RESCANS_PER_SEC {
            self.sink.problem("补扫超了每秒 50 次，跳过");
            return;
        }
        self.rescans.push_back(now);
        let vers = self.nodes.get(&puid).map(|n| n.vers.clone()).unwrap_or_default();
        match reap::all_pids(None) {
            Ok(all) => {
                for p in all {
                    if self.by_pid.contains_key(&p) {
                        continue;
                    }
                    if let Ok((u, pu, ver, opver)) = reap::uniq_ver(p)
                        && (pu == puid || vers.contains(&opver))
                    {
                        self.add(p, u, puid, ver);
                    }
                }
            }
            Err(_) => {
                self.list_fail += 1;
                self.sink.problem("补扫时列全部进程失败");
            }
        }
    }

    /// 记进表、挂上监听，挂上以后再查一次编号；再列一遍它的子进程（挂上之前它可能已经 fork 了）。
    fn add(&mut self, pid: i32, uid: u64, puid: u64, ver: i32) {
        if self.by_pid.len() >= LIVE_MAX {
            self.sink.problem("跟的表满了（活着的 4096 个），新的不记");
            return;
        }
        // 父亲已经退了：它一记进来就是脱离的
        let orphan = self.nodes.get(&puid).is_some_and(|p| !p.alive);
        self.nodes.insert(
            uid,
            Node {
                pid,
                uid,
                puid,
                vers: vec![ver],
                alive: true,
                detached: false,
            },
        );
        self.by_pid.insert(pid, uid);
        if !hooks().hold_add.is_zero() {
            std::thread::sleep(hooks().hold_add);
        }
        let ev = kev(pid as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_CLEAR, WATCH, uid);
        // SAFETY: 一个有效的 kevent。
        let r = unsafe { libc::kevent(self.kq.as_raw_fd(), &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        let err = (r < 0).then(std::io::Error::last_os_error);
        if let Some(e) = err.as_ref().filter(|e| e.raw_os_error() != Some(libc::ESRCH)) {
            self.sink.problem(&format!("挂不上 {pid} 的监听：{e}"));
        } else if err.is_some() || reap::uniq(pid).map(|u| u.0) != Ok(uid) {
            // 挂之前已经退了（没了、成了僵尸，或者号码已经换人）：撤掉挂上的，它的孩子可能已经过继，补扫
            if err.is_none() {
                let del = kev(pid as usize, libc::EVFILT_PROC, libc::EV_DELETE, 0, 0);
                // SAFETY: 同上。
                unsafe { libc::kevent(self.kq.as_raw_fd(), &del, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            }
            self.rescan(uid);
            self.exited(uid);
            return;
        }
        if orphan {
            self.detach(uid);
        }
        self.list_kids(pid, uid);
    }

    fn detach(&mut self, uid: u64) {
        let Some(n) = self.nodes.get_mut(&uid).filter(|n| n.alive && !n.detached) else {
            return;
        };
        if self.detached >= DETACHED_MAX {
            self.sink.problem("脱离的后代满了（256 个），新的不登记");
            return;
        }
        n.detached = true;
        self.detached += 1;
        let (pid, uid) = (n.pid, n.uid);
        self.sink.dreg(pid, uid);
    }

    fn exited(&mut self, uid: u64) {
        let Some(n) = self.nodes.get_mut(&uid).filter(|n| n.alive) else { return };
        n.alive = false;
        let (pid, was_detached) = (n.pid, n.detached);
        self.by_pid.remove(&pid);
        if was_detached {
            self.detached -= 1;
            self.sink.ddone(pid, uid);
        }
        if uid == self.root.1 {
            self.root_exit.get_or_insert_with(Instant::now);
        }
        self.exited.push_back(uid);
        while self.exited.len() > EXITED_MAX {
            if let Some(old) = self.exited.pop_front() {
                self.nodes.remove(&old);
            }
        }
        // 它的孩子还活着的：脱离了
        let kids: Vec<u64> = self.nodes.values().filter(|k| k.alive && k.puid == uid).map(|k| k.uid).collect();
        for k in kids {
            self.detach(k);
        }
    }

    /// `n` 是不是 `anc` 的后代（按父亲的编号一路往上找，退了的记录也算）。
    fn descends(&self, n: &Node, anc: u64) -> bool {
        let mut p = n.puid;
        for _ in 0..LIVE_MAX + EXITED_MAX {
            if p == anc {
                return true;
            }
            match self.nodes.get(&p) {
                Some(x) => p = x.puid,
                None => return false,
            }
        }
        false
    }

    fn reap_cmd(&mut self, c: ReapCmd) {
        if !hooks().hold_reap.is_zero() {
            std::thread::sleep(hooks().hold_reap);
        }
        // 先处理完手上的事件（一批，不等）
        self.batch(Some(Duration::ZERO));
        let target_ok = self.nodes.get(&c.uid).is_some_and(|n| n.pid == c.pid && c.uid != self.root.1);
        if !target_ok {
            return self.sink.reply(c.call, Err(("not_found", "不是这一代起的进程".into())));
        }
        let ids: Vec<(i32, u64)> = self
            .nodes
            .values()
            .filter(|n| n.alive && n.uid != c.uid && n.uid != self.root.1 && self.descends(n, c.uid))
            .map(|n| (n.pid, n.uid))
            .collect();
        let rep = reap::reap_ids(&ids, Instant::now() + Duration::from_secs(1));
        let until = Instant::now() + Duration::from_millis(200);
        let failed = ids.iter().filter(|(p, u)| reap::alive_uid(*p, *u, until)).count();
        self.sink.reply(c.call, Ok(json!({"reaped": rep.killed, "failed": failed})));
    }

    /// 这一代结束（X3 第 3 到 5 步）：处理还没处理的事件到 T + 1 秒，收表里全部还活着的后代（找的截止 T + 2 秒），
    /// 没了的删登记，还活着的留给看门进程。
    pub(crate) fn finish(&mut self, t: Instant) -> Done {
        let mut d = Done::default();
        loop {
            if Instant::now() >= t + Duration::from_secs(1) {
                d.late = true;
                break;
            }
            if self.batch(Some(Duration::ZERO)) == 0 {
                break;
            }
        }
        // 这一代的命令随这一代作废（P4）：不回
        self.ctl.set(None);
        self.ctl.take();
        let mut ids: Vec<(i32, u64)> = self
            .nodes
            .values()
            .filter(|n| n.alive && n.uid != self.root.1)
            .map(|n| (n.pid, n.uid))
            .collect();
        if hooks().kill_fail
            && let Some(i) = ids.iter().position(|(_, u)| self.nodes[u].detached)
        {
            ids.remove(i);
        }
        let rep: Report = reap::reap_ids(&ids, t + Duration::from_secs(2));
        d.killed = rep.killed;
        d.list_fail = self.list_fail + rep.list_fail;
        let uids: Vec<u64> = self.nodes.values().filter(|n| n.alive && n.uid != self.root.1).map(|n| n.uid).collect();
        let until = Instant::now() + Duration::from_millis(200);
        for uid in uids {
            let n = &self.nodes[&uid];
            let (pid, detached) = (n.pid, n.detached);
            if reap::alive_uid(pid, uid, until) {
                d.left += 1;
                if self.sink.confirmed(pid, uid) {
                    d.left_watched += 1;
                }
            } else if detached {
                self.sink.ddone(pid, uid);
            }
        }
        if d.left > 0 {
            self.sink.problem(&format!("这一代结束时{}", d.line()));
        }
        d
    }

    /// 表里活着的后代个数（不算根）。
    #[cfg(test)]
    fn live(&self) -> usize {
        self.by_pid.len() - usize::from(self.root_exit.is_none())
    }
}

impl Drop for Tracker<'_> {
    fn drop(&mut self) {
        self.ctl.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Rec {
        lines: Mutex<Vec<String>>,
    }

    impl Sink for Rec {
        fn dreg(&self, pid: i32, uid: u64) {
            self.lines.lock().unwrap().push(format!("dreg {pid} {uid}"));
        }
        fn ddone(&self, pid: i32, uid: u64) {
            self.lines.lock().unwrap().push(format!("ddone {pid} {uid}"));
        }
        fn confirmed(&self, _: i32, _: u64) -> bool {
            false
        }
        fn problem(&self, why: &str) {
            self.lines.lock().unwrap().push(format!("problem {why}"));
        }
        fn reply(&self, call: u64, r: Result<serde_json::Value, (&'static str, String)>) {
            self.lines.lock().unwrap().push(format!("reply {call} {r:?}"));
        }
    }

    /// 根 `sh` 起一个后台的 `sh`，后台的再起 `sleep`，然后中间那个退出（`sleep` 脱离）：表里跟住了，
    /// 根退出以后 `finish` 收掉 `sleep`。
    #[test]
    fn follows_detached_grandchild() {
        let mut root = std::process::Command::new("/bin/sh")
            .args(["-c", "read x; (/bin/sleep 60 & exit) ; read y"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let rec = Rec::default();
        let ctl = Arc::new(Ctl::default());
        let mut t = Tracker::start(root.id() as i32, ctl, &rec).unwrap();
        use std::io::Write;
        let mut stdin = root.stdin.take().unwrap();
        stdin.write_all(b"go\n").unwrap();
        // 等表里出现 sleep（脱离的）
        let end = Instant::now() + Duration::from_secs(3);
        while !rec.lines.lock().unwrap().iter().any(|l| l.starts_with("dreg ")) {
            assert!(Instant::now() < end, "没跟住脱离的 sleep：{:?}", rec.lines.lock().unwrap());
            t.batch(Some(Duration::from_millis(20)));
        }
        assert!(t.live() >= 1);
        let sleep_pid: i32 = rec
            .lines
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.starts_with("dreg "))
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        drop(stdin);
        let at = t.run();
        let d = t.finish(at);
        let _ = root.wait();
        assert_eq!((d.killed, d.left), (1, 0), "{d:?}");
        assert!(reap::uniq(sleep_pid).is_err() || reap::sig(sleep_pid, 0) != reap::Sent::Ok);
        assert!(
            rec.lines.lock().unwrap().iter().any(|l| l.starts_with("ddone ")),
            "{:?}",
            rec.lines.lock().unwrap()
        );
    }
}
