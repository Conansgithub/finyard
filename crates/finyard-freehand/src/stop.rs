//! 叫停：一个开关，谁都能扳。扳了以后，等网络的、等人答的、睡着等重试的都马上醒。
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Stop(Arc<Inner>);

#[derive(Default)]
struct Inner {
    on: AtomicBool,
    /// 正在用的连接：叫停时掐断它，卡在读上的线程就醒了
    sock: Mutex<Option<TcpStream>>,
    lock: Mutex<()>,
    cv: Condvar,
}

/// 锁里只放简单的数据，拿着它的线程崩了也照用。
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stop {
    pub fn set(&self) {
        self.0.on.store(true, Ordering::SeqCst);
        if let Some(s) = lock(&self.0.sock).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        self.wake();
    }

    /// 开始新的一轮。
    pub fn clear(&self) {
        self.0.on.store(false, Ordering::SeqCst);
    }

    pub fn on(&self) -> bool {
        self.0.on.load(Ordering::SeqCst)
    }

    /// 叫醒在 [`Stop::wait`] 里等的，让它们再看一眼自己等的事。
    pub fn wake(&self) {
        let _g = lock(&self.0.lock);
        self.0.cv.notify_all();
    }

    /// 等到 `ready` 给出东西、被叫停或者到点。被叫停、到点都是 `None`。
    pub fn wait<T>(&self, end: Option<Instant>, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
        let mut g = lock(&self.0.lock);
        loop {
            if self.on() {
                return None;
            }
            if let Some(v) = ready() {
                return Some(v);
            }
            // 没有截止的也隔一会儿看一眼：叫醒的那一下万一错过了，不会一直睡下去
            let left = end.map_or(Duration::from_secs(1), |e| e.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return None;
            }
            g = self.0.cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// 睡这么久。返回 `true` 是中途被叫停了。
    pub fn sleep(&self, d: Duration) -> bool {
        self.wait(Some(Instant::now() + d), || None::<()>);
        self.on()
    }

    /// 登记正在用的连接。已经叫停了的当场掐断。
    pub(crate) fn hold(&self, s: &TcpStream) -> io::Result<()> {
        *lock(&self.0.sock) = Some(s.try_clone()?);
        if self.on() {
            self.set();
        }
        Ok(())
    }

    pub(crate) fn release(&self) {
        lock(&self.0.sock).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_sleepers_and_waiters() {
        let s = Stop::default();
        assert!(!s.sleep(Duration::from_millis(5)));
        let s2 = s.clone();
        let t = Instant::now();
        let h = std::thread::spawn(move || s2.sleep(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(50));
        s.set();
        assert!(h.join().unwrap() && t.elapsed() < Duration::from_secs(5));
        assert_eq!(s.wait(None, || Some(1)), None, "已经叫停了");
        s.clear();
        assert_eq!(s.wait(None, || Some(1)), Some(1));
    }
}
