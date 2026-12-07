//! Claude Code 插件回归测试（第一组）：使用模拟 `claude` 覆盖边界条件与并发场景。
//! 每项开头写守着哪份第几条。跑法：nice -n 10 cargo test --offline -p finyard-claude --test review
mod common;
use common::*;
use finyard_claude::items::ITEM_MAX;
use finyard_core::reap::{self, Look};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn texts(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "text")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

fn notes(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "note")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

/// 写一个假的登录 shell：最后一个参数是要跑的命令。`body` 里 `$last` 是那条命令。
fn fake_shell(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("login.sh");
    std::fs::write(&p, format!("#!/bin/sh\nfor a; do last=$a; done\n{body}\n")).unwrap();
    std::process::Command::new("/bin/chmod").arg("755").arg(&p).status().unwrap();
    p
}

/// 文件里记的进程号（一行一个）。
fn pids_in(p: &Path) -> Vec<i32> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// 测试自己起的进程收尾：起来时间晚于 `since` 才杀（核对身份）。
fn kill_mine(pids: &[i32], since_us: u64) {
    for &p in pids {
        if let Look::Found(id) = reap::look(p)
            && id.start_us >= since_us
            && alive(p)
        {
            eprintln!("!! 收尾时 {p} 还在，杀掉");
            reap::sig(p, libc::SIGKILL);
        }
    }
}

fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as u64
}

/// p2 第 1 条：等登录 shell 的 PATH 不卡住管对话的线程。start 马上回，摘要 starting；这期间 list、打断照常；
/// 问完以后才起 claude，用的是登录 shell 的 PATH。打断了的那个不再起。
#[test]
fn path_wait_does_not_block() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fyc-pathwait-sh-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let sh = fake_shell(&base, "sleep 2\nPATH=/fyc-login-path:$PATH\neval \"$last\"");
    let mut t = quick();
    t.path_wait = Duration::from_secs(10);
    let h = H::custom("pathwait", t, fake(), Some(sh), &[]);
    let t0 = Instant::now();
    let a = h.start("first");
    let b = h.start("second");
    assert!(t0.elapsed() < Duration::from_millis(1000), "start 不等 PATH：{:?}", t0.elapsed());
    assert_eq!(h.summary(&a)["state"], "starting");
    let t1 = Instant::now();
    h.ok("list", json!({}));
    h.ok("interrupt", json!({"conv": a}));
    assert!(t1.elapsed() < Duration::from_millis(300), "等 PATH 时照常回话：{:?}", t1.elapsed());
    let ia = h.items(&a);
    assert_eq!(ia.iter().map(|i| i["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "turn_end"]);
    assert_eq!(ia[1]["result"], "interrupted");
    let ib = h.wait_turns(&b, 1, 10_000);
    assert!(t0.elapsed() >= Duration::from_millis(1900), "第一次起 claude 等登录 shell 问完");
    assert_eq!(texts(&ib), ["echo: second"]);
    assert_eq!(h.log_lines("启动 claude：").len(), 1, "打断了的那个不起");
    let path = h.fake_log().lines().find_map(|l| l.strip_prefix("PATH ").map(str::to_string)).unwrap();
    assert!(path.starts_with("/fyc-login-path:"), "{path}");
    drop(h);
    let _ = std::fs::remove_dir_all(&base);
}

/// p3 第 6 条：登录 shell 还在问时收到 bye，收掉它（和它起的）才回 bye。
#[test]
fn bye_reaps_login_shell() {
    let since = now_us();
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fyc-byesh-sh-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let pf = base.join("pids");
    let sh = fake_shell(&base, &format!("echo $$ > {0}\nsleep 30 &\necho $! >> {0}\nwait", pf.display()));
    let mut t = quick();
    t.path_wait = Duration::from_secs(30);
    let mut h = H::custom("byesh", t, fake(), Some(sh), &[]);
    h.start("x");
    let end = Instant::now() + Duration::from_secs(5);
    while pids_in(&pf).len() < 2 {
        assert!(Instant::now() < end, "假登录 shell 没起来");
        std::thread::sleep(Duration::from_millis(20));
    }
    let pids = pids_in(&pf);
    assert!(pids.iter().all(|&p| alive(p)));
    let t0 = Instant::now();
    assert!(h.shutdown(), "bye 回了");
    let ms = t0.elapsed().as_millis();
    let gone = pids.iter().all(|&p| !alive(p));
    kill_mine(&pids, since);
    assert!(gone, "bye 回之前登录 shell 和它起的 sleep 都收了");
    eprintln!("bye 用了 {ms} ms，登录 shell 一起收掉");
    assert!(ms < 3000);
    let _ = std::fs::remove_dir_all(&base);
}

/// p2 第 18 条、p3 第 12 条：登录 shell 起了个后台命令拿着标准输出、自己退了：照样拿到 PATH，不一直等；后台命令收掉。
#[test]
fn login_shell_bg_holding_stdout() {
    let since = now_us();
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-shbg-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let pf = base.join("pids");
    let sh = fake_shell(&base, &format!("sleep 30 &\necho $! > {}\neval \"$last\"", pf.display()));
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = sh.clone();
    std::thread::spawn(move || {
        let t = Instant::now();
        let p = finyard_claude::proc::login_path_with(&s2, Duration::from_secs(5), &Default::default());
        let _ = tx.send((p, t.elapsed()));
    });
    let r = rx.recv_timeout(Duration::from_secs(8));
    let pids = pids_in(&pf);
    let gone = pids.iter().all(|&p| !alive(p));
    kill_mine(&pids, since);
    let (p, took) = r.expect("8 秒没回：在等后台命令关管道");
    assert!(p.is_some_and(|p| p.contains("/usr/bin")));
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert!(!pids.is_empty() && gone, "后台命令收掉了：{pids:?}");
    // 输出很多也只留有限的：1 MiB 以上的启动输出照样认出记号
    let sh2 = fake_shell(&base, "head -c 3000000 /dev/zero | tr '\\0' x\neval \"$last\"");
    let p = finyard_claude::proc::login_path_with(&sh2, Duration::from_secs(5), &Default::default());
    assert!(p.is_some_and(|p| p.contains("/usr/bin")));
    let _ = std::fs::remove_dir_all(&base);
}

/// p2 第 2 条：还没有 claude.json（命令表是空的）时首句是 `/settings`：起来以后按这个进程的命令表认出是 /config，不发。
#[test]
fn slash_alias_before_commands_known() {
    let h = H::new("alias", quick(), &[]);
    let c = h.start("/settings");
    h.wait_item(&c, 5000, |i| i["kind"] == "note" && i["what"] == "blocked");
    h.wait_state(&c, "idle", 3000);
    h.send(&c, "hi");
    h.wait_turns(&c, 1, 5000);
    assert_eq!(h.sent_texts(), ["hi"], "/settings 没发给 claude");
    // /checkup 是 doctor 的别名，现在命令表有了，当场拦
    h.send(&c, "/checkup");
    assert_eq!(h.sent_texts(), ["hi"]);
}

/// p2 第 3 条、p3 第 10 条：新对话起不来时首句不丢，排在队里（原来的号），下次 send 先发它。
/// send 直接起不来时回 broken，这一句不留（调用方手里有）。
#[test]
fn start_failure_keeps_first_sentence() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("fyc-later-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let bin = base.join("claude-later");
    let _ = std::fs::remove_file(&bin);
    let h = H::custom("startfail", quick(), bin.clone(), None, &[]);
    let c = h.start("first");
    let s = h.summary(&c);
    assert_eq!(s["state"], "broken", "{s}");
    assert_eq!(s["queued"], json!([{"qid": 1, "preview": "first"}]), "{s}");
    // 排着的撤掉以后直接 send：起不来回 broken，不留
    h.ok("unqueue", json!({"conv": c, "qid": 1}));
    let e = h.call("send", json!({"conv": c, "text": "lost?"})).unwrap_err();
    assert_eq!(e.code, "broken");
    assert_eq!(h.summary(&c)["queued"], json!([]));
    // 另一个对话：首句排着，装好 claude 以后再说一句，先发首句
    let d = h.start("one");
    assert_eq!(h.summary(&d)["queued"][0]["preview"], "one");
    std::os::unix::fs::symlink(fake(), &bin).unwrap();
    h.send(&d, "two");
    let items = h.wait_turns(&d, 2, 10_000);
    assert_eq!(texts(&items), ["echo: one", "echo: two"]);
    assert_eq!(h.sent_texts(), ["one", "two"]);
    drop(h);
    let _ = std::fs::remove_dir_all(&base);
}

/// p2 第 5 条：选择题的序号不许重复、单选只许一个、只认给人看过的；不对的不撤卡片。
#[test]
fn pick_limits() {
    let h = H::new("picks", quick(), &[]);
    let c = h.start("fake:ask 2");
    let card = h.wait_item(&c, 5000, |i| i["kind"] == "choice");
    let req = card["req"].as_str().unwrap();
    let bad = [
        json!([{"pick": [0, 1]}, {"pick": [0]}]),       // 第 0 题单选，选了两个
        json!([{"pick": [0]}, {"pick": [1, 1, 1, 1]}]), // 重复
        json!([{"pick": [0]}, {"pick": [6]}]),          // 越界
        json!([{"pick": [0]}, {"pick": [0]}, {"pick": [0]}]),
    ];
    for a in bad {
        let e = h.call("answer", json!({"conv": c, "req": req, "answers": a})).unwrap_err();
        assert_eq!(e.code, "bad_args", "{a}");
    }
    h.ok("answer", json!({"conv": c, "req": req, "answers": [{"pick": [2]}, {"pick": [0, 2]}]}));
    let items = h.wait_turns(&c, 1, 5000);
    assert!(texts(&items).last().unwrap().contains(r#""第 1 题？":"opt10, opt12""#), "{:?}", texts(&items));
}

/// p2 第 6 条、p3 第 8 条：claude 给的 request_id、工具的 id 和 name 是 200 KiB：编号超长的不认，名字截短；
/// 没有一个条目超过 128 KiB，history 照常翻。
#[test]
fn long_ids_capped() {
    let h = H::new("longid", quick(), &[]);
    let c = h.start("fake:longid 200");
    let items = h.wait_turns(&c, 1, 10_000);
    for it in &items {
        assert!(serde_json::to_string(it).unwrap().len() <= ITEM_MAX, "条目 {} 超了", it["n"]);
    }
    assert!(!items.iter().any(|i| i["kind"] == "permit" || i["kind"] == "tool"), "编号超长的不记");
    assert_eq!(texts(&items).last().unwrap(), "long ids sent");
    assert!(!h.log_lines("超过 256 字节").is_empty());
}

/// p2 第 7 条、p3 第 1 条：底账写不进去时，待写的留着，能写了以后补上；重起后都在。
#[test]
fn save_failure_kept_and_retried() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = H::new("savefail", quick(), &[]);
    h.keep = true;
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let led = h.dir.join(format!("data/convs/{c}.jsonl"));
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o444)).unwrap();
    h.send(&c, "two");
    h.wait_turns(&c, 2, 5000);
    h.wait_log("的底账失败", 2000);
    assert!(notes(&h.items(&c)).iter().any(|n| n.starts_with("存不进磁盘")));
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o644)).unwrap();
    // 每秒一次的 tick 会再写
    let end = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&led).unwrap().contains("echo: two") {
        assert!(Instant::now() < end, "5 秒没补上");
        std::thread::sleep(Duration::from_millis(50));
    }
    let before = h.items(&c);
    let dir = h.dir.clone();
    drop(h);
    let mut h2 = H::open(dir.clone(), quick(), &[]);
    let after = h2.items(&c);
    let strip = |v: &[Value]| v.iter().map(|i| (i["n"].clone(), i["kind"].clone(), i["text"].clone())).collect::<Vec<_>>();
    assert_eq!(strip(&after), strip(&before), "重起后和写失败之前、之后内存里的一样");
    let te: Vec<&Value> = after.iter().filter(|i| i["kind"] == "turn_end").collect();
    assert_eq!(te.len(), 2);
    let text = std::fs::read_to_string(&led).unwrap();
    assert!(text.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()), "每一行都读得出");
    h2.keep = false;
}

/// p2 第 8 条、p3 第 2 条：底账暂时读不了：回 broken，不当成空对话、不追加；能读了以后照常，原来的条目没被盖掉。
#[test]
fn ledger_read_failure_is_not_empty() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = H::new("readfail", quick(), &[]);
    h.keep = true;
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let dir = h.dir.clone();
    drop(h);
    let led = dir.join(format!("data/convs/{c}.jsonl"));
    let size = std::fs::metadata(&led).unwrap().len();
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o200)).unwrap();
    let mut h = H::open(dir, quick(), &[]);
    assert_eq!(h.summary(&c)["conv"], c.as_str(), "索引里有，列表里照样有");
    let e = h.call("send", json!({"conv": c, "text": "two"})).unwrap_err();
    assert_eq!(e.code, "broken", "{e:?}");
    assert_eq!(h.call("history", json!({"conv": c})).unwrap_err().code, "broken");
    assert_eq!(std::fs::metadata(&led).unwrap().len(), size, "没往底账追加");
    std::fs::set_permissions(&led, std::fs::Permissions::from_mode(0o644)).unwrap();
    let items = h.items(&c);
    assert_eq!((items[0]["kind"].as_str(), items[0]["text"].as_str()), (Some("user"), Some("one")));
    h.keep = false;
}

/// p2 第 10 条、p3 第 15 条：claude 关了标准输入但人不退、标准输出也开着：下一句写不进去，马上停掉它、这一轮记 error，不一直「在忙」。
#[test]
fn write_failure_stops() {
    let h = H::new("closein", quick(), &[]);
    let c = h.start("fake:closein");
    h.wait_turns(&c, 1, 5000);
    let pid = h.claude_pid(1);
    h.send(&c, "after");
    let items = h.wait_turns(&c, 2, 5000);
    assert!(notes(&items).iter().any(|n| n == "写不进 Claude 的输入，结束了"), "{:?}", notes(&items));
    assert_eq!(items.iter().rfind(|i| i["kind"] == "turn_end").unwrap()["result"], "error");
    wait_gone(&[pid], 5000);
    h.wait_state(&c, "off", 3000);
}

/// p2 第 11 条：claude 先退了、它的最后一个 result 后到：排着的话不交给退了的进程，等收完了起新的再发。
#[test]
fn exited_then_late_result() {
    let h = H::new("late", quick(), &[]);
    let c = h.start("fake:lateresult");
    h.wait_item(&c, 5000, |i| i["kind"] == "text" && i["text"] == "late");
    let r = h.send(&c, "second");
    assert_eq!(r["queued"], true);
    let items = h.wait_turns(&c, 2, 10_000);
    let te: Vec<&str> = items
        .iter()
        .filter(|i| i["kind"] == "turn_end")
        .map(|i| i["result"].as_str().unwrap())
        .collect();
    assert_eq!(te, ["ok", "ok"], "{items:?}");
    assert_eq!(texts(&items), ["late", "echo: second"]);
    assert_eq!(h.log_lines("启动 claude：").len(), 2, "第二句由新起的 claude 回");
}

/// p2 第 12 条：启动不成放回排队时用原来的号，拿原来的号撤得回。
#[test]
fn qid_kept_on_requeue() {
    let mut t = quick();
    t.init_wait = Duration::from_millis(500);
    let h = H::new("qid", t, &["--fake-init", "none"]);
    let c = h.start("first");
    assert_eq!(h.send(&c, "two")["qid"], 2);
    h.wait_log("秒没回 initialize", 3000);
    h.wait_state(&c, "off", 5000);
    let q: Vec<u64> = h.summary(&c)["queued"].as_array().unwrap().iter().map(|q| q["qid"].as_u64().unwrap()).collect();
    assert_eq!(q, [1, 2]);
    h.ok("unqueue", json!({"conv": c, "qid": 1}));
    assert_eq!(h.summary(&c)["queued"], json!([{"qid": 2, "preview": "two"}]));
}

/// p2 第 13 条：还在 initialize 时换模型：起来以后先发 set_model，再发话。
#[test]
fn set_model_while_starting() {
    let h = H::new("modelstart", quick(), &["--fake-init-delay-ms", "400"]);
    let c = h.start("hi");
    h.ok("set_model", json!({"conv": c, "model": "claude-haiku-test"}));
    h.wait_turns(&c, 1, 5000);
    let log = h.fake_log();
    let sm = log.find(r#""subtype":"set_model""#).expect("发了 set_model");
    let user = log.find(r#""type":"user""#).unwrap();
    assert!(sm < user, "先换模型再发话");
    assert_eq!(h.wait_state(&c, "idle", 2000)["model"], "claude-haiku-test");
}

/// p2 第 14 条：模型要在列表里；`/model` 和 set_model 一样查；不对的不记、不当下次的 --model。
#[test]
fn model_validated() {
    let h = H::new("modelcheck", quick(), &[]);
    let c = h.start("hi");
    h.wait_turns(&c, 1, 5000);
    assert_eq!(h.call("set_model", json!({"conv": c, "model": "bogus"})).unwrap_err().code, "bad_args");
    h.send(&c, "/model bogus");
    h.send(&c, &format!("/model {}", "m".repeat(300)));
    let n = notes(&h.items(&c));
    assert_eq!(n.iter().filter(|t| t.starts_with("换模型没成")).count(), 2, "{n:?}");
    assert!(!h.fake_log().contains(r#""subtype":"set_model""#), "没发给 claude");
    // 换个对的：成功了才记
    h.ok("set_model", json!({"conv": c, "model": "default"}));
    h.wait_item(&c, 3000, |i| i["kind"] == "note" && i["text"] == "换成了 default");
}

/// p2 第 15 条：result 没有累计花费：这一轮的钱不算，基数不动；下一轮不重算前面的钱。
#[test]
fn bad_cost_keeps_base() {
    let h = H::new("cost", quick(), &[]);
    let c = h.start("a");
    h.wait_turns(&c, 1, 5000);
    h.send(&c, "fake:nocost");
    h.wait_turns(&c, 2, 5000);
    h.send(&c, "b");
    let items = h.wait_turns(&c, 3, 5000);
    let usd: f64 = items.iter().filter(|i| i["kind"] == "turn_end").map(|i| i["turn_usd"].as_f64().unwrap()).sum();
    // 假 claude 三轮各花 0.001，累计 0.003：每轮记的钱加起来不超过累计
    assert!((usd - 0.003).abs() < 1e-9, "加起来 {usd}");
    assert!(notes(&items).iter().any(|n| n == "这一轮花了多少没拿到"));
}

/// p2 第 17 条：出字时另一个插件每 2 毫秒调一次 list：delta 照样最多每 33 毫秒一条；
/// 出字中间拿的 history，接上之后的 delta 就是全文（不重、不漏）。
#[test]
fn delta_rate_with_calls() {
    let h = H::new("deltarate", quick(), &[]);
    let c = h.start("hi");
    h.wait_turns(&c, 1, 5000);
    let r = h.ok("history", json!({"conv": c}));
    h.sub(1, "conv", json!({"conv": c, "since": r["rev"]})).unwrap();
    h.send(&c, "fake:tick 60 5");
    let t0 = Instant::now();
    let mut mid: Option<Value> = None;
    loop {
        h.ok("list", json!({}));
        let items = h.items(&c);
        if mid.is_none() && items.iter().any(|i| i["kind"] == "text" && i["open"] == true) && t0.elapsed() > Duration::from_millis(100) {
            mid = Some(h.ok("history", json!({"conv": c})));
        }
        if items.iter().filter(|i| i["kind"] == "turn_end").count() >= 2 {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    let took = t0.elapsed();
    let ev = h.events(1);
    let deltas: Vec<&Value> = ev.iter().filter(|e| e.0 == "delta").map(|e| &e.1).collect();
    let limit = took.as_millis() as usize / 33 + 3;
    eprintln!("{took:?} 里 {} 条 delta（上限 {limit}）", deltas.len());
    assert!(deltas.len() <= limit, "{} 条 delta", deltas.len());
    // 中间拿的那一刻 + 之后 rev 更大的 delta = 全文
    let mid = mid.expect("出字中间拿到过 history");
    let full = texts(&h.items(&c)).last().unwrap().clone();
    let it = mid["items"].as_array().unwrap().iter().rfind(|i| i["kind"] == "text").unwrap().clone();
    // 照 Q3 使用方的规矩接：收到的条目 rev 更大才换；delta 的 rev 比手里那个条目的大才接
    let (mut got, mut rev) = (it["text"].as_str().unwrap().to_string(), it["rev"].as_u64().unwrap());
    let mut ev_s: Vec<(u64, &str, &Value)> = vec![];
    for (name, d) in &ev {
        match name.as_str() {
            "delta" if d["n"] == it["n"] => ev_s.push((d["rev"].as_u64().unwrap(), "delta", d)),
            "items" => {
                for i in d["items"].as_array().unwrap().iter().filter(|i| i["n"] == it["n"]) {
                    ev_s.push((i["rev"].as_u64().unwrap(), "item", i));
                }
            }
            _ => {}
        }
    }
    ev_s.sort_by_key(|e| e.0);
    let mut used = 0;
    for (r, k, v) in ev_s {
        if r <= rev {
            continue;
        }
        rev = r;
        used += 1;
        if k == "delta" {
            got.push_str(v["text"].as_str().unwrap());
        } else {
            got = v["text"].as_str().unwrap().to_string();
        }
    }
    assert!(used > 0);
    assert_eq!(got, full);
    // 中间那一刻的字是全文的开头：没有提前带上还没发的 delta（不然后面接上会重）
    assert!(full.starts_with(it["text"].as_str().unwrap()));
}

/// p2 第 20 条：一条 assistant 两个文字块、前面没有流事件：两块都记下。
#[test]
fn full_only_two_blocks() {
    let h = H::new("fullonly", quick(), &[]);
    let c = h.start("fake:fullonly");
    let items = h.wait_turns(&c, 1, 5000);
    assert_eq!(texts(&items), ["one", "two"]);
}

/// p3 第 13 条：claude 退了，脱离出去的后代还拿着它的标准输出：收完以后读线程不再等。
#[test]
fn reader_cancelled() {
    let h = H::new("bgout", quick(), &[]);
    let c = h.start("fake:bgout");
    h.wait_bg(1, 5000);
    h.wait_log("读线程不等它的标准输出了", 3000);
    h.wait_state(&c, "off", 3000);
}

/// p3 第 9 条（库这一层）：读存盘在管对话的线程上做，Agent::start 马上回；读完之前来的 list 读完后按先后回，内容对。
#[test]
fn slow_load_queues_calls() {
    let mut h = H::new("slowload", quick(), &[]);
    h.keep = true;
    let c = h.start("one");
    h.wait_turns(&c, 1, 5000);
    let dir = h.dir.clone();
    drop(h);
    let mut t = quick();
    t.load_delay = Duration::from_millis(1500);
    let t0 = Instant::now();
    let mut h = H::open(dir, t, &[]);
    assert!(t0.elapsed() < Duration::from_millis(500), "Agent::start 不等读存盘：{:?}", t0.elapsed());
    let l = h.ok("list", json!({}));
    assert!(t0.elapsed() >= Duration::from_millis(1400));
    assert_eq!(l["list"][0]["conv"], c.as_str());
    assert!(h.wait_log("读存盘用了", 100).contains("读了"));
    h.keep = false;
}
