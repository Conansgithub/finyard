//! 插件给插件的检查：testkit 的使用方 `agentcons` 经核心调 Claude Code 插件。都用假 claude，
//! 除了最后一项 `real_through_core`。都标了 `ignore`，跑法见 `scripts/claude-checks.sh`（一项一项跑，跑完按标记查残留）；
//! 出字的时间见 `scripts/claude-latency.sh`，真 claude 见 `scripts/claude-real.sh p2p`。
mod hostkit;
use finyard_core::reap::Look;
use hostkit::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const C1: &str = "test.c1";
const C2: &str = "test.c2";

/// Q3 第 1 步：`history` 拿最后那些条目和 `rev`。
fn history(k: &mut Kit, c: &str, conv: &str) -> (Vec<Value>, u64) {
    let r = k.ok(c, "history", json!({"conv": conv, "max": 200}));
    assert_ne!(r["more"], true, "这些检查的条目不到 200 个");
    (r["items"].as_array().unwrap().clone(), r["rev"].as_u64().unwrap())
}

/// Q3 第 1、2 步：拿条目，再从这个 rev 订阅。返回（条目，订阅号，订阅之前的行号）。
fn open(k: &mut Kit, c: &str, conv: &str) -> (Vec<Value>, u64, usize) {
    let (items, rev) = history(k, c, conv);
    let from = k.len();
    let sub = k.sub(c, "conv", json!({"conv": conv, "since": rev}));
    (items, sub, from)
}

/// 使用方手里的条目：从 `history` 拿的，加上订阅收到的 `items`（同一个 `n` 的 rev 大才换）。
fn merged(k: &Kit, c: &str, sub: u64, from: usize, base: &[Value]) -> BTreeMap<u64, Value> {
    let mut m: BTreeMap<u64, Value> = base.iter().map(|i| (i["n"].as_u64().unwrap(), i.clone())).collect();
    for (_, name, data, _) in k.events(c, sub, from) {
        if name != "items" {
            continue;
        }
        for i in data["items"].as_array().unwrap() {
            let n = i["n"].as_u64().unwrap();
            if m.get(&n).is_none_or(|old| old["rev"].as_u64() < i["rev"].as_u64()) {
                m.insert(n, i.clone());
            }
        }
    }
    m
}

fn wait_merged(k: &Kit, c: &str, sub: u64, from: usize, base: &[Value], ms: u64, f: impl Fn(&BTreeMap<u64, Value>) -> bool) -> BTreeMap<u64, Value> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let m = merged(k, c, sub, from, base);
        if f(&m) {
            return m;
        }
        assert!(
            Instant::now() < end,
            "[{}] {ms} ms 没等到。{c} 手里的：{}",
            k.name,
            serde_json::to_string_pretty(&m.values().collect::<Vec<_>>()).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn turns(m: &BTreeMap<u64, Value>) -> usize {
    m.values().filter(|i| i["kind"] == "turn_end").count()
}

/// 等 `history` 里有 `n` 个 turn_end（不订阅时用）。
fn wait_turns(k: &mut Kit, c: &str, conv: &str, n: usize, ms: u64) -> Vec<Value> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let (items, _) = history(k, c, conv);
        if items.iter().filter(|i| i["kind"] == "turn_end").count() >= n {
            return items;
        }
        assert!(Instant::now() < end, "[{}] {ms} ms 没等到第 {n} 个 turn_end：{items:?}", k.name);
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start(k: &mut Kit, c: &str, text: &str) -> String {
    let cwd = k.work.clone();
    let r = k.ok(c, "start", json!({"cwd": cwd, "text": text}));
    r["conv"].as_str().unwrap().to_string()
}

/// 一个使用方经核心：start、send、history、订阅 conv 收到 items 和 delta、answer 权限卡、interrupt、订阅 sessions。
#[test]
#[ignore]
fn through_core() {
    let mut k = Kit::new("core", &[C1], &[], Some(&[]));
    let from_s = k.len();
    let ss = k.sub(C1, "sessions", json!({"since": 0}));
    k.wait_got(C1, from_s, 3000, |v| v["t"] == "event" && v["sub"] == ss && v["name"] == "info");
    // 出 30 段字、1 秒：start 回了再拿条目、订阅，赶得上看到 delta
    let conv = start(&mut k, C1, "fake:tick 30 33");
    let (base, cs, from) = open(&mut k, C1, &conv);
    let m = wait_merged(&k, C1, cs, from, &base, 10_000, |m| turns(m) >= 1);
    let deltas = k.events(C1, cs, from).iter().filter(|e| e.1 == "delta").count();
    let (h, _) = history(&mut k, C1, &conv);
    assert_eq!(m.values().cloned().collect::<Vec<_>>(), h, "订阅拼出来的和 history 一样");
    assert!(deltas > 0, "收到了 delta");
    k.note(&format!("RESULT start + history + 订阅 conv：{} 个条目，收到 {deltas} 条 delta", h.len()));
    // 权限卡
    let r = k.ok(C1, "send", json!({"conv": conv, "text": "fake:permit"}));
    assert_eq!(r["queued"], false);
    let m = wait_merged(&k, C1, cs, from, &base, 5000, |m| {
        m.values().any(|i| i["kind"] == "permit" && i["state"] == "waiting")
    });
    let req = m.values().find(|i| i["kind"] == "permit").unwrap()["req"].clone();
    k.ok(C1, "answer", json!({"conv": conv, "req": req, "allow": true}));
    let m = wait_merged(&k, C1, cs, from, &base, 5000, |m| turns(m) >= 2);
    assert_eq!(m.values().find(|i| i["kind"] == "permit").unwrap()["state"], "allowed");
    k.note("RESULT answer 权限卡：allowed，这一轮收尾");
    // 打断
    k.ok(C1, "send", json!({"conv": conv, "text": "fake:sleep 60000"}));
    wait_merged(&k, C1, cs, from, &base, 5000, |m| {
        m.values().any(|i| i["kind"] == "tool" && i["state"] == "running")
    });
    let t = Instant::now();
    k.ok(C1, "interrupt", json!({"conv": conv}));
    let m = wait_merged(&k, C1, cs, from, &base, 5000, |m| turns(m) >= 3);
    let last = m.values().rfind(|i| i["kind"] == "turn_end").unwrap();
    assert_eq!(last["result"], "interrupted", "{last}");
    k.note(&format!("RESULT interrupt：{} ms 后收尾 interrupted", t.elapsed().as_millis()));
    let (h, _) = history(&mut k, C1, &conv);
    assert_eq!(m.values().cloned().collect::<Vec<_>>(), h, "三轮以后订阅拼出来的和 history 还是一样");
    // 会话列表：订阅里收到过这个对话的摘要；list 里有它
    let sums = k.events(C1, ss, from_s);
    assert!(
        sums.iter()
            .any(|e| e.1 == "summaries" && e.2["list"].as_array().unwrap().iter().any(|s| s["conv"] == conv.as_str())),
        "sessions 订阅收到这个对话的摘要"
    );
    let l = k.ok(C1, "list", json!({"max": 200}));
    assert!(l["list"].as_array().unwrap().iter().any(|s| s["conv"] == conv.as_str()));
    k.note(&format!("RESULT 订阅 sessions：{} 条事件（info、summaries）", sums.len()));
    k.finish();
}

/// Claude 插件被杀：使用方收到 down；重起后 up，照 Q3 第 4 步从第 1 步重来，条目和被杀之前一样，之后的不重、不漏。
#[test]
#[ignore]
fn plugin_killed() {
    let mut k = Kit::new("killed", &[C1], &[], Some(&[]));
    let conv = start(&mut k, C1, "hello");
    let (base, cs, from) = open(&mut k, C1, &conv);
    wait_merged(&k, C1, cs, from, &base, 10_000, |m| turns(m) >= 1);
    k.ok(C1, "send", json!({"conv": conv, "text": "fake:text 50"}));
    let m = wait_merged(&k, C1, cs, from, &base, 10_000, |m| turns(m) >= 2);
    let before: Vec<Value> = m.values().cloned().collect();
    let from = k.len();
    k.kill(CLAUDE);
    let un = k.wait_got(C1, from, 5000, |v| v["t"] == "unsub" && v["sub"] == cs).1;
    let down = k.wait_got(C1, from, 5000, |v| v["t"] == "peer" && v["state"] != "up").1;
    let up = k.wait_got(C1, from, 15_000, |v| v["t"] == "peer" && v["state"] == "up").1;
    assert_eq!(un["reason"], "down", "{un}");
    k.note(&format!("RESULT 插件被杀：使用方收到 {un}、{down}，重起后 {up}"));
    // 第 1 步重来：手里的 rev 作废
    let (base, cs, from) = open(&mut k, C1, &conv);
    assert_eq!(strip_rev(&base), strip_rev(&before), "重起后拿到的条目和被杀之前一样");
    k.ok(C1, "send", json!({"conv": conv, "text": "fake:text 50"}));
    let m = wait_merged(&k, C1, cs, from, &base, 10_000, |m| turns(m) >= 3);
    let ns: Vec<u64> = m.keys().copied().collect();
    assert_eq!(ns, (1..=ns.len() as u64).collect::<Vec<_>>(), "n 从 1 连着往上");
    let (h, _) = history(&mut k, C1, &conv);
    assert_eq!(m.values().cloned().collect::<Vec<_>>(), h, "重订以后拼出来的和 history 一样：没有重复、没有漏");
    assert_eq!(strip_rev(&h[..before.len()]), strip_rev(&before));
    k.note(&format!(
        "RESULT 重来以后：被杀前 {} 个条目原样，又一轮以后 {} 个，n 连着、和 history 一样",
        before.len(),
        h.len()
    ));
    k.finish();
}

/// 使用方被杀：Claude 插件收到 `unsub gone`，它的 claude 照跑，这一轮照样做完。
#[test]
#[ignore]
fn consumer_killed() {
    let mut k = Kit::new("ckilled", &[C1], &[], Some(&[]));
    let conv = start(&mut k, C1, "fake:sleep 2000");
    let (base, cs, from) = open(&mut k, C1, &conv);
    wait_merged(&k, C1, cs, from, &base, 5000, |m| {
        m.values().any(|i| i["kind"] == "tool" && i["state"] == "running")
    });
    let claude = k.claude_pid(1);
    let from = k.len();
    k.kill(C1);
    let l = k.wait_plugin_log("断了：gone", 1, 5000).remove(0);
    assert!(alive(claude), "使用方没了，claude 照跑");
    k.note(&format!("RESULT 使用方被杀：插件日志「{l}」，claude {claude} 还在"));
    // 重起的那一代握手完（PLUGIN 行可能晚到，按 HANDSHAKE 等）
    k.wait_line(&format!(" HANDSHAKE {C1} "), from, 10_000);
    let items = wait_turns(&mut k, C1, &conv, 1, 10_000);
    let end = items.iter().rfind(|i| i["kind"] == "turn_end").unwrap();
    assert_eq!(end["result"], "ok", "{end}");
    assert!(alive(claude) && k.claude_pid(1) == claude, "还是同一个 claude");
    assert_eq!(k.plugin_log().matches("claude 起来了").count(), 1, "没有另起 claude");
    k.note("RESULT 使用方重起后：这一轮照样做完（ok），还是同一个 claude");
    k.finish();
}

/// 同一个对话两个使用方各订一次：两边收到的一样。
#[test]
#[ignore]
fn two_consumers() {
    let mut k = Kit::new("two", &[C1, C2], &[], Some(&[]));
    let conv = start(&mut k, C1, "hello");
    wait_turns(&mut k, C1, &conv, 1, 10_000);
    let (b1, s1, f1) = open(&mut k, C1, &conv);
    let (b2, s2, f2) = open(&mut k, C2, &conv);
    assert_eq!(b1, b2);
    k.ok(C2, "send", json!({"conv": conv, "text": "fake:tick 30 33"}));
    wait_merged(&k, C1, s1, f1, &b1, 10_000, |m| turns(m) >= 2);
    wait_merged(&k, C2, s2, f2, &b2, 10_000, |m| turns(m) >= 2);
    let e1: Vec<(String, Value)> = k.events(C1, s1, f1).into_iter().map(|e| (e.1, e.2)).collect();
    let e2: Vec<(String, Value)> = k.events(C2, s2, f2).into_iter().map(|e| (e.1, e.2)).collect();
    assert_eq!(e1, e2, "两边收到的一样");
    let nd = e1.iter().filter(|e| e.0 == "delta").count();
    assert!(nd > 0);
    k.note(&format!("RESULT 两个使用方各收到 {} 条事件（{nd} 条 delta），一模一样", e1.len()));
    k.finish();
}

/// 出字的时间：假 claude 每 33 毫秒出一段字，连着 30 秒。从假 claude 写出这一段，到使用方收到含这段字的 delta。
/// 目标最长不超过 50 毫秒。同时量底噪（测试用主程序空循环两轮之间），超 50 毫秒这一次作废。
#[test]
#[ignore]
fn delta_latency() {
    let mut k = Kit::new("latency", &[C1], &[], Some(&[]));
    let conv = start(&mut k, C1, "hello");
    wait_turns(&mut k, C1, &conv, 1, 10_000);
    let (base, cs, from) = open(&mut k, C1, &conv);
    let _ = k.loopgap();
    k.ok(C1, "send", json!({"conv": conv, "text": "fake:tick 909 33"}));
    wait_merged(&k, C1, cs, from, &base, 60_000, |m| turns(m) >= 2);
    let gap = k.loopgap();
    let mut lat: Vec<f64> = k
        .events(C1, cs, from)
        .iter()
        .filter_map(|e| e.3.as_array().cloned())
        .flatten()
        .filter_map(|v| v.as_f64())
        .collect();
    lat.sort_by(f64::total_cmp);
    let p = |q: f64| lat[((lat.len() - 1) as f64 * q) as usize];
    let ndelta = k.events(C1, cs, from).iter().filter(|e| e.1 == "delta").count();
    let line = format!(
        "RESULT 909 段字（收到 {} 段，{ndelta} 条 delta）：中位 {:.2} ms、p99 {:.2} ms、最长 {:.2} ms；底噪最长 {gap} ms",
        lat.len(),
        p(0.5),
        p(0.99),
        p(1.0)
    );
    k.note(&line);
    println!("{line}");
    // 最后几段可能没赶上 delta：全文（assistant）先到，条目整条换掉，随 items 到。字一样，不算丢
    let full = merged(&k, C1, cs, from, &base)
        .values()
        .filter_map(|i| i["text"].as_str())
        .map(|t| t.matches('@').count())
        .sum::<usize>();
    k.note(&format!("RESULT 条目里一共 {full} 段；经 delta 到的 {} 段，其余随 items 到", lat.len()));
    assert_eq!(full, 909, "每一段都在条目里");
    assert!(lat.len() + 5 >= 909, "经 delta 到的太少：{}", lat.len());
    if gap > 50 {
        k.note(&format!("RESULT VOID 底噪 {gap} ms 超过 50 ms，这一次作废"));
        println!("RESULT VOID");
    } else {
        assert!(p(1.0) <= 50.0, "最长 {} ms，超过 50 毫秒", p(1.0));
        k.note("RESULT PASS");
        println!("RESULT PASS");
    }
    k.finish();
}

/// 登录 shell 的 PATH 在后台问：插件照常回话；第一次起 claude 等它问完，用它的 PATH。
/// 等的时候 start 照常马上回，claude 在 shell 问完以后才起。
/// 假的登录 shell 先睡 2 秒，再把 `/fyc-login-path` 加在 PATH 前面。
#[test]
#[ignore]
fn login_path_waits() {
    let sh = Kit::home_of("path").with_extension("sh");
    std::fs::write(
        &sh,
        "#!/bin/sh\n# 假的登录 shell：最后一个参数是要跑的命令\nfor a; do last=$a; done\nsleep 2\nPATH=/fyc-login-path:$PATH\neval \"$last\"\n",
    )
    .unwrap();
    std::process::Command::new("/bin/chmod").arg("755").arg(&sh).status().unwrap();
    let mut k = Kit::new("path", &[C1], &[("SHELL", sh.to_str().unwrap())], Some(&[]));
    let spawned: f64 = k
        .all()
        .iter()
        .find(|l| l.contains(&format!(" SPAWNED {CLAUDE} ")))
        .and_then(|l| l.split(' ').next()?.parse().ok())
        .unwrap();
    let t = finyard_core::procinfo::mono_ms();
    k.ok(C1, "list", json!({"max": 10}));
    let list_at = finyard_core::procinfo::mono_ms();
    let conv = start(&mut k, C1, "hello");
    let start_at = finyard_core::procinfo::mono_ms();
    wait_turns(&mut k, C1, &conv, 1, 10_000);
    let path = k
        .fake_log()
        .lines()
        .find_map(|l| l.strip_prefix("PATH ").map(str::to_string))
        .unwrap_or_default();
    // claude 起来的时刻：看使用方第一次在 history 里拿到回答的字（每 50 毫秒问一次，只会偏晚）
    let first = k
        .got(C1, 0)
        .into_iter()
        .find(|(_, v)| v["t"] == "reply" && v["ok"]["items"].as_array().is_some_and(|a| a.iter().any(|i| i["kind"] == "text")))
        .map(|x| x.0)
        .unwrap();
    let line = format!(
        "RESULT 插件起来后 {:.0} ms 回了 list（{:.0} ms）；start 在插件起来后 {:.0} ms 回；第一句回答在插件起来后 {:.0} ms 拿到；claude 的 PATH 开头：{}",
        list_at - spawned,
        list_at - t,
        start_at - spawned,
        first - spawned,
        &path[..path.len().min(40)]
    );
    k.note(&line);
    assert!(list_at - spawned < 1800.0, "问 PATH 时插件照常回话");
    assert!(start_at - spawned < 1800.0, "start 不等 PATH");
    assert!(first - spawned >= 1900.0, "第一次起 claude 等登录 shell 问完");
    assert!(path.starts_with("/fyc-login-path:"), "用的是登录 shell 的 PATH：{path}");
    k.finish();
    let _ = std::fs::remove_file(&sh);
}

/// 真 claude 一项：经核心，一个使用方开对话、说一句、收到回答、订阅收到 turn_end。
/// 发第一句之前看插件日志那一行：start 回了马上看（这时 claude 还在 initialize，几秒以后才写第一句），
/// 不对就停用插件，不往下跑。
#[test]
#[ignore]
fn real_through_core() {
    let mut k = Kit::new("real", &[C1], &[], None);
    let conv = start(&mut k, C1, "只回答两个字：你好");
    let l = k.wait_plugin_log("启动 claude：", 1, 5000).remove(0);
    let model = hostkit::real_model();
    let ok = l.contains(&format!(r#""--model","{model}""#))
        && l.contains(&format!(r#"\"ANTHROPIC_SMALL_FAST_MODEL\":\"{model}\""#))
        && l.contains(&format!(r#"\"ANTHROPIC_DEFAULT_HAIKU_MODEL\":\"{model}\""#))
        && l.contains(r#""--max-budget-usd","0.2""#)
        && !l.contains("fake-claude");
    if !ok {
        k.cmd(&format!("disable {CLAUDE}"));
        panic!("启动那一行不对，停用了插件：{l}");
    }
    k.note(&format!("启动那一行：{l}"));
    let (base, cs, from) = open(&mut k, C1, &conv);
    let m = wait_merged(&k, C1, cs, from, &base, 120_000, |m| turns(m) >= 1);
    let te = m.values().find(|i| i["kind"] == "turn_end").unwrap().clone();
    let got_te = k
        .events(C1, cs, from)
        .iter()
        .any(|e| e.1 == "items" && e.2["items"].as_array().unwrap().iter().any(|i| i["kind"] == "turn_end"));
    let text: Vec<String> = m
        .values()
        .filter(|i| i["kind"] == "text")
        .map(|i| i["text"].as_str().unwrap_or("").to_string())
        .collect();
    k.note(&format!("RESULT 真 claude：回答 {text:?}，turn_end {te}，订阅里收到 turn_end：{got_te}"));
    println!("RESULT 回答 {text:?} turn_end {te}");
    assert!(!text.is_empty() && te["result"] == "ok");
    assert!(got_te, "订阅收到 turn_end（不只是 history 里有）");
    k.finish();
}

/// （X5 最后一条）：真 claude 后台跑 `/bin/sleep 600`，`kill -9` 那个 claude，1 秒内 `sleep` 没了
/// （插件调 `host.procs` 的 `reap`，主程序按它跟住的那份收）。启动那一行照 `real_through_core` 核对，不对不往下跑。
#[test]
#[ignore]
fn real_reap_after_kill() {
    let mut k = Kit::new("real-reap", &[C1], &[], None);
    let conv = start(
        &mut k,
        C1,
        "Call the Bash tool once with run_in_background set to true and command exactly /bin/sleep 600. Then reply with just: started.",
    );
    let l = k.wait_plugin_log("启动 claude：", 1, 5000).remove(0);
    let model = hostkit::real_model();
    let ok = l.contains(&format!(r#""--model","{model}""#))
        && l.contains(&format!(r#"\"ANTHROPIC_SMALL_FAST_MODEL\":\"{model}\""#))
        && l.contains(&format!(r#"\"ANTHROPIC_DEFAULT_HAIKU_MODEL\":\"{model}\""#))
        && l.contains(r#""--max-budget-usd","0.2""#)
        && !l.contains("fake-claude");
    if !ok {
        k.cmd(&format!("disable {CLAUDE}"));
        panic!("启动那一行不对，停用了插件：{l}");
    }
    let claude = k.claude_pid(1);
    let (base, cs, from) = open(&mut k, C1, &conv);
    // 权限卡一律允许，等 /bin/sleep 600 出现在 claude 的后代里（要 sleep 本身，不要包着它的 shell）
    let t = Instant::now();
    let sleep = loop {
        let m = merged(&k, C1, cs, from, &base);
        if let Some(p) = m.values().find(|i| i["kind"] == "permit" && i["state"] == "waiting") {
            let _ = k.call(C1, "answer", json!({"conv": conv, "req": p["req"], "allow": true}));
        }
        let Look::Found(id) = finyard_core::reap::look(claude) else {
            panic!("claude 没了")
        };
        let ids = finyard_claude::proc::descendants(&id).ids;
        if let Some(p) = ids.iter().map(|i| i.pid).find(|&p| cmd_of(p).starts_with("/bin/sleep 600")) {
            break p;
        }
        assert!(t.elapsed() < Duration::from_secs(120), "120 秒没起来 /bin/sleep 600");
        std::thread::sleep(Duration::from_millis(200));
    };
    // 等这一轮收尾（花费记在 turn_end 里，claude-real.sh 按它算钱）
    wait_merged(&k, C1, cs, from, &base, 60_000, |m| turns(m) >= 1);
    let (uid, _) = finyard_core::reap::uniq(sleep).expect("查不到 sleep 的编号");
    k.note(&format!("kill -9 claude（进程号 {claude}），后台的 sleep 是 {sleep}：{}", cmd_of(sleep)));
    let t0 = Instant::now();
    // SAFETY: 只是发信号；claude 是这一项起的。
    unsafe { libc::kill(claude, libc::SIGKILL) };
    while finyard_core::reap::alive_uid(sleep, uid, Instant::now()) {
        assert!(t0.elapsed() < Duration::from_secs(3), "3 秒了后台的 sleep 还在");
        std::thread::sleep(Duration::from_millis(10));
    }
    let gone = t0.elapsed();
    let l = k.wait_plugin_log("host.procs reap 回", 1, 3000).remove(0);
    k.note(&format!("RESULT 真 claude：kill -9 以后 {} ms 后台的 sleep 没了；{l}", gone.as_millis()));
    println!("RESULT {} ms {l}", gone.as_millis());
    assert!(gone < Duration::from_secs(1), "{gone:?}");
    k.finish();
}

/// 进程的命令行（`ps`），查不到是空的。
fn cmd_of(pid: i32) -> String {
    let o = std::process::Command::new("/bin/ps").args(["-o", "command=", "-p", &pid.to_string()]).output();
    o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}
