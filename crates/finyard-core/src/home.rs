//! 数据根目录（A2）和「先写临时文件再改名」。
use std::io::Write;
use std::path::{Path, PathBuf};

/// `FINYARD_HOME`，没设就是 `~/Library/Application Support/finyard`。
pub fn root() -> PathBuf {
    if let Some(h) = std::env::var_os("FINYARD_HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Application Support/finyard")
}

/// 写一半崩了也不会留下半个文件：先写同目录的临时文件、落盘，再改名盖过去。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let r = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// `settings.json`、`layout.json` 最大 1 MiB（任务 23 定的，写在 `docs/protocol.md`）。正常的只有几 KB。
pub const DATA_MAX: u64 = 1 << 20;

/// 测试用：读的过程中两个时刻插一手（C7）。`between`：看过以后、打开以前；`opened`：打开以后、读以前；
/// `read`：读到了多少字节（上限加 1 以内才对）。
#[derive(Default)]
pub(crate) struct ReadHooks<'a> {
    pub between: Option<&'a dyn Fn()>,
    pub opened: Option<&'a dyn Fn()>,
    pub read: Option<&'a dyn Fn(usize)>,
}

/// 限长读一个文件：只读普通文件（解开软链接以后），超过 `max` 字节算错。没有这个文件返回 `Ok(None)`。
/// 管道、设备文件一律不读：没人写的管道一打开就卡住，`/dev/zero` 读不到头。
/// 读的时候也按上限截断，不信先看到的大小（任务 21 读清单的做法，任务 23 设置、排法也用）。
pub fn read_capped(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    read_capped_with(path, max, &ReadHooks::default())
}

pub(crate) fn read_capped_with(path: &Path, max: u64, hooks: &ReadHooks) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let size = if max >= 1 << 20 {
        format!("{} MiB", max >> 20)
    } else {
        format!("{} KiB", max >> 10)
    };
    let check = |m: std::io::Result<std::fs::Metadata>| -> Result<(), String> {
        let m = m.map_err(|e| format!("读不出 {name}：{e}"))?;
        if !m.is_file() {
            return Err(format!("{name} 不是普通文件"));
        }
        if m.len() > max {
            return Err(format!("{name} 超过 {size}"));
        }
        Ok(())
    };
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        m => check(m)?,
    }
    if let Some(h) = hooks.between {
        h();
    }
    // 看过到打开之间可能被换成管道：带 O_NONBLOCK 打开管道不会卡住，打开以后再看一次是不是普通文件
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("读不出 {name}：{e}"))?;
    check(f.metadata())?;
    if let Some(h) = hooks.opened {
        h();
    }
    let mut buf = vec![];
    f.take(max + 1).read_to_end(&mut buf).map_err(|e| format!("读不出 {name}：{e}"))?;
    if let Some(h) = hooks.read {
        h(buf.len());
    }
    if buf.len() as u64 > max {
        return Err(format!("{name} 超过 {size}"));
    }
    Ok(Some(buf))
}

/// 自己的数据文件读不出来时怎么办的（A2、E2）。
#[derive(Clone, Debug, PartialEq)]
pub enum SetAside {
    /// 原文件改名成了这个
    Moved(PathBuf),
    /// 改名也失败了（带原因）。这次运行不能再往原文件里写，不然就盖掉了
    Stuck(String),
}

/// 读自己的数据文件（`settings.json`、`layout.json`）。两处都用这一个函数（任务 21）。
/// 没有这个文件：`Ok(None)`。读失败（比如权限被改了）、`parse` 说坏了：原文件改名成 `<名>.bad-<时间>`，
/// 记日志，返回 `Err(Moved)`。不改名的话，之后一存就把它盖掉。改名也失败：`Err(Stuck)`。
/// 用 [`read_capped`] 读（R3-1）：管道、设备文件、超过 [`DATA_MAX`] 的都算读不出来，不卡、不吃内存。
pub fn load_or_set_aside<T>(path: &Path, parse: impl FnOnce(&[u8]) -> Result<T, String>) -> Result<Option<T>, SetAside> {
    let why = match read_capped(path, DATA_MAX) {
        Ok(Some(b)) => match parse(&b) {
            Ok(v) => return Ok(Some(v)),
            Err(e) => e,
        },
        Ok(None) => return Ok(None),
        Err(e) => e,
    };
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let stamp: String = crate::log::utc_now().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let to = path.with_file_name(format!("{name}.bad-{stamp}"));
    match std::fs::rename(path, &to) {
        Ok(()) => {
            crate::log::log(&format!("{name} 坏了，原文件改名为 {}，这次用默认值。原因：{why}", to.display()));
            Err(SetAside::Moved(to))
        }
        Err(e) => {
            let why = format!("{why}；改名也失败：{e}");
            crate::log::log(&format!("{name} 坏了，这次用默认值，这次运行不写它。原因：{why}"));
            Err(SetAside::Stuck(why))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn write_atomic_replaces_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("fy-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.json");
        super::write_atomic(&p, b"1").unwrap();
        super::write_atomic(&p, b"22").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"22");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn mkfifo(p: &std::path::Path) {
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: c 是以 0 结尾的路径
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    /// 在另一个线程上跑，3 秒没完算卡住。
    fn in_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(3)).expect("3 秒没读完：卡住了")
    }

    /// 任务 23（R3-1）：设置、排法是没人写的管道、指向 /dev/zero 的软链接、超过 1 MiB 的普通文件：
    /// 马上算读不出来，改名留底（改的是管道、软链接本身），不卡、不吃内存。正好 1 MiB 的照常交给 parse。
    #[test]
    fn set_aside_pipe_device_and_big() {
        use super::{DATA_MAX, SetAside, load_or_set_aside};
        let dir = std::env::temp_dir().join(format!("fy-aside-odd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        for what in ["pipe", "zero", "big"] {
            match what {
                "pipe" => mkfifo(&p),
                "zero" => std::os::unix::fs::symlink("/dev/zero", &p).unwrap(),
                _ => std::fs::File::create(&p).unwrap().set_len(DATA_MAX + 1).unwrap(),
            }
            let p2 = p.clone();
            let r = in_time(move || load_or_set_aside(&p2, |b| Ok(b.len())));
            let Err(SetAside::Moved(to)) = r else { panic!("{what}：{r:?}") };
            assert!(std::fs::symlink_metadata(&p).is_err() && std::fs::symlink_metadata(&to).is_ok(), "{what}");
            std::fs::remove_file(&to).unwrap();
        }
        std::fs::File::create(&p).unwrap().set_len(DATA_MAX).unwrap();
        assert_eq!(load_or_set_aside(&p, |b| Ok(b.len())), Ok(Some(DATA_MAX as usize)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 任务 23（C7）：三道保护各自要管用。样本不是事先摆好的：
    /// 看过以后、打开以前把普通文件换成管道（去掉不阻塞打开就卡住，去掉打开后复查就读成空的）；
    /// 打开以后让文件继续长到超过上限 1 MiB（去掉限长读就整个读进来）。清单和设置、排法用的是同一个函数。
    #[test]
    fn capped_read_guards_hold_under_swaps() {
        use super::{ReadHooks, read_capped_with};
        let dir = std::env::temp_dir().join(format!("fy-capped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let max = crate::manifest::MAX_BYTES;
        let p = dir.join("plugin.toml");
        std::fs::write(&p, "id = \"a\"\n").unwrap();
        let p2 = p.clone();
        let r = in_time(move || {
            let swap = || {
                std::fs::remove_file(&p2).unwrap();
                mkfifo(&p2);
            };
            read_capped_with(
                &p2,
                max,
                &ReadHooks {
                    between: Some(&swap),
                    ..Default::default()
                },
            )
        });
        assert_eq!(r, Err("plugin.toml 不是普通文件".to_string()), "看过以后换成管道");
        std::fs::remove_file(&p).unwrap();
        std::fs::write(&p, "id = \"a\"\n").unwrap();
        let got = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (p2, g2) = (p.clone(), got.clone());
        let r = in_time(move || {
            let grow = || std::fs::OpenOptions::new().write(true).open(&p2).unwrap().set_len(max + (1 << 20)).unwrap();
            let seen = |n: usize| g2.store(n, std::sync::atomic::Ordering::SeqCst);
            read_capped_with(
                &p2,
                max,
                &ReadHooks {
                    opened: Some(&grow),
                    read: Some(&seen),
                    ..Default::default()
                },
            )
        });
        let n = got.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(r, Err("plugin.toml 超过 64 KiB".to_string()), "打开以后长大");
        assert!(n as u64 <= max + 1, "读进来 {n} 字节，超过上限加 1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 任务 21：读失败也改名留底；改名失败回 Stuck，原文件不动。测完权限改回来再删。
    #[test]
    fn set_aside_on_read_failure() {
        use super::{SetAside, load_or_set_aside};
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fy-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        let ok = |b: &[u8]| Ok(b.to_vec());
        assert_eq!(load_or_set_aside(&p, ok), Ok(None));
        std::fs::write(&p, b"keep").unwrap();
        assert_eq!(load_or_set_aside(&p, ok), Ok(Some(b"keep".to_vec())));
        // 坏了
        let r = load_or_set_aside(&p, |_| Err::<(), _>("坏".into()));
        let Err(SetAside::Moved(to)) = r else { panic!("{r:?}") };
        assert_eq!(std::fs::read(&to).unwrap(), b"keep");
        assert!(!p.exists());
        std::fs::remove_file(&to).unwrap();
        // 读不出来（不可读）
        std::fs::write(&p, b"keep").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = load_or_set_aside(&p, ok);
        let Err(SetAside::Moved(to)) = r else { panic!("{r:?}") };
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"keep");
        std::fs::remove_file(&to).unwrap();
        // 读不出来，目录也不可写：改不了名，原文件还在
        std::fs::write(&p, b"keep").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let r = load_or_set_aside(&p, ok);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(r, Err(SetAside::Stuck(_))), "{r:?}");
        assert_eq!(std::fs::read(&p).unwrap(), b"keep");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
