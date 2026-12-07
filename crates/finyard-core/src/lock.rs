//! 同一个数据目录只能有一个主程序（A3）。
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;

/// 拿到锁就返回锁文件，进程活着时一直拿着它；别人拿着时返回 `Ok(None)`。
/// 已有的根目录和锁文件不会被改：只打开，不截断、不写。
/// std 打开文件时总是带「执行时关闭」，插件拿不到这个描述符。
pub fn acquire(root: &Path) -> std::io::Result<Option<File>> {
    std::fs::create_dir_all(root)?;
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("finyard.lock"))?;
    // SAFETY: f 在这次调用期间一直有效。
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(f));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(e) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn second_lock_in_same_process_fails() {
        let dir = std::env::temp_dir().join(format!("fy-lock-{}", std::process::id()));
        let first = super::acquire(&dir).unwrap();
        assert!(first.is_some());
        // flock 按打开的文件算，同一进程再开一次也拿不到。
        assert!(super::acquire(&dir).unwrap().is_none());
        drop(first);
        // 同一进程里别的测试在起子进程：fork 出来、还没 exec 的子进程带着这个描述符的副本，
        // 锁跟着打开的文件走，要等它 exec 时关掉副本才放。所以 drop 以后可能晚一点才拿得到，最多等 2 秒。
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let again = loop {
            let l = super::acquire(&dir).unwrap();
            if l.is_some() || std::time::Instant::now() >= end {
                break l;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(again.is_some(), "drop 以后 2 秒还拿不到锁");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
