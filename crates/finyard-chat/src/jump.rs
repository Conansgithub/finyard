//! 对话插件的收件箱：别的界面插件（工作区总览）请它打开一个会话，或者在某个文件夹里开新对话。
//!
//! 界面插件之间没有直接的通道（用 `agent` 的插件不能再提供能力，`docs/architecture.md` 第 5 节），所以放一个小文件：
//! 发的一方写 `<数据根>/data/finyard.chat/jump.json`（先写临时文件再改名），对话插件看到就拿走（删掉）照做。
//! 只管「看哪里」：打开、切换，不发话、不替人答，谁写了它最多是换了一屏。
use crate::fleet::Id;
use crate::{n, now_ms, s};
use finyard_core::home;
use finyard_plugin::serde_json::{self, Value, json};
use std::path::{Path, PathBuf};

/// 对话插件的 id（`plugins/chat/plugin.toml`）。
pub const CHAT: &str = "finyard.chat";
const FILE: &str = "jump.json";
/// 一份最大多少字节。
const MAX: u64 = 16 * 1024;
/// 放了这么久还没人拿的作废：人早就去干别的了。
pub const FRESH_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Jump {
    /// 打开这个会话
    Open(Id),
    /// 在这个文件夹（一个工作区）里开新对话，等人写第一句
    New { cwd: String },
}

/// 对话插件的收件箱在哪：和自己的数据目录并排。没有 `FINYARD_DATA_DIR`（不是主程序起的）、对话插件从没起过是 `None`。
pub fn chat_inbox() -> Option<PathBuf> {
    let own = PathBuf::from(std::env::var_os("FINYARD_DATA_DIR").filter(|d| !d.is_empty())?);
    let dir = own.parent()?.join(CHAT);
    dir.is_dir().then_some(dir)
}

pub fn send(dir: &Path, j: &Jump) -> std::io::Result<()> {
    let mut v = json!({"v": 1, "at_ms": now_ms()});
    match j {
        Jump::Open(id) => v["open"] = json!({"provider": id.prov, "conv": id.conv}),
        Jump::New { cwd } => v["new"] = json!({"cwd": cwd}),
    }
    home::write_atomic(&dir.join(FILE), v.to_string().as_bytes())
}

/// 还没被拿走。
pub fn waiting(dir: &Path) -> bool {
    dir.join(FILE).exists()
}

/// 拿走收件箱里的那一份。没有、坏了、过时了都是 `None`；坏了、过时了的也删掉。
/// 先改名再读：读和删的中间对方又放了一份新的，删的也还是手上这一份，新的留在原处等下一次拿。
pub fn take(dir: &Path) -> Option<Jump> {
    let path = dir.join(format!(".{FILE}.taken-{}", std::process::id()));
    match std::fs::rename(dir.join(FILE), &path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("收件箱：拿不走 {FILE}：{e}");
            return None;
        }
    }
    let raw = match home::read_capped(&path, MAX) {
        Ok(None) => return None,
        Ok(Some(b)) => Some(b),
        Err(why) => {
            eprintln!("收件箱：{why}");
            None
        }
    };
    if let Err(e) = std::fs::remove_file(&path) {
        eprintln!("收件箱：删不掉拿走的那一份：{e}");
    }
    let v: Value = serde_json::from_slice(&raw?).ok()?;
    if v["v"] != 1 || now_ms().saturating_sub(n(&v, "at_ms")) > FRESH_MS {
        return None;
    }
    let (open, new) = (&v["open"], &v["new"]);
    if !s(open, "provider").is_empty() && !s(open, "conv").is_empty() {
        return Some(Jump::Open(Id::new(s(open, "provider"), s(open, "conv"))));
    }
    let cwd = s(new, "cwd");
    Path::new(cwd).is_absolute().then(|| Jump::New { cwd: cwd.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_round_trip() {
        let dir = std::env::temp_dir().join(format!("fy-jump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(take(&dir), None);
        for j in [Jump::Open(Id::new("a.b", "c/1")), Jump::New { cwd: "/w/x".into() }] {
            send(&dir, &j).unwrap();
            assert!(waiting(&dir));
            assert_eq!(take(&dir), Some(j));
            assert!(!waiting(&dir), "拿走以后还在");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "改名拿走的那一份没留下");
        // 坏的、过时的、太大的：不照做，也不留着
        let old = json!({"v": 1, "at_ms": now_ms() - FRESH_MS - 1000, "new": {"cwd": "/w"}}).to_string();
        let rel = json!({"v": 1, "at_ms": now_ms(), "new": {"cwd": "w"}}).to_string();
        for bad in ["{", "[]", old.as_str(), rel.as_str(), &"x".repeat(MAX as usize + 1)] {
            std::fs::write(dir.join(FILE), bad).unwrap();
            assert_eq!(take(&dir), None, "{bad:.40}");
            assert!(!waiting(&dir));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
