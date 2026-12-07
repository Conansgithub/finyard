//! `logs/host.log`（D8）：到 4 MB 换一个文件，留 1 个旧的。
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX: u64 = 4 << 20;
/// 界面线程排着没写的日志最多这么多字节。再多的丢掉、记个数：磁盘卡住时内存不能一直涨
const QUEUE_MAX: usize = 8 << 20;

static LOG: HostLog = HostLog::new(MAX);

thread_local! {
    /// 这个线程记日志只排队、不等写盘
    static NOWAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn init(root: &Path) {
    let dir = root.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    LOG.set(dir.join("host.log"));
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        // 发行版 panic 就 abort（D9）：先把排着的几行写完，最多等 300 毫秒
        std::panic::set_hook(Box::new(move |info| {
            flush(Duration::from_millis(300));
            prev(info);
        }));
    });
}

/// 写一行。没初始化时写到标准错误。
pub fn log(msg: &str) {
    LOG.line(&format!("{} {msg}\n", utc_now()));
}

/// 界面线程开头叫一次：之后这个线程记日志只排队、不等写盘（审查 r3-v1-3）。
/// 它排着的几行在退出前、panic 时由 `flush` 写完；被强杀时会丢。
pub fn nowait_on_this_thread() {
    NOWAIT.with(|n| n.set(true));
}

/// 等排着的日志都写完，最多等 `max`。
pub fn flush(max: Duration) {
    LOG.flush(max);
}

/// `host.log`。碰文件的只有 `host-log` 一个线程：别的线程把一行排进队列，它按先后查大小、换文件、打开、写盘、写标准错误。
/// 换文件和写盘在同一个线程上，一行不会写进已经被换掉、删掉的文件（审查 r3-v1-5）。
/// 锁里只做内存里的事（审查 r2-q5-6）。一般的线程排进去以后等自己那一行写完才返回，
/// 崩溃前的最后几行不比以前丢得多；叫过 `nowait_on_this_thread` 的线程排进去就返回。
struct HostLog {
    st: Mutex<HostState>,
    /// 写的线程等有活；记日志的线程等自己那一行写完
    cv: Condvar,
    max: u64,
    /// 测试钩子：每次写盘前先睡这么久，假装磁盘慢
    #[cfg(test)]
    slow_ms: std::sync::atomic::AtomicU64,
    /// 测试钩子：写的线程进到过慢写盘
    #[cfg(test)]
    in_slow: std::sync::atomic::AtomicBool,
}

struct HostState {
    path: Option<Arc<Path>>,
    /// 排着没写的：写到哪个文件、哪一行
    q: VecDeque<(Arc<Path>, String)>,
    bytes: usize,
    /// 排进去过多少行、写完了多少行
    queued: u64,
    done: u64,
    /// 队列满了丢掉的行数，写的线程补记一行
    dropped: u64,
    started: bool,
}

impl HostLog {
    const fn new(max: u64) -> HostLog {
        HostLog {
            st: Mutex::new(HostState {
                path: None,
                q: VecDeque::new(),
                bytes: 0,
                queued: 0,
                done: 0,
                dropped: 0,
                started: false,
            }),
            cv: Condvar::new(),
            max,
            #[cfg(test)]
            slow_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            in_slow: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 定下写到哪个文件，第一次时起写的线程。线程起不来就照旧没有文件，日志写到标准错误。
    fn set(&'static self, path: PathBuf) {
        let mut g = self.lock();
        if !g.started {
            if let Err(e) = std::thread::Builder::new().name("host-log".into()).spawn(move || self.run()) {
                drop(g);
                eprintln!("起不了写日志的线程（{e}），日志写到标准错误");
                return;
            }
            g.started = true;
        }
        g.path = Some(path.into());
    }

    /// 往 `host.log` 追加一行：排进队列。
    fn line(&self, line: &str) {
        let nowait = NOWAIT.with(|n| n.get());
        let mut g = self.lock();
        let Some(path) = g.path.clone() else {
            drop(g);
            eprint!("{line}");
            return;
        };
        if nowait && g.bytes + line.len() > QUEUE_MAX {
            g.dropped += 1;
            return;
        }
        g.bytes += line.len();
        g.q.push_back((path, line.to_string()));
        g.queued += 1;
        let mine = g.queued;
        self.cv.notify_all();
        while !nowait && g.done < mine {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn flush(&self, max: Duration) {
        let end = Instant::now() + max;
        let mut g = self.lock();
        while g.done < g.queued {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            g = self.cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// 写的线程：一行一行取出来写。
    fn run(&self) {
        let mut warned = false;
        loop {
            let (path, line, dropped) = {
                let mut g = self.lock();
                loop {
                    if let Some((path, line)) = g.q.pop_front() {
                        g.bytes -= line.len();
                        break (path, line, std::mem::take(&mut g.dropped));
                    }
                    g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            };
            self.write(&mut warned, &path, &line);
            if dropped > 0 {
                let note = format!("{} 写盘跟不上，界面线程有 {dropped} 行日志没记下\n", utc_now());
                self.write(&mut warned, &path, &note);
            }
            self.lock().done += 1;
            self.cv.notify_all();
        }
    }

    /// 写一行，到上限先换文件。换不成（比如目录不可写）就不往这个文件写，这一行改写到标准错误（审查 2-8）。
    fn write(&self, warned: &mut bool, path: &Path, line: &str) {
        let open = || std::fs::OpenOptions::new().create(true).append(true).open(path);
        let mut f = open();
        if f.as_ref().is_ok_and(|f| f.metadata().map_or(0, |m| m.len()) >= self.max) {
            if let Err(e) = std::fs::rename(path, path.with_extension("log.1")) {
                if !std::mem::replace(warned, true) {
                    eprintln!("{} 到上限了，换文件失败（{e}），之后的日志写到标准错误", path.display());
                }
                eprint!("{line}");
                return;
            }
            *warned = false;
            f = open();
        }
        #[cfg(test)]
        {
            let ms = self.slow_ms.load(std::sync::atomic::Ordering::SeqCst);
            if ms > 0 {
                self.in_slow.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        if f.and_then(|mut f| f.write_all(line.as_bytes())).is_err() {
            eprint!("{line}");
        }
    }
}

/// 到大小就换文件、留 1 个旧的（`<名>.1`）的追加日志（D8：插件日志、`watcher.log`）。
/// 文件一直开着，换文件时重开。多个线程写同一个插件的日志，所以带锁。
pub struct Rotating {
    path: PathBuf,
    max: u64,
    f: Mutex<Option<(std::fs::File, u64)>>,
    /// 换文件失败、已经在标准错误说过了。换成了就清掉
    warned: std::sync::atomic::AtomicBool,
}

impl Rotating {
    pub fn new(path: PathBuf, max: u64) -> Rotating {
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        Rotating {
            path,
            max,
            f: Mutex::new(None),
            warned: Default::default(),
        }
    }

    /// 写一行，前面加时间。写不进去就算了：日志不能挡住别的事。
    pub fn line(&self, msg: &str) {
        let line = format!("{} {msg}\n", utc_now());
        let mut g = self.f.lock().unwrap_or_else(|e| e.into_inner());
        let open = || {
            let f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path);
            f.ok().map(|f| {
                let n = f.metadata().map_or(0, |m| m.len());
                (f, n)
            })
        };
        if g.is_none() {
            *g = open();
        }
        if g.as_ref().is_some_and(|(_, n)| n + line.len() as u64 > self.max) {
            // 换不成（比如目录不可写）就不往这个文件写，下一行再试着换（审查 2-8）
            if let Err(e) = std::fs::rename(&self.path, self.path.with_extension("log.1")) {
                if !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("{} 到上限了，换文件失败（{e}），先不往里写", self.path.display());
                }
                return;
            }
            self.warned.store(false, std::sync::atomic::Ordering::Relaxed);
            *g = open();
        }
        #[cfg(test)]
        tests::slow_write();
        if let Some((f, n)) = g.as_mut()
            && f.write_all(line.as_bytes()).is_ok()
        {
            *n += line.len() as u64;
        }
    }
}

/// `2026-11-14T08:30:00.123Z`。只为日志好读，不引入时间库。
pub fn utc_now() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant 的 civil_from_days。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    thread_local! {
        /// 测试钩子（`Rotating` 认；`host.log` 的在 `HostLog::slow_ms`）：这个线程写盘之前先睡这么久，假装磁盘慢
        pub(crate) static SLOW_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    pub(crate) static IN_SLOW: AtomicBool = AtomicBool::new(false);

    pub(super) fn slow_write() {
        let ms = SLOW_MS.with(|s| s.get());
        if ms > 0 {
            IN_SLOW.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    fn host_log(name: &str, max: u64) -> (std::path::PathBuf, &'static super::HostLog) {
        let dir = std::env::temp_dir().join(format!("fy-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hl: &'static super::HostLog = Box::leak(Box::new(super::HostLog::new(max)));
        hl.set(dir.join("host.log"));
        hl.line("先建好文件\n");
        (dir, hl)
    }

    fn wait_slow(hl: &super::HostLog) {
        let end = Instant::now() + Duration::from_secs(5);
        while !hl.in_slow.load(Ordering::SeqCst) {
            assert!(Instant::now() < end, "5 秒没进到写盘");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// 审查 r2-q5-6、r3-v1-3：磁盘慢（每次写盘 500 毫秒）、另一个线程正写着时，界面线程记一行不超过 5 毫秒；
    /// 等写完，两行都在文件里。改前界面线程自己打开、写盘，等了 504 毫秒。
    #[test]
    fn ui_thread_does_not_wait_for_disk() {
        let (dir, hl) = host_log("ui", super::MAX);
        hl.slow_ms.store(500, Ordering::SeqCst);
        let t = std::thread::spawn(move || hl.line("别的线程慢的一行\n"));
        wait_slow(hl);
        let took = std::thread::spawn(move || {
            super::nowait_on_this_thread();
            let t0 = Instant::now();
            hl.line("界面线程的一行\n");
            t0.elapsed()
        })
        .join()
        .unwrap();
        t.join().unwrap();
        hl.flush(Duration::from_secs(5));
        let text = std::fs::read_to_string(dir.join("host.log")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(took < Duration::from_millis(5), "磁盘慢，界面线程这一行等了 {took:?}");
        assert!(text.contains("别的线程慢的一行") && text.contains("界面线程的一行"), "{text:?}");
    }

    /// 审查 r3-v1-5：一行正在写（磁盘慢）时别的线程又记了够换两次文件的 5 行。记这一行的调用一返回，它就在 `host.log` 或 `.1` 里。
    /// 改前那 5 行这时直接写、换了两次文件，这一行写进已经删掉的文件，两个文件里都没有。
    #[test]
    fn rotation_keeps_line_in_flight() {
        let (dir, hl) = host_log("inflight", 200);
        let p = dir.join("host.log");
        hl.slow_ms.store(300, Ordering::SeqCst);
        let t = std::thread::spawn(move || {
            hl.line("正在写的一行\n");
            let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap_or_default();
            read(p.with_extension("log.1")) + &read(p)
        });
        wait_slow(hl);
        std::thread::spawn(move || {
            super::nowait_on_this_thread();
            for i in 0..5 {
                hl.line(&format!("{i} {}\n", "x".repeat(100)));
            }
        })
        .join()
        .unwrap();
        let text = t.join().unwrap();
        hl.slow_ms.store(0, Ordering::SeqCst);
        hl.flush(Duration::from_secs(5));
        let last = std::fs::read_to_string(dir.join("host.log")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(text.contains("正在写的一行"), "记完返回了，这一行不在 host.log 和 .1 里：{text:?}");
        assert!(last.starts_with("4 x"), "排着的 5 行没按先后写完：{last:?}");
    }

    /// 界面线程排着的超过上限：多出来的丢掉，不等、不涨内存；写的线程补记丢了几行。
    #[test]
    fn ui_queue_is_bounded() {
        let (dir, hl) = host_log("cap", super::MAX);
        hl.slow_ms.store(200, Ordering::SeqCst);
        let big = "y".repeat(super::QUEUE_MAX / 2);
        std::thread::spawn(move || {
            super::nowait_on_this_thread();
            for i in 0..4 {
                hl.line(&format!("{i} {big}\n"));
            }
        })
        .join()
        .unwrap();
        let queued = hl.lock().bytes;
        hl.slow_ms.store(0, Ordering::SeqCst);
        hl.flush(Duration::from_secs(5));
        let text = std::fs::read_to_string(dir.join("host.log")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(queued <= super::QUEUE_MAX, "排着 {queued} 字节");
        assert!(text.contains("行日志没记下"), "没补记丢了几行");
    }

    #[test]
    fn utc_format_shape() {
        let s = super::utc_now();
        assert_eq!(s.len(), 24, "{s}");
        assert!(s.starts_with("20") && s.ends_with('Z'));
    }

    /// 任务 21（审查 2-8）：日志目录不可写、文件可写：换不成文件时不再往里写，文件不超过上限加一行。
    #[test]
    fn rotate_failure_stops_growth() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let dir = std::env::temp_dir().join(format!("fy-log-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (p, h) = (dir.join("p.log"), dir.join("host.log"));
        let max = 4096;
        let r = super::Rotating::new(p.clone(), max);
        r.line("先建好文件");
        let hl: &'static super::HostLog = Box::leak(Box::new(super::HostLog::new(max)));
        hl.set(h.clone());
        hl.line("先建好文件\n");
        mode(&dir, 0o500);
        let one = "x".repeat(100);
        for _ in 0..200 {
            r.line(&one);
            hl.line(&format!("{one}\n"));
        }
        let (np, nh) = (std::fs::metadata(&p).unwrap().len(), std::fs::metadata(&h).unwrap().len());
        // 改回来以后能换文件，接着写（任务 23，C8：新文件在、恢复以后写的几行都在新文件里，旧的 .1 里没有）
        mode(&dir, 0o700);
        for i in 0..3 {
            r.line(&format!("恢复以后 {i}"));
            hl.line(&format!("恢复以后 {i}\n"));
        }
        let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        let (newp, oldp) = (read(p.clone()), read(dir.join("p.log.1")));
        let (newh, oldh) = (read(h.clone()), read(dir.join("host.log.1")));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(np <= max, "插件日志 {np} 字节，超过 {max}");
        assert!(nh <= max + 200, "host.log {nh} 字节，超过 {max} 加一行");
        assert!(!oldp.is_empty() && !oldh.is_empty(), "目录改回可写以后没换文件");
        for (name, new, old) in [("p.log", &newp, &oldp), ("host.log", &newh, &oldh)] {
            assert!(
                (0..3).all(|i| new.contains(&format!("恢复以后 {i}"))),
                "{name}：恢复以后写的不在新文件里：{new:?}"
            );
            assert!(!old.contains("恢复以后"), "{name}：恢复以后写的进了旧文件");
            assert!(!new.contains(&one), "{name}：新文件里还有旧内容");
        }
    }
}
