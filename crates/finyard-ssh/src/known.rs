//! 自己核对 known_hosts。russh 0.65.1 的 `known_host_keys_path` 把打不开的文件当空的、
//! 同一台换了算法的钥匙当「没记过」、不认 `@revoked`、注释行不算行号，所以不用它判。规矩：
//! - 文件在但读不了：拒连。
//! - `@revoked` 的那把钥匙（主机名对得上）：拒连。
//! - 这台在任何一个文件里有记录：有一条钥匙对得上就信任；一条都对不上就拒连，不管算法，报第一条记录的文件和行。
//! - 都没有记录：不认识，问人。
//!
//! 主机名的写法照 OpenSSH：端口 22 写 `host`，别的写 `[host]:port`；逗号分开的几个；`!` 开头的排除；`*`、`?` 通配；
//! `|1|盐|散列` 是 HMAC-SHA1。
//! - 这台对得上一行 `@cert-authority`（给它配了主机证书）：拒连。这一版不认主机证书，不能降成「第一次连、问人」。
//!
//! 文件只读普通文件、最多 8 MiB，打开时不等（指到管道、设备的不会卡住）。
use data_encoding::BASE64;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::PublicKey;
use sha1::Sha1;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Trusted,
    Unknown,
    Changed {
        file: PathBuf,
        line: usize,
    },
    Revoked {
        file: PathBuf,
        line: usize,
    },
    Unreadable {
        file: PathBuf,
        why: String,
    },
    /// 这台配了主机证书（`@cert-authority`），这一版不认
    CertAuthority {
        file: PathBuf,
        line: usize,
    },
}

/// known_hosts 最多读这么大
const MAX_KNOWN: u64 = 8 << 20;

/// 只读普通文件、最多 `max` 字节。打开时不等（管道、设备不会卡住），打开以后再看是不是普通文件。
pub fn read_regular(path: &Path, max: u64) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "不是普通文件"));
    }
    let too_big = || Error::new(ErrorKind::InvalidInput, format!("超过 {} KiB", max / 1024));
    if m.len() > max {
        return Err(too_big());
    }
    let mut text = String::new();
    f.take(max + 1).read_to_string(&mut text)?;
    if text.len() as u64 > max {
        return Err(too_big());
    }
    Ok(text)
}

/// 记一台新信任的：追加一行，写完、落盘才算成（russh 的 `learn_known_hosts_path` 用带缓冲的写，最后一次写的错会被丢掉）。
pub fn learn(path: &Path, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let old = match read_regular(path, MAX_KNOWN) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let name = if port == 22 { host.to_string() } else { format!("[{host}]:{port}") };
    let key = key.to_openssh().map_err(std::io::Error::other)?;
    let sep = if old.is_empty() || old.ends_with('\n') { "" } else { "\n" };
    let mut o = std::fs::OpenOptions::new();
    o.append(true).create(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path)?;
    f.write_all(format!("{sep}{name} {key}\n").as_bytes())?;
    f.sync_all()
}

pub fn check(files: &[&Path], host: &str, port: u16, key: &PublicKey) -> Verdict {
    let name = if port == 22 { host.to_string() } else { format!("[{host}]:{port}") };
    let (mut trusted, mut changed) = (false, None);
    for file in files {
        let text = match read_regular(file, MAX_KNOWN) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Verdict::Unreadable {
                    file: file.to_path_buf(),
                    why: e.to_string(),
                };
            }
        };
        for (i, line) in text.lines().enumerate() {
            let mut f = line.split_whitespace();
            let Some(mut first) = f.next().filter(|w| !w.starts_with('#')) else {
                continue;
            };
            let mut revoked = false;
            if first.starts_with('@') {
                let Some(next) = f.next() else { continue };
                match first {
                    "@revoked" => revoked = true,
                    "@cert-authority" if host_matches(&name, next) => {
                        let (file, line) = (file.to_path_buf(), i + 1);
                        return Verdict::CertAuthority { file, line };
                    }
                    _ => continue,
                }
                first = next;
            }
            if !host_matches(&name, first) {
                continue;
            }
            let _alg = f.next();
            // 钥匙读不懂的记录也算「记过、对不上」：宁可拒连
            let same = f
                .next()
                .and_then(|b| russh::keys::parse_public_key_base64(b).ok())
                .is_some_and(|k| k.key_data() == key.key_data());
            let at = || (file.to_path_buf(), i + 1);
            match (revoked, same) {
                (true, true) => {
                    let (file, line) = at();
                    return Verdict::Revoked { file, line };
                }
                (true, false) => {}
                (false, true) => trusted = true,
                (false, false) => {
                    changed.get_or_insert_with(at);
                }
            }
        }
    }
    match (trusted, changed) {
        (true, _) => Verdict::Trusted,
        (false, Some((file, line))) => Verdict::Changed { file, line },
        (false, None) => Verdict::Unknown,
    }
}

/// 一行的主机名那一栏对不对得上 `name`（`host` 或 `[host]:port`）。有一个排除的对上了就不算。
fn host_matches(name: &str, field: &str) -> bool {
    let mut hit = false;
    for p in field.split(',') {
        if let Some(neg) = p.strip_prefix('!') {
            if crate::import::wildcard_match(neg, name) {
                return false;
            }
        } else if let Some(h) = p.strip_prefix("|1|") {
            hit |= hashed_matches(name, h);
        } else {
            hit |= crate::import::wildcard_match(p, name);
        }
    }
    hit
}

fn hashed_matches(name: &str, salt_hash: &str) -> bool {
    let Some((salt, hash)) = salt_hash.split_once('|') else { return false };
    let (Ok(salt), Ok(hash)) = (BASE64.decode(salt.as_bytes()), BASE64.decode(hash.as_bytes())) else {
        return false;
    };
    Hmac::<Sha1>::new_from_slice(&salt).is_ok_and(|m| m.chain_update(name).verify_slice(&hash).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIEztW2/wq63DFiLY8YjofZvyPdt+P+ewZdKR61Mv9BwK";
    const B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIARbbDm1j5fUnFMR/mpWuYmotzsi7MG+HD4DLuGT/Vge";
    const C: &str =
        "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBF7WjvdGjdCbZM/J0+v0uFk3zR9sSs3P09kz9jPvqLU7PDSycPOnw6zF4WulzYC2PSYsD66nayx5sqwS9HmaLo8=";

    fn key(b: &str) -> PublicKey {
        russh::keys::parse_public_key_base64(b).unwrap()
    }

    fn file(name: &str, text: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("fy-ssh-known-{name}-{}", std::process::id()));
        std::fs::write(&p, text).unwrap();
        p
    }

    fn hashed(name: &str) -> String {
        let salt = [7u8; 20];
        let h = Hmac::<Sha1>::new_from_slice(&salt).unwrap().chain_update(name).finalize().into_bytes();
        format!("|1|{}|{}", BASE64.encode(&salt), BASE64.encode(&h))
    }

    #[test]
    fn verdicts() {
        let f = file(
            "a",
            &format!(
                "# 注释算一行\n\nexample.com ssh-ed25519 {A}\n[10.0.0.1]:2422,other ssh-ed25519 {B}\n{} ssh-ed25519 {A}\n*.wild,!no.wild ssh-ed25519 {B}\n@revoked bad.host ssh-ed25519 {A}\n@cert-authority *.ca ssh-ed25519 {B}\n",
                hashed("[hashed.host]:2200")
            ),
        );
        let ck = |h: &str, port: u16, k: &str| check(&[f.as_path()], h, port, &key(k));
        assert_eq!(ck("example.com", 22, A), Verdict::Trusted);
        // 换了一把（同算法）、换了算法：都算变了，行号按文件里的实际行
        assert_eq!(ck("example.com", 22, B), Verdict::Changed { file: f.clone(), line: 3 });
        assert_eq!(ck("example.com", 22, C), Verdict::Changed { file: f.clone(), line: 3 });
        assert_eq!(ck("10.0.0.1", 2422, B), Verdict::Trusted);
        assert_eq!(ck("10.0.0.1", 22, B), Verdict::Unknown);
        assert_eq!(ck("hashed.host", 2200, A), Verdict::Trusted);
        assert_eq!(ck("hashed.host", 2200, B), Verdict::Changed { file: f.clone(), line: 5 });
        assert_eq!(ck("x.wild", 22, B), Verdict::Trusted);
        assert_eq!(ck("no.wild", 22, B), Verdict::Unknown);
        assert_eq!(ck("bad.host", 22, A), Verdict::Revoked { file: f.clone(), line: 7 });
        assert_eq!(ck("bad.host", 22, B), Verdict::Unknown);
        assert_eq!(ck("x.ca", 22, B), Verdict::CertAuthority { file: f.clone(), line: 8 });
        assert_eq!(ck("y.other", 22, B), Verdict::Unknown);
        // 记新的：追加一行，之后认得；文件没以换行结尾的先补一个
        let g = file("learn", &format!("example.com ssh-ed25519 {A}"));
        learn(&g, "new.host", 2422, &key(B)).unwrap();
        assert_eq!(check(&[g.as_path()], "new.host", 2422, &key(B)), Verdict::Trusted);
        assert_eq!(check(&[g.as_path()], "example.com", 22, &key(A)), Verdict::Trusted);
        let _ = std::fs::remove_file(&g);
        // 读得到的文件里没有、另一个文件在但读不了：拒连
        let dir = std::env::temp_dir().join(format!("fy-ssh-known-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            check(&[f.as_path(), dir.as_path()], "new.host", 22, &key(A)),
            Verdict::Unreadable { .. }
        ));
        // 不在的文件不算
        let gone = dir.join("nope");
        assert_eq!(check(&[gone.as_path()], "new.host", 22, &key(A)), Verdict::Unknown);
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
