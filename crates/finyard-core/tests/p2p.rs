//! 集成检查：插件间能力调用与订阅转发。不开窗口。
//!
//! 都标了 `ignore`，跑法见 `scripts/discovery.sh`。
//! 原始输出写到 `evidence/step1/p2p-<项>.txt`。
//! 测试插件是 testkit 的 `p2p`（直接说协议）、`sdkprov`、`sdkcons`（用小库），见 `testkit/p2p_roles.rs`。
//! 它们收到的东西写成 `set`，测试用主程序打成 `MSG <id> <代> {"t":"set",…,"name":"got","value":{…}}`。
mod common;
use common::*;
use finyard_core::procinfo::{footprint, mono_ms};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const PROV: &str = "test.prov";

fn new(name: &str, env: &[(&str, &str)]) -> Run {
    Run::make("p2p", name, env, None, false)
}

/// 用户插件文件夹 `<根>/plugins/<id>`：清单加 testkit。
fn put(r: &Run, id: &str, role: &str, extra: &str) {
    let d = r.home.join("plugins").join(id);
    std::fs::create_dir_all(&d).unwrap();
    // 已经有了不再放：硬链接的同一个文件拷到自己身上会被截成空的
    if !d.join("testkit").exists() {
        link(&r.home.join("dist/testkit"), &d.join("testkit"));
    }
    let toml = format!("id = \"{id}\"\nname = \"测试 {id}\"\nversion = \"0.1\"\nprotocol = 1\n{extra}\n[process]\nexec = \"testkit\"\nargs = [\"{role}\"]\n");
    std::fs::write(d.join("plugin.toml"), toml).unwrap();
}

fn provider(r: &Run, id: &str, role: &str) {
    put(r, id, role, "provides = [\"agent\"]");
}

fn consumer(r: &Run, id: &str, role: &str) {
    put(r, id, role, "uses = [\"agent\"]");
}

fn plugin_state(l: &str) -> &str {
    l.split_whitespace().nth(4).unwrap_or("")
}

/// 等这个插件到这个状态（`PLUGIN u/<id> <id> <状态>` 行），从第 `from` 行起。
fn wait_state(r: &Run, id: &str, st: &str, from: usize, ms: u64) -> String {
    let pat = format!("PLUGIN u/{id} ");
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        if let Some(l) = r.all().iter().skip(from).find(|l| l.contains(&pat) && plugin_state(l) == st) {
            return l.clone();
        }
        assert!(Instant::now() < end, "[{}] {ms} ms 内 {id} 没到「{st}」", r.name);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 启用这几个，等它们都在跑。
fn enable(r: &mut Run, ids: &[&str]) {
    let from = r.all().len();
    for id in ids {
        wait_state(r, id, "discovered", 0, 5000);
        r.cmd(&format!("enable {id}"));
    }
    for id in ids {
        wait_state(r, id, "running", from, 8000);
    }
}

fn cb(r: &mut Run, id: &str, name: &str, args: Value) {
    r.cmd(&format!("cb {id} {name} {args}"));
}

/// 第 `from` 行起，插件 `id` 写回的 `got`：（时刻，值）。
fn got(r: &Run, id: &str, from: usize) -> Vec<(f64, Value)> {
    let pat = format!(" MSG {id} ");
    r.all()
        .iter()
        .skip(from)
        .filter(|l| l.contains(&pat))
        .filter_map(|l| {
            let v: Value = serde_json::from_str(&l[l.find('{')?..]).ok()?;
            (v["name"] == "got").then(|| (t_of(l), v["value"].clone()))
        })
        .collect()
}

/// 等到 `id` 写回的 `got` 里有 `n` 个满足 `f` 的，返回它们。
fn wait_got(r: &Run, id: &str, from: usize, n: usize, ms: u64, f: impl Fn(&Value) -> bool) -> Vec<(f64, Value)> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let v: Vec<_> = got(r, id, from).into_iter().filter(|x| f(&x.1)).collect();
        if v.len() >= n {
            return v;
        }
        if Instant::now() >= end {
            let all: Vec<String> = got(r, id, from).iter().map(|x| x.1.to_string()).collect();
            panic!(
                "[{}] {ms} ms 内 {id} 只有 {} 个要的，要 {n} 个。它收到的：\n{}",
                r.name,
                v.len(),
                all.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn is(t: &str) -> impl Fn(&Value) -> bool + '_ {
    move |v| v["t"] == t
}

/// 让 `c` 调提供方一次（`p2p` 角色），等回包，返回（毫秒，回包摘要）。
fn call1(r: &mut Run, c: &str, to: &str, cap: &str, method: &str, bytes: usize) -> (f64, Value) {
    let from = r.all().len();
    let t = mono_ms();
    cb(r, c, "calls", json!([to, cap, method, 1, bytes]));
    let (at, v) = wait_got(r, c, from, 1, 8000, is("reply")).remove(0);
    (at - t, v)
}

fn list(r: &mut Run) -> Vec<Value> {
    let n = r.count(" LIST ");
    r.cmd("list");
    let l = r.wait_n(" LIST ", n + 1, 6000);
    let v: Value = serde_json::from_str(l.split_once(" LIST ").unwrap().1).unwrap();
    v.as_array().unwrap().clone()
}

fn entry(l: &[Value], id: &str) -> Value {
    l.iter().find(|e| e["id"] == id).cloned().unwrap_or(Value::Null)
}

/// 订阅的号：提供方收到的 `serve`（`is_sub`）里核心编的号。
fn served_subs(r: &Run, prov: &str, from: usize) -> Vec<u64> {
    got(r, prov, from)
        .iter()
        .filter(|x| x.1["t"] == "serve" && x.1["is_sub"] == true)
        .filter_map(|x| x.1["id"].as_u64())
        .collect()
}

fn host_log(r: &Run) -> String {
    r.file("logs/host.log")
}

// ───────────────────────────── P3 的六条

/// 调一次，要回 `want`，并且 500 毫秒内回。
#[allow(clippy::too_many_arguments)]
fn check(r: &mut Run, c: &str, to: &str, cap: &str, method: &str, bytes: usize, want: &str, what: &str) {
    let (ms, v) = call1(r, c, to, cap, method, bytes);
    r.note(&format!(
        "RESULT {what}：{c} → {to} {cap}/{}：{} {ms:.1} ms",
        &method[..method.len().min(20)],
        v["code"]
    ));
    assert_eq!(v["code"], want, "{what}：{v}");
    assert!(ms < 500.0, "{what} 用了 {ms} ms");
}

/// P3 第 1 到 5 条，各回对的错，调用方不用等到超时（都在 500 毫秒内回）。
/// 第 1 条：没写 uses 的；第 2 条：提供方硬发调用；第 3 条：to 不在、to 不提供这一项；第 4 条：提供方停着；
/// 第 5 条：同时 17 个、内容超 192 KiB、超长的 method、33 个订阅、提供方 64 个没回。
#[test]
#[ignore]
fn p3_checks() {
    let mut r = new("p3", &[]);
    provider(&r, PROV, "p2p");
    provider(&r, "test.prov2", "p2p");
    consumer(&r, "test.c", "p2p");
    put(&r, "test.nouse", "p2p", "");
    put(&r, "test.other", "p2p", "provides = [\"other\"]");
    for i in 0..4 {
        consumer(&r, &format!("test.f{i}"), "p2p");
    }
    put(&r, "test.off", "p2p", "provides = [\"agent\"]");
    provider(&r, "test.p64", "p2p");
    consumer(&r, "test.g", "p2p");
    let all = [
        "test.prov",
        "test.prov2",
        "test.c",
        "test.nouse",
        "test.other",
        "test.f0",
        "test.f1",
        "test.f2",
        "test.f3",
        "test.p64",
        "test.g",
    ];
    enable(&mut r, &all);
    check(&mut r, "test.nouse", PROV, "agent", "send", 10, "denied", "第 1 条 没写 uses");
    check(&mut r, "test.prov2", PROV, "agent", "send", 10, "denied", "第 2 条 提供方硬发调用");
    check(&mut r, "test.c", "test.nobody", "agent", "send", 10, "no_provider", "第 3 条 to 不在");
    check(&mut r, "test.c", "test.other", "agent", "send", 10, "no_provider", "第 3 条 to 不提供 agent");
    check(&mut r, "test.c", "test.off", "agent", "send", 10, "down", "第 4 条 提供方没启用");
    check(&mut r, "test.c", PROV, "agent", &"m".repeat(65), 10, "bad_args", "第 5 条 超长的 method");
    check(&mut r, "test.c", PROV, "agent", "send", 192 * 1024, "too_large", "第 5 条 内容超 192 KiB");
    let (_, v) = call1(&mut r, "test.c", PROV, "agent", "send", 190 * 1024);
    assert_eq!(v["ok"], true, "190 KiB 的该过：{v}");
    r.note("RESULT 内容 190 KiB 的照常转、照常回");
    // 第 5 条：同时 17 个。提供方不回
    cb(&mut r, PROV, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    let t = mono_ms();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 17, 10]));
    let (at, v) = wait_got(&r, "test.c", from, 1, 3000, is("reply")).remove(0);
    r.note(&format!("RESULT 第 5 条 同时 17 个：第一个回包 {:.1} ms，{v}", at - t));
    assert_eq!(v["code"], "busy");
    // 33 个订阅：前面 16 个 call 还在等，先撤掉这个使用方（停用再启用）
    let from = r.all().len();
    r.cmd("disable test.c");
    wait_state(&r, "test.c", "stopped", from, 5000);
    r.cmd("enable test.c");
    wait_state(&r, "test.c", "running", from, 5000);
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    for _ in 0..3 {
        cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 11, 10, true]));
        std::thread::sleep(Duration::from_millis(300));
    }
    let replies = wait_got(&r, "test.c", from, 33, 5000, is("reply"));
    let busy: Vec<&Value> = replies.iter().map(|x| &x.1).filter(|v| v["code"] == "busy").collect();
    r.note(&format!(
        "RESULT 第 5 条 33 个订阅：{} 个接通，{} 个 busy",
        replies.len() - busy.len(),
        busy.len()
    ));
    assert_eq!((replies.len() - busy.len(), busy.len()), (32, 1));
    // 第 5 条：提供方 64 个没回。另一个提供方（前面 test.c 撤掉时等着的调用还占着 test.prov 的名额），
    // 4 个使用方各 16 个，第 65 个 busy
    cb(&mut r, "test.p64", "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    for i in 0..4 {
        cb(&mut r, &format!("test.f{i}"), "calls", json!(["test.p64", "agent", "send", 16, 10]));
    }
    wait_got(&r, "test.p64", from, 64, 3000, is("serve"));
    check(&mut r, "test.g", "test.p64", "agent", "send", 10, "busy", "第 5 条 提供方 64 个没回");
    assert_eq!(r.count(&format!("GEN_END {PROV} ")), 0, "提供方被结束了");
    r.finish();
}

/// P3 第 0 条（发来的那一头）：使用方发了一个调用马上崩，插件表放慢（测试入口），`GenEnd` 先到、这条后处理：
/// 丢掉，提供方收不到 `serve`。
/// P3 第 0 条（要转去的那一头）：提供方已经收到 `GenEnd`、还在退出（列表上还写着在跑）时来的调用：回 `down`，不等到超时。
#[test]
#[ignore]
fn p3_rule0_gen_end() {
    let mut r = new("p3-gen", &[("FINYARD_TEST_TABLE_SLOW_MS", "300")]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    consumer(&r, "test.d", "p2p");
    enable(&mut r, &[PROV, "test.c", "test.d"]);
    let from = r.all().len();
    // 先塞一条让插件表忙着，再发调用、马上崩
    cb(&mut r, "test.d", "calls", json!([PROV, "agent", "send", 1, 10]));
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "late", 1, 10]));
    cb(&mut r, "test.c", "exit", json!([]));
    r.wait_from("GEN_END test.c ", from, 3000);
    std::thread::sleep(Duration::from_millis(1500));
    let serves: Vec<Value> = got(&r, PROV, from).into_iter().map(|x| x.1).filter(|v| v["t"] == "serve").collect();
    r.note(&format!("RESULT 使用方崩了以后：提供方收到的 serve {serves:?}"));
    assert!(serves.iter().all(|v| v["method"] != "late"), "已经结束的那一代的调用被转了");
    assert!(serves.iter().any(|v| v["method"] == "send"), "对照的那一条没转");
    assert!(host_log(&r).contains("插件给插件"), "host.log 没有插件给插件的行");
    // 要转去的那一头：提供方不读输入（收不到 bye），停用它：GenEnd 马上发，进程 2 秒后才收完
    cb(&mut r, PROV, "stall", json!([4000]));
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(300));
    let from = r.all().len();
    r.cmd(&format!("disable {PROV}"));
    let ge = r.wait_from(&format!("GEN_END {PROV} "), from, 3000);
    std::thread::sleep(Duration::from_millis(100));
    let st = r
        .all()
        .iter()
        .rev()
        .find(|l| l.contains(&format!("PLUGIN u/{PROV} ")))
        .map(|l| plugin_state(l).to_string());
    let (ms, v) = call1(&mut r, "test.d", PROV, "agent", "send", 10);
    r.note(&format!("RESULT 提供方 GenEnd 以后（{ge}），列表上是 {st:?}：调用 {ms:.1} ms 回 {}", v["code"]));
    assert_eq!(st.as_deref(), Some("running"), "没造出「列表上还在跑」");
    assert_eq!(v["code"], "down");
    assert!(ms < 1000.0 + 300.0 * 2.0);
    r.finish();
}

// ───────────────────────────── P4 一边没了

/// 提供方被杀：等着的调用回 `down`、接通的订阅 `unsub down`、`peer down`，起来以后 `peer up`。
/// 使用方被杀：提供方收到 `unsub gone`。握手完收到每个提供方的 `peer`。
#[test]
#[ignore]
fn p4_one_side_gone() {
    let mut r = new("p4", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    enable(&mut r, &[PROV, "test.c"]);
    // 两个一起启用：使用方握手时提供方可能还在启动中（down），到了在跑再来一条 up
    let peers = wait_got(&r, "test.c", 0, 1, 3000, |v| v["t"] == "peer" && v["state"] == "up");
    let all: Vec<Value> = got(&r, "test.c", 0).into_iter().map(|x| x.1).filter(|v| v["t"] == "peer").collect();
    r.note(&format!("RESULT 使用方握手完收到的 peer：{all:?}"));
    assert_eq!(peers[0].1["id"], PROV);
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "reply" && v["ok"] == true);
    cb(&mut r, PROV, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 1, 10]));
    std::thread::sleep(Duration::from_millis(300));
    let from = r.all().len();
    let pid = r.pid_of(PROV);
    sig(pid, libc::SIGKILL);
    r.note(&format!("kill -9 提供方 {pid}"));
    let down = wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "reply" && v["code"] == "down");
    let un = wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "unsub" && v["reason"] == "down");
    let pd = wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "peer" && v["state"] == "down");
    let pu = wait_got(&r, "test.c", from, 1, 5000, |v| v["t"] == "peer" && v["state"] == "up");
    r.note(&format!("RESULT 提供方被杀：{} / {} / {} / 起来以后 {}", down[0].1, un[0].1, pd[0].1, pu[0].1));
    // 使用方被杀：提供方收到 unsub gone
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 2, 10, true]));
    wait_got(&r, "test.c", from, 2, 3000, |v| v["t"] == "reply" && v["ok"] == true);
    let from = r.all().len();
    let cpid = r.pid_of("test.c");
    sig(cpid, libc::SIGKILL);
    let gone = wait_got(&r, PROV, from, 2, 3000, |v| v["t"] == "unsub" && v["reason"] == "gone");
    r.note(&format!("RESULT 使用方被杀：提供方收到 {} 条 unsub gone", gone.len()));
    // 停用提供方：使用方收到 peer off
    let from = r.all().len();
    wait_state(&r, "test.c", "running", from, 5000);
    let from = r.all().len();
    r.cmd(&format!("disable {PROV}"));
    let off = wait_got(&r, "test.c", from, 1, 5000, |v| v["t"] == "peer" && v["state"] == "off");
    r.note(&format!("RESULT 停用提供方：{}", off[0].1));
    assert!(host_log(&r).contains("peer："), "host.log 没记 peer");
    r.finish();
}

// ───────────────────────────── 订阅还没接通

/// 订阅还没接通就撤、超时（60 秒）、使用方崩了：提供方都收到 `unsub`（consumer、timeout、gone），
/// 之后它回的 `ok` 被丢掉，名额还回来（再开 32 个都接通）。
#[test]
#[ignore]
fn pending_sub_ends() {
    let mut r = new("pending-sub", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    consumer(&r, "test.d", "p2p");
    enable(&mut r, &[PROV, "test.c", "test.d"]);
    cb(&mut r, PROV, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    // 撤：使用方自己的号从 1 起
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let sid = wait_got(&r, PROV, from, 1, 3000, is("serve"))[0].1["id"].as_u64().unwrap();
    cb(&mut r, "test.c", "send", json!([{"t": "unsub", "sub": 1}]));
    let u = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "unsub" && v["sub"] == sid);
    let c = wait_got(&r, "test.c", from, 1, 3000, is("reply"));
    r.note(&format!("RESULT 没接通就撤：提供方 {}，使用方 {}", u[0].1, c[0].1));
    assert_eq!((u[0].1["reason"].as_str(), c[0].1["code"].as_str()), (Some("consumer"), Some("cancelled")));
    // 提供方这时才回 ok：丢掉，使用方收不到
    let from2 = r.all().len();
    cb(&mut r, PROV, "send", json!([{"t": "served", "id": sid, "ok": {}}]));
    // 使用方崩了
    cb(&mut r, "test.d", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let sid2 = wait_got(&r, PROV, from2, 1, 3000, is("serve"))[0].1["id"].as_u64().unwrap();
    cb(&mut r, "test.d", "exit", json!([]));
    let u = wait_got(&r, PROV, from2, 1, 3000, |v| v["t"] == "unsub" && v["sub"] == sid2);
    r.note(&format!("RESULT 使用方崩了：提供方 {}", u[0].1));
    assert_eq!(u[0].1["reason"], "gone");
    // 超时：60 秒
    let from3 = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let s3 = wait_got(&r, PROV, from3, 1, 3000, is("serve"));
    let sid3 = s3[0].1["id"].as_u64().unwrap();
    let u = wait_got(&r, PROV, from3, 1, 63_000, |v| v["t"] == "unsub" && v["sub"] == sid3);
    let c = wait_got(&r, "test.c", from3, 1, 3000, is("reply"));
    r.note(&format!("RESULT 超时：{:.1} ms 后提供方 {}，使用方 {}", u[0].0 - s3[0].0, u[0].1, c[0].1));
    assert_eq!((u[0].1["reason"].as_str(), c[0].1["code"].as_str()), (Some("timeout"), Some("timeout")));
    assert!((59_000.0..62_000.0).contains(&(u[0].0 - s3[0].0)));
    cb(&mut r, PROV, "send", json!([{"t": "served", "id": sid3, "ok": {}}]));
    std::thread::sleep(Duration::from_millis(500));
    let late: Vec<Value> = got(&r, "test.c", from)
        .into_iter()
        .map(|x| x.1)
        .filter(|v| v["t"] == "reply" && v["ok"] == true)
        .collect();
    assert!(late.is_empty(), "迟到的 ok 转给了使用方：{late:?}");
    r.note("RESULT 撤了、超时以后提供方再回 ok：都丢掉，使用方没收到");
    // 名额还回来
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    for _ in 0..4 {
        cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 8, 10, true]));
        std::thread::sleep(Duration::from_millis(200));
    }
    let rs = wait_got(&r, "test.c", from, 32, 5000, is("reply"));
    let ok = rs.iter().filter(|x| x.1["ok"] == true).count();
    r.note(&format!("RESULT 之后再开 32 个订阅：{ok} 个接通"));
    assert_eq!(ok, 32);
    r.finish();
}

// ───────────────────────────── 发出队列

/// 使用方连着发 6 个 192 KiB 的调用、提供方不读：提供方不被结束，多的回 `busy`。
/// 提供方连着发大事件、使用方不读：使用方不被结束，订阅以 `slow` 断（两边都收到）。
#[test]
#[ignore]
fn outbox_room() {
    let mut r = new("outbox", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    enable(&mut r, &[PROV, "test.c"]);
    cb(&mut r, PROV, "stall", json!([3000]));
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 6, 192 * 1024 - 20]));
    // 写线程手里的一条、管道里的不算在队列里，所以放得进的是 3 个左右
    let busy = wait_got(&r, "test.c", from, 1, 3000, |v| v["code"] == "busy");
    let all = wait_got(&r, "test.c", from, 6, 8000, is("reply"));
    let ok = all.iter().filter(|x| x.1["ok"] == true).count();
    let busy_n = all.iter().filter(|x| x.1["code"] == "busy").count();
    r.note(&format!(
        "RESULT 6 个 192 KiB：{busy_n} 个 busy（第一个 {:.1} ms 回），{ok} 个提供方醒了以后回 ok",
        busy[0].0 - t_of(&r.all()[from])
    ));
    assert_eq!(ok + busy_n, 6);
    assert!(busy_n >= 1);
    assert_eq!(r.count(&format!("GEN_END {PROV} ")), 0, "提供方被结束了");
    // 提供方连着发大事件，使用方不读
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let sid = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "serve" && v["is_sub"] == true)[0].1["id"]
        .as_u64()
        .unwrap();
    wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "reply" && v["ok"] == true);
    cb(&mut r, "test.c", "stall", json!([3000]));
    std::thread::sleep(Duration::from_millis(200));
    cb(&mut r, PROV, "emit", json!([sid, 40, 150 * 1024, 5]));
    let pu = wait_got(&r, PROV, from, 1, 5000, |v| v["t"] == "unsub" && v["reason"] == "slow");
    let cu = wait_got(&r, "test.c", from, 1, 8000, |v| v["t"] == "unsub" && v["reason"] == "slow");
    let n_ev = got(&r, "test.c", from).iter().filter(|x| x.1["t"] == "event").count();
    r.note(&format!("RESULT 大事件：提供方 {}，使用方醒了收到 {n_ev} 条事件后 {}", pu[0].1, cu[0].1));
    assert_eq!(r.count("GEN_END test.c "), 0, "使用方被结束了");
    assert_eq!(r.count(&format!("GEN_END {PROV} ")), 0, "提供方被结束了");
    r.finish();
}

// ───────────────────────────── 超长的短字符串、整行

/// 超长的 method 回 `bad_args`（在 p3_checks）；提供方的 `reason` 不合规则：丢掉、回 `warn type`，两边都断 `bad`；
/// 提供方回的 `err.code` 不合规则：使用方 `bad_reply`；提供方回的太大：使用方 `too_large`、提供方 `warn too_large`。
/// 调用方都不用等到超时。
#[test]
#[ignore]
fn bad_strings() {
    let mut r = new("bad-strings", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    enable(&mut r, &[PROV, "test.c"]);
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let sid = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "serve")[0].1["id"].as_u64().unwrap();
    wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "reply" && v["ok"] == true);
    cb(&mut r, PROV, "send", json!([{"t": "unsub", "sub": sid, "reason": "R".repeat(70)}]));
    let w = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "warn");
    let pu = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "unsub" && v["reason"] == "bad");
    let cu = wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "unsub" && v["reason"] == "bad");
    r.note(&format!("RESULT 超长的 reason：{} / {} / {}", w[0].1, pu[0].1, cu[0].1));
    for (mode, want) in [("badcode", "bad_reply"), ("big", "too_large")] {
        cb(&mut r, PROV, "mode", json!([mode]));
        std::thread::sleep(Duration::from_millis(200));
        let (ms, v) = call1(&mut r, "test.c", PROV, "agent", "send", 10);
        r.note(&format!("RESULT 提供方 {mode}：使用方 {ms:.1} ms 收到 {v}"));
        assert_eq!(v["code"], want);
        assert!(ms < 1000.0);
    }
    let warns: Vec<Value> = got(&r, PROV, from).into_iter().map(|x| x.1).filter(|v| v["t"] == "warn").collect();
    r.note(&format!("RESULT 提供方收到的 warn：{warns:?}"));
    assert!(warns.iter().any(|v| v["code"] == "too_large"));
    // 整行：内容 192 KiB 以内的一定装得下 256 KiB（P5）。这里发内容正好不到上限的，转得过去
    cb(&mut r, PROV, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let (_, v) = call1(&mut r, "test.c", PROV, "agent", &"m".repeat(64), 192 * 1024 - 20);
    r.note(&format!("RESULT method 64 字、内容将近 192 KiB 的整行：{v}"));
    assert_eq!(v["ok"], true);
    r.finish();
}

// ───────────────────────────── 很多使用方一起退出

/// 10 个使用方各开 16 个订阅，提供方不读输入（测试入口）时它们一起退出：提供方不被结束，起来以后收到全部 160 条 `unsub gone`。
#[test]
#[ignore]
fn many_consumers_exit() {
    let mut r = new("many-exit", &[]);
    provider(&r, PROV, "p2p");
    let cs: Vec<String> = (0..10).map(|i| format!("test.c{i}")).collect();
    for c in &cs {
        consumer(&r, c, "p2p");
    }
    let mut ids: Vec<&str> = vec![PROV];
    ids.extend(cs.iter().map(String::as_str));
    enable(&mut r, &ids);
    let from = r.all().len();
    // 一个一个来：一起发的话提供方同时没回的会超过 64 个
    for c in &cs {
        cb(&mut r, c, "calls", json!([PROV, "agent", "conv", 16, 10, true]));
        wait_got(&r, c, from, 16, 5000, |v| v["t"] == "reply" && v["ok"] == true);
    }
    let subs = served_subs(&r, PROV, from);
    assert_eq!(subs.len(), 160);
    let from = r.all().len();
    cb(&mut r, PROV, "stall", json!([4000]));
    std::thread::sleep(Duration::from_millis(200));
    for c in &cs {
        cb(&mut r, c, "exit", json!([]));
    }
    let gone = wait_got(&r, PROV, from, 160, 10_000, |v| v["t"] == "unsub" && v["reason"] == "gone");
    r.note(&format!("RESULT 10 个使用方一起退出：提供方醒了以后收到 {} 条 unsub gone", gone.len()));
    assert_eq!(r.count(&format!("GEN_END {PROV} ")), 0, "提供方被结束了");
    r.finish();
}

// ───────────────────────────── 小库

/// 使用方（小库）在一个同步调用里等着时，提供方不停地发事件：小库攒到上限后断这个订阅、调 `on_unsub slow`，
/// 回包照样收得到，插件内存不再涨。
#[test]
#[ignore]
fn sdk_backlog() {
    let mut r = new("sdk-backlog", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.s", "sdkcons");
    enable(&mut r, &[PROV, "test.s"]);
    cb(&mut r, PROV, "mode", json!(["slow"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, "test.s", "sub", json!([PROV, "conv", {}]));
    let s = wait_got(&r, "test.s", from, 1, 3000, is("subbed"));
    r.note(&format!("RESULT 小库 sub：{}", s[0].1));
    let sid = served_subs(&r, PROV, from)[0];
    cb(&mut r, "test.s", "count", json!([]));
    let mem0 = wait_got(&r, "test.s", from, 1, 3000, is("count"))[0].1["mem"].as_u64().unwrap();
    // 先让使用方进同步调用（提供方 3 秒后才回），每毫秒左右一条、共 1500 条 4 KiB 的事件
    cb(&mut r, "test.s", "call", json!([PROV, "slow", {}, 20]));
    std::thread::sleep(Duration::from_millis(300));
    cb(&mut r, PROV, "emit", json!([sid, 1500, 4096, 1]));
    let un = wait_got(&r, "test.s", from, 1, 10_000, is("unsub"));
    let called = wait_got(&r, "test.s", from, 1, 10_000, is("called"));
    let pu = wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "unsub" && v["sub"] == sid);
    r.note(&format!("RESULT 等着的时候：{}；回包 {}；提供方收到 {}", un[0].1, called[0].1, pu[0].1));
    assert_eq!(un[0].1["reason"], "slow");
    assert!(called[0].1["r"].as_str().unwrap().starts_with("Ok"), "{}", called[0].1);
    assert_eq!(pu[0].1["reason"], "consumer");
    std::thread::sleep(Duration::from_millis(1000));
    cb(&mut r, "test.s", "count", json!([]));
    let mem1 = wait_got(&r, "test.s", from, 2, 3000, is("count"))[1].1["mem"].as_u64().unwrap();
    std::thread::sleep(Duration::from_millis(2000));
    cb(&mut r, "test.s", "count", json!([]));
    let mem2 = wait_got(&r, "test.s", from, 3, 3000, is("count"))[2].1["mem"].as_u64().unwrap();
    r.note(&format!("RESULT 小库内存：开始 {mem0}，断了以后 {mem1}，再过 2 秒 {mem2}"));
    assert!(mem2 <= mem1 + 512 * 1024, "断了以后内存还在涨");
    assert!(mem1 < mem0 + 16 * 1024 * 1024, "攒的超过了上限该有的量");
    r.finish();
}

/// 小库的提供方：`Serve::Later` 从别的线程回，一个号回两次只发第一次；名字不合规则、内容超了当场返回错误。
/// 小库的使用方：`call_to`、`call_to_then`、`sub` 收得到事件，`on_peer` 收到 `up`。
#[test]
#[ignore]
fn sdk_both_sides() {
    let mut r = new("sdk-both", &[]);
    provider(&r, PROV, "sdkprov");
    consumer(&r, "test.s", "sdkcons");
    enable(&mut r, &[PROV, "test.s"]);
    wait_got(&r, "test.s", 0, 1, 3000, |v| v["t"] == "peer" && v["state"] == "up");
    let from = r.all().len();
    cb(&mut r, "test.s", "call", json!([PROV, "echo", {"x": 1}, 5]));
    let c = wait_got(&r, "test.s", from, 1, 3000, is("called"));
    assert!(
        c[0].1["r"].as_str().unwrap().contains("\"x\": Number(1)") || c[0].1["r"].as_str().unwrap().contains("x"),
        "{}",
        c[0].1
    );
    cb(&mut r, "test.s", "then", json!([PROV, "later", {}]));
    let t = wait_got(&r, "test.s", from, 1, 3000, is("then"));
    let l = wait_got(&r, PROV, from, 1, 3000, is("later"));
    r.note(&format!(
        "RESULT call_to {}；call_to_then {}；提供方回两次、错名字、太大：{}",
        c[0].1, t[0].1, l[0].1
    ));
    assert!(t[0].1["r"].as_str().unwrap().contains("Number(1)"), "收到的不是第一次回的");
    assert!(l[0].1["bad"].as_str().unwrap().contains("BadName"));
    assert!(l[0].1["big"].as_str().unwrap().contains("TooLarge"));
    cb(&mut r, "test.s", "sub", json!([PROV, "conv", {"every_ms": 1, "n": 300, "bytes": 100}]));
    let ev = wait_got(&r, "test.s", from, 3, 5000, is("events"));
    r.note(&format!("RESULT sub 收到事件：{}", ev[2].1));
    r.finish();
}

// ───────────────────────────── 配额

/// 分出去的消息算配额：提供方猛发 `emit`、插件表故意放慢（测试入口），照 C6 结束提供方这一代（发得太多），
/// 主程序内存不涨过 C5 的合计（32 MiB）。
#[test]
#[ignore]
fn routed_quota() {
    let mut r = new("quota", &[("FINYARD_TEST_TABLE_SLOW_MS", "5")]);
    provider(&r, PROV, "p2p");
    enable(&mut r, &[PROV]);
    std::thread::sleep(Duration::from_millis(500));
    let mem0 = footprint(r.host_pid).unwrap();
    let from = r.all().len();
    // 4000 条各 7 KiB，发给一个不存在的订阅（照样占配额，插件表处理时才丢）
    cb(&mut r, PROV, "emit", json!([999, 4000, 7 * 1024, 0]));
    let mut peak = mem0;
    let end = Instant::now() + Duration::from_secs(10);
    while r.all().iter().skip(from).all(|l| !l.contains(&format!("GEN_END {PROV} "))) {
        assert!(Instant::now() < end, "10 秒没结束提供方");
        peak = peak.max(footprint(r.host_pid).unwrap_or(0));
        std::thread::sleep(Duration::from_millis(10));
    }
    let ge = r.wait_from(&format!("GEN_END {PROV} "), from, 100);
    r.note(&format!("RESULT {ge}；主程序内存 {mem0} → 最高 {peak}（涨 {} KiB）", (peak - mem0) / 1024));
    assert!(ge.contains("发得太多"), "{ge}");
    assert!(peak - mem0 < 32 * 1024 * 1024, "主程序内存涨过了 32 MiB");
    r.finish();
}

// ───────────────────────────── `agent` 的 `coord_env`

/// 使用方自己写的顶层 `coord_env`，`agent` 的每个方法、每个订阅都到不了提供方，别的键照转；
/// 不是 `agent` 的能力不归这条管（也证明提供方那边看得见这个键）。
#[test]
#[ignore]
fn coord_env_is_stripped() {
    let mut r = new("coord-env", &[]);
    put(&r, PROV, "p2p", "provides = [\"agent\", \"other\"]");
    put(&r, "test.c", "p2p", "uses = [\"agent\", \"other\"]");
    enable(&mut r, &[PROV, "test.c"]);
    std::thread::sleep(Duration::from_millis(300));
    let cases = [
        ("call", "agent", "start"),
        ("call", "agent", "send"),
        ("call", "agent", "answer"),
        ("call", "agent", "set_policy"),
        ("call", "agent", "later_added"),
        ("sub", "agent", "conv"),
        ("sub", "agent", "start"),
        ("call", "other", "start"),
    ];
    for (i, (t, cap, method)) in cases.into_iter().enumerate() {
        let from = r.all().len();
        let msg = json!({"t": t, "id": 1000 + i, "cap": cap, "to": PROV, "method": method,
            "args": {"conv": "c1", "coord_env": {"token": "forged", "endpoint": "unix:/evil"}, "z": 1}});
        cb(&mut r, "test.c", "send", json!([msg]));
        let (_, v) = wait_got(&r, PROV, from, 1, 3000, is("serve")).remove(0);
        let want = if cap == "agent" {
            json!(["conv", "z"])
        } else {
            json!(["conv", "coord_env", "z"])
        };
        r.note(&format!("RESULT {t} {cap}/{method} 带了 coord_env：提供方收到的键 {}", v["keys"]));
        assert_eq!((&v["method"], &v["keys"]), (&json!(method), &want), "{t} {cap}：{v}");
    }
    r.finish();
}

// ───────────────────────────── 清单

/// 同一代里改清单不生效：在跑的使用方把 uses 删掉、改成提供方，这一代照样能调；重启以后被拒。
/// 用户插件清单多写了 uses：这一代、下一代都回 `denied`，列表上 `uses_changed`；`list` 带 provides、uses、used_by。
#[test]
#[ignore]
fn manifest_per_gen() {
    let mut r = new("manifest-gen", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    put(&r, "test.later", "p2p", "");
    enable(&mut r, &[PROV, "test.c", "test.later"]);
    let l = list(&mut r);
    let p = entry(&l, PROV);
    r.note(&format!(
        "RESULT list：提供方 provides={} used_by={}；使用方 uses={}",
        p["provides"],
        p["used_by"],
        entry(&l, "test.c")["uses"]
    ));
    assert_eq!(p["provides"], json!(["agent"]));
    assert_eq!(p["used_by"], json!(["test.c"]));
    assert_eq!(entry(&l, "test.c")["uses"], json!(["agent"]));
    // 同一代里改清单：使用方变成提供方
    let from = r.all().len();
    put(&r, "test.c", "p2p", "provides = [\"agent\"]");
    r.wait_from("PLUGIN u/test.c ", from, 3000);
    std::thread::sleep(Duration::from_millis(300));
    let (_, v) = call1(&mut r, "test.c", PROV, "agent", "send", 10);
    r.note(&format!("RESULT 同一代里改了清单以后：调用 {v}"));
    assert_eq!(v["ok"], true);
    let from = r.all().len();
    r.cmd("again test.c");
    r.wait_from("HANDSHAKE test.c ", from, 5000);
    std::thread::sleep(Duration::from_millis(300));
    let (_, v) = call1(&mut r, "test.c", PROV, "agent", "send", 10);
    r.note(&format!("RESULT 重启以后：{v}"));
    assert_eq!(v["code"], "denied");
    // 用户插件清单多写了 uses
    let from = r.all().len();
    put(&r, "test.later", "p2p", "uses = [\"agent\"]");
    r.wait_from("PLUGIN u/test.later ", from, 3000);
    r.cmd("again test.later");
    r.wait_from("HANDSHAKE test.later ", from, 5000);
    std::thread::sleep(Duration::from_millis(300));
    let (_, v) = call1(&mut r, "test.later", PROV, "agent", "send", 10);
    let l = list(&mut r);
    let e = entry(&l, "test.later");
    r.note(&format!(
        "RESULT 清单多写了 uses，下一代：{v}；列表 uses={} uses_changed={}",
        e["uses"], e["uses_changed"]
    ));
    assert_eq!(v["code"], "denied");
    assert_eq!(e["uses_changed"], true);
    // 停用再启用：要重新问
    let from = r.all().len();
    r.cmd("disable test.later");
    wait_state(&r, "test.later", "stopped", from, 5000);
    let e = entry(&list(&mut r), "test.later");
    assert!(e["ask"]["text"].as_str().unwrap_or("").contains("会用：跑 agent"));
    // 07-p1-2：不带 copy 的启用（发请求的人看到的是变之前「不用问」的那份）不能把新的 uses 记成同意过
    let from = r.all().len();
    r.cmd("enable test.later");
    let refused = r.wait_from("REFUSED enable test.later ", from, 3000);
    std::thread::sleep(Duration::from_millis(300));
    let rec: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    let st = entry(&list(&mut r), "test.later")["state"].clone();
    r.note(&format!(
        "RESULT 清单多写了 uses、不带 copy 就启用：{refused}；状态 {st}；记录的 uses {}",
        rec["plugins"]["test.later"]["uses"]
    ));
    assert_eq!(st, "stopped");
    assert_ne!(rec["plugins"]["test.later"]["uses"], json!(["agent"]), "没确认就记成同意了");
    // 带着确认框那一份的 copy 启用，同意了以后能用
    let from = r.all().len();
    r.cmd(&format!("enable_copy test.later {}", e["copy"].as_str().unwrap()));
    wait_state(&r, "test.later", "running", from, 5000);
    std::thread::sleep(Duration::from_millis(300));
    let (_, v) = call1(&mut r, "test.later", PROV, "agent", "send", 10);
    r.note(&format!("RESULT 重新启用（确认框写着「会用：跑 agent」）以后：{v}"));
    assert_eq!(v["ok"], true);
    let rec: Value = serde_json::from_str(&r.file("settings.json")).unwrap();
    assert_eq!(rec["plugins"]["test.later"]["uses"], json!(["agent"]));
    r.finish();
}

/// 07-p1-1：插件回完 `hello` 紧跟着就调提供方。管家发完 `Handshake`、标「握手完」之前停 300 毫秒（钩子），
/// 读线程这时已经读到了那条调用：要等握手的结论再转，不能当「发早了」丢掉（原来回 `warn early`，调用等到超时）。
#[test]
#[ignore]
fn call_right_after_hello() {
    let mut r = new("early-call", &[("FINYARD_TEST_HELLO_PAUSE_MS", "300")]);
    provider(&r, PROV, "p2p");
    put(&r, "test.c", &format!("p2p\", \"{PROV}"), "uses = [\"agent\"]");
    enable(&mut r, &[PROV]);
    let from = r.all().len();
    enable(&mut r, &["test.c"]);
    let v = wait_got(&r, "test.c", from, 1, 5000, |v| v["t"] == "reply" || v["t"] == "warn").remove(0).1;
    r.note(&format!("RESULT 回完 hello 紧跟着的调用：{v}"));
    assert_eq!(v["t"], "reply", "被当成发早了：{v}");
    assert_eq!(v["ok"], true, "{v}");
    r.finish();
}

/// 07-p1-3：提供方在跑时把清单改成不提供了（不重启）。这一代照旧能调，`peer` 也要照这一代说，不能报「不在了」。
/// 重启以后这一代真不提供了，才报 `gone`。
#[test]
#[ignore]
fn peer_follows_running_gen() {
    let mut r = new("peer-gen", &[]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    enable(&mut r, &[PROV, "test.c"]);
    wait_got(&r, "test.c", 0, 1, 3000, |v| v["t"] == "peer" && v["state"] == "up");
    let from = r.all().len();
    put(&r, PROV, "p2p", "");
    r.wait_from(&format!("PLUGIN u/{PROV} "), from, 3000);
    std::thread::sleep(Duration::from_millis(500));
    let peers: Vec<Value> = got(&r, "test.c", from).into_iter().map(|x| x.1).filter(|v| v["t"] == "peer").collect();
    let (_, v) = call1(&mut r, "test.c", PROV, "agent", "send", 10);
    r.note(&format!("RESULT 同一代里提供方清单改成不提供：使用方收到的 peer {peers:?}；调用 {v}"));
    assert!(peers.is_empty(), "这一代还在提供，却发了 {peers:?}");
    assert_eq!(v["ok"], true);
    let from = r.all().len();
    r.cmd(&format!("again {PROV}"));
    r.wait_from(&format!("HANDSHAKE {PROV} "), from, 5000);
    let v = wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "peer" && v["state"] == "gone").remove(0).1;
    r.note(&format!("RESULT 重启以后：{v}"));
    r.finish();
}

// ───────────────────────────── 时间

/// Claude 插件那种用法：提供方每 33 毫秒发一条 1 KiB 的 `emit`，连着 30 秒。
/// 核心这一段（主程序读线程读到 → 写线程写进使用方管道，`FINYARD_TRACE` 时量）最长不超过 5 毫秒；
/// 端到端（提供方写出 → 使用方读到）p99 不超过 5 毫秒、最长不超过 50 毫秒。测试用主程序的界面线程（空循环）两轮之间超过 50 毫秒的，
/// 这一次作废（打 `RESULT VOID`），由 `scripts/p2p-latency.sh` 隔 10 分钟再试，最多 4 次。这一项不用 nice 跑。
#[test]
#[ignore]
fn emit_latency() {
    let mut r = new("latency", &[("FINYARD_TRACE", "1")]);
    provider(&r, PROV, "p2p");
    consumer(&r, "test.c", "p2p");
    enable(&mut r, &[PROV, "test.c"]);
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "conv", 1, 10, true]));
    let sid = served_subs(&r, PROV, from);
    let sid = if sid.is_empty() {
        wait_got(&r, PROV, from, 1, 3000, |v| v["t"] == "serve")[0].1["id"].as_u64().unwrap()
    } else {
        sid[0]
    };
    wait_got(&r, "test.c", from, 1, 3000, |v| v["t"] == "reply" && v["ok"] == true);
    let _ = r.stats();
    let from = r.all().len();
    cb(&mut r, PROV, "emit", json!([sid, 909, 1024, 33]));
    let ev = wait_got(&r, "test.c", from, 909, 40_000, is("event"));
    let mut lat: Vec<f64> = ev.iter().filter_map(|x| x.1["lat"].as_f64()).collect();
    // 核心这一段：主程序读线程读到 → 写线程写进使用方管道（FINYARD_TRACE 时主程序打 `P2P_CORE ms=…`）
    let mut core: Vec<f64> = r
        .all()
        .iter()
        .skip(from)
        .filter_map(|l| l.strip_prefix("P2P_CORE ms=")?.trim().parse().ok())
        .collect();
    lat.sort_by(f64::total_cmp);
    core.sort_by(f64::total_cmp);
    let (_, _, _, gap) = r.stats();
    let p = |v: &[f64], q: f64| v[((v.len() - 1) as f64 * q) as usize];
    r.note(&format!(
        "RESULT {} 条 1 KiB 的事件，每 33 ms 一条。核心这一段（{} 条）：中位 {:.2} ms、p99 {:.2} ms、最长 {:.2} ms；\
         端到端：中位 {:.2} ms、p99 {:.2} ms、最长 {:.2} ms；底噪（界面线程两轮之间）最长 {gap} ms",
        lat.len(),
        core.len(),
        p(&core, 0.5),
        p(&core, 0.99),
        p(&core, 1.0),
        p(&lat, 0.5),
        p(&lat, 0.99),
        p(&lat, 1.0)
    ));
    assert_eq!((lat.len(), core.len()), (909, 909));
    // 的作废规则：空循环（底噪）两轮之间超过 50 毫秒，说明机器太忙，这一次不算过也不算不过
    if gap > 50 {
        r.note(&format!("RESULT VOID 底噪 {gap} ms 超过 50 ms，这一次作废"));
    } else {
        assert!(p(&core, 1.0) <= 5.0, "核心这一段最长 {} ms，超过 5 毫秒", p(&core, 1.0));
        assert!(p(&lat, 0.99) <= 5.0, "端到端 p99 {} ms，超过 5 毫秒", p(&lat, 0.99));
        assert!(p(&lat, 1.0) <= 50.0, "端到端最长 {} ms，超过 50 毫秒", p(&lat, 1.0));
        r.note("RESULT PASS");
    }
    r.finish();
}

/// （X3）：`host.procs` 的 `reap` 和普通调用、订阅共用 16 个。10 个调用、5 个订阅（提供方都不回）
/// 加 1 个 `reap`（测试入口让它停 3 秒才办）占满 16 个：第 17 个，不管是调用还是 `reap`，都回 `busy`。
#[test]
#[ignore]
fn procs_busy() {
    let mut r = new("procs-busy", &[("FINYARD_TEST_TRACK_HOLD_REAP_MS", "3000")]);
    provider(&r, PROV, "p2p");
    put(&r, "test.c", "p2p", "uses = [\"agent\", \"host.procs\"]");
    enable(&mut r, &[PROV, "test.c"]);
    cb(&mut r, PROV, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 10, 10]));
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 5, 10, true]));
    let reap = |id: u64| json!([{"t": "call", "id": id, "cap": "host.procs", "method": "reap", "args": {"pid": 2, "uid": 1}}]);
    cb(&mut r, "test.c", "send", reap(9001));
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        got(&r, "test.c", from).iter().all(|x| x.1["t"] != "reply"),
        "16 个以内就回了：{:?}",
        got(&r, "test.c", from)
    );
    cb(&mut r, "test.c", "calls", json!([PROV, "agent", "send", 1, 10]));
    let v = wait_got(&r, "test.c", from, 1, 3000, is("reply")).remove(0).1;
    r.note(&format!("RESULT 10 个调用、5 个订阅、1 个 reap 占满以后第 17 个调用：{v}"));
    assert_eq!(v["code"], "busy");
    cb(&mut r, "test.c", "send", reap(9002));
    let v = wait_got(&r, "test.c", from, 2, 3000, is("reply")).remove(1).1;
    r.note(&format!("RESULT 第 17 个是 reap：{v}"));
    assert_eq!((v["id"].as_u64(), v["code"].as_str()), (Some(9002), Some("busy")));
    // 3 秒后第一个 reap 办了：pid 2 不是这一代起的
    let v = wait_got(&r, "test.c", from, 3, 5000, is("reply")).remove(2).1;
    r.note(&format!("RESULT 停了 3 秒的那个 reap：{v}"));
    assert_eq!((v["id"].as_u64(), v["code"].as_str()), (Some(9001), Some("not_found")));
    r.finish();
}

// ───────────────────────────── 转交连接

const CP: &str = "test.cp";
const CC: &str = "test.cc";
const MB5: u64 = 5 * 1024 * 1024;

/// `connprov`（提供 `test.conn`）和 `conncons`（用它），`cons_args` 是 `conncons` 多带的参数。
fn conn_pair(r: &mut Run, cons_args: &str) {
    put(r, CP, "connprov", "provides = [\"test.conn\"]");
    put(r, CC, &format!("conncons{cons_args}"), "uses = [\"test.conn\"]");
    enable(r, &[CP, CC]);
    wait_got(r, CC, 0, 1, 3000, |v| v["t"] == "peer" && v["state"] == "up");
}

/// 核心（测试用主程序）开着几个描述符。等 300 毫秒让刚关的落定。
fn host_fds(r: &mut Run) -> i64 {
    std::thread::sleep(Duration::from_millis(300));
    r.stats().1
}

/// 等核心的描述符数回到 `want`，最多 `ms` 毫秒（插件刚重起过，上一代的管道、看门进程收尾要一两秒）。返回最后看到的。
fn host_fds_back(r: &mut Run, want: i64, ms: u64) -> i64 {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let n = host_fds(r);
        if n == want || Instant::now() >= end {
            return n;
        }
    }
}

/// 两个方向各 5 MB 对得上；核心的描述符数回到转交前；两边起的子进程拿不到连接；日志一行。
#[test]
#[ignore]
fn conn_bytes() {
    let mut r = new("conn-bytes", &[]);
    conn_pair(&mut r, "");
    let fds0 = host_fds(&mut r);
    for round in 0..3 {
        let from = r.all().len();
        cb(&mut r, CC, "open", json!([CP, {"send": MB5}, MB5]));
        let o = wait_got(&r, CC, from, 1, 5000, is("opened")).remove(0).1;
        assert!(o["ok"].is_object(), "没拿到连接：{o}");
        let ce = wait_got(&r, CC, from, 1, 5000, is("eof")).remove(0).1;
        let pe = wait_got(&r, CP, from, 1, 5000, is("eof")).remove(0).1;
        r.note(&format!(
            "RESULT 第 {round} 次：拿到连接 {:.1} ms；使用方收完 {} 字节 {:.1} ms，对得上 {}；提供方收完 {} 字节，对得上 {}",
            o["ms"].as_f64().unwrap_or(-1.0),
            ce["n"],
            ce["ms"].as_f64().unwrap_or(-1.0),
            ce["same"],
            pe["n"],
            pe["same"]
        ));
        assert_eq!((ce["n"].as_u64(), ce["same"].as_bool()), (Some(MB5), Some(true)), "使用方收的：{ce}");
        assert_eq!((pe["n"].as_u64(), pe["same"].as_bool()), (Some(MB5), Some(true)), "提供方收的：{pe}");
    }
    let serves: Vec<Value> = got(&r, CP, 0).into_iter().map(|x| x.1).filter(|v| v["t"] == "serve").collect();
    let cgen = r
        .all()
        .iter()
        .rev()
        .find(|l| l.contains(&format!("SPAWNED {CC} ")))
        .and_then(|l| l.split_whitespace().rev().nth(1).map(String::from));
    r.note(&format!("RESULT 提供方收到的 serve：{serves:?}；使用方这一代 {cgen:?}"));
    assert!(
        serves.iter().all(|v| v["conn"] == true && Some(v["from_gen"].to_string()) == cgen),
        "from_gen 不是使用方的代次"
    );
    let fds1 = host_fds(&mut r);
    r.note(&format!("RESULT 核心的描述符：转交前 {fds0}，3 次以后 {fds1}"));
    assert_eq!(fds0, fds1, "核心手里留了描述符");
    // 拿着连接时两边起的子进程：只有 0、1、2
    let from = r.all().len();
    cb(&mut r, CC, "hold", json!([CP, {}]));
    wait_got(&r, CC, from, 1, 3000, is("held"));
    cb(&mut r, CC, "child", json!([]));
    cb(&mut r, CP, "child", json!([]));
    let a = wait_got(&r, CC, from, 1, 3000, is("child")).remove(0).1;
    let b = wait_got(&r, CP, from, 1, 3000, is("child")).remove(0).1;
    r.note(&format!("RESULT 拿着连接时子进程开着的：使用方的 {}，提供方的 {}", a["fds"], b["fds"]));
    assert_eq!((a["fds"].as_str(), b["fds"].as_str()), (Some("[0, 1, 2]"), Some("[0, 1, 2]")));
    let log = host_log(&r);
    let line = log
        .lines()
        .find(|l| l.contains("转交连接：test.cc → test.cp test.conn/open"))
        .unwrap_or("")
        .to_string();
    r.note(&format!("RESULT 日志：{line}"));
    assert!(line.contains("：ok "), "host.log 没记转交成功");
    r.finish();
}

/// 提供方回 `err`：使用方收到那个码；提供方读到结尾；核心的描述符数回到转交前。
#[test]
#[ignore]
fn conn_err() {
    let mut r = new("conn-err", &[]);
    conn_pair(&mut r, "");
    let fds0 = host_fds(&mut r);
    cb(&mut r, CP, "mode", json!(["err"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "open", json!([CP, {}, 0]));
    let o = wait_got(&r, CC, from, 1, 3000, is("opened")).remove(0).1;
    let pe = wait_got(&r, CP, from, 1, 1000, is("eof")).remove(0).1;
    let fds1 = host_fds(&mut r);
    r.note(&format!("RESULT 回 err：使用方 {o}；提供方读到结尾 {pe}；核心描述符 {fds0} → {fds1}"));
    assert_eq!(o["code"], "nope");
    assert_eq!(fds0, fds1);
    // 不拿连接就回 ok：使用方拿到的马上读到结尾
    cb(&mut r, CP, "mode", json!(["notake"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "open", json!([CP, {}, 0]));
    let ce = wait_got(&r, CC, from, 1, 1000, is("eof")).remove(0).1;
    r.note(&format!("RESULT 提供方没拿连接：使用方 {ce}"));
    assert_eq!(ce["n"], 0);
    r.finish();
}

/// 没写 `uses` 的回 `denied`；整条超 8 KiB 回 `too_large`；调核心的 `call` 带 `conn` 回 `bad_args`。都没建套接字。
#[test]
#[ignore]
fn conn_refused() {
    let mut r = new("conn-refused", &[]);
    put(&r, "test.cx", "conncons", "");
    put(&r, "test.raw", "p2p", "");
    conn_pair(&mut r, "");
    enable(&mut r, &["test.cx", "test.raw"]);
    let fds0 = host_fds(&mut r);
    let from = r.all().len();
    cb(&mut r, "test.cx", "open", json!([CP, {}, 0]));
    cb(&mut r, CC, "open", json!([CP, {"pad": "x".repeat(9000)}, 0]));
    cb(
        &mut r,
        "test.raw",
        "send",
        json!([{"t": "call", "id": 77, "cap": "host.plugins", "method": "list", "args": {}, "conn": true}]),
    );
    cb(
        &mut r,
        "test.raw",
        "send",
        json!([{"t": "sub", "id": 78, "cap": "test.conn", "to": CP, "method": "open", "args": {}, "conn": true}]),
    );
    let a = wait_got(&r, "test.cx", from, 1, 3000, is("opened")).remove(0).1;
    let b = wait_got(&r, CC, from, 1, 3000, is("opened")).remove(0).1;
    let c = wait_got(&r, "test.raw", from, 2, 3000, is("reply"));
    let (c, d) = (c[0].1.clone(), c[1].1.clone());
    let fds1 = host_fds(&mut r);
    r.note(&format!(
        "RESULT 没写 uses：{a}；超 8 KiB：{b}；调核心带 conn：{c}；订阅带 conn：{d}；核心描述符 {fds0} → {fds1}"
    ));
    assert_eq!((a["code"].as_str(), b["code"].as_str()), (Some("denied"), Some("too_large")));
    assert_eq!((c["code"].as_str(), d["code"].as_str()), (Some("bad_args"), Some("bad_args")));
    assert!(got(&r, CP, from).iter().all(|x| x.1["t"] != "serve"), "提供方收到了 serve");
    assert_eq!(fds0, fds1);
    r.finish();
}

/// 提供方收下不回，核心先到点（测试入口改成 2 秒）：核心关掉使用方那头、回 `timeout`，提供方读到结尾；名额放了（再发 16 个都回）。
#[test]
#[ignore]
fn conn_noreply() {
    let mut r = new("conn-noreply", &[("FINYARD_TEST_SERVE_MS", "2000")]);
    conn_pair(&mut r, "");
    let fds0 = host_fds(&mut r);
    cb(&mut r, CP, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    let t = wait_got(&r, CC, from, 1, 4000, is("then")).remove(0);
    let pe = wait_got(&r, CP, from, 1, 1000, is("eof")).remove(0);
    r.note(&format!("RESULT 不回：使用方 {}；提供方读到结尾晚了 {:.0} ms", t.1, pe.0 - t.0));
    assert_eq!(t.1["code"], "timeout");
    assert!((pe.0 - t.0).abs() < 1000.0);
    let from = r.all().len();
    cb(&mut r, CC, "calls", json!([CP, 16]));
    let v = wait_got(&r, CC, from, 16, 3000, is("plain"));
    assert!(v.iter().all(|x| x.1["ok"] == true), "名额没放：{v:?}");
    let fds1 = host_fds(&mut r);
    r.note(&format!("RESULT 之后 16 个调用都回了；核心描述符 {fds0} → {fds1}"));
    assert_eq!(fds0, fds1);
    r.finish();
}

/// 使用方的小库丢了通道上来的回包（测试钩子）：提供方 1 秒内读到结尾；使用方等到超时；名额放了。
#[test]
#[ignore]
fn conn_lost_reply() {
    let mut r = new("conn-lost-reply", &[]);
    conn_pair(&mut r, "\", \"dropreply");
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    let s = wait_got(&r, CP, from, 1, 3000, is("serve")).remove(0);
    let pe = wait_got(&r, CP, from, 1, 1500, is("eof")).remove(0);
    let t = wait_got(&r, CC, from, 1, 12000, is("then")).remove(0);
    r.note(&format!(
        "RESULT 回包丢了：提供方 {:.0} ms 后读到结尾；使用方 {:.0} ms 后 {}",
        pe.0 - s.0,
        t.0 - s.0,
        t.1
    ));
    assert!(pe.0 - s.0 < 1000.0);
    assert_eq!(t.1["code"], "local:Timeout");
    let from = r.all().len();
    cb(&mut r, CC, "calls", json!([CP, 16]));
    let v = wait_got(&r, CC, from, 16, 3000, is("plain"));
    assert!(v.iter().all(|x| x.1["ok"] == true), "名额没放：{v:?}");
    r.finish();
}

/// 回包递不过去（测试入口当成使用方的通道满了）：使用方经标准输出收到 `slow`；提供方读到结尾；核心不留描述符。
#[test]
#[ignore]
fn conn_reply_fail() {
    let mut r = new("conn-reply-fail", &[("FINYARD_TEST_DELIVER_FAIL", "1")]);
    conn_pair(&mut r, "");
    let fds0 = host_fds(&mut r);
    let from = r.all().len();
    cb(&mut r, CC, "open", json!([CP, {}, 0]));
    let o = wait_got(&r, CC, from, 1, 3000, is("opened")).remove(0).1;
    let pe = wait_got(&r, CP, from, 1, 1000, is("eof")).remove(0).1;
    let fds1 = host_fds(&mut r);
    r.note(&format!("RESULT 递不过去：使用方 {o}；提供方 {pe}；核心描述符 {fds0} → {fds1}"));
    assert_eq!(o["code"], "slow");
    assert!(o["ms"].as_f64().unwrap_or(1e9) < 1000.0, "使用方等久了：{o}");
    assert_eq!(fds0, fds1);
    r.finish();
}

/// 一边没了，四种：使用方在等时被杀、提供方在回之前被杀、交付以后杀使用方、交付以后杀提供方。
#[test]
#[ignore]
fn conn_gone() {
    let mut r = new("conn-gone", &[]);
    conn_pair(&mut r, "");
    let fds0 = host_fds(&mut r);
    // 1. 使用方在等的时候被杀：提供方 1 秒内读到结尾；之后它回的 ok 被丢掉
    cb(&mut r, CP, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    let s = wait_got(&r, CP, from, 1, 3000, is("serve")).remove(0).1;
    let k = r.all().len();
    sig(r.pid_of(CC), libc::SIGKILL);
    let t = mono_ms();
    let pe = wait_got(&r, CP, from, 1, 1500, is("eof")).remove(0);
    r.note(&format!("RESULT 使用方在等时被杀：提供方 {:.0} ms 后读到结尾", pe.0 - t));
    assert!(pe.0 - t < 1000.0);
    cb(&mut r, CP, "answer", json!([s["id"]]));
    wait_got(&r, CP, from, 1, 3000, is("answered"));
    // 重起的那一代握完手才发 peer up（不认 running 那一行：被杀的那一代也打过）
    wait_got(&r, CC, k, 1, 8000, |v| v["t"] == "peer" && v["state"] == "up");
    // 2. 提供方在回之前被杀：使用方收到 down
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    wait_got(&r, CP, from, 1, 3000, is("serve"));
    sig(r.pid_of(CP), libc::SIGKILL);
    let t = wait_got(&r, CC, from, 1, 3000, is("then")).remove(0).1;
    r.note(&format!("RESULT 提供方回之前被杀：使用方 {t}"));
    assert_eq!(t["code"], "down");
    wait_got(&r, CC, from, 1, 8000, |v| v["t"] == "peer" && v["state"] == "up");
    // 3. 交付以后杀使用方：提供方 1 秒内读到结尾
    let from = r.all().len();
    cb(&mut r, CC, "hold", json!([CP, {}]));
    wait_got(&r, CC, from, 1, 3000, is("held"));
    let k = r.all().len();
    sig(r.pid_of(CC), libc::SIGKILL);
    let t = mono_ms();
    let pe = wait_got(&r, CP, from, 1, 1500, is("eof")).remove(0);
    r.note(&format!("RESULT 交付以后杀使用方：提供方 {:.0} ms 后读到结尾", pe.0 - t));
    assert!(pe.0 - t < 1000.0);
    wait_got(&r, CC, k, 1, 8000, |v| v["t"] == "peer" && v["state"] == "up");
    // 4. 交付以后杀提供方：使用方 1 秒内读到结尾，另外收到 peer down
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    wait_got(&r, CC, from, 1, 3000, is("then"));
    sig(r.pid_of(CP), libc::SIGKILL);
    let t = mono_ms();
    let ce = wait_got(&r, CC, from, 1, 1500, is("eof")).remove(0);
    let pd = wait_got(&r, CC, from, 1, 3000, |v| v["t"] == "peer" && v["state"] == "down").remove(0);
    r.note(&format!(
        "RESULT 交付以后杀提供方：使用方 {:.0} ms 后读到结尾，{:.0} ms 后 peer down",
        ce.0 - t,
        pd.0 - t
    ));
    assert!(ce.0 - t < 1000.0);
    wait_got(&r, CC, from, 1, 8000, |v| v["t"] == "peer" && v["state"] == "up");
    let fds1 = host_fds_back(&mut r, fds0, 5000);
    r.note(&format!("RESULT 核心描述符 {fds0} → {fds1}（等上一代收尾，最多 5 秒）"));
    assert_eq!(fds0, fds1);
    r.finish();
}

/// 提供方收下不回，小库先到点（10 秒；核心改成 12 秒）：使用方先收到小库自己的超时；核心到点时提供方才读到结尾；名额放了。
#[test]
#[ignore]
fn conn_noreply_sdk_first() {
    let mut r = new("conn-noreply-sdk", &[("FINYARD_TEST_SERVE_MS", "12000")]);
    conn_pair(&mut r, "");
    cb(&mut r, CP, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    let s = wait_got(&r, CP, from, 1, 3000, is("serve")).remove(0);
    let t = wait_got(&r, CC, from, 1, 12000, is("then")).remove(0);
    let pe = wait_got(&r, CP, from, 1, 4000, is("eof")).remove(0);
    r.note(&format!(
        "RESULT 小库先到点：使用方 {:.0} ms 后 {}；提供方 {:.0} ms 后读到结尾",
        t.0 - s.0,
        t.1,
        pe.0 - s.0
    ));
    assert_eq!(t.1["code"], "local:Timeout");
    assert!(pe.0 - s.0 > 11000.0, "提供方早于核心到点就读到结尾了");
    let from = r.all().len();
    cb(&mut r, CC, "calls", json!([CP, 16]));
    let v = wait_got(&r, CC, from, 16, 3000, is("plain"));
    assert!(v.iter().all(|x| x.1["ok"] == true), "名额没放：{v:?}");
    r.finish();
}

/// 名额顶满：一个使用方 16 个在等，第 17 个回 `busy`；4 个使用方各 16 个顶满提供方的 64 个，第 5 个的回 `busy`。
/// 核心到点（2 秒）以后都放了：再要收得下。
#[test]
#[ignore]
fn conn_quota() {
    let mut r = new("conn-quota", &[("FINYARD_TEST_SERVE_MS", "2000")]);
    put(&r, CP, "connprov", "provides = [\"test.conn\"]");
    let cs = ["test.c1", "test.c2", "test.c3", "test.c4", "test.c5"];
    for c in cs {
        put(&r, c, "conncons", "uses = [\"test.conn\"]");
    }
    let mut ids = vec![CP];
    ids.extend(cs);
    enable(&mut r, &ids);
    for c in cs {
        wait_got(&r, c, 0, 1, 5000, |v| v["t"] == "peer" && v["state"] == "up");
    }
    cb(&mut r, CP, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    for _ in 0..17 {
        cb(&mut r, "test.c1", "then", json!([CP, {}]));
    }
    let busy = wait_got(&r, "test.c1", from, 1, 1500, is("then")).remove(0);
    r.note(&format!("RESULT 一个使用方第 17 个：{}", busy.1));
    assert_eq!(busy.1["code"], "busy");
    // 2 秒到点，16 个都回了 timeout；再来 4 个各 16 个顶满提供方
    wait_got(&r, "test.c1", from, 17, 5000, is("then"));
    let from = r.all().len();
    for c in &cs[..4] {
        for _ in 0..16 {
            cb(&mut r, c, "then", json!([CP, {}]));
        }
    }
    wait_got(&r, CP, from, 64, 5000, is("serve"));
    cb(&mut r, "test.c5", "then", json!([CP, {}]));
    let b = wait_got(&r, "test.c5", from, 1, 1500, is("then")).remove(0).1;
    r.note(&format!("RESULT 提供方 64 个没回时再来一个：{b}"));
    assert_eq!(b["code"], "busy");
    // 都到点以后：再要一个，提供方收到、回了
    for c in &cs[..4] {
        wait_got(&r, c, from, 16, 5000, is("then"));
    }
    cb(&mut r, CP, "mode", json!(["ok"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, "test.c5", "then", json!([CP, {}]));
    let ok = wait_got(&r, "test.c5", from, 1, 3000, is("then")).remove(0).1;
    r.note(&format!("RESULT 都到点以后再要：{ok}"));
    assert!(ok["ok"].is_object(), "名额没放：{ok}");
    r.finish();
}

/// 提供方的小库真丢了 `serve`（测试钩子，走收进队列满了那条路）：小库撤了那个号；核心到点回 `timeout`；核心不留描述符。
#[test]
#[ignore]
fn conn_lost_serve() {
    let mut r = new("conn-lost-serve", &[("FINYARD_TEST_SERVE_MS", "2000")]);
    put(&r, CP, "connprov\", \"dropserve", "provides = [\"test.conn\"]");
    put(&r, CC, "conncons", "uses = [\"test.conn\"]");
    enable(&mut r, &[CP, CC]);
    wait_got(&r, CC, 0, 1, 3000, |v| v["t"] == "peer" && v["state"] == "up");
    let fds0 = host_fds(&mut r);
    let from = r.all().len();
    cb(&mut r, CC, "then", json!([CP, {}]));
    let t = wait_got(&r, CC, from, 1, 4000, is("then")).remove(0).1;
    cb(&mut r, CP, "serving", json!([1]));
    let sv = wait_got(&r, CP, from, 1, 3000, is("serving")).remove(0).1;
    let fds1 = host_fds(&mut r);
    r.note(&format!(
        "RESULT 提供方丢了 serve：使用方 {t}；提供方的小库还记着这个号吗 {sv}；核心描述符 {fds0} → {fds1}"
    ));
    assert_eq!(t["code"], "timeout");
    assert!(got(&r, CP, from).iter().all(|x| x.1["t"] != "serve"), "丢了的 serve 交给了处理函数");
    assert_eq!(sv["on"], false, "小库没撤这个号");
    assert!(
        r.file(&format!("logs/plugins/{CP}.log")).contains("收进队列满了，通道上丢掉一条"),
        "钩子没走到丢的那条路"
    );
    assert_eq!(fds0, fds1);
    r.finish();
}

/// 不丢、只迟到的成功回包：使用方的同步调用 1 秒先超时；提供方之后回 `ok`，核心照样递过去，
/// 小库没人要就关掉，提供方读到结尾。
#[test]
#[ignore]
fn conn_late_reply() {
    let mut r = new("conn-late-reply", &[]);
    conn_pair(&mut r, "");
    cb(&mut r, CP, "mode", json!(["none"]));
    std::thread::sleep(Duration::from_millis(200));
    let from = r.all().len();
    cb(&mut r, CC, "late", json!([CP, 1000]));
    let s = wait_got(&r, CP, from, 1, 3000, is("serve")).remove(0).1;
    let t = wait_got(&r, CC, from, 1, 3000, is("late")).remove(0).1;
    cb(&mut r, CP, "answer", json!([s["id"]]));
    let a = mono_ms();
    let pe = wait_got(&r, CP, from, 1, 2000, is("eof")).remove(0);
    let log = host_log(&r);
    r.note(&format!("RESULT 迟到的回包：使用方先 {t}；提供方回了以后 {:.0} ms 读到结尾", pe.0 - a));
    assert_eq!(t["code"], "local:Timeout");
    assert!(pe.0 - a < 1000.0);
    assert!(log.contains("转交连接：test.cc → test.cp test.conn/open call：ok"), "核心没把迟到的回包递过去");
    r.finish();
}
