//! 私有文件：目录 `0700`，文件 `0600`，先写在旁边再换过去，读到的不是旧的就是新的。
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// 私有文件最大读这么多。
const MAX: u64 = 4 * 1024 * 1024;

/// 建目录（连着上层一起）。已经有的，把别人的权限收掉。
pub fn private_dir(p: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(p)?;
    if fs::metadata(p)?.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    // 不跟着软链接走：别处的文件不会被写到
    o.write(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    o
}

pub fn open_private(p: &Path) -> io::Result<File> {
    options().truncate(false).open(p)
}

/// 只读打开。是符号链接的不跟着走（`ELOOP`）；是管道的也不会停在这里等人来写。
pub fn open_read(p: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)
}

/// 写到旁边的临时文件，`fill` 写完再换过去。
pub fn replace(p: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let name = p.file_name().and_then(|n| n.to_str()).ok_or(io::ErrorKind::InvalidInput)?;
    let tmp = p.with_file_name(format!(".{name}.{}.tmp", crate::random_hex(6)));
    let r = (|| {
        let mut f = options().create_new(true).open(&tmp)?;
        // 创建时的权限还要过一遍 umask，这里说定
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        fill(&mut f)?;
        drop(f);
        fs::rename(&tmp, p)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

pub fn write_private(p: &Path, b: &[u8]) -> io::Result<()> {
    if let Some(d) = p.parent() {
        private_dir(d)?;
    }
    replace(p, |f| {
        f.write_all(b)?;
        // 登录、令牌丢了要人重来：落了盘再换
        f.sync_all()
    })
}

/// 读一个放着密钥的文件。没有是 `None`；别人也读得到的，先把权限收紧。
pub fn read_private(p: &Path) -> io::Result<Option<Vec<u8>>> {
    let f = match open_read(p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(io::Error::other("它是符号链接，这里只认真的文件")),
        Err(e) => return Err(e),
    };
    if f.metadata()?.permissions().mode() & 0o077 != 0 {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let mut b = vec![];
    f.take(MAX).read_to_end(&mut b)?;
    Ok(Some(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_can_read() {
        let d = std::env::temp_dir().join(format!("fyf-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let p = d.join("a/b.json");
        write_private(&p, b"1").unwrap();
        write_private(&p, b"22").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&p), mode(&d.join("a"))), (0o600, 0o700));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_private(&p).unwrap().unwrap(), b"22");
        assert_eq!(mode(&p), 0o600, "放宽了的收回来");
        assert_eq!(read_private(&d.join("none")).unwrap(), None);
        // 符号链接不跟着走，指着的文件也不动它的权限
        let (far, link) = (d.join("far.json"), d.join("a/link.json"));
        fs::write(&far, b"3").unwrap();
        fs::set_permissions(&far, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&far, &link).unwrap();
        assert!(read_private(&link).unwrap_err().to_string().contains("符号链接"));
        assert_eq!(mode(&far), 0o644);
        fs::remove_file(&link).unwrap();
        // 写到一半失败：原来的还在，不留临时文件
        assert!(replace(&p, |_| Err(io::ErrorKind::Other.into())).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"22");
        assert_eq!(fs::read_dir(d.join("a")).unwrap().count(), 1);
        fs::remove_dir_all(&d).unwrap();
    }
}
