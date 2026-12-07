//! Claude Code 插件回归测试（第二组）：使用模拟 `claude` 覆盖额外边界条件与状态恢复。
//! 全用假 claude。跑法：nice -n 10 cargo test --offline -p finyard-claude --test review2
mod common;
use common::*;
use finyard_core::reap::{self, Look};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn notes(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "note")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

fn base(name: &str) -> PathBuf {
    let d = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fyc-r2-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 一个假的登录 shell：最后一个参数是要跑的命令，`body` 里 `$last` 是那条命令。
fn fake_shell(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("login.sh");
    std::fs::write(&p, format!("#!/bin/sh\nfor a; do last=$a; done\n{body}\n")).unwrap();
    std::process::Command::new("/bin/chmod").arg("755").arg(&p).status().unwrap();
    p
}

fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as u64
}

/// r2 q2 第 1 条 = q3 第 4 条：连着两轮写盘失败，补写以后每一行结账都带着它自己的基数（基数 = 那一行的累计花费）。
#[test]
fn bills_keep_own_base() {
    use std::os::unix::fs::PermissionsExt;
    let h = H::new("r2bills", quick(), &[]);
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let led = h.dir.join(format!("data/convs/{c}.jsonl"));
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o444)).unwrap();
    h.send(&c, "two");
    h.wait_turns(&c, 2, 5000);
    h.wait_log("的底账失败", 2000);
    h.send(&c, "three");
    h.wait_turns(&c, 3, 5000);
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o644)).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&led).unwrap().contains("echo: three") {
        assert!(Instant::now() < end, "5 秒没补上");
        std::thread::sleep(Duration::from_millis(50));
    }
    let text = std::fs::read_to_string(&led).unwrap();
    let mut bills = 0;
    for l in text.lines() {
        let v: Value = serde_json::from_str(l).unwrap();
        if v["item"]["kind"] != "turn_end" {
            continue;
        }
        bills += 1;
        let b = v["meta"]["bases"].as_object().unwrap_or_else(|| panic!("结账行没带基数：{l}"));
        let base = b.values().next().unwrap().as_f64().unwrap();
        let total = v["item"]["total_usd"].as_f64().unwrap();
        assert!((base - total).abs() < 1e-9, "这一行的基数是别的轮的：{l}");
    }
    assert_eq!(bills, 3);
}

/// r2 q2 第 2 条：claude 起来了、回 initialize 之前就退了：首句放回排队（原来的号），不丢，也不记成你的话。
#[test]
fn exit_before_init_keeps_first() {
    let h = H::new("r2early", quick(), &["--fake-init", "exit"]);
    let r = h.ok("start", json!({"cwd": h.cwd, "text": "first"}));
    let c = r["conv"].as_str().unwrap().to_string();
    assert_eq!(r["qid"], 1);
    let s = h.wait_state(&c, "broken", 5000);
    assert_eq!(s["queued"], json!([{"qid": 1, "preview": "first"}]), "{s}");
    assert!(!h.items(&c).iter().any(|i| i["kind"] == "user"), "没发出去的不记成你的话");
    assert_eq!(h.log_lines("启动 claude：").len(), 1, "不自己一直重起");
}

/// 另外一件（r2 q4 第 7 条）：start 的回包带 qid：排进去的是它的号，插件自己处理掉的命令是 null。
#[test]
fn start_returns_qid() {
    let h = H::new("r2qid", quick(), &[]);
    let r = h.ok("start", json!({"cwd": h.cwd, "text": "hi"}));
    assert_eq!(r["qid"], 1, "{r}");
    let r = h.ok("start", json!({"cwd": h.cwd, "text": "/help"}));
    assert!(r["qid"].is_null(), "{r}");
    assert!(r["conv"].is_string());
}

/// r2 q2 第 3 条（前一半）：读存盘时排着的 send，轮到时已经等过了时限：不做，回 broken；list 照常。
#[test]
fn stale_call_refused() {
    let mut h = H::new("r2stale", quick(), &[]);
    h.keep = true;
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let dir = h.dir.clone();
    drop(h);
    let mut t = quick();
    t.load_delay = Duration::from_millis(1000);
    t.stale_call = Duration::from_millis(500);
    let mut h = H::open(dir, t, &[]);
    let e = h.call("send", json!({"conv": c, "text": "two"})).unwrap_err();
    assert_eq!(e.code, "broken", "{e:?}");
    assert!(e.text.contains("等太久没做"), "{e:?}");
    h.ok("list", json!({}));
    h.send(&c, "three");
    h.wait_turns(&c, 2, 5000);
    assert_eq!(h.sent_texts(), ["one", "three"], "等太久的那句没发");
    h.keep = false;
}

/// r2 q2 第 3 条（后一半）：读存盘读到一半收到 bye：两本底账之间就停下，不等全读完；索引不被没读完的盖掉。
#[test]
fn bye_during_slow_load() {
    let mut h = H::new("r2byeload", quick(), &[]);
    h.keep = true;
    for k in 0..3 {
        let c = h.start(&format!("c{k}"));
        h.wait_turns(&c, 1, 5000);
    }
    let dir = h.dir.clone();
    assert!(h.shutdown());
    drop(h);
    let mut t = quick();
    t.load_delay = Duration::from_millis(600);
    let mut h = H::open(dir.clone(), t, &[]);
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    assert!(h.shutdown(), "bye 回了");
    let ms = t0.elapsed().as_millis();
    eprintln!("读存盘时 bye 用了 {ms} ms");
    assert!(ms < 1000, "读两本底账之间就看 bye：{ms} ms");
    assert!(h.log_lines("收到 bye，没读完").len() == 1);
    let idx: Value = serde_json::from_slice(&std::fs::read(dir.join("data/convs.json")).unwrap()).unwrap();
    assert_eq!(idx["convs"].as_object().unwrap().len(), 3, "索引没被盖掉");
    h.keep = false;
}

/// r2 q2 第 4 条：启动中、还没有模型列表时换成列表里没有的模型：起来以后按列表查，不发、不记，下次启动不带它。
#[test]
fn pending_model_checked() {
    let mut h = H::new("r2model", quick(), &["--fake-init-delay-ms", "400"]);
    h.keep = true;
    let c = h.start("hi");
    h.ok("set_model", json!({"conv": c, "model": "bogus"}));
    let items = h.wait_turns(&c, 1, 5000);
    assert!(notes(&items).iter().any(|n| n == "换模型没成：模型列表里没有 bogus"), "{:?}", notes(&items));
    assert!(!h.fake_log().contains(r#""subtype":"set_model""#), "没发给 claude");
    let dir = h.dir.clone();
    drop(h);
    let mut h = H::open(dir, quick(), &[]);
    h.send(&c, "again");
    h.wait_turns(&c, 2, 5000);
    let argv: Vec<String> = h.fake_log().lines().filter(|l| l.starts_with("ARGV")).map(str::to_string).collect();
    assert_eq!(argv.len(), 2);
    assert!(argv.iter().all(|l| !l.contains("bogus")), "{argv:?}");
    h.keep = false;
}

/// r2 q2 第 5 条：选择题的题目很大：整个回包装不下，回 too_long，卡片留着。
#[test]
fn answer_reply_too_big() {
    let h = H::new("r2bigans", quick(), &[]);
    let c = h.start("fake:ask 1 huge");
    let card = h.wait_item(&c, 10_000, |i| i["kind"] == "choice");
    let req = card["req"].as_str().unwrap();
    let e = h.call("answer", json!({"conv": c, "req": req, "answers": [{"pick": [0]}]})).unwrap_err();
    assert_eq!(e.code, "too_long", "{e:?}");
    let s = h.summary(&c);
    assert_eq!(s["state"], "waiting", "卡片留着：{s}");
    assert!(h.log_lines("不读输入").is_empty(), "claude 没被当成不读输入停掉");
}

/// r2 q2 第 7 条 = q3 第 1 条：登录 shell 打完两个记号、还没退时收到 bye：马上收掉，不等满时限。
#[test]
fn bye_after_path_marks() {
    let since = now_us();
    let b = base("marks");
    let pf = b.join("pid");
    let sh = fake_shell(&b, &format!("eval \"$last\"\nsleep 30 &\necho $! > {}\nwait", pf.display()));
    let mut t = quick();
    t.path_wait = Duration::from_secs(30);
    let mut h = H::custom("r2marks", t, fake(), Some(sh), &[]);
    let end = Instant::now() + Duration::from_secs(5);
    let pid: i32 = loop {
        if let Some(p) = std::fs::read_to_string(&pf).ok().and_then(|s| s.trim().parse().ok()) {
            break p;
        }
        assert!(Instant::now() < end, "假登录 shell 没起来");
        std::thread::sleep(Duration::from_millis(20));
    };
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    let ok = h.shutdown();
    let ms = t0.elapsed().as_millis();
    let gone = !alive(pid);
    if let Look::Found(id) = reap::look(pid)
        && id.start_us >= since
        && alive(pid)
    {
        reap::sig(pid, libc::SIGKILL);
    }
    eprintln!("打完记号以后 bye 用了 {ms} ms");
    assert!(ok && ms < 3000, "{ms} ms");
    assert!(gone, "shell 起的 sleep 一起收了");
    let _ = std::fs::remove_dir_all(&b);
}
