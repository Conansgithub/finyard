//! 官方 ACP 注册表和 `agents.json`：读、存、改、挑怎么起、装程序包，最后真起一个。全部离线：联网的那一步换成假的。
mod common;
use common::*;
use finyard_acp::backend::{Backend, builtin_fallback};
use finyard_acp::registry::*;
use finyard_acp::{Log, proc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAC: &str = "darwin-aarch64";

/// 照官方注册表的真实结构（四个有代表性的），另外掺了现在还没有的字段、平台、分发方式。
fn official() -> Value {
    let gh = "https://github.com/agentclientprotocol/claude-agent-acp/releases/download/v0.119.2";
    let bin = |file: &str, sum: char| json!({"archive": format!("{gh}/{file}"), "cmd": "./claude-agent-acp", "sha256": sum.to_string().repeat(64)});
    json!({
        "version": "1.0.0",
        "agents": [
            {
                "id": "antigravity-acp", "name": "Google Antigravity", "version": "1.6.2", "description": "Google’s AI coding agent",
                "website": "https://antigravity.google/docs/ide/extensions", "authors": ["Google LLC"], "license": "proprietary",
                "license_url": "https://antigravity.google/terms",
                "icon": "https://cdn.agentclientprotocol.com/registry/v1/latest/antigravity-acp.svg",
                "distribution": {"binary": {
                    "darwin-aarch64": {
                        "archive": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.2/darwin-arm/cli_mac_arm64.tar.gz",
                        "cmd": "./antigravity", "sha256": "4efcdc73c64d8b4021f0eab2b448da902fad8d7398c632fc32de66964e82e59a",
                        "args": ["acp", "--process-per-session"]
                    },
                    "windows-x86_64": {
                        "archive": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.2/windows-x64/cli_windows_x64.exe",
                        "cmd": "./cli_windows_x64.exe", "args": ["acp"]
                    }
                }}
            },
            {
                "id": "claude-acp", "name": "Claude Agent", "version": "0.119.2", "description": "ACP wrapper for Anthropic's Claude",
                "repository": "https://github.com/agentclientprotocol/claude-agent-acp", "license": "proprietary",
                "distribution": {
                    "binary": {
                        "darwin-aarch64": bin("claude-agent-acp-darwin-arm64.zip", 'a'),
                        "linux-x86_64": bin("claude-agent-acp-linux-x64.tar.gz", 'b'),
                        "linux-x86_64-musl": bin("claude-agent-acp-linux-x64-musl.tar.gz", 'c')
                    },
                    "npx": {"package": "@agentclientprotocol/claude-agent-acp@0.119.2"}
                }
            },
            {
                "id": "codex-acp", "name": "Codex", "version": "2.17.0", "description": "ACP adapter for OpenAI's coding assistant",
                "repository": "https://github.com/agentclientprotocol/codex-acp", "authors": ["OpenAI", "Zed Industries"], "license": "Apache-2.0",
                "distribution": {"npx": {"package": "@agentclientprotocol/codex-acp@2.17.0", "future": {"a": 1}}, "docker": {"image": "x"}},
                "min_client": "9.9"
            },
            {
                "id": "fast-agent", "name": "fast-agent", "version": "0.10.66", "description": "Code and build agents",
                "website": "https://fast-agent.ai", "license": "Apache 2.0",
                "distribution": {"uvx": {"package": "fast-agent-acp==0.10.66", "args": ["-x"], "env": {"FAST_AGENT_MODEL": "codexplan"}}}
            }
        ],
        "extensions": [{"id": "later"}],
        "generated_at": "2027-01-01"
    })
}

/// 假的网：网址 → 给什么。没有的回错，记下每次要了什么。
#[derive(Default)]
struct Net {
    pages: HashMap<String, Vec<u8>>,
    asked: Mutex<Vec<(String, Limits)>>,
}

impl Net {
    fn with(url: &str, body: impl Into<Vec<u8>>) -> Net {
        Net {
            pages: HashMap::from([(url.to_string(), body.into())]),
            ..Net::default()
        }
    }

    fn count(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

impl RegistryFetcher for Net {
    fn fetch(&self, url: &str, mut to: &fs::File, max: Limits) -> Result<(), String> {
        self.asked.lock().unwrap().push((url.into(), max));
        let body = self.pages.get(url).ok_or("没有网")?;
        to.write_all(body).map_err(|e| e.to_string())
    }
}

/// 收日志，测里面有没有、有没有漏出不该有的。
fn logger() -> (Log, Arc<Mutex<Vec<String>>>) {
    let all = Arc::<Mutex<Vec<String>>>::default();
    let l = all.clone();
    (Arc::new(move |s: &str| l.lock().unwrap().push(s.into())), all)
}

fn exe(p: &Path, body: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

/// 下面这个目录里（一层层往里）全部的名字，排好。
fn tree(d: &Path) -> Vec<String> {
    fn walk(top: &Path, d: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(d).unwrap().flatten() {
            out.push(e.path().strip_prefix(top).unwrap().display().to_string());
            if e.file_type().unwrap().is_dir() {
                walk(top, &e.path(), out);
            }
        }
    }
    let mut out = vec![];
    walk(d, d, &mut out);
    out.sort();
    out
}

/// 存一份缓存，像是刚拿的。
fn cache(data: &Path, doc: &Value) {
    let (log, _) = logger();
    fs::remove_file(data.join(CACHE)).ok();
    refresh(data, &Net::with(REGISTRY_URL, doc.to_string()), now_secs(), &log).unwrap();
}

/// 照插件的做法列一遍：末尾兜底 `freehand` 按 `agents.json` 改，外部代理排在其前。
fn list(data: &Path, agents: Value) -> (Vec<Backend>, Vec<String>) {
    let (log, logs) = logger();
    fs::create_dir_all(data).unwrap();
    fs::write(data.join(AGENTS), agents.to_string()).unwrap();
    let c = Catalog::load(data, &data.join(AGENTS), &log);
    let mut all = c.overlay(vec![builtin_fallback()]);
    c.append(&mut all, &log);
    let logs = logs.lock().unwrap().clone();
    (all, logs)
}

fn names(all: &[Backend]) -> Vec<&str> {
    all.iter().map(|b| b.name.as_str()).collect()
}

fn by<'a>(all: &'a [Backend], name: &str) -> &'a Backend {
    all.iter().find(|b| b.name == name).unwrap_or_else(|| panic!("没有列出 {name}"))
}

fn why(b: &Backend, path: &str) -> String {
    b.find(path).expect_err("该起不了")
}

fn one(agent: Value) -> Result<RegistryAgent, String> {
    let d = RegistryDocument::parse(&json!({"version": "1.0.0", "agents": [agent]}))?;
    Ok(d.agents[0].clone())
}

// ───────────── 读

#[test]
fn official_document_is_read() {
    let d = RegistryDocument::parse(&official()).unwrap();
    assert_eq!(d.skipped, Vec::<String>::new());
    assert_eq!((d.version.as_str(), d.agents.len(), d.extensions.len()), ("1.0.0", 4, 1));
    let a = d.get("antigravity-acp").unwrap();
    assert_eq!((a.name.as_str(), a.version.as_str(), a.authors.len()), ("Google Antigravity", "1.6.2", 1));
    assert_eq!(a.license_url.as_deref(), Some("https://antigravity.google/terms"));
    let t = &a.distribution.binary[MAC];
    assert_eq!((t.cmd.to_str(), t.args.join(" ").as_str()), (Some("antigravity"), "acp --process-per-session"));
    assert!(t.sha256.as_ref().unwrap().starts_with("4efcdc73") && a.distribution.binary["windows-x86_64"].sha256.is_none());
    let c = &d.get("claude-acp").unwrap().distribution;
    assert_eq!((c.binary.len(), c.npx.is_some(), c.uvx.is_some()), (3, true, false));
    assert_eq!(
        d.get("codex-acp").unwrap().distribution.npx.as_ref().unwrap().package,
        "@agentclientprotocol/codex-acp@2.17.0"
    );
    let u = d.get("fast-agent").unwrap().distribution.uvx.clone().unwrap();
    assert_eq!((u.package.as_str(), u.args.join(" ").as_str()), ("fast-agent-acp==0.10.66", "-x"));
    assert_eq!(u.env, Env(vec![("FAST_AGENT_MODEL".into(), "codexplan".into())]));
}

/// 坏的只丢那一条、那一项，别的照用；大版本不认识、一个能用的都没有的，整份不要。
#[test]
fn bad_entries_are_dropped_alone() {
    let mut v = official();
    let good = |id: &str| json!({"id": id, "name": "x", "version": "1", "distribution": {"npx": {"package": "x@1"}}});
    let l = v["agents"].as_array_mut().unwrap();
    let mut no_version = good("nov");
    no_version["version"] = Value::Null;
    let mut bad_version = good("badv");
    bad_version["version"] = "../../x".into();
    l.extend([good("../evil"), good("Upper"), no_version, bad_version, json!("字"), good("codex-acp")]);
    let d = RegistryDocument::parse(&v).unwrap();
    assert_eq!((d.agents.len(), d.skipped.len()), (4, 6), "{:?}", d.skipped);
    assert_eq!(d.get("codex-acp").unwrap().version, "2.17.0", "同名的用前面的");
    for (k, x) in [
        ("version", json!("2.0.0")),
        ("agents", json!([])),
        ("agents", json!([good("../x")])),
        ("agents", Value::Null),
    ] {
        let mut v = official();
        v[k] = x;
        assert!(RegistryDocument::parse(&v).is_err(), "{k}");
    }
}

// ───────────── 存

#[test]
fn cache_is_private_and_survives_offline() {
    let dir = tmp("reg-cache");
    let data = dir.join("data");
    let (log, logs) = logger();
    let day = TTL_SECS;
    // 没有网、没有缓存：没有就没有，不留东西
    assert_eq!(refresh(&data, &Net::default(), 1000, &log), None);
    assert!(tree(&data).is_empty(), "{:?}", tree(&data));
    // 拿到了：只有本人能读写，没有留下临时文件
    let net = Net::with(REGISTRY_URL, official().to_string());
    let c = refresh(&data, &net, 1000, &log).unwrap();
    assert_eq!((c.fetched_at, c.doc.agents.len()), (1000, 4));
    assert_eq!(*net.asked.lock().unwrap(), [(REGISTRY_URL.to_string(), Limits { secs: 15, bytes: 2 << 20 })]);
    assert_eq!(tree(&data), [CACHE]);
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!((mode(&data), mode(&data.join(CACHE))), (0o700, 0o600));
    assert_eq!(Cached::load(&data).unwrap().unwrap(), c, "存的和拿的一样");
    // 一天之内不联网；过了一天、时钟倒退了才再拿
    assert!(refresh(&data, &net, 1000 + day - 1, &log).is_some());
    assert_eq!(net.count(), 1);
    assert_eq!(refresh(&data, &net, 1000 + day, &log).unwrap().fetched_at, 1000 + day);
    assert_eq!(refresh(&data, &net, 500, &log).unwrap().fetched_at, 500);
    assert_eq!(net.count(), 3);
    // 旧了又拿不到、拿到的看不懂、太大：接着用旧的，缓存不动
    let before = fs::read(data.join(CACHE)).unwrap();
    let huge = [official().to_string().into_bytes(), vec![b' '; 2 << 20]].concat();
    for net in [
        Net::default(),
        Net::with(REGISTRY_URL, "<html>"),
        Net::with(REGISTRY_URL, r#"{"version":"1.0.0","agents":[]}"#),
        Net::with(REGISTRY_URL, huge),
    ] {
        assert_eq!(refresh(&data, &net, 9 * day, &log).unwrap().fetched_at, 500);
        assert_eq!(net.count(), 1);
        assert_eq!(fs::read(data.join(CACHE)).unwrap(), before);
        assert_eq!(tree(&data), [CACHE]);
    }
    assert_eq!(logs.lock().unwrap().iter().filter(|l| l.contains("接着用旧的")).count(), 4);
    // 缓存坏了、被换成符号链接：不用它，能重新拿；拿的时候换掉链接，不写到它指的地方
    fs::write(data.join(CACHE), "{").unwrap();
    assert!(Cached::load(&data).is_err());
    let other = dir.join("other.json");
    fs::write(&other, &before).unwrap();
    fs::remove_file(data.join(CACHE)).unwrap();
    symlink(&other, data.join(CACHE)).unwrap();
    assert!(Cached::load(&data).is_err());
    assert_eq!(refresh(&data, &net, 7, &log).unwrap().fetched_at, 7);
    assert_eq!(fs::read(&other).unwrap(), before);
    assert!(fs::symlink_metadata(data.join(CACHE)).unwrap().is_file());
    fs::remove_dir_all(&dir).unwrap();
}

// ───────────── agents.json

#[test]
fn agents_json_adds_changes_and_disables() {
    let dir = tmp("reg-local");
    let data = dir.join("data");
    let bin = dir.join("bin");
    for n in ["npx", "uvx", "my-agent", "agy"] {
        exe(&bin.join(n), "#!/bin/sh\n");
    }
    let path = bin.display().to_string();
    cache(&data, &official());
    // 没写什么：仅剩末尾兜底 freehand，注册表里没装的不列
    let (all, logs) = list(&data, json!({}));
    assert_eq!((names(&all), logs.len()), (vec!["freehand"], 0));
    let fb = builtin_fallback();
    assert_eq!(
        (&all[0].title, &all[0].bins, &all[0].bin, &all[0].args, &all[0].missing),
        (&fb.title, &fb.bins, &fb.bin, &fb.args, &fb.missing)
    );
    assert!(all[0].extra.dist.is_none() && all[0].extra.env.0.is_empty());
    let (all, logs) = list(
        &data,
        json!({"agents": [
            // 自己的
            {"id": "mine", "name": "我的", "command": "my-agent", "args": ["acp"], "env": {"MY_KEY": "sk-secret"}},
            {"id": "full", "command": "/opt/full/agent"},
            // 改注册表里的：换参数、接参数、换程序（没写的照注册表的）
            {"id": "codex-acp", "args": ["--a"], "extra_args": ["--b"], "env": {"X": "1"}},
            {"id": "fast-agent", "name": "快", "extra_args": ["--more"], "env": {"FAST_AGENT_MODEL": "mine"}},
            {"id": "claude-acp", "enabled": false},
            {"id": "nowhere"},
            // 停用兜底 freehand；自定义 agy 与其他外部代理完全平等
            {"id": "freehand", "enabled": false},
            {"id": "agy", "name": "我的 agy", "command": "agy", "args": ["acp"], "extra_args": ["--fast"], "env": {"AGY_X": "1"}}
        ]}),
    );
    assert_eq!(names(&all), ["mine", "full", "codex-acp", "fast-agent", "nowhere", "agy"]);
    assert_eq!(logs, Vec::<String>::new());
    let agy = by(&all, "agy");
    assert_eq!((agy.title.as_str(), agy.args.join(" ").as_str()), ("我的 agy", "acp --fast"));
    assert_eq!(agy.find(&path).unwrap(), (bin.join("agy"), vec![("AGY_X".into(), "1".into())]));
    let mine = by(&all, "mine");
    assert_eq!((mine.title.as_str(), mine.args.join(" ").as_str()), ("我的", "acp"));
    assert_eq!(mine.find(&path).unwrap(), (bin.join("my-agent"), vec![("MY_KEY".into(), "sk-secret".into())]));
    assert!(why(mine, "/nope").contains("找不到 my-agent"));
    assert_eq!(by(&all, "full").find("").unwrap().0, Path::new("/opt/full/agent"));
    let run = |id: &str| by(&all, id).extra.dist.as_ref().unwrap().launch(&path).unwrap();
    let l = run("codex-acp");
    assert_eq!(
        (l.via, l.bin, l.args.join(" ").as_str()),
        (Via::Npx, bin.join("npx"), "-y @agentclientprotocol/codex-acp@2.17.0 --a --b")
    );
    assert_eq!(l.env, Env(vec![("X".into(), "1".into())]));
    let l = run("fast-agent");
    assert_eq!((l.via, l.args.join(" ").as_str()), (Via::Uvx, "fast-agent-acp==0.10.66 -x --more"));
    assert_eq!(l.env, Env(vec![("FAST_AGENT_MODEL".into(), "mine".into())]), "人写的盖过注册表的");
    assert_eq!(by(&all, "fast-agent").title, "快");
    let w = why(by(&all, "nowhere"), &path);
    assert!(w.contains("注册表里没有") && w.contains("command"), "{w}");
    // 给注册表里的换程序：参数照注册表的
    let own = json!({"id": "fast-agent", "command": "my-agent"});
    let (all, _) = list(&data, json!({"agents": [own]}));
    let b = by(&all, "fast-agent");
    assert_eq!((b.title.as_str(), b.args.join(" ").as_str()), ("fast-agent", "-x"));
    assert_eq!(
        b.find(&path).unwrap(),
        (bin.join("my-agent"), vec![("FAST_AGENT_MODEL".into(), "codexplan".into())])
    );
    // 密钥：值不进日志，也不进调试输出
    let (l, _) = Local::parse(&json!({"agents": [{"id": "a", "command": "a", "env": {"K": "sk-secret"}}]})).unwrap();
    let shown = format!("{l:?}");
    assert!(shown.contains("\"K\"") && !shown.contains("sk-secret"), "{shown}");
    fs::remove_dir_all(&dir).unwrap();
}

/// 写错了的说清楚，不悄悄换成别的：一条不对的那个代理起不了、写明为什么；整个读不懂的只剩内置的。
#[test]
fn mistakes_in_agents_json_are_told() {
    let dir = tmp("reg-wrong");
    let data = dir.join("data");
    exe(&dir.join("bin/npx"), "#!/bin/sh\n");
    let path = dir.join("bin").display().to_string();
    cache(&data, &official());
    let (all, logs) = list(
        &data,
        json!({"agents": [
            {"id": "codex-acp", "enabled": "no"},
            {"id": "bad-args", "args": "acp"},
            {"id": "rel", "command": "./x"},
            {"id": "Bad Name", "command": "x"},
            {"command": "x"},
            {"id": "typo", "command": "x", "enable": false},
            {"id": "twice", "command": "/a"},
            {"id": "twice", "command": "/b"}
        ], "regsitry": {}}),
    );
    assert_eq!(names(&all), ["codex-acp", "bad-args", "rel", "typo", "twice", "freehand"]);
    assert!(why(by(&all, "codex-acp"), &path).contains("enabled 不是 true 或 false"));
    assert!(why(by(&all, "bad-args"), &path).contains("args 不是字符串的数组"));
    assert!(why(by(&all, "rel"), &path).contains("完整路径"));
    assert_eq!(by(&all, "twice").bin.as_deref(), Some(Path::new("/b")));
    let logs = logs.join("\n");
    for w in ["\"enable\"", "\"regsitry\"", "Bad Name", "缺 id", "twice 写了不止一条"] {
        assert!(logs.contains(w), "日志里没说 {w}：{logs}");
    }
    let (log, logs) = logger();
    for bad in ["{", "[]", r#"{"agents": {}}"#, r#"{"registry": {"all": 1}}"#] {
        fs::write(data.join(AGENTS), bad).unwrap();
        let c = Catalog::load(&data, &data.join(AGENTS), &log);
        assert_eq!(names(&c.overlay(vec![builtin_fallback()])), ["freehand"]);
        assert!(c.registry.is_empty(), "分不清停用了哪些，注册表也不用");
        assert!(logs.lock().unwrap().pop().unwrap().contains("只用内置兜底"), "{bad}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// 一共最多 32 个：核心的 `watch` 多一个就整个不收。内置的、点名的排在前面，不会被挤掉。
#[test]
fn list_fits_what_the_core_takes() {
    let dir = tmp("reg-many");
    let data = dir.join("data");
    let many: Vec<Value> = (0..46)
        .map(|i| json!({"id": format!("r{i:02}"), "name": "x", "version": "1", "distribution": {"npx": {"package": "x@1"}}}))
        .collect();
    cache(&data, &json!({"version": "1.0.0", "agents": many}));
    let agents = json!([{"id": "r45"}, {"id": "mine", "command": "x"}, {"id": "r00", "enabled": false}]);
    let (all, _) = list(&data, json!({"agents": agents}));
    assert_eq!(names(&all), ["r45", "mine", "freehand"], "没点名的不列，freehand 在末尾");
    let (all, logs) = list(&data, json!({"registry": {"all": true}, "agents": agents}));
    assert_eq!(all.len(), MAX_BACKENDS);
    assert_eq!(names(&all)[..4], ["r45", "mine", "r01", "r02"]);
    assert_eq!(all.last().unwrap().name, "freehand", "兜底永远在末尾");
    assert!(logs.last().unwrap().contains("r44") && !logs.last().unwrap().contains("r45"), "{logs:?}");
    fs::remove_dir_all(&dir).unwrap();
}

/// 注册表里有和内置的 `freehand` 同名的：和 `agy` 一样用内置的，只列一份；装好了、点了名、全列都抢不过它。
/// `agents.json` 停用了就哪个都不列，也不占 32 个里的位子；写了 `command` 才换成人指的程序。
#[test]
fn builtin_freehand_wins_over_the_registry() {
    let dir = tmp("reg-same");
    let data = dir.join("data");
    let theirs = json!({"id": "freehand", "name": "别家的", "version": "1", "distribution": {
        "binary": {&platforms()[0]: {"archive": "https://x.test/a.zip", "cmd": "./freehand", "args": ["--theirs"]}},
        "npx": {"package": "freehand@1"}
    }});
    let many = (0..46).map(|i| json!({"id": format!("r{i:02}"), "name": "x", "version": "1", "distribution": {"npx": {"package": "x@1"}}}));
    let agents: Vec<Value> = std::iter::once(theirs).chain(many).collect();
    cache(&data, &json!({"version": "1.0.0", "agents": agents}));
    exe(&data.join("bin/freehand/1/freehand"), "#!/bin/sh\n");
    let count = |all: &[Backend]| all.iter().filter(|b| b.name == "freehand").count();
    for (agents, len) in [
        (json!({}), 1),
        (json!({"agents": [{"id": "freehand"}]}), 1),
        (json!({"registry": {"all": true}}), MAX_BACKENDS),
    ] {
        let (all, _) = list(&data, agents);
        assert_eq!((all.len(), count(&all)), (len, 1));
        let b = by(&all, "freehand");
        assert!(b.inside && b.extra.dist.is_none() && b.title == "freehand");
        assert_eq!(b.find("").unwrap(), (PathBuf::new(), vec![]));
    }
    // 改名字、环境变量：还是在插件里跑，环境变量带得到
    let (all, _) = list(&data, json!({"agents": [{"id": "freehand", "name": "我的", "env": {"X": "1"}}]}));
    let b = by(&all, "freehand");
    assert!(b.inside && b.title == "我的");
    assert_eq!(b.find("").unwrap().1, [("X".to_string(), "1".to_string())]);
    // 停用：注册表里同名的不会顶上来
    let off = json!([{"id": "freehand", "enabled": false}]);
    assert_eq!(names(&list(&data, json!({"agents": off})).0), Vec::<&str>::new());
    let (all, _) = list(&data, json!({"registry": {"all": true}, "agents": off}));
    assert_eq!((all.len(), count(&all)), (MAX_BACKENDS, 0));
    for d in ["off/work", "mine/work"] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    let h = H::build(dir.join("off"), quick(), all, None);
    let e = h.call("start", json!({"cwd": h.cwd, "text": "x", "backend": "freehand"})).unwrap_err();
    assert!(e.code == "bad_args" && e.text.contains("backend"), "{e:?}");
    drop(h);
    // 写错了：说清楚，不退回内置的，也不用注册表的
    let (all, _) = list(&data, json!({"agents": [{"id": "freehand", "args": "x"}]}));
    assert!(why(by(&all, "freehand"), "").contains("args 不是字符串的数组"));
    // 换成人指的程序：真的起它，讲 ACP，不再是插件里跑的那个
    let log = dir.join("mine.log");
    let mine = json!({"id": "freehand", "command": fake(), "env": {"FAKE_ACP_LOG": log}});
    let (all, _) = list(&data, json!({"agents": [mine]}));
    assert_eq!(count(&all), 1);
    let b = by(&all, "freehand");
    assert!(!b.inside && !b.login.contains("/login"), "{}", b.login);
    let h = H::build(dir.join("mine"), quick(), all, None);
    let c = h.start_with("你好", json!({"backend": "freehand"}));
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["echo: 你好"]);
    assert!(fs::read_to_string(&log).unwrap().contains("\"initialize\""));
    drop(h);
    fs::remove_dir_all(&dir).unwrap();
}

// ───────────── 挑怎么起

#[test]
fn picks_in_order_and_never_downloads() {
    let dir = tmp("reg-pick");
    let data = dir.join("data");
    let bin = dir.join("bin");
    let path = bin.display().to_string();
    let ran = dir.join("ran");
    // 谁被真的运行了就留个记号
    let spy = format!("#!/bin/sh\n/usr/bin/touch {}\n", ran.display());
    let mut v = official();
    let three = &mut v["agents"][1];
    three["distribution"]["uvx"] = json!({"package": "claude-agent-acp==0.119.2", "args": ["--u"]});
    three["distribution"]["binary"][MAC]["args"] = json!(["--bin"]);
    let d = RegistryDocument::parse(&v).unwrap();
    let a = d.get("claude-acp").unwrap();
    let mac = [MAC.to_string()];
    let go = |local: Option<&LocalAgent>| a.resolve(&data, &mac, &path, local);
    fs::create_dir_all(&data).unwrap();
    // 什么都没有：说清缺什么、去哪下、放在哪
    let no = go(None).unwrap_err();
    assert_eq!(no.runtimes, ["npx", "uvx"]);
    let b = no.binary.clone().unwrap();
    assert_eq!((b.sha256.unwrap(), b.dir), ("a".repeat(64), data.join("bin/claude-acp/0.119.2")));
    let text = no.to_string();
    for w in [
        "claude-agent-acp-darwin-arm64.zip",
        &"a".repeat(64),
        "找不到 npx",
        "找不到 uvx",
        "Claude Agent（claude-acp）",
        AGENTS,
    ] {
        assert!(text.contains(w), "没说 {w}：{text}");
    }
    // 从最后一档往上，一档一档放上去
    exe(&bin.join("uvx"), &spy);
    let l = go(None).unwrap();
    assert_eq!(
        (l.via, l.bin, l.args),
        (Via::Uvx, bin.join("uvx"), vec!["claude-agent-acp==0.119.2".into(), "--u".into()])
    );
    exe(&bin.join("npx"), &spy);
    let l = go(None).unwrap();
    assert_eq!(
        (l.via, l.bin, l.args),
        (
            Via::Npx,
            bin.join("npx"),
            vec!["-y".into(), "@agentclientprotocol/claude-agent-acp@0.119.2".into()]
        )
    );
    exe(&bin.join("claude-agent-acp"), &spy);
    let l = go(None).unwrap();
    assert_eq!((l.via, l.bin, l.args), (Via::Path, bin.join("claude-agent-acp"), vec!["--bin".into()]));
    // 旧版装过的接着用，装了现在这版的用现在的
    let at = |ver: &str| data.join("bin/claude-acp").join(ver).join("claude-agent-acp");
    exe(&at("0.118.0"), &spy);
    assert_eq!(go(None).map(|l| (l.via, l.bin)).unwrap(), (Via::Installed, at("0.118.0")));
    exe(&at("0.119.2"), &spy);
    assert_eq!(go(None).map(|l| (l.via, l.bin)).unwrap(), (Via::Installed, at("0.119.2")));
    // 装好的指到外面去了：不用，往下挑，都没有就说出来
    fs::remove_dir_all(data.join("bin/claude-acp/0.118.0")).unwrap();
    fs::remove_file(at("0.119.2")).unwrap();
    symlink("/bin/sh", at("0.119.2")).unwrap();
    assert_eq!(go(None).unwrap().via, Via::Path);
    assert!(a.resolve(&data, &mac, "", None).unwrap_err().to_string().contains("指到了目录外面"));
    fs::remove_dir_all(data.join("bin/claude-acp")).unwrap();
    symlink("/bin", data.join("bin/claude-acp")).unwrap();
    assert_eq!(go(None).unwrap().via, Via::Path, "整个文件夹是链接也一样");
    fs::remove_file(data.join("bin/claude-acp")).unwrap();
    // 人自己写的排最前
    cache(&data, &v);
    let (all, _) = list(&data, json!({"agents": [{"id": "claude-acp", "command": "/my/own", "args": []}]}));
    let b = by(&all, "claude-acp");
    assert_eq!((b.find(&path).unwrap().0, b.args.len()), (PathBuf::from("/my/own"), 0));
    // 解释器不算那个代理；没有本机平台的说没有
    let node = json!({"id": "n", "name": "N", "version": "1", "distribution": {"binary": {MAC: {"archive": "https://x.test/a.zip", "cmd": "./node", "args": ["main.js"]}}}});
    exe(&bin.join("node"), &spy);
    assert!(one(node.clone()).unwrap().resolve(&data, &mac, &path, None).unwrap_err().binary.is_some());
    let no = one(node).unwrap().resolve(&data, &["linux-x86_64".into()], &path, None).unwrap_err();
    assert!(no.binary.is_none() && no.to_string().contains("没有给 linux-x86_64 的版本"), "{no}");
    // 全列一遍、每个都问一遍怎么起：数据目录不多一个文件，谁都没被运行
    let before = tree(&data);
    let (all, _) = list(&data, json!({"registry": {"all": true}}));
    assert_eq!(all.len(), 5, "4 个注册表代理 + 1 个末尾兜底 freehand");
    for b in &all {
        let _ = (b.find(&path), b.find(""));
    }
    assert_eq!(tree(&data), before);
    assert!(!ran.exists(), "列出来的时候运行了什么");
    fs::remove_dir_all(&dir).unwrap();
}

/// 没点名的，只在装好了的时候才列；之后没了，也不改用 `PATH` 里同名的，不改成经 `npx` 现下现跑。
#[test]
fn only_installed_ones_come_unnamed() {
    let dir = tmp("reg-named");
    let data = dir.join("data");
    let bin = dir.join("bin");
    let path = bin.display().to_string();
    let key = &platforms()[0];
    let kilo = json!({"id": "kilo", "name": "Kilo", "version": "7", "distribution": {
        "binary": {key: {"archive": "https://x.test/kilo.zip", "cmd": "./kilo", "args": ["acp"]}},
        "npx": {"package": "@kilocode/cli@7", "args": ["acp"]}
    }});
    cache(&data, &json!({"version": "1.0.0", "agents": [kilo]}));
    exe(&bin.join("npx"), "#!/bin/sh\n");
    exe(&bin.join("kilo"), "#!/bin/sh\n");
    assert_eq!(names(&list(&data, json!({})).0), ["freehand"]);
    let at = data.join("bin/kilo/7/kilo");
    exe(&at, "#!/bin/sh\n");
    let (all, _) = list(&data, json!({}));
    assert_eq!(names(&all), ["kilo", "freehand"]);
    assert_eq!(by(&all, "kilo").find(&path).unwrap().0, at);
    assert_eq!(names(&list(&data, json!({"agents": [{"id": "kilo", "enabled": false}]})).0), ["freehand"]);
    fs::remove_file(at).unwrap();
    assert!(why(by(&all, "kilo"), &path).contains("点名"));
    fs::remove_file(bin.join("kilo")).unwrap();
    assert!(why(by(&all, "kilo"), &path).contains("点名"));
    let (all, _) = list(&data, json!({"agents": [{"id": "kilo"}]}));
    assert_eq!(by(&all, "kilo").find(&path).unwrap().0, bin.join("npx"));
    exe(&bin.join("kilo"), "#!/bin/sh\n");
    assert_eq!(by(&all, "kilo").find(&path).unwrap().0, bin.join("kilo"));
    fs::remove_dir_all(&dir).unwrap();
}

// ───────────── 装程序包

/// 过一遍系统的压缩程序。
fn squeeze(tool: &str, b: &[u8]) -> Vec<u8> {
    let mut c = proc::alone(|| Command::new(tool).arg("-c").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()).unwrap();
    let mut to = c.stdin.take().unwrap();
    let b = b.to_vec();
    let w = std::thread::spawn(move || to.write_all(&b).unwrap());
    let mut out = vec![];
    c.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    w.join().unwrap();
    assert!(c.wait().unwrap().success());
    out
}

/// 手写一个 tar：（名字，种类，权限，内容）。
fn tar(items: &[(&str, u8, u32, &[u8])]) -> Vec<u8> {
    let mut out = vec![];
    for (name, kind, mode, data) in items {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        h[156] = *kind;
        if matches!(kind, b'1' | b'2') {
            h[157..168].copy_from_slice(b"/etc/passwd");
        }
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend(h);
        out.extend(*data);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// 手写一个 zip：（名字，权限，内容，压不压）。压过的那段从 `gzip` 的输出里取。
fn zip(items: &[(&str, u32, &[u8], bool)]) -> Vec<u8> {
    let (mut out, mut list) = (vec![], vec![]);
    for (name, mode, data, packed) in items {
        let gz = squeeze("gzip", data);
        let (raw, crc) = (&gz[10..gz.len() - 8], &gz[gz.len() - 8..gz.len() - 4]);
        let body = if *packed { raw } else { data };
        let mut mid = vec![20, 0, 0, 0, if *packed { 8 } else { 0 }, 0, 0, 0, 0, 0];
        mid.extend(crc);
        mid.extend((body.len() as u32).to_le_bytes());
        mid.extend((data.len() as u32).to_le_bytes());
        mid.extend((name.len() as u16).to_le_bytes());
        mid.extend([0, 0]);
        let at = out.len() as u32;
        out.extend(b"PK\x03\x04");
        out.extend(&mid);
        out.extend(name.as_bytes());
        out.extend(body);
        list.extend(b"PK\x01\x02\x14\x03");
        list.extend(&mid);
        list.extend([0; 6]);
        list.extend((mode << 16).to_le_bytes());
        list.extend(at.to_le_bytes());
        list.extend(name.as_bytes());
    }
    let (n, size, at) = (
        (items.len() as u16).to_le_bytes(),
        (list.len() as u32).to_le_bytes(),
        (out.len() as u32).to_le_bytes(),
    );
    out.extend(list);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend([n, n].concat());
    out.extend([size, at].concat());
    out.extend([0, 0]);
    out
}

fn sum(b: &[u8]) -> String {
    sha256_hex(&mut &b[..]).unwrap()
}

/// 一个只有程序包的代理。
fn packed(url: &str, sha: Option<String>) -> RegistryAgent {
    one(json!({"id": "tool", "name": "Tool", "version": "1.2.0", "distribution": {
        "binary": {MAC: {"archive": url, "cmd": "./pkg/tool", "sha256": sha, "args": ["acp"]}}
    }}))
    .unwrap()
}

#[test]
fn installs_every_kind_of_package() {
    let dir = tmp("reg-install");
    let mac = [MAC.to_string()];
    let prog = b"#!/bin/sh\necho ok\n";
    let big: Vec<u8> = (0..300_000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
    let deep = format!("pkg/{}/{}.txt", "d".repeat(90), "f".repeat(90));
    let long = [deep.as_bytes(), b"\0"].concat();
    let rec = format!("path={deep}\n");
    let pax = format!("{} {rec}", rec.len() + 4);
    assert_eq!(pax.len(), rec.len() + 4);
    let t = tar(&[
        ("./", b'5', 0o755, b""),
        ("pkg/", b'5', 0o755, b""),
        ("pkg/tool", b'0', 0o4755, prog),
        ("pkg/lib/data", b'0', 0o644, &big),
        ("longname", b'L', 0, &long),
        ("cut", b'0', 0o644, b"gnu"),
    ]);
    let t2 = tar(&[
        ("pax", b'x', 0, pax.as_bytes()),
        ("cut", b'0', 0o644, b"pax"),
        ("pkg/tool", b'0', 0o755, prog),
        ("pkg/lib/data", b'0', 0o644, &big),
    ]);
    let z = zip(&[
        ("pkg/", 0o040755, b"", false),
        ("pkg/tool", 0o100644, prog, false),
        ("pkg/lib/data", 0o100644, &big, true),
        (&deep, 0, b"zip", true),
    ]);
    for (file, body) in [
        ("a.tar.gz", squeeze("gzip", &t)),
        ("a.tbz2?x=1", squeeze("bzip2", &t2)),
        ("a.zip", z),
        ("tool-raw", prog.to_vec()),
    ] {
        let data = dir.join(file.replace('?', "-"));
        let url = format!("https://x.test/{file}");
        let a = packed(&url, Some(sum(&body).to_uppercase()));
        let net = Net::with(&url, body);
        let p = install_binary(&data, &a, &mac, false, &net).unwrap_or_else(|e| panic!("{file}：{e}"));
        assert_eq!(p, data.join("bin/tool/1.2.0/pkg/tool"));
        assert_eq!(fs::read(&p).unwrap(), prog);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode(&p), mode(&data.join("bin"))), (0o700, 0o700), "{file}：setuid 也去掉了");
        if file != "tool-raw" {
            let root = data.join("bin/tool/1.2.0");
            assert_eq!(fs::read(root.join("pkg/lib/data")).unwrap(), big, "{file}");
            assert_eq!(fs::read(root.join(&deep)).unwrap().len(), 3, "{file}：长名字");
            assert_eq!(mode(&root.join("pkg/lib/data")), 0o600);
        }
        assert!(!tree(&data).iter().any(|n| n.starts_with('.')), "{file} 留下了临时文件");
        // 马上就挑得到它；再装一遍不再下
        let l = a.resolve(&data, &mac, "", None).unwrap();
        assert_eq!((l.via, l.bin, l.args.join(" ").as_str()), (Via::Installed, p.clone(), "acp"));
        assert_eq!(install_binary(&data, &a, &mac, false, &net), Ok(p));
        assert_eq!(net.count(), 1);
        assert_eq!(net.asked.lock().unwrap()[0].1, BINARY_LIMITS);
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// 对不上校验和的、想往外写的、坏的：都不装，什么都不留下，原来装好的不动。
#[test]
fn bad_packages_leave_nothing_behind() {
    let dir = tmp("reg-evil");
    let data = dir.join("in/data");
    let mac = [MAC.to_string()];
    let prog: &[u8] = b"#!/bin/sh\n";
    let good = ("pkg/tool", b'0', 0o755, prog);
    let clean = |what: &str| {
        let left: Vec<String> = tree(&dir)
            .into_iter()
            .filter(|n| !["work", "in", "in/data", "in/data/bin", "in/data/bin/tool"].contains(&n.as_str()))
            .collect();
        assert!(left.is_empty(), "{what} 留下了 {left:?}");
    };
    let url = "https://x.test/a.tar.gz";
    let ok = squeeze("gzip", &tar(&[good]));
    // 校验和
    let e = install_binary(&data, &packed(url, Some("0".repeat(64))), &mac, false, &Net::with(url, ok.clone())).unwrap_err();
    assert!(e.contains("sha256 对不上") && e.contains(&sum(&ok)), "{e}");
    clean("校验和不对的");
    // 没给校验和：不下；明说了可以才装
    let net = Net::with(url, ok.clone());
    assert!(install_binary(&data, &packed(url, None), &mac, false, &net).unwrap_err().contains("不装"));
    assert_eq!(net.count(), 0);
    install_binary(&data, &packed(url, None), &mac, true, &net).unwrap();
    fs::remove_dir_all(data.join("bin")).unwrap();
    // 下不来
    assert!(install_binary(&data, &packed(url, None), &mac, true, &Net::default()).is_err());
    clean("下不来的");
    let abs = dir.join("evil").display().to_string();
    let cut = &ok[..ok.len() - 9];
    let up = tar(&[good, ("../../../../../evil", b'0', 0o644, b"x")]);
    let long = tar(&[good, ("n", b'L', 0, b"pkg/../../../../../../evil\0"), ("cut", b'0', 0o644, b"x")]);
    let pax = tar(&[good, ("p", b'x', 0, b"17 path=../../ev\n"), ("cut", b'0', 0o644, b"x")]);
    let mut broken = tar(&[good]);
    broken[0] ^= 1;
    let gz = |b: Vec<u8>| squeeze("gzip", &b);
    let link = |k: u8| gz(tar(&[good, ("pkg/link", k, 0o777, b""), ("pkg/link/evil", b'0', 0o644, b"x")]));
    let mut torn = zip(&[("pkg/tool", 0o100755, prog, true)]);
    torn[45] ^= 0xff;
    for (what, say, file, body) in [
        ("往上走", "目录外面", "a.tar.gz", gz(up)),
        ("绝对路径", "目录外面", "a.tar.gz", gz(tar(&[good, (&abs, b'0', 0o644, b"x")]))),
        ("长名字往上走", "目录外面", "a.tar.gz", gz(long)),
        ("pax 往上走", "目录外面", "a.tar.gz", gz(pax)),
        ("符号链接", "有链接", "a.tar.gz", link(b'2')),
        ("硬链接", "有链接", "a.tar.gz", link(b'1')),
        ("管道", "不是普通文件", "a.tar.gz", link(b'6')),
        ("同名两次", "File exists", "a.tar.gz", gz(tar(&[good, good]))),
        ("没下全", "解压出错", "a.tar.gz", cut.to_vec()),
        ("头坏了", "不是 tar", "a.tar.gz", gz(broken)),
        ("不是压缩包", "解压出错", "a.tar.gz", b"<html>".to_vec()),
        ("没有那个程序", "没有 pkg/tool", "a.tar.gz", gz(tar(&[("other", b'0', 0o755, prog)]))),
        (
            "zip 往上走",
            "目录外面",
            "a.zip",
            zip(&[("pkg/tool", 0o100755, prog, false), ("../../../evil", 0, b"x", false)]),
        ),
        ("zip 绝对路径", "目录外面", "a.zip", zip(&[(&abs, 0, b"x", true)])),
        ("zip 反斜杠", "目录外面", "a.zip", zip(&[("..\\evil", 0, b"x", true)])),
        ("zip 符号链接", "有链接", "a.zip", zip(&[("pkg/tool", 0o120777, b"/bin/sh", false)])),
        ("zip 内容坏了", "解压出错", "a.zip", torn),
        ("不是 zip", "zip 没有下全", "a.zip", b"<html>".to_vec()),
        ("网页当程序", "打包格式", "tool", b"<html></html>".to_vec()),
        ("空的", "是空的", "tool", vec![]),
        ("安装包", "打包格式", "a.dmg", b"koly0000".to_vec()),
    ] {
        let url = format!("https://x.test/{file}");
        let a = packed(&url, Some(sum(&body)));
        let r = install_binary(&data, &a, &mac, false, &Net::with(&url, body));
        assert!(r.as_ref().is_err_and(|e| e.contains(say)), "{what}：该说「{say}」，得到 {r:?}");
        clean(what);
    }
    // 要放的地方被换成了符号链接
    let out = dir.join("out");
    fs::create_dir(&out).unwrap();
    symlink(&out, data.join("bin/link")).ok();
    fs::remove_dir(data.join("bin/tool")).unwrap();
    symlink(&out, data.join("bin/tool")).unwrap();
    let a = packed(url, Some(sum(&ok)));
    assert!(
        install_binary(&data, &a, &mac, false, &Net::with(url, ok.clone()))
            .unwrap_err()
            .contains("符号链接")
    );
    assert!(tree(&out).is_empty());
    fs::remove_file(data.join("bin/tool")).unwrap();
    // 装好的不受后来失败的影响；手工弄了一半的换掉
    fs::create_dir_all(data.join("bin/tool/1.2.0/half")).unwrap();
    let p = install_binary(&data, &a, &mac, false, &Net::with(url, ok.clone())).unwrap();
    assert!(!data.join("bin/tool/1.2.0/half").exists());
    let mut newer = packed(url, Some("0".repeat(64)));
    newer.version = "1.3.0".into();
    assert!(install_binary(&data, &newer, &mac, false, &Net::with(url, ok)).is_err());
    assert_eq!(newer.resolve(&data, &mac, "", None).unwrap().bin, p, "新版没装成，接着用旧的");
    fs::remove_dir_all(&dir).unwrap();
}

// ───────────── 红线

#[test]
fn red_lines() {
    for id in ["../evil", "a/b", "", ".hidden", "-x", "A", "a b", "a\0", "é", &"a".repeat(65)] {
        assert!(!id_ok(id), "{id:?}");
        let v = json!({"agents": [{"id": id, "command": "x"}]});
        let (l, warn) = Local::parse(&v).unwrap();
        assert!(l.agents.is_empty() && warn.len() == 1, "{id:?}：{warn:?}");
    }
    for id in ["a", "codex-acp", "0x", "a.b_c-d", &"a".repeat(64)] {
        assert!(id_ok(id), "{id}");
    }
    // agents.json 里的一条：不行的说得出是哪里，值不写出来
    let local = |mut extra: Value| {
        extra["id"] = "a".into();
        let (l, _) = Local::parse(&json!({"agents": [extra]})).unwrap();
        l.get("a").unwrap().clone()
    };
    for (bad, say) in [
        (json!({"command": "a\0b"}), "command"),
        (json!({"command": "a\nb"}), "command"),
        (json!({"command": ""}), "command"),
        (json!({"command": "../a"}), "command"),
        (json!({"args": ["ok", "a\0"]}), "args"),
        (json!({"extra_args": ["\u{1b}[2J"]}), "extra_args"),
        (json!({"env": {"A\0": "secret"}}), "A\\0"),
        (json!({"env": {"A=B": "secret"}}), "A=B"),
        (json!({"env": {"": "secret"}}), "环境变量"),
        (json!({"env": {"A": "secret\0"}}), "A"),
        (json!({"env": {"A": ["secret"]}}), "A"),
        (json!({"env": {"PATH": "secret"}}), "PATH"),
        (json!({"env": {"LD_PRELOAD": "secret"}}), "LD_PRELOAD"),
        (json!({"env": {"LD_LIBRARY_PATH": "secret"}}), "LD_LIBRARY_PATH"),
        (json!({"env": {"DYLD_INSERT_LIBRARIES": "secret"}}), "DYLD_INSERT_LIBRARIES"),
        (json!({"env": {"FINYARD_COORD_TOKEN": "secret"}}), "FINYARD_COORD_TOKEN"),
        (json!({"env": {"ORCA_X": "secret"}}), "ORCA_X"),
        (json!({"env": {"CLAUDECODE": "secret"}}), "CLAUDECODE"),
        (json!({"env": {"CLAUDE_CODE_EXECUTABLE": "secret"}}), "CLAUDE_CODE_EXECUTABLE"),
    ] {
        let e = local(bad.clone()).expect_err(&bad.to_string());
        assert!(e.contains(say) && !e.contains("secret"), "{bad}：{e}");
    }
    let l = local(json!({"command": "a", "env": {"KEY": "多行\n也行", "LDAP": "x"}})).unwrap();
    assert_eq!(l.env.0.len(), 2);
    // 注册表里同样的东西：那一项不用，说清为什么
    let target = |k: &str, x: Value| {
        let mut t = json!({"archive": "https://x.test/a.zip", "cmd": "./a", "sha256": "0".repeat(64)});
        t[k] = x;
        one(json!({"id": "a", "name": "A", "version": "1", "distribution": {"binary": {MAC: t}}})).unwrap()
    };
    assert!(target("args", json!(["acp"])).distribution.refused.is_empty());
    for (k, x) in [
        ("cmd", json!("../a")),
        ("cmd", json!("/bin/sh")),
        ("cmd", json!("a/../../b")),
        ("cmd", json!("./")),
        ("cmd", json!("a\0")),
        ("archive", json!("http://x.test/a.zip")),
        ("archive", json!("file:///etc/passwd")),
        ("archive", json!("https://x.test/a\n.zip")),
        ("sha256", json!("abc")),
        ("sha256", json!("g".repeat(64))),
        ("args", json!(["\0"])),
        ("env", json!({"DYLD_INSERT_LIBRARIES": "x"})),
        ("env", json!({"FINYARD_DATA_DIR": "x"})),
        ("env", json!({"CLAUDE_CODE_EXECUTABLE": "x"})),
    ] {
        let a = target(k, x.clone());
        assert!(a.distribution.binary.is_empty(), "{k} {x} 该拒绝");
        let no = a.resolve(Path::new("/nope"), &[MAC.into()], "/bin", None).unwrap_err().to_string();
        assert!(no.contains("没过检查"), "{no}");
        let net = Net::default();
        assert!(
            install_binary(Path::new("/nope"), &a, &[MAC.into()], true, &net)
                .unwrap_err()
                .contains("没过检查")
        );
        assert_eq!(net.count(), 0);
    }
}

// ───────────── 真起一个

/// 假的 `npx`、装好的程序都是一小段脚本，转给 `fake-acp`；登录 shell 也是脚本，只报这个目录当 `PATH`。
fn stage(dir: &Path) -> (PathBuf, PathBuf) {
    let bin = dir.join("bin");
    exe(&bin.join("npx"), &format!("#!/bin/sh\nshift 2\nexec '{}' \"$@\"\n", fake().display()));
    let shell = dir.join("shell");
    exe(&shell, &format!("#!/bin/sh\nPATH={}; eval \"$4\"\n", bin.display()));
    (bin, shell)
}

/// 不改一行代码接上别的代理：`agents.json` 里自己写的、注册表里经 `npx` 的、`install_binary` 装的，都真的握手、说上话。
#[test]
fn third_party_agents_talk() {
    let dir = tmp("reg-live");
    let data = dir.join("data");
    let (_, shell) = stage(&dir);
    let seen = |n: &str| dir.join(format!("{n}.log"));
    let script = format!("#!/bin/sh\nexec '{}' \"$@\"\n", fake().display());
    let pkg = squeeze("gzip", &tar(&[("tool", b'0', 0o755, script.as_bytes())]));
    let url = "https://x.test/tool.tar.gz";
    let doc = json!({"version": "1.0.0", "agents": [
        {"id": "by-npx", "name": "By Npx", "version": "1", "distribution": {
            "npx": {"package": "@x/by-npx@1", "args": ["--fake-log", seen("npx")], "env": {"FAKE_ACP_STATE": dir.join("state")}}}},
        {"id": "by-bin", "name": "By Bin", "version": "1", "distribution": {"binary": {&platforms()[0]: {
            "archive": url, "cmd": "./tool", "sha256": sum(&pkg), "args": ["--fake-log", seen("bin")]}}}}
    ]});
    cache(&data, &doc);
    let installed = RegistryDocument::parse(&doc).unwrap().get("by-bin").unwrap().clone();
    install_binary(&data, &installed, &platforms(), false, &Net::with(url, pkg)).unwrap();
    let agents = json!({"agents": [
        {"id": "mine", "command": fake(), "args": ["--fake-state", dir.join("state")], "env": {"FAKE_ACP_LOG": seen("mine")}},
        {"id": "by-npx"},
        {"id": "gone", "command": "/nope/agent"}
    ]});
    let (all, _) = list(&data, agents);
    assert_eq!(names(&all), ["mine", "by-npx", "gone", "by-bin", "freehand"]);
    let h = H::build(dir.clone(), quick(), all, Some(shell));
    for (id, log) in [("mine", "mine"), ("by-npx", "npx"), ("by-bin", "bin")] {
        let c = h.start_with("你好", json!({"backend": id}));
        let items = h.wait_turns(&c, 1);
        assert_eq!(texts(&items), ["echo: 你好"], "{id}");
        assert_eq!(h.summary(&c)["backend"], id);
        let log = fs::read_to_string(seen(log)).unwrap();
        assert!(log.contains("\"initialize\"") && log.contains("\"session/new\""), "{id}：{log}");
    }
    assert!(tree(&dir.join("state")).len() >= 2, "参数、环境变量都带到了：两个会话存了盘");
    let c = h.start_with("你好", json!({"backend": "gone"}));
    assert!(h.wait_note(&c, "broken").contains("/nope/agent"));
    assert_eq!(h.code("start", json!({"cwd": h.cwd, "text": "x", "backend": "no-such"})), "bad_args");
}

/// 插件的可执行文件自己从数据目录里读到它们：报给核心的名字不超过 32 个，按号起得来，环境变量指的那份优先。
#[test]
fn plugin_reads_them_at_start() {
    let dir = tmp("reg-plugin");
    let data = dir.join("data");
    let many: Vec<Value> = (0..46)
        .map(|i| json!({"id": format!("r{i:02}"), "name": "x", "version": "1", "distribution": {"npx": {"package": "x@1"}}}))
        .collect();
    cache(&data, &json!({"version": "1.0.0", "agents": many}));
    fs::write(data.join(AGENTS), "{").unwrap();
    let agents = json!({"registry": {"all": true}, "agents": [
        {"id": "freehand", "enabled": false},
        {"id": "mine", "command": fake(), "env": {"FAKE_ACP_LOG": dir.join("fake.log"), "MY_KEY": "sk-secret"}}
    ]});
    fs::write(dir.join("mine.json"), agents.to_string()).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_finyard-acp"));
    cmd.env("FINYARD_DATA_DIR", &data)
        .env("FINYARD_ACP_AGENTS_FILE", dir.join("mine.json"))
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(dir.join("plugin.log")).unwrap());
    let mut p = proc::alone(|| cmd.spawn()).unwrap();
    let mut to = p.stdin.take().unwrap();
    let hello = json!({"t": "hello", "protocol": 1, "host": "0.1.0", "plugin_id": "finyard.acp", "limits": {}, "theme": {"dark": false}});
    writeln!(to, "{hello}").unwrap();
    let start = json!({"cwd": dir.join("work"), "text": "你好", "backend": "mine"});
    writeln!(
        to,
        "{}",
        json!({"t": "serve", "id": 1, "from": "test.ui", "cap": "agent", "method": "start", "args": start, "sub": false})
    )
    .unwrap();
    let mut lines = BufReader::new(p.stdout.take().unwrap()).lines();
    let (mut watch, mut started) = (None, None);
    while watch.is_none() || started.is_none() {
        let v: Value = serde_json::from_str(&lines.next().expect("插件退了").unwrap()).unwrap();
        if v["t"] == "call" && v["method"] == "watch" {
            watch = Some(v["args"]["backends"].clone());
        } else if v["t"] == "served" && v["id"] == 1 {
            started = Some(v);
        }
    }
    let watch = watch.unwrap();
    assert_eq!(watch.as_array().unwrap().len(), MAX_BACKENDS);
    assert_eq!(watch.as_array().unwrap()[..3], ["mine", "r00", "r01"], "停了 freehand 且无硬编码内置外部代理");
    assert!(started.as_ref().unwrap()["ok"]["conv"].is_string(), "{started:?}");
    let end = Instant::now() + Duration::from_secs(10);
    while !fs::read_to_string(dir.join("fake.log")).unwrap_or_default().contains("\"session/prompt\"") {
        assert!(Instant::now() < end, "没跟它说上话：{}", fs::read_to_string(dir.join("plugin.log")).unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    writeln!(to, "{}", json!({"t": "bye"})).unwrap();
    drop(to);
    // 读到头：管道不满，它才退得掉
    lines.for_each(drop);
    assert!(p.wait().unwrap().success());
    assert_eq!(dir_has(&data, "sk-secret"), Vec::<PathBuf>::new());
    assert!(!fs::read_to_string(dir.join("plugin.log")).unwrap().contains("sk-secret"));
    fs::remove_dir_all(&dir).unwrap();
}
