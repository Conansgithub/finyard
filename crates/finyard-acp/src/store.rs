//! 存盘：每个会话一本底账 `convs/<会话号>.jsonl`（只往后加），会话列表的索引 `convs.json`，插件自己记的 `acp.json`。
//! 底账是唯一的事实来源，索引丢了、旧了都能从底账重建。
use finyard_core::reap::{self, Look};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const INDEX: &str = "convs.json";
pub const OWN: &str = "acp.json";

/// 临时文件名里的序号
static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Store {
    dir: PathBuf,
    /// `convs/` 的目录句柄：起来时核对过不是符号链接，之后的底账都经它打开（`openat`），
    /// 这一层后来被换成链接也写不到别处
    convs: fs::File,
    /// 这一次运行里已经修过尾巴的底账
    fixed: HashSet<String>,
}

/// 读出来的一本底账。
#[derive(Default)]
pub struct Ledger {
    /// 同一个 `n` 取最后一次
    pub items: BTreeMap<u64, Map<String, Value>>,
    /// 按字段取最后一次
    pub meta: Map<String, Value>,
}

impl Store {
    pub fn new(dir: &Path) -> io::Result<Store> {
        let path = dir.join("convs");
        fs::create_dir_all(&path)?;
        let convs = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("{} 不是普通的文件夹（是符号链接？），不用：{e}", path.display())))?;
        // 只有本人能进。改不了（有的网络盘不认权限）也照常用：里面的文件自己是 0600
        for d in [&fs::File::open(dir)?, &convs] {
            let _ = d.set_permissions(fs::Permissions::from_mode(0o700));
        }
        // 上次写到一半被杀留下的临时文件：只删本插件起的名字、写它的进程已经不在的、普通文件
        for e in fs::read_dir(dir)?.flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(stale_tmp_pid)
                && pid != std::process::id() as i32
                && matches!(reap::look(pid), Look::Gone)
                && e.file_type().is_ok_and(|t| t.is_file())
            {
                let _ = fs::remove_file(e.path());
            }
        }
        Ok(Store {
            dir: dir.to_path_buf(),
            convs,
            fixed: HashSet::new(),
        })
    }

    pub fn ledger_path(&self, conv: &str) -> PathBuf {
        self.dir.join("convs").join(format!("{conv}.jsonl"))
    }

    /// 经 `convs/` 的目录句柄打开一本底账：不跟符号链接，只认普通文件。
    fn open_ledger(&self, conv: &str, flags: libc::c_int) -> io::Result<fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        if conv.contains('/') {
            return Err(io::Error::other("会话号里有 /"));
        }
        let name = std::ffi::CString::new(format!("{conv}.jsonl")).map_err(io::Error::other)?;
        // SAFETY: 目录句柄有效，名字是以 0 结尾的字符串。O_NONBLOCK：名字被换成管道时不卡在打开上。
        let fd = unsafe {
            libc::openat(
                self.convs.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 刚打开的、只归这里的句柄。
        let f = unsafe { fs::File::from_raw_fd(fd) };
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("不是普通文件"));
        }
        Ok(f)
    }

    /// 往底账追加一行。这一次运行里第一次写这本之前先修尾巴。返回写完后的文件大小。
    /// 写失败了（可能写出了半行）：下一次追加之前重新修尾巴。
    pub fn append(&mut self, conv: &str, line: &Value) -> io::Result<u64> {
        if !self.fixed.contains(conv) {
            match self.open_ledger(conv, libc::O_RDWR) {
                Ok(mut f) => fix_tail(&mut f)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            self.fixed.insert(conv.to_string());
        }
        let r = (|| {
            let mut s = serde_json::to_string(line).map_err(io::Error::other)?;
            s.push('\n');
            let mut f = self.open_ledger(conv, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND)?;
            f.write_all(s.as_bytes())?;
            Ok(f.metadata()?.len())
        })();
        if r.is_err() {
            self.fixed.remove(conv);
        }
        r
    }

    pub fn read(&self, conv: &str) -> io::Result<Ledger> {
        let mut data = vec![];
        self.open_ledger(conv, libc::O_RDONLY)?.read_to_end(&mut data)?;
        parse_ledger(&data)
    }

    /// `convs/` 下全部底账：（会话号，文件大小，改动时间）。
    pub fn list(&self) -> Vec<(String, u64, std::time::SystemTime)> {
        let Ok(rd) = fs::read_dir(self.dir.join("convs")) else { return vec![] };
        rd.flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.strip_suffix(".jsonl")?.to_string();
                let m = e.metadata().ok()?;
                Some((name, m.len(), m.modified().ok()?))
            })
            .collect()
    }

    /// 读 `<数据目录>/<name>`，读不出来就是 `None`。
    pub fn read_json(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.dir.join(name)).ok()?).ok()
    }

    /// 先写临时文件再改名。临时文件每次一个新名字、只新建不打开已有的：那个名字被人换成符号链接也写不到别处；
    /// 名字已经有了（别人的）就失败，也不删它，只删这次自己建成的。
    pub fn write_json(&self, name: &str, v: &Value) -> io::Result<()> {
        let tmp = self
            .dir
            .join(format!(".{name}.{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let r = (|| {
            f.write_all(&serde_json::to_vec(v).map_err(io::Error::other)?)?;
            // 索引丢了能从底账重建，自己记的这份不能：先落盘再改名
            if name == OWN {
                f.sync_data()?;
            }
            fs::rename(&tmp, self.dir.join(name))
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }
}

/// `write_json` 起的临时文件名 `.<文件>.<进程号>.<序号>.tmp`：返回进程号。别的名字不认。
fn stale_tmp_pid(name: &str) -> Option<i32> {
    let mid = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let rest = [INDEX, OWN].into_iter().find_map(|f| mid.strip_prefix(f)?.strip_prefix('.'))?;
    let (pid, seq) = rest.split_once('.')?;
    seq.parse::<u64>().ok()?;
    pid.parse().ok().filter(|&p| p > 0)
}

/// 最后一行读不成 JSON：截掉到上一个换行。最后一行完整但没换行：补一个换行。
/// 读和改用同一个已经核对过的句柄。
fn fix_tail(f: &mut fs::File) -> io::Result<()> {
    let mut data = vec![];
    f.read_to_end(&mut data)?;
    let body = data.strip_suffix(b"\n").unwrap_or(&data);
    if body.is_empty() {
        return Ok(());
    }
    let start = body.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    if serde_json::from_slice::<Value>(&body[start..]).is_err() {
        f.set_len(start as u64)?;
    } else if body.len() == data.len() {
        f.seek(SeekFrom::End(0))?;
        f.write_all(b"\n")?;
    }
    Ok(())
}

/// 读一本底账。`n` 是 0、或者比带条目的行数还大，算底账坏了：
/// 读的人要按 `n` 补齐缺号，不能让文件里的一个数决定补多少。
fn parse_ledger(data: &[u8]) -> io::Result<Ledger> {
    let mut lg = Ledger::default();
    let mut lines = 0u64;
    for line in data.split(|&b| b == b'\n') {
        let Ok(Value::Object(mut v)) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(Value::Object(item)) = v.remove("item")
            && let Some(n) = item.get("n").and_then(Value::as_u64)
        {
            lines += 1;
            lg.items.insert(n, item);
        }
        if let Some(Value::Object(meta)) = v.remove("meta") {
            lg.meta.extend(meta);
        }
    }
    let max = lg.items.keys().next_back().copied().unwrap_or(0);
    if lg.items.contains_key(&0) || max > lines {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("底账坏了：条目编号到 {max}，带条目的只有 {lines} 行"),
        ));
    }
    Ok(lg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fya-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tail_is_fixed_before_append() {
        let d = tmp("tail");
        let mut s = Store::new(&d).unwrap();
        // 半行：截掉
        let p = s.ledger_path("a");
        fs::write(&p, "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":2,\"te").unwrap();
        s.append("a", &json!({"item": {"n": 3}})).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":3}}\n");
        // 完整但没换行：补一个
        fs::write(s.ledger_path("b"), "{\"item\":{\"n\":1}}").unwrap();
        s.append("b", &json!({"item": {"n": 2}})).unwrap();
        assert_eq!(s.read("b").unwrap().items.keys().copied().collect::<Vec<_>>(), [1, 2]);
        // 只有半行
        fs::write(s.ledger_path("c"), "{\"it").unwrap();
        s.append("c", &json!({"item": {"n": 1}})).unwrap();
        assert_eq!(fs::read_to_string(s.ledger_path("c")).unwrap(), "{\"item\":{\"n\":1}}\n");
        let _ = fs::remove_dir_all(&d);
    }

    /// 里面有对话和文件夹名：文件只有本人能读写，文件夹只有本人能进。原来松的收紧。
    #[test]
    fn only_the_owner_can_read() {
        let d = tmp("mode");
        fs::create_dir(d.join("convs")).unwrap();
        for p in [d.clone(), d.join("convs")] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(d.join(INDEX), "{}").unwrap();
        fs::set_permissions(d.join(INDEX), fs::Permissions::from_mode(0o644)).unwrap();
        let mut s = Store::new(&d).unwrap();
        s.append("a", &json!({"item": {"n": 1}})).unwrap();
        s.write_json(INDEX, &json!({})).unwrap();
        s.write_json(OWN, &json!({})).unwrap();
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!([d.clone(), d.join("convs")].map(mode), [0o700; 2]);
        assert_eq!([s.ledger_path("a"), d.join(INDEX), d.join(OWN)].map(mode), [0o600; 3]);
        let _ = fs::remove_dir_all(&d);
    }

    /// 追加失败（可能留了半行）以后，下一次追加先重新修尾巴。
    #[test]
    fn failed_append_refixes_tail() {
        let d = tmp("refix");
        let mut s = Store::new(&d).unwrap();
        let p = s.ledger_path("a");
        s.append("a", &json!({"item": {"n": 1}})).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(s.append("a", &json!({"item": {"n": 2}})).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"item\":{\"n\":2,\"te").unwrap();
        s.append("a", &json!({"item": {"n": 2}})).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":2}}\n");
        let _ = fs::remove_dir_all(&d);
    }

    /// 一条 n=1000000000 的小文件不让人补十亿个条目，报底账坏了。`meta` 按字段取最后一次。
    #[test]
    fn huge_n_is_corrupt_and_meta_merges() {
        let d = tmp("hugen");
        let mut s = Store::new(&d).unwrap();
        fs::write(s.ledger_path("a"), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":1000000000}}\n").unwrap();
        assert_eq!(s.read("a").err().expect("要报错").kind(), io::ErrorKind::InvalidData);
        fs::write(s.ledger_path("b"), "{\"item\":{\"n\":0}}\n").unwrap();
        assert!(s.read("b").is_err());
        // 同一个 n 改过几次：编号不超过行数，照常
        s.append("c", &json!({"item": {"n": 1}, "meta": {"session": "s1", "title": "t"}})).unwrap();
        s.append("c", &json!({"item": {"n": 1, "x": 2}})).unwrap();
        s.append("c", &json!({"meta": {"session": "s2"}})).unwrap();
        let lg = s.read("c").unwrap();
        assert_eq!((lg.items.len(), &lg.items[&1]["x"]), (1, &json!(2)));
        assert_eq!(Value::Object(lg.meta), json!({"session": "s2", "title": "t"}));
        let _ = fs::remove_dir_all(&d);
    }

    /// 底账是符号链接、是管道：不读不写。`convs` 这一层是符号链接：不起来；起来以后被换成链接：照样写在原来的目录里。
    #[test]
    fn symlinks_are_not_followed() {
        let d = tmp("link");
        let other = tmp("link-other");
        let mut s = Store::new(&d).unwrap();
        let victim = d.join("victim.txt");
        fs::write(&victim, "keep me\n{\"x").unwrap();
        std::os::unix::fs::symlink(&victim, s.ledger_path("a")).unwrap();
        assert!(s.append("a", &json!({"item": {"n": 1}})).is_err() && s.read("a").is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me\n{\"x");
        assert!(s.append("../x", &json!({})).is_err());
        let fifo = std::ffi::CString::new(s.ledger_path("p").to_str().unwrap()).unwrap();
        // SAFETY: 路径是以 0 结尾的字符串。
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(s.read("p").is_err(), "是管道，不该卡住也不该读成");
        s.append("b", &json!({"item": {"n": 1}})).unwrap();
        fs::rename(d.join("convs"), d.join("convs.old")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("convs")).unwrap();
        s.append("b", &json!({"item": {"n": 2}})).unwrap();
        assert_eq!(s.read("b").unwrap().items.len(), 2);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0, "没写到链接指的目录里");
        let e = Store::new(&d).err().expect("convs 是链接要拒绝");
        assert!(e.to_string().contains("符号链接"), "{e}");
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&other);
    }

    /// 起来时只删本插件起的、写它的进程已经不在的临时文件。
    #[test]
    fn only_own_dead_tmp_removed() {
        let d = tmp("tmpown");
        let mut g = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = g.id();
        g.wait().unwrap();
        let live = std::process::id();
        let keep = [
            format!(".convs.json.{live}.999999.tmp"),
            ".other.tmp".to_string(),
            ".convs.json.x.0.tmp".to_string(),
            format!(".notes.json.{dead}.0.tmp"),
        ];
        let gone = format!(".acp.json.{dead}.7.tmp");
        for n in keep.iter().chain([&gone]) {
            fs::write(d.join(n), "x").unwrap();
        }
        let s = Store::new(&d).unwrap();
        assert!(keep.iter().all(|n| d.join(n).exists()), "不该删的删了");
        assert!(!d.join(&gone).exists(), "{gone} 该删");
        s.write_json(INDEX, &json!({"convs": {}})).unwrap();
        assert_eq!(s.read_json(INDEX), Some(json!({"convs": {}})));
        let _ = fs::remove_dir_all(&d);
    }
}
