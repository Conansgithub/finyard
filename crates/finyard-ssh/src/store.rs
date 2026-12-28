//! 主机列表 `$FINYARD_DATA_DIR/hosts.toml` 与钥匙串凭据管理。
//! 支持主机配置、跳板链校验以及先写临时文件再原子改名的持久化策略。`hosts.toml` 仅由主循环读写。
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    #[default]
    Password,
    Key,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    /// 私钥路径（`auth = "key"` 时），可以 `~` 开头。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// 跳板机：另一台的 id，空是直连。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub jump: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub last_unix_ms: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Default for Host {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: AuthMethod::Password,
            key: String::new(),
            jump: String::new(),
            last_unix_ms: 0,
        }
    }
}

impl Host {
    pub fn target(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }

    /// 连法变了（地址、端口、用户、登录方式、私钥）：钥匙串里存的密码、口令对不上了，要删。
    pub fn login_changed(&self, new: &Host) -> bool {
        (&self.host, self.port, &self.user, self.auth, &self.key) != (&new.host, new.port, &new.user, new.auth, &new.key)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    import_asked: bool,
    host: Vec<Host>,
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    file: File,
}

impl Store {
    /// 读 `hosts.toml`。没有是空的；格式不对：原文件改名成 `hosts.toml.bad-<毫秒>` 留着，从空的开始；
    /// 读不了（没权限这类）：不改名，从空的开始，这次运行不写它。返回的第二项是给人看的一行。
    pub fn open(path: PathBuf) -> (Self, Option<String>) {
        let read = match std::fs::read_to_string(&path) {
            Ok(t) => toml::from_str::<File>(&t).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(File::default()),
            Err(e) => {
                let note = format!("读不了主机列表 {}（{e}），这次先不写它", path.display());
                return (
                    Self {
                        path: PathBuf::new(),
                        file: File::default(),
                    },
                    Some(note),
                );
            }
        };
        match read {
            Ok(file) => (Self { path, file }, None),
            Err(why) => {
                let bad = path.with_extension(format!("toml.bad-{}", crate::now_ms()));
                let note = match std::fs::rename(&path, &bad) {
                    Ok(()) => format!("主机列表坏了（{why}），原来的存成了 {}", bad.display()),
                    Err(e) => format!("主机列表坏了（{why}），改名留着也失败了（{e}），先不写它"),
                };
                let keep = bad.exists();
                let mut s = Self { path, file: File::default() };
                if !keep {
                    // 改名没成：不能拿空的盖掉原文件
                    s.path = PathBuf::new();
                }
                (s, Some(note))
            }
        }
    }

    /// 写回去（临时文件再改名，只有自己能读写）。
    pub fn save(&self) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Err("主机列表读不了或者坏了没留住，这次不写".into());
        }
        let text = toml::to_string_pretty(&self.file).map_err(|e| e.to_string())?;
        write_atomic(&self.path, &text).map_err(|e| format!("写 {} 失败：{e}", self.path.display()))
    }

    /// 这次读进来了（没有文件也算）。读不了、坏了又没改名留住的：假，这次不写它。
    pub fn loaded(&self) -> bool {
        !self.path.as_os_str().is_empty()
    }

    pub fn hosts(&self) -> &[Host] {
        &self.file.host
    }

    pub fn host(&self, id: &str) -> Option<&Host> {
        self.file.host.iter().find(|h| h.id == id)
    }

    pub fn import_asked(&self) -> bool {
        self.file.import_asked
    }

    pub fn set_import_asked(&mut self) {
        self.file.import_asked = true;
    }

    /// 新加（`id` 空的，编一个 `h` 加 8 位随机十六进制）或者改。返回 id。
    /// 随机的号：两个数据目录、坏档从空的开始，都不会编出和钥匙串里旧账户一样的号。
    pub fn upsert(&mut self, mut h: Host) -> String {
        while h.id.is_empty() {
            // SAFETY: arc4random 没有前提条件
            let id = format!("h{:08x}", unsafe { libc::arc4random() });
            if self.host(&id).is_none() {
                h.id = id;
            }
        }
        let id = h.id.clone();
        match self.file.host.iter_mut().find(|x| x.id == id) {
            Some(x) => *x = h,
            None => self.file.host.push(h),
        }
        id
    }

    pub fn remove(&mut self, id: &str) -> Option<Host> {
        let i = self.file.host.iter().position(|h| h.id == id)?;
        Some(self.file.host.remove(i))
    }

    pub fn touch(&mut self, id: &str, ms: u64) {
        if let Some(h) = self.file.host.iter_mut().find(|h| h.id == id) {
            h.last_unix_ms = ms;
        }
    }

    /// 连这台要过的整条链：第一跳在前，目标在最后。跳板删了、绕回来了：返回原因。
    pub fn chain(&self, id: &str) -> Result<Vec<Host>, String> {
        let mut chain = vec![self.host(id).ok_or("这台主机删了")?.clone()];
        while let Some(next) = chain.last().map(|h| h.jump.clone()).filter(|j| !j.is_empty()) {
            let last = chain.last().map(|h| h.name.clone()).unwrap_or_default();
            if chain.iter().any(|h| h.id == next) {
                return Err(format!("「{last}」的跳板绕回来了"));
            }
            chain.push(self.host(&next).ok_or_else(|| format!("「{last}」的跳板删了"))?.clone());
        }
        chain.reverse();
        Ok(chain)
    }
}

/// 开头的 `~` 换成家目录。
pub fn expand_tilde(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        (None, Some(home)) if path == "~" => home,
        _ => PathBuf::from(path),
    }
}

/// 先写临时文件再改名：写到一半被杀也不会坏原文件。只有自己能读写。
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // 带进程号：两个进程（测试里的上一代）不会写同一个临时文件
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    if crate::test_hook("FINYARD_SSH_TEST_SAVE_DIE") {
        // 写了一半被杀（`s_hosts_file`）
        std::process::exit(9);
    }
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// 秘密的种类：钥匙串里的账户是 `<主机 id>/password`、`<主机 id>/passphrase`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Password,
    Passphrase,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Password => "password",
            Kind::Passphrase => "passphrase",
        }
    }
}

/// 钥匙串（服务名 `finyard.ssh`）。测试构建设了 `FINYARD_SSH_TEST_SECRETS=<文件>` 时换成那个文件，不碰钥匙串。
pub mod secrets {
    use super::Kind;
    const SERVICE: &str = "finyard.ssh";

    fn test_file() -> Option<std::path::PathBuf> {
        if !cfg!(feature = "testhooks") {
            return None;
        }
        std::env::var_os("FINYARD_SSH_TEST_SECRETS").map(Into::into)
    }

    fn account(id: &str, kind: Kind) -> String {
        format!("{id}/{}", kind.name())
    }

    fn read_file(f: &std::path::Path) -> std::collections::BTreeMap<String, String> {
        std::fs::read_to_string(f).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    /// 没存过、读不出：`None`。
    pub fn get(id: &str, kind: Kind) -> Option<String> {
        if let Some(f) = test_file() {
            return read_file(&f).get(&account(id, kind)).cloned();
        }
        keyring::Entry::new(SERVICE, &account(id, kind)).and_then(|e| e.get_password()).ok()
    }

    pub fn set(id: &str, kind: Kind, value: &str) -> Result<(), String> {
        if let Some(f) = test_file() {
            let mut m = read_file(&f);
            m.insert(account(id, kind), value.into());
            let t = toml::to_string(&m).map_err(|e| e.to_string())?;
            return super::write_atomic(&f, &t).map_err(|e| e.to_string());
        }
        keyring::Entry::new(SERVICE, &account(id, kind))
            .and_then(|e| e.set_password(value))
            .map_err(|e| format!("存进钥匙串失败：{e}"))
    }

    /// 删这台的两项；本来就没有也算成。
    pub fn delete_all(id: &str) {
        for kind in [Kind::Password, Kind::Passphrase] {
            if let Some(f) = test_file() {
                let mut m = read_file(&f);
                if m.remove(&account(id, kind)).is_some()
                    && let Ok(t) = toml::to_string(&m)
                {
                    let _ = super::write_atomic(&f, &t);
                }
            } else if let Ok(e) = keyring::Entry::new(SERVICE, &account(id, kind)) {
                let _ = e.delete_credential();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fy-ssh-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("hosts.toml")
    }

    #[test]
    fn ids_not_reused_and_roundtrip() {
        let p = tmp("ids");
        let (mut s, note) = Store::open(p.clone());
        assert!(note.is_none());
        let a = s.upsert(Host {
            name: "a".into(),
            ..Host::default()
        });
        let b = s.upsert(Host {
            name: "b".into(),
            jump: a.clone(),
            ..Host::default()
        });
        s.remove(&b);
        let c = s.upsert(Host {
            name: "c".into(),
            ..Host::default()
        });
        for id in [&a, &b, &c] {
            assert!(id.len() == 9 && id.starts_with('h') && id[1..].chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        }
        assert!(a != b && b != c && a != c);
        s.set_import_asked();
        s.save().unwrap();
        let (s2, _) = Store::open(p);
        assert_eq!(s2.hosts().len(), 2);
        assert!(s2.import_asked());
        assert_eq!(s2.host(&c).unwrap().name, "c");
    }

    #[test]
    fn unreadable_file_not_renamed() {
        let p = tmp("unreadable");
        std::fs::create_dir_all(&p).unwrap(); // 目录读不成文件
        let (s, note) = Store::open(p.clone());
        assert!(note.unwrap().contains("读不了"));
        assert!(p.is_dir(), "没被改名");
        assert!(s.save().is_err(), "这次不写");
    }

    #[test]
    fn chain_and_loops() {
        let (mut s, _) = Store::open(tmp("chain"));
        let a = s.upsert(Host {
            name: "a".into(),
            ..Host::default()
        });
        let b = s.upsert(Host {
            name: "b".into(),
            jump: a.clone(),
            ..Host::default()
        });
        let ids: Vec<String> = s.chain(&b).unwrap().into_iter().map(|h| h.id).collect();
        assert_eq!(ids, [a.clone(), b.clone()]);
        let mut h = s.host(&a).unwrap().clone();
        h.jump = b.clone();
        s.upsert(h);
        assert!(s.chain(&b).unwrap_err().contains("绕回来"));
        s.remove(&a);
        assert!(s.chain(&b).unwrap_err().contains("删了"));
    }

    #[test]
    fn bad_file_kept_aside() {
        let p = tmp("bad");
        std::fs::write(&p, "这不是 toml [[[").unwrap();
        let (s, note) = Store::open(p.clone());
        assert!(s.hosts().is_empty());
        let note = note.unwrap();
        assert!(note.contains("坏了"), "{note}");
        let kept: Vec<_> = std::fs::read_dir(p.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("hosts.toml.bad-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), "这不是 toml [[[");
        s.save().unwrap();
        assert!(p.exists());
    }
}
