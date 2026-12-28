//! 事件流存盘：`<根>/coord/events/<UTC 日期>.jsonl`，只往后加。写和启动时重读在插件表线程上，翻记录（[`query`]）另开线程。
//!
//! - 启动：按日期从旧到新读一遍，交给 [`super::state::State`] 推出内存里的索引；最后一个文件没写完的那一行截掉
//!   （好的部分写进临时文件再改名盖过去，中途被杀也不会更坏）；
//! - 追加：一批事件一次写完，写失败退回原来的长度，退不回去就在下一次写之前重新修尾巴；
//! - 中间的坏行不动它，跳过并记一行日志。
//!
//! 目录和文件都不跟符号链接，权限是只有自己能读写。

use super::event::{DIR, Event, LINE_MAX, shard_name};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// 往回翻一次读多少字节。
const CHUNK: usize = 256 * 1024;

pub struct Store {
    dir: PathBuf,
    /// 上一次写失败、又没能退回原来长度的分片：下次写之前先修尾巴
    torn: Option<PathBuf>,
}

/// 建一个只有自己能进的目录（上一级必须在）。已经有了的：要是真的目录、是自己的；权限松了收紧。
pub(super) fn private_dir(p: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = fs::symlink_metadata(p)?;
    // SAFETY: geteuid 没有参数，不会失败。
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other(format!("{} 不是自己的普通文件夹", p.display())));
    }
    if m.mode() & 0o077 != 0 {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open(p: &Path, o: &mut OpenOptions) -> io::Result<File> {
    let f = o.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other(format!("{} 不是普通文件", p.display())));
    }
    Ok(f)
}

/// 目录里的分片，按日期从旧到新。别的文件不认。
fn shards(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let dated = |n: &str| {
        n.len() == 16
            && n.ends_with(".jsonl")
            && n[..10]
                .bytes()
                .enumerate()
                .all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
    };
    let mut v: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(dated))
        .map(|e| e.path())
        .collect();
    v.sort();
    Ok(v)
}

/// 最后一行没写完（没有换行，或者读不成事件）：截到上一个换行。返回截掉了几个字节。
fn fix_tail(p: &Path) -> io::Result<u64> {
    let mut f = match open(p, OpenOptions::new().read(true)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    // 一行最多 LINE_MAX，倒着看两行的长度就够找到最后一行的开头
    let from = len.saturating_sub(2 * LINE_MAX as u64);
    f.seek(SeekFrom::Start(from))?;
    let mut tail = vec![];
    f.read_to_end(&mut tail)?;
    if tail.is_empty() {
        return Ok(0);
    }
    let body = tail.strip_suffix(b"\n").unwrap_or(&tail);
    let start = body.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let whole = tail.ends_with(b"\n") && std::str::from_utf8(&body[start..]).is_ok_and(|l| Event::from_line(l).is_ok());
    if whole {
        return Ok(0);
    }
    let keep = from + start as u64;
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("shard");
    let tmp = p.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let r = (|| {
        let mut out = open(&tmp, OpenOptions::new().write(true).create_new(true))?;
        f.seek(SeekFrom::Start(0))?;
        io::copy(&mut (&mut f).take(keep), &mut out)?;
        out.sync_all()?;
        fs::rename(&tmp, p)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r.map(|()| len - keep)
}

impl Store {
    /// 打开（没有就建），从旧到新把每个事件交给 `each`。
    pub fn open(root: &Path, mut each: impl FnMut(&Event)) -> io::Result<Store> {
        let dir = root.join(DIR);
        private_dir(dir.parent().expect("DIR 有两段"))?;
        private_dir(&dir)?;
        let list = shards(&dir)?;
        if let Some(last) = list.last() {
            let cut = fix_tail(last)?;
            if cut > 0 {
                crate::log::log(&format!("协调：{} 最后一行没写完，截掉 {cut} 字节", last.display()));
            }
        }
        for p in &list {
            let (mut bad, mut line) = (0u64, vec![]);
            let mut r = BufReader::with_capacity(CHUNK, open(p, OpenOptions::new().read(true))?);
            loop {
                line.clear();
                if r.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                match std::str::from_utf8(&line).ok().and_then(|l| Event::from_line(l).ok()) {
                    Some(ev) => each(&ev),
                    None => bad += 1,
                }
            }
            if bad > 0 {
                crate::log::log(&format!("协调：{} 有 {bad} 行读不懂，跳过", p.display()));
            }
        }
        Ok(Store { dir, torn: None })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 追加一批（同一个时刻的，进同一个分片）。要么全写进去，要么一条都不算。
    /// `flush`：落到磁盘再返回（要人定的、交办的状态）；只记一笔的不等。
    pub fn append(&mut self, ts_ms: u64, lines: &str, flush: bool) -> io::Result<()> {
        if let Some(p) = &self.torn {
            fix_tail(p)?;
            self.torn = None;
        }
        let p = self.dir.join(shard_name(ts_ms));
        let mut f = open(&p, OpenOptions::new().append(true).create(true))?;
        let before = f.metadata()?.len();
        let r = f.write_all(lines.as_bytes()).and_then(|()| {
            // SAFETY: 句柄有效。用 fsync 不用 F_FULLFSYNC：防进程和系统崩，不为断电多等几十毫秒。
            if flush && unsafe { libc::fsync(f.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        if r.is_err() && f.set_len(before).is_err() {
            self.torn = Some(p);
        }
        r
    }
}

/// 翻记录的条件，全是可选的。
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Query {
    /// 只要 `seq` 比它小的（上一页的 `next`）
    pub before: Option<u64>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub task_id: Option<String>,
    pub conv: Option<String>,
    /// 提供方插件的 id，或者外部代理的名字
    pub agent: Option<String>,
    /// 最多几条，1 到 [`PAGE_MAX`]，不写是 50
    pub max: Option<usize>,
}

pub const PAGE_MAX: usize = 200;
/// 一页最多多少字节（回包上限是 192 KiB）。
const PAGE_BYTES: usize = 160 * 1024;
/// 一次最多翻多少行：条件很偏的时候分几次翻，不一口气读完全部历史。
const SCAN_MAX: usize = 50_000;

/// 一页记录，新的在前。`next` 不空：前面可能还有，拿它当 `before` 再翻。
#[derive(Debug, Default)]
pub struct Page {
    pub list: Vec<Event>,
    pub next: Option<u64>,
}

impl Query {
    fn hit(&self, ev: &Event) -> bool {
        self.since_ms.is_none_or(|t| ev.ts_ms >= t)
            && self.until_ms.is_none_or(|t| ev.ts_ms < t)
            && self.task_id.as_ref().is_none_or(|t| ev.task_id.as_ref() == Some(t))
            && self.conv.as_ref().is_none_or(|c| ev.about("conv", c))
            && self.agent.as_ref().is_none_or(|a| ev.about("provider", a) || ev.about("backend", a))
    }
}

/// 倒着一行一行读：不把整个文件读进内存。
struct Backward {
    f: File,
    /// 还没读的部分的长度
    left: u64,
    /// 读进来、还没交出去的（最后一段是完整的行尾）
    buf: Vec<u8>,
}

impl Backward {
    fn open(p: &Path) -> io::Result<Backward> {
        let f = open(p, OpenOptions::new().read(true))?;
        let left = f.metadata()?.len();
        let mut b = Backward { f, left, buf: vec![] };
        // 正在写的那一行可能还没写完：没有换行的结尾不算
        b.fill()?;
        while !b.buf.contains(&b'\n') && b.left > 0 {
            b.fill()?;
        }
        let end = b.buf.iter().rposition(|x| *x == b'\n').unwrap_or(0);
        b.buf.truncate(end);
        Ok(b)
    }

    fn fill(&mut self) -> io::Result<()> {
        let n = self.left.min(CHUNK as u64);
        self.left -= n;
        self.f.seek(SeekFrom::Start(self.left))?;
        let mut head = vec![0; n as usize];
        self.f.read_exact(&mut head)?;
        head.append(&mut self.buf);
        self.buf = head;
        Ok(())
    }

    fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(i) = self.buf.iter().rposition(|x| *x == b'\n') {
                let line = self.buf.split_off(i + 1);
                self.buf.pop();
                return Ok(Some(line));
            }
            if self.left == 0 {
                return Ok((!self.buf.is_empty()).then(|| std::mem::take(&mut self.buf)));
            }
            self.fill()?;
        }
    }
}

/// 翻一页记录。只读文件，在别的线程上调；同时有人在追加也没关系。
pub fn query(dir: &Path, q: &Query) -> io::Result<Page> {
    let max = q.max.unwrap_or(50).clamp(1, PAGE_MAX);
    let mut page = Page::default();
    let (mut bytes, mut scanned) = (0, 0);
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    for p in shards(dir)?.into_iter().rev() {
        if q.until_ms.is_some_and(|t| name(&p) > shard_name(t)) {
            continue;
        }
        if q.since_ms.is_some_and(|t| name(&p) < shard_name(t)) {
            break;
        }
        // 整个分片都不比 `before` 旧：看第一行就知道，不用翻
        if let Some(b) = q.before {
            let mut first = vec![];
            BufReader::new(open(&p, OpenOptions::new().read(true))?)
                .take(LINE_MAX as u64)
                .read_until(b'\n', &mut first)?;
            if std::str::from_utf8(&first)
                .ok()
                .and_then(|l| Event::from_line(l).ok())
                .is_some_and(|e| e.seq >= b)
            {
                continue;
            }
        }
        let mut r = Backward::open(&p)?;
        while let Some(line) = r.next()? {
            let Some(ev) = std::str::from_utf8(&line).ok().and_then(|l| Event::from_line(l).ok()) else {
                continue;
            };
            if q.before.is_some_and(|b| ev.seq >= b) {
                continue;
            }
            scanned += 1;
            let hit = q.hit(&ev);
            if (hit && (page.list.len() == max || (bytes + line.len() > PAGE_BYTES && !page.list.is_empty()))) || scanned > SCAN_MAX {
                // 这一条留给下一页
                page.next = Some(ev.seq + 1);
                return Ok(page);
            }
            if hit {
                bytes += line.len();
                page.list.push(ev);
            }
        }
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::super::event::{Actor, Kind};
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fy-coord-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const DAY: u64 = 86_400_000;

    fn ev(seq: u64, ts_ms: u64, task: &str, conv: &str) -> Event {
        Event {
            seq,
            ts_ms,
            kind: Kind::TaskProgress,
            actor: Actor::Agent {
                plugin: "p".into(),
                provider_gen: 1,
                conv: conv.into(),
            },
            task_id: Some(task.into()),
            req_id: None,
            payload: json!({"text": format!("第 {seq} 条")}),
        }
    }

    fn put(s: &mut Store, e: &Event) {
        s.append(e.ts_ms, &e.to_line().unwrap(), true).unwrap();
    }

    fn all(root: &Path) -> Vec<u64> {
        let mut v = vec![];
        Store::open(root, |e| v.push(e.seq)).unwrap();
        v
    }

    /// 按天分片、从旧到新读回；目录、文件只有自己能读写；不是分片的文件不认。
    #[test]
    fn shards_by_day_and_private() {
        let root = tmp("shards");
        let mut s = Store::open(&root, |_| panic!("空的")).unwrap();
        for (seq, ts) in [(1, 0), (2, DAY - 1), (3, DAY), (4, 3 * DAY)] {
            put(&mut s, &ev(seq, ts, "t1", "c1"));
        }
        let names: Vec<String> = shards(s.dir())
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().into())
            .collect();
        assert_eq!(names, ["1970-01-01.jsonl", "1970-01-02.jsonl", "1970-01-04.jsonl"]);
        fs::write(s.dir().join("notes.jsonl"), "x\n").unwrap();
        assert_eq!(all(&root), [1, 2, 3, 4]);
        for (p, want) in [
            (root.join("coord"), 0o700),
            (s.dir().to_path_buf(), 0o700),
            (s.dir().join("1970-01-01.jsonl"), 0o600),
        ] {
            assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, want, "{}", p.display());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// 最后一行没写完：启动时截掉，前面的一条不少，不留临时文件；之后接着写。中间的坏行跳过，文件不动。
    #[test]
    fn torn_tail_is_cut_and_middle_garbage_is_skipped() {
        let root = tmp("tail");
        let mut s = Store::open(&root, |_| {}).unwrap();
        put(&mut s, &ev(1, 0, "t1", "c1"));
        put(&mut s, &ev(2, 0, "t1", "c1"));
        let p = s.dir().join("1970-01-01.jsonl");
        let good = fs::read(&p).unwrap();
        let half = ev(3, 0, "t1", "c1").to_line().unwrap();
        for tail in [&half[..half.len() / 2], &half[..half.len() - 1], "{\"seq\":3}\n", "\u{0}\u{0}\n"] {
            fs::write(&p, [&good, tail.as_bytes()].concat()).unwrap();
            assert_eq!(all(&root), [1, 2], "{tail:?}");
            assert_eq!(fs::read(&p).unwrap(), good, "{tail:?}");
        }
        assert_eq!(fs::read_dir(s.dir()).unwrap().count(), 1, "留下了临时文件");
        // 整个文件只有半行
        fs::write(&p, "{\"se").unwrap();
        assert!(all(&root).is_empty() && fs::read(&p).unwrap().is_empty());
        let mid = [&good, b"garbage\n".as_slice(), half.as_bytes()].concat();
        fs::write(&p, &mid).unwrap();
        assert_eq!(all(&root), [1, 2, 3]);
        assert_eq!(fs::read(&p).unwrap(), mid);
        fs::remove_dir_all(&root).unwrap();
    }

    /// 分片被换成符号链接、管道：不读不写，报错。
    #[test]
    fn odd_files_are_refused() {
        let root = tmp("odd");
        let mut s = Store::open(&root, |_| {}).unwrap();
        let out = root.join("elsewhere");
        fs::write(&out, "").unwrap();
        std::os::unix::fs::symlink(&out, s.dir().join("1970-01-01.jsonl")).unwrap();
        assert!(s.append(0, "x\n", false).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"");
        assert!(Store::open(&root, |_| {}).is_err());
        fs::remove_dir_all(root.join("coord")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("coord")).unwrap();
        assert!(Store::open(&root, |_| {}).is_err(), "coord 本身是符号链接");
        fs::remove_dir_all(&root).unwrap();
    }

    /// 翻记录：新的在前、跨天、按任务、会话、代理、时间筛，一页一页接得上，一条不重不漏。
    #[test]
    fn query_pages_and_filters() {
        let root = tmp("query");
        let mut s = Store::open(&root, |_| {}).unwrap();
        for seq in 1..=300u64 {
            let (t, c) = (format!("t{}", seq % 3), format!("c{}", seq % 2));
            put(&mut s, &ev(seq, seq * DAY / 100, &t, &c));
        }
        let dir = s.dir().to_path_buf();
        let pages = |q: &Query| {
            let (mut q, mut got, mut n) = (q.clone(), vec![], 0);
            loop {
                let p = query(&dir, &q).unwrap();
                got.extend(p.list.iter().map(|e| e.seq));
                n += 1;
                match p.next {
                    Some(b) => q.before = Some(b),
                    None => return (got, n),
                }
            }
        };
        let (got, n) = pages(&Query::default());
        assert_eq!((got, n), ((1..=300).rev().collect::<Vec<_>>(), 6));
        let q = Query {
            task_id: Some("t0".into()),
            conv: Some("c1".into()),
            agent: Some("p".into()),
            max: Some(7),
            ..Query::default()
        };
        assert_eq!(pages(&q).0, (1..=300).rev().filter(|s| s % 6 == 3).collect::<Vec<_>>());
        let q = Query {
            since_ms: Some(DAY),
            until_ms: Some(2 * DAY),
            ..Query::default()
        };
        assert_eq!(pages(&q).0, (100..200).rev().collect::<Vec<_>>());
        let none = Query {
            agent: Some("nobody".into()),
            ..Query::default()
        };
        assert!(pages(&none).0.is_empty());
        // 正在写的半行不算
        let p = shards(&dir).unwrap().pop().unwrap();
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"seq\":301").unwrap();
        assert_eq!(query(&dir, &Query::default()).unwrap().list[0].seq, 300);
        fs::remove_dir_all(&root).unwrap();
    }

    /// 倒着读：一行正好跨在两块中间也读得全。
    #[test]
    fn backward_reader_crosses_chunks() {
        let root = tmp("chunks");
        let p = root.join("f");
        let lines: Vec<String> = (0..40).map(|i| format!("{i}-{}", "x".repeat(CHUNK / 7 + i))).collect();
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        let mut r = Backward::open(&p).unwrap();
        let mut got = vec![];
        while let Some(l) = r.next().unwrap() {
            got.push(String::from_utf8(l).unwrap());
        }
        got.reverse();
        assert!(got == lines);
        fs::remove_dir_all(&root).unwrap();
    }
}
