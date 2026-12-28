//! 记录每个分区上次的工作目录：`$FINYARD_DATA_DIR/panes.json`（例如 `{"k7q2-3":{"cwd":"/tmp/work"}}`）。
//! 远程的另记 `host`：想连哪台和最后的本机目录分开存，本机会话晚到的目录只改 `cwd`。
//! 只有存盘线程写；主循环把整张表的快照交给它，它只写最新的那份。
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use finyard_plugin::serde_json::{self, Map, Value, json};

/// 最多记几块。
const MAX_PANES: usize = 64;
/// 文件最大多少。
const MAX_BYTES: usize = 64 * 1024;

/// 一块分区的记录：目录、最后用的时刻（丢最久没用的）、哪个会话报的（序号小的晚到不能盖过序号大的）。
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub cwd: PathBuf,
    pub used: u64,
    pub serial: u64,
    /// 这一块选的 SSH 主机；`None` 是本机
    pub host: Option<String>,
}

pub type Table = BTreeMap<String, Entry>;

/// 读出来；坏的改名成 `panes.json.bad` 留着，当成空的。
pub fn load(dir: &Path) -> Table {
    let p = dir.join("panes.json");
    let Ok(text) = std::fs::read(&p) else { return Table::new() };
    let parsed = (text.len() <= MAX_BYTES)
        .then(|| serde_json::from_slice::<Map<String, Value>>(&text).ok())
        .flatten();
    let Some(m) = parsed else {
        eprintln!("panes.json 坏了，改名成 panes.json.bad，当成空的");
        let _ = std::fs::rename(&p, dir.join("panes.json.bad"));
        return Table::new();
    };
    let mut t = Table::new();
    for (k, v) in m {
        let host = v.get("host").and_then(Value::as_str).filter(|h| !h.is_empty()).map(str::to_string);
        let cwd = v.get("cwd").and_then(Value::as_str);
        if cwd.is_some() || host.is_some() {
            let used = v.get("used").and_then(Value::as_u64).unwrap_or(0);
            t.insert(
                k,
                Entry {
                    cwd: cwd.unwrap_or("").into(),
                    used,
                    serial: 0,
                    host,
                },
            );
        }
    }
    t
}

fn encode(t: &Table) -> Vec<u8> {
    let mut items: Vec<(&String, &Entry)> = t.iter().collect();
    // 多了丢掉最久没用的
    items.sort_by_key(|e| std::cmp::Reverse(e.1.used));
    items.truncate(MAX_PANES);
    loop {
        let m: Map<String, Value> = items
            .iter()
            .map(|(k, e)| {
                let mut v = json!({"cwd": e.cwd.to_string_lossy(), "used": e.used});
                if let Some(h) = &e.host {
                    v["host"] = json!(h);
                }
                ((*k).clone(), v)
            })
            .collect();
        let b = serde_json::to_vec_pretty(&Value::Object(m)).unwrap_or_default();
        if b.len() <= MAX_BYTES || items.is_empty() {
            return b;
        }
        items.pop();
    }
}

/// 存盘线程的把手。
pub struct Store {
    tx: Sender<Msg>,
    done: Receiver<u64>,
    next: u64,
}

enum Msg {
    Save(u64, Table),
    Stop,
}

impl Store {
    pub fn start(dir: PathBuf) -> Store {
        let (tx, rx) = channel::<Msg>();
        let (done_tx, done) = channel();
        std::thread::Builder::new()
            .name("term-store".into())
            .spawn(move || {
                loop {
                    let Ok(first) = rx.recv() else { return };
                    // 只写最新的那份；`Stop` 跟着来的也先写完再停
                    let (mut latest, mut stop) = (None, false);
                    for m in std::iter::once(first).chain(rx.try_iter()) {
                        match m {
                            Msg::Save(n, t) => latest = Some((n, t)),
                            Msg::Stop => stop = true,
                        }
                    }
                    let Some((n, t)) = latest else { return };
                    if crate::test_hook("FINYARD_TERM_TEST_STORE_STUCK") {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    let tmp = dir.join("panes.json.tmp");
                    let r = std::fs::create_dir_all(&dir)
                        .and_then(|_| std::fs::write(&tmp, encode(&t)))
                        .and_then(|_| std::fs::rename(&tmp, dir.join("panes.json")));
                    if let Err(e) = r {
                        eprintln!("写 panes.json 失败：{e}（下次照样写，旧文件不动）");
                    }
                    let _ = done_tx.send(n);
                    if stop {
                        return;
                    }
                }
            })
            .expect("起存盘线程");
        Store { tx, done, next: 0 }
    }

    /// 交一份快照，返回它的号。
    pub fn save(&mut self, t: &Table) -> u64 {
        self.next += 1;
        let _ = self.tx.send(Msg::Save(self.next, t.clone()));
        self.next
    }

    /// 等号为 `n` 的那份（或更新的）写完，最多等到 `until`。
    pub fn wait(&self, n: u64, until: Instant) -> bool {
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.done.recv_timeout(left) {
                Ok(k) if k >= n => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Msg::Stop);
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_bad_file() {
        let d = std::env::temp_dir().join(format!("fyterm-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut t = Table::new();
        t.insert(
            "ab-1".into(),
            Entry {
                cwd: "/tmp".into(),
                used: 5,
                serial: 1,
                host: None,
            },
        );
        t.insert(
            "ab-2".into(),
            Entry {
                cwd: "/var".into(),
                used: 6,
                serial: 1,
                host: Some("h3f9a01c2".into()),
            },
        );
        let mut s = Store::start(d.clone());
        let n = s.save(&t);
        assert!(s.wait(n, Instant::now() + Duration::from_secs(3)));
        let back = load(&d);
        assert_eq!(back["ab-1"].cwd, PathBuf::from("/tmp"));
        assert_eq!(back["ab-1"].host, None);
        assert_eq!(
            (back["ab-2"].cwd.clone(), back["ab-2"].host.clone()),
            (PathBuf::from("/var"), Some("h3f9a01c2".into()))
        );
        std::fs::write(d.join("panes.json"), b"{not json").unwrap();
        assert!(load(&d).is_empty());
        assert!(d.join("panes.json.bad").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn keeps_newest_64() {
        let mut t = Table::new();
        for i in 0..100u64 {
            t.insert(
                format!("p-{i}"),
                Entry {
                    cwd: "/tmp".into(),
                    used: i,
                    serial: 0,
                    host: None,
                },
            );
        }
        let m: Map<String, Value> = serde_json::from_slice(&encode(&t)).unwrap();
        assert_eq!(m.len(), 64);
        assert!(m.contains_key("p-99") && !m.contains_key("p-0"));
    }
}
