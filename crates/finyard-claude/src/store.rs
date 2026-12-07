//! 存盘（Q1）：每个对话一本底账 `convs/<conv>.jsonl`，会话列表的索引 `convs.json`，`claude.json`。
use finyard_core::reap::{self, Look};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 临时文件名里的序号
static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Store {
    dir: PathBuf,
    /// `convs/` 的目录句柄：起来时核对过不是符号链接，之后的底账都经它打开（`openat`），
    /// 这一层后来被换成链接也写不到别处（审查 r2 q3 第 3 条）
    convs: fs::File,
    /// 这一次运行里已经修过尾巴的底账
    fixed: HashSet<String>,
}

/// 读出来的一本底账。
#[derive(Default)]
pub struct Ledger {
    /// 同一个 `n` 取最后一次
    pub items: BTreeMap<u64, Map<String, Value>>,
    /// 按字段取最后一次；`bases` 按会话号取最后一次
    pub meta: Map<String, Value>,
    /// 读到的字节数（文件大小）
    pub bytes: u64,
}

impl Store {
    pub fn new(dir: &Path) -> io::Result<Store> {
        fs::create_dir_all(dir.join("convs"))?;
        let convs = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir.join("convs"))
            .map_err(|e| io::Error::new(e.kind(), format!("{} 不是普通的文件夹（是符号链接？），不用：{e}", dir.join("convs").display())))?;
        // 上次写到一半被杀留下的临时文件：只删本插件起的名字（`.<文件>.<进程号>.<序号>.tmp`）、
        // 写它的进程已经不在的、普通文件（审查 r2 q3 第 2 条）
        for e in fs::read_dir(dir)?.flatten() {
            let name = e.file_name();
            if let Some(pid) = name.to_str().and_then(stale_tmp_pid)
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

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn ledger_path(&self, conv: &str) -> PathBuf {
        self.dir.join("convs").join(format!("{conv}.jsonl"))
    }

    /// 经 `convs/` 的目录句柄打开一本底账：不跟符号链接，只认普通文件（审查 p3 第 4 条、r2 q3 第 3 条）。
    fn open_ledger(&self, conv: &str, flags: libc::c_int) -> io::Result<fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        if conv.contains('/') {
            return Err(io::Error::other("对话编号里有 /"));
        }
        let name = std::ffi::CString::new(format!("{conv}.jsonl")).map_err(io::Error::other)?;
        // SAFETY: 目录句柄有效，名字是以 0 结尾的字符串。
        let fd = unsafe { libc::openat(self.convs.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o644) };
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
    /// 写失败了（可能写出了半行）：下一次追加之前重新修尾巴（审查 p2 第 7 条、p3 第 1 条）。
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

    /// `convs/` 下全部底账：（对话编号，文件大小，改动时间）。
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

    /// 先写临时文件再改名（A2）。
    /// 临时文件每次一个新名字、只新建不打开已有的：那个名字被人换成符号链接也写不到别处（审查 p3 第 4 条）。
    pub fn write_json(&self, name: &str, v: &Value) -> io::Result<()> {
        let tmp = self
            .dir
            .join(format!(".{name}.{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        // 只新建：这个名字已经有了（别人的）就失败，失败时也不删它，只删这次自己建成的（审查 r2 q3 第 2 条）
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let r = (|| {
            f.write_all(&serde_json::to_vec(v).map_err(io::Error::other)?)?;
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
    let file = ["convs.json", "claude.json"].into_iter().find(|f| mid.starts_with(&format!("{f}.")))?;
    let (pid, seq) = mid[file.len() + 1..].split_once('.')?;
    seq.parse::<u64>().ok()?;
    pid.parse().ok().filter(|&p| p > 0)
}

/// 最后一行读不成 JSON：截掉到上一个换行。最后一行完整但没换行：补一个换行。
/// 读和改用同一个已经核对过的句柄。
fn fix_tail(f: &mut fs::File) -> io::Result<()> {
    // 一个对话这一次运行只修一次，整本读一遍就行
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
/// 读的人要按 `n` 补齐缺号，不能让文件里的一个数决定补多少（审查 p2 第 9 条、p3 第 3 条）。
fn parse_ledger(data: &[u8]) -> io::Result<Ledger> {
    let mut lg = Ledger {
        bytes: data.len() as u64,
        ..Default::default()
    };
    let mut item_lines = 0u64;
    for line in data.split(|&b| b == b'\n') {
        let Ok(Value::Object(mut v)) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(Value::Object(item)) = v.remove("item")
            && let Some(n) = item.get("n").and_then(Value::as_u64)
        {
            item_lines += 1;
            lg.items.insert(n, item);
        }
        if let Some(Value::Object(meta)) = v.remove("meta") {
            merge_meta(&mut lg.meta, meta);
        }
    }
    let max = lg.items.keys().next_back().copied().unwrap_or(0);
    if lg.items.contains_key(&0) || max > item_lines {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("底账坏了：条目编号到 {max}，带条目的只有 {item_lines} 行"),
        ));
    }
    Ok(lg)
}

/// `meta` 按字段取最后一次；`bases` 按会话号取最后一次。
pub fn merge_meta(into: &mut Map<String, Value>, meta: Map<String, Value>) {
    for (k, v) in meta {
        match (k.as_str(), v) {
            ("bases", Value::Object(b)) => {
                let e = into.entry("bases").or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(old) = e {
                    old.extend(b);
                }
            }
            (_, v) => {
                into.insert(k, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fyc-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tail_is_fixed_before_append() {
        let d = tmp("tail");
        let mut s = Store::new(&d).unwrap();
        let p = s.ledger_path("a");
        // 半行：截掉
        fs::write(&p, "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":2,\"te").unwrap();
        s.append("a", &json!({"item": {"n": 3}})).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":3}}\n");
        // 完整但没换行：补一个
        fs::write(s.ledger_path("b"), "{\"item\":{\"n\":1}}").unwrap();
        s.append("b", &json!({"item": {"n": 2}})).unwrap();
        let lg = s.read("b").unwrap();
        assert_eq!(lg.items.keys().copied().collect::<Vec<_>>(), vec![1, 2]);
        // 只有半行
        fs::write(s.ledger_path("c"), "{\"it").unwrap();
        s.append("c", &json!({"item": {"n": 1}})).unwrap();
        assert_eq!(fs::read_to_string(s.ledger_path("c")).unwrap(), "{\"item\":{\"n\":1}}\n");
        let _ = fs::remove_dir_all(&d);
    }

    /// 审查 p2 第 7 条、p3 第 1 条：追加失败（可能留了半行）以后，下一次追加先重新修尾巴。
    #[test]
    fn failed_append_refixes_tail() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("refix");
        let mut s = Store::new(&d).unwrap();
        let p = s.ledger_path("a");
        s.append("a", &json!({"item": {"n": 1}})).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(s.append("a", &json!({"item": {"n": 2}})).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        // 演写出了半行
        OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"item\":{\"n\":2,\"te").unwrap();
        s.append("a", &json!({"item": {"n": 2}})).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":2}}\n");
        let _ = fs::remove_dir_all(&d);
    }

    /// 审查 p2 第 9 条、p3 第 3 条：一条 n=1000000000 的小文件不让人补十亿个条目，报底账坏了。
    #[test]
    fn huge_n_is_corrupt() {
        let d = tmp("hugen");
        let s = Store::new(&d).unwrap();
        fs::write(s.ledger_path("a"), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":1000000000}}\n").unwrap();
        let e = s.read("a").err().expect("要报错");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        fs::write(s.ledger_path("b"), "{\"item\":{\"n\":0}}\n").unwrap();
        assert!(s.read("b").is_err());
        // 同一个 n 改过几次：编号不超过行数，照常
        fs::write(s.ledger_path("c"), "{\"item\":{\"n\":1}}\n{\"item\":{\"n\":1}}\n{\"item\":{\"n\":2}}\n").unwrap();
        assert_eq!(s.read("c").unwrap().items.len(), 2);
        let _ = fs::remove_dir_all(&d);
    }

    /// 审查 p3 第 4 条：底账、临时文件是符号链接时，不写到它指的文件上。
    #[test]
    fn symlinks_are_not_followed() {
        let d = tmp("link");
        let mut s = Store::new(&d).unwrap();
        let victim = d.join("victim.txt");
        fs::write(&victim, "keep me\n{\"x").unwrap();
        std::os::unix::fs::symlink(&victim, s.ledger_path("a")).unwrap();
        assert!(s.append("a", &json!({"item": {"n": 1}})).is_err());
        assert!(s.read("a").is_err());
        std::os::unix::fs::symlink(&victim, d.join(".convs.json.tmp")).unwrap();
        s.write_json("convs.json", &json!({"convs": {}})).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me\n{\"x");
        assert_eq!(s.read_json("convs.json"), Some(json!({"convs": {}})));
        // 被杀在写临时文件的半路：下次起来删掉，符号链接不碰
        // 写它的进程已经不在了
        let mut g = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let half = d.join(format!(".convs.json.{}.0.tmp", g.id()));
        g.wait().unwrap();
        fs::write(&half, "half").unwrap();
        drop(s);
        Store::new(&d).unwrap();
        assert!(!half.exists());
        assert!(fs::symlink_metadata(d.join(".convs.json.tmp")).is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    /// 审查 r2 q3 第 2 条：起来时只删本插件起的、写它的进程已经不在的临时文件；
    /// `write_json` 的临时文件名已经有了（别人的）时，失败但不删它。
    #[test]
    fn only_own_dead_tmp_removed() {
        let d = tmp("tmpown");
        fs::create_dir_all(&d).unwrap();
        let mut c = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let live = c.id();
        let mut g = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = g.id();
        g.wait().unwrap();
        let keep = [
            format!(".convs.json.{live}.0.tmp"),
            ".other.tmp".to_string(),
            ".convs.json.x.0.tmp".to_string(),
            format!(".notes.json.{dead}.0.tmp"),
        ];
        let gone = format!(".claude.json.{dead}.7.tmp");
        for n in keep.iter().chain([&gone]) {
            fs::write(d.join(n), "x").unwrap();
        }
        let s = Store::new(&d).unwrap();
        let _ = c.kill();
        let _ = c.wait();
        for n in &keep {
            assert!(d.join(n).exists(), "{n} 不该删");
        }
        assert!(!d.join(&gone).exists(), "{gone} 该删");
        // 接下来的几个名字都先被占着：create_new 失败，占着的那个不许删
        let seq = SEQ.load(Ordering::SeqCst);
        let taken: Vec<PathBuf> = (seq..seq + 200).map(|k| d.join(format!(".x.json.{}.{k}.tmp", std::process::id()))).collect();
        for p in &taken {
            fs::write(p, "theirs").unwrap();
        }
        assert!(s.write_json("x.json", &json!({})).is_err());
        assert!(taken.iter().all(|p| fs::read_to_string(p).is_ok_and(|t| t == "theirs")), "别人的临时文件被删了");
        let _ = fs::remove_dir_all(&d);
    }

    /// 审查 r2 q3 第 3 条：`convs` 这一层是符号链接：不起来。起来以后被换成链接：底账照样写在原来的目录里。
    #[test]
    fn convs_dir_symlink_refused() {
        let d = tmp("convlink");
        let other = tmp("convlink-other");
        std::os::unix::fs::symlink(&other, d.join("convs")).unwrap();
        let e = Store::new(&d).err().expect("convs 是链接要拒绝");
        assert!(e.to_string().contains("符号链接"), "{e}");
        fs::remove_file(d.join("convs")).unwrap();
        let mut s = Store::new(&d).unwrap();
        s.append("a", &json!({"item": {"n": 1}})).unwrap();
        fs::rename(d.join("convs"), d.join("convs.old")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("convs")).unwrap();
        s.append("a", &json!({"item": {"n": 2}})).unwrap();
        assert_eq!(s.read("a").unwrap().items.len(), 2);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0, "没写到链接指的目录里");
        assert_eq!(fs::read_to_string(d.join("convs.old/a.jsonl")).unwrap().lines().count(), 2);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn meta_merges_by_field() {
        let d = tmp("meta");
        let mut s = Store::new(&d).unwrap();
        s.append("a", &json!({"meta": {"session": "s1", "title": "t", "bases": {"s1": 0.1}}})).unwrap();
        s.append("a", &json!({"item": {"n": 1, "kind": "turn_end"}, "meta": {"bases": {"s2": 0.2}}}))
            .unwrap();
        s.append("a", &json!({"meta": {"session": "s2"}})).unwrap();
        let lg = s.read("a").unwrap();
        assert_eq!(Value::Object(lg.meta), json!({"session": "s2", "title": "t", "bases": {"s1": 0.1, "s2": 0.2}}));
        assert_eq!(lg.items.len(), 1);
        let _ = fs::remove_dir_all(&d);
    }
}
