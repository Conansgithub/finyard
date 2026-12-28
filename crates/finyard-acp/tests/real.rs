//! 真的外部代理各跑一遍：说一句、空闲停、唤醒、核对它还记得前面的话、进程和后代归零、它自己的配置文件没变。
//! 要联网、用本机的登录和额度，所以默认不跑：
//!   cargo test -p finyard-acp --test real -- --ignored --nocapture --test-threads 1 agy
//! Claude Code 要先有它的 ACP 桥；不在 `PATH` 里的用 `FINYARD_ACP_CLAUDE_BIN` 指。
//! `FINYARD_REAL_ACP_MODEL` 可以指定用哪个模型（便宜的）。
mod common;
use common::*;
use finyard_acp::{Log, Timing, backend, proc};
use finyard_core::reap::{self, Look};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// 人自己写的那几个配置文件的内容。代理自己记账的文件（启动次数、历史）不算。
fn configs() -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(d: &Path, depth: u8, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let (p, name) = (e.path(), e.file_name().to_string_lossy().to_string());
            if p.is_dir() && depth > 0 {
                walk(&p, depth - 1, out);
            } else if ["settings", "mcp", "CLAUDE.md", "GEMINI.md", "AGENTS.md"].iter().any(|k| name.starts_with(k))
                && let Ok(b) = std::fs::read(&p)
            {
                out.insert(p, b);
            }
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let mut out = BTreeMap::new();
    walk(&home.join(".claude"), 0, &mut out);
    walk(&home.join(".gemini"), 2, &mut out);
    out
}

fn real(name: &str) {
    let log: Log = Arc::new(|s: &str| eprintln!("{s}"));
    let before = configs();
    assert!(!before.is_empty(), "一个配置文件都没找到，比不了");
    let shell = std::env::var_os("SHELL").map(PathBuf::from);
    let h = H::build(tmp(&format!("real-{name}")), Timing::default(), backend::from_env(&log), shell);
    let model = std::env::var("FINYARD_REAL_ACP_MODEL").unwrap_or_default();
    let wait = |what: &str, f: &dyn Fn() -> bool| h.wait(120_000, what, || f().then_some(()));
    let turns = |c: &str| h.items(c).iter().filter(|i| i["kind"] == "turn_end").count();
    let c = h.start_with(
        "记住一个词：海棠。不要用任何工具，只回复两个字：好的",
        json!({"backend": name, "idle_stop_secs": 5}),
    );
    if !model.is_empty() {
        h.ok("set_model", json!({"conv": c, "model": model}));
    }
    wait("第一轮", &|| turns(&c) == 1 || h.summary(&c)["state"] == "broken");
    let items = h.items(&c);
    eprintln!("{:#?}", items);
    assert_eq!(last(&items, "turn_end")["result"], "ok");
    let pid = |k: usize| -> i32 {
        let l = h.log_lines("起来了：进程号 ").get(k).cloned().unwrap();
        l.split("进程号 ").nth(1).unwrap().split('，').next().unwrap().parse().unwrap()
    };
    let root = match reap::look(pid(0)) {
        Look::Found(i) => i,
        o => panic!("代理不在：{o:?}"),
    };
    let kids = proc::descendants(&root).0;
    let mb = |p: i32| finyard_core::procinfo::footprint(p).unwrap_or(0) >> 20;
    let total: u64 = mb(root.pid) + kids.iter().map(|k| mb(k.pid)).sum::<u64>();
    eprintln!("{name}：代理 {} MB，后代 {} 个，合计 {total} MB", mb(root.pid), kids.len());
    let s = h.wait_state(&c, "idle");
    assert!(s["idle_deadline_ms"].is_u64());
    wait("空闲停", &|| h.summary(&c)["state_5"] == "stopped");
    let left: Vec<i32> = kids.iter().chain([&root]).map(|i| i.pid).filter(|p| alive(*p)).collect();
    assert_eq!(left, [0; 0], "没收干净");
    h.send(&c, "刚才让你记住的是哪个词？不要用任何工具，只回复那个词");
    wait("第二轮", &|| turns(&c) == 2);
    let items = h.items(&c);
    eprintln!("{}\n{:?}", h.wait_note(&c, "woke"), texts(&items));
    assert!(texts(&items).last().unwrap().contains("海棠"), "上下文丢了");
    let info: Value = h.summary(&c);
    eprintln!("摘要：{info}");
    let last_pid = pid(1);
    drop(h);
    assert!(!alive(last_pid));
    let after = configs();
    let changed: Vec<&PathBuf> = before.iter().filter(|(p, b)| after.get(*p) != Some(*b)).map(|(p, _)| p).collect();
    assert!(changed.is_empty(), "配置文件变了：{changed:?}");
    eprintln!("{} 个配置文件都没变", before.len());
    std::thread::sleep(Duration::from_millis(200));
}

#[test]
#[ignore = "真的 agy，要联网和额度"]
fn agy() {
    real("agy");
}

#[test]
#[ignore = "真的 Claude Code，要联网和额度"]
fn claude() {
    real("claude");
}
