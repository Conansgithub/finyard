//! 从 `~/.ssh/config` 导入 SSH 主机配置。
//!
//! 同一个别名命中多个 `Host` 块（含通配符）时，每个字段取第一次出现的值；支持 `Include`
//! （相对路径以 `~/.ssh` 为基准，文件名支持通配符 `*`/`?`）；`Match` 块跳过。
//! 若遇到读不全的情况（`Include` 文件存在但不可读、嵌套过深、超过文件上限，或 `Match` 块
//! 内含影响路由/鉴权的字段），则放弃本次导入并返回原因，避免把未解析的跳板误当成直连。
use crate::store::{AuthMethod, Host, Store, expand_tilde};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 单个配置文件读取上限（1 MiB）。
const MAX_BYTES: u64 = 1 << 20;
/// 一次导入最多读取的文件数（`~/.ssh/config` 及其 `Include` 的文件）。
const MAX_FILES: usize = 32;

/// 只读普通文件，最多 1 MiB，最多 32 个。打开时不阻塞（管道、设备不会卡住），打开后再核对文件类型。
fn read_small(path: &Path, budget: &mut usize) -> std::io::Result<String> {
    if *budget == 0 {
        return Err(std::io::Error::other(format!("读的文件超过 {MAX_FILES} 个")));
    }
    *budget -= 1;
    crate::known::read_regular(path, MAX_BYTES)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Entry {
    alias: String,
    host_name: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    proxy_jump: Option<String>,
    proxy_command: bool,
}

struct Block {
    /// 空列表表示 `Match` 块：不匹配任何别名。
    patterns: Vec<String>,
    settings: Vec<(String, String)>,
}

/// 读配置，给出每个具体别名（不含通配符）的设置。外层 `Err` 表示 `~/.ssh/config` 本身不可读；内层表示内容读不全。
fn parse_ssh_config(path: &Path, base: &Path, budget: &mut usize) -> std::io::Result<Result<Vec<Entry>, String>> {
    let text = read_small(path, budget)?;
    Ok(parse(&text, base, budget))
}

/// 影响连接目标或认证方式的字段：`Match` 块中出现这些字段时判定为读不全。
const ROUTE_KEYS: [&str; 6] = ["hostname", "port", "user", "identityfile", "proxyjump", "proxycommand"];

fn parse(text: &str, base: &Path, budget: &mut usize) -> Result<Vec<Entry>, String> {
    let mut blocks = vec![Block {
        patterns: vec!["*".into()],
        settings: Vec::new(),
    }];
    let mut bad = None;
    parse_into(text, base, 0, &mut blocks, budget, &mut bad);
    if let Some(k) = blocks
        .iter()
        .filter(|b| b.patterns.is_empty())
        .flat_map(|b| &b.settings)
        .map(|(k, _)| k.as_str())
        .find(|k| ROUTE_KEYS.contains(k))
    {
        bad.get_or_insert_with(|| format!("Match 块里写了 {k}，读不懂"));
    }
    match bad {
        Some(why) => Err(why),
        None => Ok(effective_entries(&blocks)),
    }
}

fn parse_into(text: &str, base: &Path, depth: usize, blocks: &mut Vec<Block>, budget: &mut usize, bad: &mut Option<String>) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (keyword, value) = split_keyword(line);
        match keyword.to_ascii_lowercase().as_str() {
            "host" => blocks.push(Block {
                patterns: split_args(value),
                settings: Vec::new(),
            }),
            "match" => blocks.push(Block {
                patterns: Vec::new(),
                settings: Vec::new(),
            }),
            "include" if depth >= 8 => {
                bad.get_or_insert_with(|| "Include 套了超过 8 层".into());
            }
            "include" => {
                for pattern in split_args(value) {
                    for file in expand_include(&pattern, base) {
                        match read_small(&file, budget) {
                            Ok(text) => parse_into(&text, base, depth + 1, blocks, budget, bad),
                            // 按 OpenSSH 惯例忽略不存在的 Include 文件
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                bad.get_or_insert_with(|| format!("读不了 Include 的 {}：{e}", file.display()));
                            }
                        }
                    }
                }
            }
            key => {
                let value = split_args(value).into_iter().next().unwrap_or_default();
                if let Some(block) = blocks.last_mut() {
                    block.settings.push((key.to_owned(), value));
                }
            }
        }
    }
}

/// `Key Value` 或 `Key=Value`。
fn split_keyword(line: &str) -> (&str, &str) {
    let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
    let rest = line[end..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    (&line[..end], rest)
}

/// 按空白切分，双引号内视作一个参数。
fn split_args(value: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in value.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

fn expand_include(pattern: &str, base: &Path) -> Vec<PathBuf> {
    let path = expand_tilde(pattern);
    let path = if path.is_absolute() { path } else { base.join(path) };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    // shortcut: 只认文件名里的通配符（config.d/*），目录里有通配符的很少见
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| wildcard_match(&name, &n.to_string_lossy())))
        .collect();
    files.sort();
    files
}

fn effective_entries(blocks: &[Block]) -> Vec<Entry> {
    let mut aliases: Vec<&str> = Vec::new();
    for block in blocks {
        for p in &block.patterns {
            if !p.contains(['*', '?', '!']) && !aliases.contains(&p.as_str()) {
                aliases.push(p);
            }
        }
    }
    aliases
        .into_iter()
        .map(|alias| {
            let mut entry = Entry {
                alias: alias.to_owned(),
                ..Default::default()
            };
            for block in blocks.iter().filter(|b| block_matches(b, alias)) {
                for (key, value) in &block.settings {
                    let slot = match key.as_str() {
                        "hostname" => &mut entry.host_name,
                        "user" => &mut entry.user,
                        "identityfile" => &mut entry.identity_file,
                        "proxyjump" => &mut entry.proxy_jump,
                        "proxycommand" => {
                            entry.proxy_command |= !value.eq_ignore_ascii_case("none");
                            continue;
                        }
                        "port" => {
                            if entry.port.is_none() {
                                entry.port = value.parse().ok();
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    slot.get_or_insert_with(|| value.clone());
                }
            }
            entry
        })
        .collect()
}

fn block_matches(block: &Block, alias: &str) -> bool {
    let mut positive = false;
    for pattern in &block.patterns {
        match pattern.strip_prefix('!') {
            Some(negated) if wildcard_match(negated, alias) => return false,
            Some(_) => {}
            None => positive |= wildcard_match(pattern, alias),
        }
    }
    positive
}

/// 只认 `*` 和 `?`。
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// 没写 IdentityFile 时，按 OpenSSH 顺序选用首个存在的默认私钥；都没有则留空。
fn default_key(home: &Path) -> String {
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .find(|n| home.join(".ssh").join(n).exists())
        .map(|n| format!("~/.ssh/{n}"))
        .unwrap_or_default()
}

/// 一台候选主机：（配置别名，主机记录，跳板别名）。
struct Cand {
    key: String,
    host: Host,
    jump: String,
}

/// 从 `~/.ssh/config` 读取候选主机。读取失败或解析不全时跳过并在第二项返回原因。
fn candidates(ssh_config: &Path, home: &Path, default_user: &str) -> (Vec<Cand>, Vec<String>) {
    let mut notes = vec![];
    let mut budget = MAX_FILES;
    let mut sc = vec![];
    match parse_ssh_config(ssh_config, &home.join(".ssh"), &mut budget) {
        Ok(Err(why)) => notes.push(format!("~/.ssh/config 这次没导入：{why}")),
        Ok(Ok(entries)) => {
            for e in entries {
                // 只有 ProxyCommand 才连得上的不导入
                if e.proxy_command {
                    continue;
                }
                sc.push(Cand {
                    key: e.alias.clone(),
                    host: Host {
                        name: e.alias.clone(),
                        host: e.host_name.clone().unwrap_or_else(|| e.alias.clone()),
                        port: e.port.unwrap_or(22),
                        user: e.user.clone().unwrap_or_else(|| default_user.into()),
                        auth: AuthMethod::Key,
                        key: e.identity_file.clone().unwrap_or_else(|| default_key(home)),
                        ..Host::default()
                    },
                    jump: e.proxy_jump.unwrap_or_default(),
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => notes.push(format!("读不了 ~/.ssh/config：{e}")),
    }
    (sc, notes)
}

/// 导入结果：新加几台、跳过几台（已经存在），以及未能导入的原因列表。
#[derive(Debug, PartialEq)]
pub struct Summary {
    pub added: usize,
    pub skipped: usize,
    pub notes: Vec<String>,
}

/// 从 `~/.ssh/config` 导入进 `store`（不写盘，由调用方保存）。
/// 相同的 `user@host:port` 且跳板一致时跳过。
/// 跳板必须在同一次配置中唯一匹配到另一台可导入主机；多级跳板、地址写法、缺失、重名或成环时
/// 跳过该主机并把原因记入 `notes`，不会降级成直连。
pub fn import(store: &mut Store, ssh_config: &Path, home: &Path, default_user: &str) -> Summary {
    let (cands, mut notes) = candidates(ssh_config, home, default_user);
    let mut sum = Summary {
        added: 0,
        skipped: 0,
        notes: vec![],
    };
    // 别名 → 下标；出现多次时有歧义，记 None
    let mut by_key: BTreeMap<String, Option<usize>> = BTreeMap::new();
    for (i, c) in cands.iter().enumerate() {
        by_key.entry(c.key.clone()).and_modify(|v| *v = None).or_insert(Some(i));
    }
    let mut done: Vec<Option<Result<String, String>>> = vec![None; cands.len()];
    for i in 0..cands.len() {
        if let Err(why) = resolve(store, &cands, &by_key, &mut done, &mut sum, i, &mut vec![]) {
            notes.push(format!("{}：{why}，没导入", cands[i].host.name));
        }
    }
    sum.notes = notes;
    sum
}

/// 导入第 `i` 台（先导它的跳板）：返回内部 id 或跳过原因。每台只处理一次（`done`）。
fn resolve(
    store: &mut Store,
    cands: &[Cand],
    by_key: &BTreeMap<String, Option<usize>>,
    done: &mut Vec<Option<Result<String, String>>>,
    sum: &mut Summary,
    i: usize,
    stack: &mut Vec<usize>,
) -> Result<String, String> {
    if let Some(r) = &done[i] {
        return r.clone();
    }
    let c = &cands[i];
    let j = c.jump.trim();
    let jump = if j.is_empty() || j.eq_ignore_ascii_case("none") {
        Ok(String::new())
    } else if j.contains(',') {
        Err(format!("跳板「{j}」是多级的，不认"))
    } else {
        match by_key.get(j) {
            Some(Some(k)) if *k == i || stack.contains(k) => Err("跳板绕回来了".to_string()),
            Some(Some(k)) => {
                stack.push(i);
                let r = resolve(store, cands, by_key, done, sum, *k, stack);
                stack.pop();
                r.map_err(|_| format!("跳板「{j}」没导入"))
            }
            Some(None) => Err(format!("跳板「{j}」有重名的，对不上")),
            None if j.contains('@') || j.contains(':') => Err(format!("跳板「{j}」写的是地址，要写成列表里的一台")),
            None => Err(format!("跳板「{j}」不在这次导入的里面")),
        }
    };
    let r = jump.map(|jump| {
        let t = c.host.target();
        match store.hosts().iter().find(|h| h.target() == t && h.jump == jump) {
            Some(h) => {
                sum.skipped += 1;
                h.id.clone()
            }
            None => {
                sum.added += 1;
                store.upsert(Host { jump, ..c.host.clone() })
            }
        }
    });
    done[i] = Some(r.clone());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fy-ssh-import-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".ssh")).unwrap();
        d
    }

    #[test]
    fn first_value_wins_and_match_skipped() {
        let e = parse(
            "User fallback\nHost web db\n  HostName 10.0.0.9\n  Port=2200\nHost \"db\"\n  User dba\nHost *\n  User nobody\nMatch host db\n  ForwardAgent yes\nHost pc\n  ProxyCommand nc %h %p\n",
            Path::new("/nonexistent"),
            &mut 32,
        )
        .unwrap();
        let db = e.iter().find(|x| x.alias == "db").unwrap();
        assert_eq!(
            (db.port, db.user.as_deref(), db.host_name.as_deref()),
            (Some(2200), Some("fallback"), Some("10.0.0.9"))
        );
        assert!(e.iter().find(|x| x.alias == "pc").unwrap().proxy_command);
    }

    #[test]
    fn import_skips_existing_and_links_jumps() {
        let d = dir("config");
        std::fs::write(
            d.join(".ssh/config"),
            "Host bastion\n  HostName 10.0.0.1\n  User ops\nHost app\n  HostName 10.0.0.5\n  User ops\n  ProxyJump bastion\nHost *.x\n  User q\n",
        )
        .unwrap();
        let (mut s, _) = Store::open(d.join("hosts.toml"));
        let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
        assert_eq!(
            r,
            Summary {
                added: 2,
                skipped: 0,
                notes: vec![]
            }
        );
        let by = |n: &str| s.hosts().iter().find(|h| h.name == n).unwrap().clone();
        assert_eq!(by("app").jump, by("bastion").id);
        assert_eq!(by("app").auth, AuthMethod::Key);
        // 再导一次：全部跳过
        let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
        assert_eq!((r.added, r.skipped), (0, 2));
    }

    #[test]
    fn bad_jumps_skipped_with_reason() {
        let d = dir("jumps");
        std::fs::write(
            d.join(".ssh/config"),
            "Host multi\n  HostName 10.1.0.1\n  ProxyJump a,b\nHost addr\n  HostName 10.1.0.2\n  ProxyJump ops@10.0.0.9\nHost missing\n  HostName 10.1.0.3\n  ProxyJump nobody\nHost viapc\n  HostName 10.1.0.4\n  ProxyJump pc\nHost pc\n  ProxyCommand nc %h %p\nHost l1\n  HostName 10.1.0.5\n  ProxyJump l2\nHost l2\n  HostName 10.1.0.6\n  ProxyJump l1\nHost plain\n  HostName 10.1.0.7\n",
        )
        .unwrap();
        let (mut s, _) = Store::open(d.join("hosts.toml"));
        let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
        assert_eq!((r.added, r.skipped), (1, 0), "{r:?}");
        assert_eq!(r.notes.len(), 6, "{r:?}");
        for (n, why) in [
            ("multi", "多级"),
            ("addr", "地址"),
            ("missing", "不在"),
            ("viapc", "不在"),
            ("l1", "没导入"),
            ("l2", "绕回来"),
        ] {
            assert!(r.notes.iter().any(|x| x.starts_with(n) && x.contains(why)), "{n} {r:?}");
        }
        // 同一个 user@host:port、跳板不一样：不算已经有
        std::fs::write(
            d.join(".ssh/config"),
            "Host j\n  HostName 10.2.0.1\nHost plain\n  HostName 10.1.0.7\n  ProxyJump j\n",
        )
        .unwrap();
        let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
        assert_eq!((r.added, r.skipped), (2, 0), "{r:?}");
        // 不是普通文件、太大：不读，写原因
        let big = d.join("big");
        std::fs::write(&big, vec![b'#'; (MAX_BYTES + 1) as usize]).unwrap();
        let r = import(&mut s, &big, &d, "me");
        assert_eq!(r.notes.len(), 1, "{r:?}");
        assert!(r.notes[0].contains("1024 KiB"), "{r:?}");
        let r = import(&mut s, &d.join(".ssh"), &d, "me");
        assert_eq!(r.notes.len(), 1, "{r:?}");
        assert!(r.notes[0].contains("不是普通文件"), "{r:?}");
        // 读不全：Include 的读不了、Match 里写了跳板、套太深：整个 ~/.ssh/config 不导入，写原因
        let n = s.hosts().len();
        std::fs::create_dir_all(d.join(".ssh/inc.d")).unwrap();
        for (text, why) in [
            ("Include inc.d\nHost x1\n  HostName 10.3.0.1\n", "读不了 Include"),
            ("Host x2\n  HostName 10.3.0.2\nMatch host x2\n  ProxyJump j\n", "Match 块里写了 proxyjump"),
            ("Include self\nHost x3\n", "套了超过 8 层"),
        ] {
            std::fs::write(d.join(".ssh/config"), text).unwrap();
            std::fs::write(d.join(".ssh/self"), "Include self\n").unwrap();
            let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
            assert_eq!(r.added, 0, "{text} {r:?}");
            assert!(r.notes.iter().any(|x| x.contains("没导入") && x.contains(why)), "{text} {r:?}");
        }
        assert_eq!(s.hosts().len(), n);
        // 不在的 Include 按 OpenSSH 惯例忽略
        std::fs::write(d.join(".ssh/config"), "Include nope\nHost x4\n  HostName 10.3.0.4\n").unwrap();
        let r = import(&mut s, &d.join(".ssh/config"), &d, "me");
        assert_eq!(r.added, 1, "{r:?}");
    }
}
