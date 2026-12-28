//! 模型自己能改的上下文：`transcript.json`，每轮落盘，下一次请求之前看它改过没有。
//!
//! - 改过、形状对：按改过的发；
//! - 改坏了（不是 JSON、工具调用和结果对不上）：用回上一份好的，坏的留在 `transcript.rejected.json`，告诉模型为什么；
//! - 看着对、对方却不收：退回改之前的那一份（[`Transcript::revert`]）。
//!
//! 内容只在一轮进行的时候放在内存里，闲着的会话只占磁盘。
use crate::files;
use crate::wire::Proto;
use crate::wire::pieces::{self, NOTE, Piece, strip_thinking};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// 模型能改的那一份。
pub const FILE: &str = "transcript.json";
/// 我们写下、或者收下的最后一份，用来认出改没改、改坏了退回哪里。
const GOOD: &str = "last_good.json";
const BEFORE: &str = "before_edit.json";
const REJECTED: &str = "transcript.rejected.json";
/// 比哪家的窗口都大得多。
const MAX: u64 = 64 * 1024 * 1024;

const LOST: &str = "[interrupted: the outcome of this call is unknown]";

#[derive(Debug, PartialEq)]
pub enum Sync {
    Same,
    /// 收下了模型的版本：（改之前、之后多少字节）
    Edited(u64, u64),
    /// 用不了，退回了：为什么
    Broken(String),
}

pub struct Transcript {
    dir: PathBuf,
    proto: Proto,
    items: Vec<Value>,
    /// 前多少条已经在盘上
    saved: usize,
    /// 最近一次回答从第几条开始
    reply: usize,
    /// 收下改动、对方还没认的时候：改动之后新加的从第几条开始
    undo: Option<usize>,
    stamp: Option<(u64, u64, i64, i64)>,
}

fn stamp(p: &Path) -> Option<(u64, u64, i64, i64)> {
    fs::symlink_metadata(p).ok().map(|m| (m.ino(), m.size(), m.ctime(), m.ctime_nsec()))
}

fn read(p: &Path) -> Result<Vec<u8>, String> {
    let f = files::open_read(p).map_err(|e| match e.raw_os_error() {
        Some(libc::ENOENT) => "the file was removed".into(),
        Some(libc::ELOOP) => "it is a symbolic link, not a regular file".into(),
        _ => e.to_string(),
    })?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err("it is not a regular file".into());
    }
    if m.len() > MAX {
        return Err(format!("it is larger than {} MiB", MAX >> 20));
    }
    let mut b = Vec::with_capacity(m.len() as usize);
    f.take(MAX).read_to_end(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

/// `{"protocol":"…","items":[…]}`，光写一个数组的也认。
fn parse(b: &[u8]) -> Result<Vec<Value>, String> {
    parse_all(b).map(|(_, items)| items)
}

fn parse_all(b: &[u8]) -> Result<(Option<Proto>, Vec<Value>), String> {
    let mut v: Value = serde_json::from_slice(b).map_err(|e| format!("it is not valid JSON: {e}"))?;
    let proto = v["protocol"].as_str().and_then(Proto::parse);
    let v = if v.is_object() { v["items"].take() } else { v };
    match v {
        Value::Array(a) => Ok((proto, a)),
        _ => Err("it has no \"items\" array".into()),
    }
}

/// 一条一行：用 `sed`、`jq`、`python` 都好改。写着是哪个接口的格式：读回来不用猜。
fn write(w: &mut impl Write, proto: Proto, items: &[Value]) -> io::Result<()> {
    write!(w, "{{\"protocol\":\"{}\",\"items\":[", proto.name())?;
    for (i, it) in items.iter().enumerate() {
        w.write_all(if i == 0 { b"\n" } else { b",\n" })?;
        serde_json::to_writer(&mut *w, it)?;
    }
    w.write_all(b"\n]}\n")
}

impl Transcript {
    pub fn new(dir: &Path, proto: Proto) -> Transcript {
        Transcript {
            dir: dir.to_path_buf(),
            proto,
            items: vec![],
            saved: 0,
            reply: 0,
            undo: None,
            stamp: None,
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    pub fn proto(&self) -> Proto {
        self.proto
    }

    pub fn items(&self) -> &[Value] {
        &self.items
    }

    /// 说过话没有。
    pub fn exists(&self) -> bool {
        self.dir.join(GOOD).exists() || self.path().exists()
    }

    /// 找回盘上的。没说过话的是 `None`；两份都读不了是 `Err`。
    pub fn find(dir: &Path) -> Result<Option<Transcript>, String> {
        let get = |name: &str| read(&dir.join(name)).and_then(|b| parse_all(&b)).ok().and_then(|(p, _)| p);
        match get(GOOD).or_else(|| get(FILE)) {
            Some(p) => Ok(Some(Transcript::new(dir, p))),
            None if dir.join(GOOD).exists() || dir.join(FILE).exists() => Err("原来的会话的上下文读不出来".into()),
            None => Ok(None),
        }
    }

    /// 把盘上现在这一份另存。
    pub fn archive(&mut self, to: &Path) -> io::Result<()> {
        self.save()?;
        let _ = fs::remove_file(to);
        fs::copy(self.path(), to).map(drop)
    }

    /// 从盘上读回来（一轮开始时）。中间被改过的，和一轮里改的一样处理。什么都没有是 `Err`。
    pub fn load(&mut self) -> Result<Sync, String> {
        let good = read(&self.dir.join(GOOD)).and_then(|b| parse(&b));
        self.reply = 0;
        self.undo = None;
        self.stamp = None;
        match good {
            Ok(items) => {
                self.saved = items.len();
                self.items = items;
                let r = self.sync();
                // 退回的也是上一份好的，一样可能死在半路上。收下改动的那一种已经补过了
                if matches!(r, Sync::Same | Sync::Broken(_)) {
                    self.patch();
                }
                Ok(r)
            }
            // 上一份好的没了，模型那一份还在：能用就用
            Err(e) => {
                self.items = read(&self.path()).and_then(|b| parse(&b)).map_err(|_| format!("读不到这个会话的上下文：{e}"))?;
                self.saved = 0;
                self.patch();
                pieces::check(self.proto, &self.items)?;
                Ok(Sync::Same)
            }
        }
    }

    /// 上一轮死在半路上：没有结果的工具调用补一个「不知道」。
    fn patch(&mut self) {
        patch(self.proto, &mut self.items, LOST);
    }

    /// 停在半路：还没有结果的调用都写上这一句。
    pub fn close_calls(&mut self, text: &str) {
        patch(self.proto, &mut self.items, text);
    }

    /// 放掉内存里的（一轮完了，已经落盘）。
    pub fn unload(&mut self) {
        self.items = vec![];
        self.saved = 0;
    }

    pub fn push(&mut self, more: Vec<Piece>) {
        pieces::extend(self.proto, &mut self.items, more);
    }

    /// 模型的一次回答。之后的工具结果都是答它的。
    pub fn push_reply(&mut self, more: Vec<Value>) {
        self.reply = self.items.len();
        self.items.extend(more);
    }

    /// 全换掉（换接口、压缩、去掉思考块）。之前没被对方认过的改动，也不再能退。
    pub fn set(&mut self, proto: Proto, items: Vec<Value>) {
        self.proto = proto;
        self.items = items;
        self.saved = 0;
        self.reply = self.items.len();
        self.accepted();
    }

    /// 去掉全部思考块。返回去掉了没有。
    pub fn strip(&mut self) -> bool {
        // 条数可能变：能退回的位置跟着挪
        let at = self.undo.unwrap_or(self.items.len()).min(self.items.len());
        let mut tail = self.items.split_off(at);
        let hit = strip_thinking(self.proto, &mut self.items, 0) | strip_thinking(self.proto, &mut tail, 0);
        self.undo = self.undo.map(|_| self.items.len());
        self.items.append(&mut tail);
        if hit {
            self.saved = 0;
            self.reply = self.items.len();
        }
        hit
    }

    /// 上下文有多少字节，估 token 用。
    pub fn size(&self) -> u64 {
        struct Count(u64);
        impl Write for Count {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0 += b.len() as u64;
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut c = Count(0);
        let _ = write(&mut c, self.proto, &self.items);
        c.0
    }

    /// 落盘。先 [`Transcript::sync`] 再写，不然会盖掉模型的改动。
    pub fn save(&mut self) -> io::Result<()> {
        let path = self.path();
        files::replace(&path, |f| {
            let mut w = BufWriter::with_capacity(64 * 1024, f);
            write(&mut w, self.proto, &self.items)?;
            w.flush()
        })?;
        self.stamp = stamp(&path);
        self.copy(FILE, GOOD)?;
        self.saved = self.items.len();
        Ok(())
    }

    /// 同一个磁盘上是写时复制的克隆，不真的抄一遍。
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        let tmp = self.dir.join(format!(".{to}.tmp"));
        let _ = fs::remove_file(&tmp);
        fs::copy(self.dir.join(from), &tmp)?;
        fs::rename(&tmp, self.dir.join(to))
    }

    /// 看模型改过没有。
    pub fn sync(&mut self) -> Sync {
        let path = self.path();
        let now = stamp(&path);
        if now.is_some() && now == self.stamp {
            return Sync::Same;
        }
        let got = read(&path);
        let good = read(&self.dir.join(GOOD)).unwrap_or_default();
        if got.as_ref().is_ok_and(|b| *b == good) {
            self.stamp = now;
            return Sync::Same;
        }
        let before = good.len() as u64;
        drop(good);
        match got.and_then(|b| self.take_edit(&b)) {
            Ok(false) => Sync::Same,
            Ok(true) => Sync::Edited(before, self.size()),
            Err(why) => {
                let _ = fs::rename(&path, self.dir.join(REJECTED));
                // 盘上现在没有了，下一次落盘写回好的
                self.stamp = None;
                Sync::Broken(why)
            }
        }
    }

    /// 收下改过的：接上落盘以后新加的，核对一遍。返回真的变了没有。
    fn take_edit(&mut self, b: &[u8]) -> Result<bool, String> {
        let mut new = parse(b)?;
        let tail = &self.items[self.saved.min(self.items.len())..];
        let asked: HashSet<String> = pieces::split(self.proto, &new)?
            .into_iter()
            .filter_map(|p| if let Piece::Call { id, .. } = p { Some(id) } else { None })
            .collect();
        let orphan = pieces::split(self.proto, tail)?
            .iter()
            .any(|p| matches!(p, Piece::Out { id, .. } if !asked.contains(id)));
        if orphan {
            // 把刚才那次回答也删了，可它要的结果才到：回答补回来
            let reply = &self.items[self.reply.min(self.saved)..self.saved];
            new.retain(|i| !reply.contains(i));
            new.extend_from_slice(reply);
        }
        // 只有第一条必须是人的话（或者结果）的接口：前面全删了的补一句
        if new.first().is_none_or(|i| i["role"] == "assistant") && self.proto != Proto::Responses && !(new.is_empty() && tail.is_empty()) {
            new.insert(0, json!({"role": "user", "content": format!("{NOTE} earlier context was removed")}));
        }
        let undo = new.len();
        new.extend_from_slice(tail);
        // 刚读回来的可能死在半路上；一轮里的都该有结果，缺了就是删坏了
        if self.reply == 0 {
            patch(self.proto, &mut new, LOST);
        }
        pieces::check(self.proto, &new)?;
        let same = new.iter().zip(&self.items).take_while(|(a, b)| a == b).count();
        if same == new.len() && same == self.items.len() {
            return Ok(false);
        }
        // Anthropic 的思考块和它前面的每一个字绑在一起：第一处改动之后的都不能再带回去
        let n = new.len();
        if self.proto == Proto::Anthropic {
            strip_thinking(self.proto, &mut new, same);
        }
        // 去掉的都在改动之后、新加的（没有思考块）之前
        self.undo = self.copy(GOOD, BEFORE).is_ok().then_some(undo - (n - new.len()));
        self.items = new;
        self.saved = 0;
        self.reply = self.items.len();
        Ok(true)
    }

    /// 对方收了这份上下文：之前的那一份用不着了。
    pub fn accepted(&mut self) {
        if self.undo.take().is_some() {
            let _ = fs::remove_file(self.dir.join(BEFORE));
        }
    }

    /// 刚收下的改动对方不收：退回改之前的，接上之后新加的。没有能退的是 `false`。
    pub fn revert(&mut self) -> bool {
        let Some(at) = self.undo else { return false };
        let Ok(mut old) = read(&self.dir.join(BEFORE)).and_then(|b| parse(&b)) else {
            return false;
        };
        old.extend_from_slice(&self.items[at.min(self.items.len())..]);
        if pieces::check(self.proto, &old).is_err() {
            return false;
        }
        let _ = fs::rename(self.path(), self.dir.join(REJECTED));
        self.set(self.proto, old);
        true
    }
}

fn patch(proto: Proto, items: &mut Vec<Value>, text: &str) {
    let outs: Vec<Piece> = pieces::dangling(proto, items)
        .into_iter()
        .map(|id| Piece::Out {
            id,
            text: text.into(),
            failed: true,
        })
        .collect();
    if outs.is_empty() {
        return;
    }
    pieces::extend(proto, items, outs);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一份上下文和它的文件夹，用完就删。
    struct Tmp(Transcript, PathBuf);

    impl std::ops::Deref for Tmp {
        type Target = Transcript;
        fn deref(&self) -> &Transcript {
            &self.0
        }
    }

    impl std::ops::DerefMut for Tmp {
        fn deref_mut(&mut self) -> &mut Transcript {
            &mut self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.1);
        }
    }

    fn fresh(name: &str, proto: Proto) -> Tmp {
        let d = std::env::temp_dir().join(format!("fyf-ts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        files::private_dir(&d).unwrap();
        Tmp(Transcript::new(&d, proto), d)
    }

    fn call(id: &str) -> Vec<Piece> {
        vec![
            Piece::Said(format!("said {id}")),
            Piece::Call {
                id: id.into(),
                name: "bash".into(),
                args: "{}".into(),
            },
        ]
    }

    fn out(id: &str) -> Vec<Piece> {
        vec![Piece::Out {
            id: id.into(),
            text: format!("result {id}"),
            failed: false,
        }]
    }

    /// 一段：问、答（带调用 a）、结果 a、答（带调用 b），都落了盘；结果 b 刚到，还没落盘。
    fn mid(name: &str, proto: Proto) -> Tmp {
        let mut t = fresh(name, proto);
        t.push(vec![Piece::User("ask".into())]);
        t.push_reply(pieces::join(proto, call("a")));
        t.push(out("a"));
        t.push_reply(pieces::join(proto, call("b")));
        t.save().unwrap();
        t.push(out("b"));
        t
    }

    fn put(t: &Transcript, v: &Value) {
        fs::write(t.path(), v.to_string()).unwrap();
    }

    fn on_disk(t: &Transcript) -> Vec<Value> {
        parse(&fs::read(t.path()).unwrap()).unwrap()
    }

    const ALL: [Proto; 3] = [Proto::Responses, Proto::Chat, Proto::Anthropic];

    #[test]
    fn untouched_and_only_reformatted_files_change_nothing() {
        let mut t = mid("same", Proto::Chat);
        assert_eq!(t.sync(), Sync::Same);
        let v = json!({"items": on_disk(&t)});
        put(&t, &v);
        let n = t.items().len();
        assert_eq!(t.sync(), Sync::Same);
        assert_eq!(t.items().len(), n);
        use std::os::unix::fs::PermissionsExt;
        t.save().unwrap();
        assert_eq!(fs::metadata(t.path()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// 删掉旧的一段：照它的来，刚到的结果接在后面。
    #[test]
    fn edits_are_taken_and_new_results_kept() {
        for p in ALL {
            let mut t = mid(&format!("edit-{p:?}"), p);
            let mut v = on_disk(&t);
            v.drain(..v.len() - pieces::join(p, call("b")).len());
            v.insert(0, json!({"role": "user", "content": "summary"}));
            put(&t, &json!({"items": v}));
            assert!(matches!(t.sync(), Sync::Edited(a, b) if b < a), "{p:?}");
            let s = format!("{:?}", t.items());
            assert!(s.contains("summary") && s.contains("result b") && !s.contains("result a"), "{p:?} {s}");
            t.save().unwrap();
            assert_eq!(t.sync(), Sync::Same);
            // 对方不收：退回改之前的，刚到的结果还在
            assert!(t.revert(), "{p:?}");
            let s = format!("{:?}", t.items());
            assert!(!s.contains("summary") && s.contains("result a") && s.contains("result b"), "{p:?} {s}");
            pieces::check(p, t.items()).unwrap();
            assert!(!t.revert(), "只能退一次");
        }
    }

    /// 连刚才那次回答一起删光了：回答补回来，不然结果没有主。
    #[test]
    fn deleting_everything_still_leaves_a_valid_talk() {
        for p in ALL {
            let mut t = mid(&format!("wipe-{p:?}"), p);
            put(&t, &json!([]));
            assert!(matches!(t.sync(), Sync::Edited(..)), "{p:?}");
            pieces::check(p, t.items()).unwrap();
            let s = format!("{:?}", t.items());
            assert!(s.contains("said b") && s.contains("result b") && !s.contains("ask"), "{p:?} {s}");
            if p != Proto::Responses {
                assert_eq!(t.items()[0]["role"], "user");
            }
        }
    }

    #[test]
    fn broken_edits_fall_back() {
        for p in ALL {
            for (i, bad) in ["{\"items\":[", "{}", "[{\"role\":\"robot\"}]", "\"x\""].iter().enumerate() {
                let mut t = mid(&format!("bad-{p:?}-{i}"), p);
                let was = t.items().to_vec();
                fs::write(t.path(), bad).unwrap();
                assert!(matches!(t.sync(), Sync::Broken(_)), "{bad}");
                assert_eq!(t.items(), was);
                assert_eq!(fs::read_to_string(t.dir.join(REJECTED)).unwrap(), *bad);
                t.save().unwrap();
                assert_eq!(on_disk(&t), was);
            }
            // 删了旧的结果、留着调用
            let mut t = mid(&format!("orphan-{p:?}"), p);
            let mut v = on_disk(&t);
            v.retain(|i| !i.to_string().contains("result a"));
            put(&t, &json!({"items": v}));
            assert!(matches!(t.sync(), Sync::Broken(e) if e.contains("no result")), "{p:?}");
            // 整个文件删了
            fs::remove_file(t.path()).ok();
            assert!(matches!(t.sync(), Sync::Broken(e) if e.contains("removed")));
        }
    }

    /// 两轮之间被改过、死在半路上的，读回来都能接着用。
    #[test]
    fn load_after_a_crash_or_an_edit() {
        for p in ALL {
            let t = mid(&format!("load-{p:?}"), p);
            let mut u = Transcript::new(&t.dir, p);
            assert_eq!(u.load().unwrap(), Sync::Same);
            pieces::check(p, u.items()).unwrap();
            assert!(format!("{:?}", u.items()).contains("unknown"), "没有结果的调用补上了");
            put(&u, &json!([{"role": "user", "content": "mine"}]));
            let mut w = Transcript::new(&t.dir, p);
            assert!(matches!(w.load().unwrap(), Sync::Edited(..)));
            assert_eq!(w.items().len(), 1);
            fs::remove_file(t.dir.join(GOOD)).unwrap();
            assert_eq!(Transcript::new(&t.dir, p).load(), Ok(Sync::Same));
            fs::remove_dir_all(&t.dir).unwrap();
            assert!(Transcript::new(&t.dir, p).load().is_err());
        }
    }

    /// 工具跑到一半程序没了，那条命令又把文件写坏、删掉了：退回上一份好的，没有结果的调用照样补上，
    /// 之后接着说、再落盘，也还是能发的。
    #[test]
    fn a_crash_and_a_broken_file_together_do_not_ruin_the_talk() {
        for p in ALL {
            for bad in [Some("{\"items\":["), Some("{}"), None] {
                let t = mid(&format!("both-{p:?}"), p);
                assert!(pieces::check(p, &on_disk(&t)).is_err(), "盘上那一份的最后一个调用还没有结果");
                match bad {
                    Some(b) => fs::write(t.path(), b).unwrap(),
                    None => fs::remove_file(t.path()).unwrap(),
                }
                let mut u = Transcript::new(&t.dir, p);
                assert!(matches!(u.load(), Ok(Sync::Broken(_))), "{p:?} {bad:?}");
                pieces::check(p, u.items()).unwrap_or_else(|e| panic!("{p:?} {bad:?}：{e}"));
                let s = format!("{:?}", u.items());
                assert!(s.contains("result a") && s.contains(LOST), "{p:?} {s}");
                u.push(vec![Piece::Note(format!("{NOTE} not used")), Piece::User("go on".into())]);
                u.save().unwrap();
                let mut w = Transcript::new(&t.dir, p);
                assert_eq!(w.load(), Ok(Sync::Same));
                pieces::check(p, w.items()).unwrap();
            }
        }
    }

    /// 换成了符号链接、管道的：不跟着走、不等，当成写坏了。指着的那个文件不动。
    #[test]
    fn links_and_pipes_are_not_followed() {
        let mut t = mid("link", Proto::Chat);
        let was = t.items().to_vec();
        let other = t.dir.join("other.json");
        fs::write(&other, r#"[{"role":"user","content":"elsewhere"}]"#).unwrap();
        fs::remove_file(t.path()).unwrap();
        std::os::unix::fs::symlink(&other, t.path()).unwrap();
        assert!(matches!(t.sync(), Sync::Broken(e) if e.contains("symbolic link")));
        assert_eq!(t.items(), was);
        t.save().unwrap();
        assert!(fs::symlink_metadata(t.path()).unwrap().is_file());
        assert!(fs::read_to_string(&other).unwrap().contains("elsewhere"));
        // 原来那个文件挪开、再链回来：内容一样也不认
        let moved = t.dir.join("moved.json");
        fs::rename(t.path(), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, t.path()).unwrap();
        assert!(matches!(t.sync(), Sync::Broken(e) if e.contains("symbolic link")));
        t.save().unwrap();
        fs::remove_file(t.path()).unwrap();
        let c = std::ffi::CString::new(t.path().to_str().unwrap()).unwrap();
        // SAFETY: 以 NUL 结尾的路径。
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(matches!(t.sync(), Sync::Broken(e) if e.contains("regular file")));
    }

    /// Anthropic 的思考块：改动前面的留着，后面的去掉。
    #[test]
    fn thinking_after_the_edit_is_dropped() {
        let think = |t: &str| json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": t}, {"type": "text", "text": t}]});
        let user = |t: &str| json!({"role": "user", "content": t});
        let mut t = fresh("think", Proto::Anthropic);
        t.push_reply(vec![user("1"), think("sig-a"), user("2"), think("sig-b"), user("3")]);
        t.save().unwrap();
        let mut v = on_disk(&t);
        v[2] = user("two");
        put(&t, &json!({"items": v}));
        assert!(matches!(t.sync(), Sync::Edited(..)));
        assert_eq!(t.items()[1]["content"][0]["signature"], "sig-a");
        assert_eq!(t.items()[3]["content"], json!([{"type": "text", "text": "sig-b"}]));
        assert!(t.revert());
        assert_eq!(t.items()[3]["content"][0]["signature"], "sig-b");
    }
}
