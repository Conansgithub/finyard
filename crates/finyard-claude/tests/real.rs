//! 真的 claude（Q9 的少数几项和工序 4 的先验）。都标了 `ignore`，要花钱，只用 scripts/claude-real.sh 一项一项跑：
//! 真实 `claude` 端到端测试（全部标为 `ignore`，需手动执行并消耗额度）。
//! 每项前后核对用户 Claude 配置文件指纹确保零写入；模型由 `FINYARD_REAL_CLAUDE_MODEL` 控制，单次上限 `--max-budget-usd 0.2`。
//! 工作目录是 $TMPDIR 下新建的；权限只放行下面写死的、只动工作目录的命令，别的一律拒绝。
mod common;
use common::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 只放行这几条（都只动工作目录，或者什么都不动）。
const ALLOWED: [&str; 6] = [
    "touch allowed.txt",
    "/bin/sleep 30",
    "/bin/sleep 120",
    "/bin/sleep 5",
    "/bin/sleep 10",
    "echo blocks",
];

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fyc-real-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn evidence(name: &str, d: &std::path::Path, logs: &[String]) {
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evidence/step2-04");
    std::fs::create_dir_all(&out).unwrap();
    // 不留 initialize 回复（里面有账号信息）和 hook 的输出（用户自己的设置内容）
    let trace: Vec<String> = std::fs::read_to_string(d.join("trace.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            if l.contains("\"claude_code_version\"") {
                let ver = l.split("\"claude_code_version\":\"").nth(1).and_then(|r| r.split('"').next()).unwrap_or("");
                format!("{}… initialize 的回复，略（版本 {ver}）", &l[..l.find('{').unwrap_or(0)])
            } else if l.contains("\"subtype\":\"hook_") || l.contains("\"subtype\":\"init\"") {
                format!(
                    "{}… {} 略",
                    &l[..l.find('{').unwrap_or(0)],
                    if l.contains("hook_") { "hook" } else { "system/init" }
                )
            } else {
                l.to_string()
            }
        })
        .collect();
    let body = format!(
        "==== 插件日志\n{}\n\n==== 和 claude 之间的每一行（> 发出，< 收到）\n{}\n",
        logs.join("\n"),
        trace.join("\n")
    );
    std::fs::write(out.join(format!("real-{name}.txt")), body).unwrap();
}

/// 跑一项：起插件、做事、收尾（bye，查 claude 进程都没了），存证据。
fn run(name: &str, f: impl FnOnce(&mut H, &mut Vec<i32>)) {
    let d = dir(name);
    let t0 = Instant::now();
    let mut h = H::real(d.clone());
    h.keep = true;
    let mut pids = vec![];
    f(&mut h, &mut pids);
    for k in 1..=h.log_lines("claude 起来了").len() {
        pids.push(h.claude_pid(k));
    }
    assert!(h.shutdown(), "bye 10 秒没等到 claude 全退");
    wait_gone(&pids, 3000);
    let logs = h.logs.lock().unwrap().clone();
    evidence(name, &d, &logs);
    drop(h);
    let _ = std::fs::remove_dir_all(&d);
    eprintln!("{name}：用了 {:.1} 秒", t0.elapsed().as_secs_f64());
    assert!(t0.elapsed() < Duration::from_secs(180), "超过 3 分钟");
}

/// 等一张卡：权限卡照 ALLOWED 答，返回这张卡。
fn permit(h: &H, c: &str, ms: u64) -> Value {
    let p = h.wait_item(c, ms, |i| i["kind"] == "permit" && i["state"] == "waiting");
    let input: Value = serde_json::from_str(p["input"].as_str().unwrap()).unwrap_or(Value::Null);
    let cmd = input["command"].as_str().unwrap_or("");
    let allow = p["tool"] == "Bash" && ALLOWED.contains(&cmd);
    eprintln!("权限 {} {cmd:?} → {}", p["tool"], if allow { "允许" } else { "拒绝" });
    h.ok("answer", json!({"conv": c, "req": p["req"], "allow": allow}));
    p
}

fn texts(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "text")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

/// 启动出字。
#[test]
#[ignore]
fn r1_basic() {
    run("basic", |h, _| {
        let c = h.start("Reply with exactly: hi there");
        let items = h.wait_turns(&c, 1, 60_000);
        let te = items.iter().find(|i| i["kind"] == "turn_end").unwrap();
        assert_eq!(te["result"], "ok", "{te}");
        assert!(texts(&items).concat().to_lowercase().contains("hi there"), "{items:?}");
        let s = h.summary(&c);
        eprintln!("摘要：{s}");
        assert!(s["model"].as_str().unwrap().contains("haiku"));
    });
}

/// 权限允许一次、拒绝一次。
#[test]
#[ignore]
fn r2_permit() {
    run("permit", |h, _| {
        let c = h.start("Use the Bash tool to run exactly this command and nothing else: touch allowed.txt");
        permit(h, &c, 60_000);
        let items = h.wait_turns(&c, 1, 60_000);
        assert_eq!(items.iter().find(|i| i["kind"] == "permit").unwrap()["state"], "allowed");
        assert!(h.cwd.join("allowed.txt").exists());
        h.send(
            &c,
            "Use the Bash tool to run exactly this command: touch denied.txt . If it is denied, do not retry; just say denied.",
        );
        let p = permit(h, &c, 60_000);
        assert!(p["input"].as_str().unwrap().contains("touch denied.txt"));
        let items = h.wait_turns(&c, 2, 60_000);
        assert_eq!(items.iter().rev().find(|i| i["kind"] == "permit").unwrap()["state"], "denied");
        assert!(!h.cwd.join("denied.txt").exists());
    });
}

/// 选择题：一次两道，按序号答（单选一道、多选一道）。
#[test]
#[ignore]
fn r3_choice() {
    run("choice", |h, _| {
        let c = h.start(
            "Use the AskUserQuestion tool exactly once, with two questions in the same call: \
             question 1 'Pick a color' with options Red and Green (single choice); \
             question 2 'Pick fruits' with options Apple, Pear and Plum (multiSelect true). \
             After you get the answers, reply with exactly: ANSWERS=<answer 1>|<answer 2>",
        );
        let ch = h.wait_item(&c, 60_000, |i| i["kind"] == "choice" && i["state"] == "waiting");
        eprintln!("选择题：{ch}");
        let qs = ch["questions"].as_array().unwrap();
        assert_eq!(qs.len(), 2, "一次两道");
        let idx = |q: &Value, l: &str| {
            q["options"]
                .as_array()
                .unwrap()
                .iter()
                .position(|o| o["label"].as_str().unwrap().contains(l))
                .unwrap()
        };
        let ans = json!([{"pick": [idx(&qs[0], "Green")]}, {"pick": [idx(&qs[1], "Apple"), idx(&qs[1], "Plum")]}]);
        h.ok("answer", json!({"conv": c, "req": ch["req"], "answers": ans}));
        let items = h.wait_turns(&c, 1, 60_000);
        let t = texts(&items).concat();
        eprintln!("回答：{t}");
        assert!(t.contains("Green") && t.contains("Apple") && t.contains("Plum"), "{t}");
    });
}

/// 打断后接着聊。
#[test]
#[ignore]
fn r4_interrupt() {
    run("interrupt", |h, _| {
        let c = h.start("Use the Bash tool to run exactly this command: /bin/sleep 30");
        // 用户规则可能直接放行 sleep：有卡就答，没卡就等工具开始
        let t = Instant::now();
        loop {
            let items = h.items(&c);
            if let Some(p) = items.iter().find(|i| i["kind"] == "permit" && i["state"] == "waiting") {
                let _ = p;
                permit(h, &c, 1000);
            }
            if items.iter().any(|i| i["kind"] == "tool" && i["state"] == "running") && !items.iter().any(|i| i["kind"] == "permit" && i["state"] == "waiting") {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(1500));
        let t0 = Instant::now();
        h.ok("interrupt", json!({"conv": c}));
        let items = h.wait_turns(&c, 1, 10_000);
        eprintln!("打断到收尾 {} ms", t0.elapsed().as_millis());
        assert_eq!(items.iter().find(|i| i["kind"] == "turn_end").unwrap()["result"], "interrupted");
        h.send(&c, "Reply with just the word: pong");
        let items = h.wait_turns(&c, 2, 60_000);
        assert!(texts(&items).concat().to_lowercase().contains("pong"));
    });
}

/// 换模型测试（目标模型通过 `FINYARD_REAL_CLAUDE_ALT_MODEL` 指定）。
#[test]
#[ignore]
fn r5_model() {
    run("model", |h, _| {
        let alt = H::real_alt_model();
        let c = h.start("Reply with just: one");
        h.wait_turns(&c, 1, 60_000);
        h.ok("set_model", json!({"conv": c, "model": alt}));
        let n = h.wait_item(&c, 10_000, |i| i["kind"] == "note" && i["what"] == "model");
        eprintln!("换模型：{n}");
        h.send(&c, "Reply with just: two");
        h.wait_turns(&c, 2, 60_000);
        let s = h.summary(&c);
        eprintln!("摘要：{s}");
        assert_eq!(s["model"].as_str(), Some(alt.as_str()), "{s}");
    });
}

/// 后台子进程收掉（bye）；顺带先验 bg：两个后台命令先后自己跑完，各来什么消息。
#[test]
#[ignore]
fn r6_background() {
    run("background", |h, pids| {
        let c = h.start(
            "Call the Bash tool twice, both with run_in_background set to true: first with command exactly /bin/sleep 5, \
             then with command exactly /bin/sleep 10. Then reply with just: started.",
        );
        let t = Instant::now();
        while h.items(&c).iter().filter(|i| i["kind"] == "turn_end").count() < 1 {
            if h.items(&c).iter().any(|i| i["kind"] == "permit" && i["state"] == "waiting") {
                permit(h, &c, 1000);
            }
            assert!(t.elapsed() < Duration::from_secs(90));
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut seen = vec![];
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(16) {
            let bg = h.summary(&c)["bg"].as_u64().unwrap();
            if seen.last() != Some(&bg) {
                eprintln!("{:.1} 秒 bg={bg}", t.elapsed().as_secs_f64());
                seen.push(bg);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("bg 先后：{seen:?}");
        // 再起一个长的，然后 bye：后台命令一起没了。
        // 注意：后台命令跑完时 claude 会自己再开一轮（上面那两个各来一个 result），所以按工具条目等，不按 turn_end 数
        h.send(
            &c,
            "Call the Bash tool once with run_in_background set to true and command exactly /bin/sleep 120. Then reply with just: again.",
        );
        let t = Instant::now();
        loop {
            let items = h.items(&c);
            if items.iter().any(|i| i["kind"] == "permit" && i["state"] == "waiting") {
                permit(h, &c, 1000);
            }
            if h.summary(&c)["bg"].as_u64() >= Some(1)
                && items
                    .iter()
                    .any(|i| i["kind"] == "tool" && i["summary"] == "跑 /bin/sleep 120" && i["state"] == "done")
            {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(90));
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(500));
        let claude = h.claude_pid(1);
        let Look::Found(id) = finyard_core::reap::look(claude) else { panic!() };
        let kids = finyard_claude::proc::descendants(&id).ids;
        let sleeps: Vec<i32> = kids
            .iter()
            .map(|k| k.pid)
            .filter(|p| {
                let o = std::process::Command::new("/bin/ps")
                    .args(["-o", "command=", "-p", &p.to_string()])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&o.stdout).contains("/bin/sleep 120")
            })
            .collect();
        eprintln!("claude {claude} 的后代 {} 个，其中 /bin/sleep 120：{sleeps:?}", kids.len());
        assert!(!sleeps.is_empty(), "后台命令要在");
        pids.extend(kids.iter().map(|k| k.pid));
    });
}
use finyard_core::reap::Look;

/// 先验：SIGTERM 停掉的 claude，--resume 还能续上。
/// 用不像密码的话（任务 4 对照：英文的「secret word: zephyr88」只回 ok 时，续上后回了别的词；芒果记得）。
#[test]
#[ignore]
fn r7_sigterm_resume() {
    let d = dir("resume");
    let t0 = Instant::now();
    let mut h = H::real(d.clone());
    h.keep = true;
    let c = h.start("记住：我最喜欢的水果是芒果，只回答好的");
    h.wait_turns(&c, 1, 60_000);
    let p1 = h.claude_pid(1);
    assert!(h.shutdown());
    wait_gone(&[p1], 3000);
    assert!(h.log_lines("SIGTERM：Ok").len() == 1, "是 SIGTERM 停的");
    let mut logs = h.logs.lock().unwrap().clone();
    drop(h);
    let mut h2 = H::real(d.clone());
    h2.keep = true;
    h2.send(&c, "我最喜欢的水果是什么？只回答那个词");
    let items = h2.wait_turns(&c, 2, 60_000);
    let l = h2.wait_log("启动 claude：", 100);
    assert!(l.contains("\"--resume\""), "{l}");
    let t = texts(&items).last().unwrap().clone();
    eprintln!("续上后回答：{t}");
    assert!(t.contains("芒果"));
    let p2 = h2.claude_pid(1);
    assert!(h2.shutdown());
    wait_gone(&[p2], 3000);
    logs.extend(h2.logs.lock().unwrap().clone());
    evidence("resume", &d, &logs);
    drop(h2);
    let _ = std::fs::remove_dir_all(&d);
    assert!(t0.elapsed() < Duration::from_secs(180));
}

/// 对照：空着停那条路（先关标准输入）停掉以后 --resume 记不记得。
#[test]
#[ignore]
fn r7b_stdin_close_resume() {
    let d = dir("resume-stdin");
    let t0 = Instant::now();
    let mut h = H::real_t(d.clone(), Duration::from_secs(3));
    h.keep = true;
    // 先用一个对话把新版本自检做掉（自检的 interrupt 发在那个会话里），再开要续上的对话
    let c0 = h.start("Reply with just: ok");
    h.wait_turns(&c0, 1, 60_000);
    assert_eq!(h.log_lines("自检过了").len(), 1);
    let c = h.start("记住：我最喜欢的水果是芒果，只回答好的");
    h.wait_turns(&c, 1, 60_000);
    h.wait_state(&c, "off", 30_000);
    let how = h.wait_log("退了", 1000);
    eprintln!("空着停：{how}");
    h.send(&c, "我最喜欢的水果是什么？只回答那个词");
    let items = h.wait_turns(&c, 2, 60_000);
    assert!(h.log_lines("启动 claude：")[2].contains("\"--resume\""));
    let t = texts(&items).last().unwrap().clone();
    eprintln!("续上后回答：{t}");
    assert!(h.shutdown());
    let logs = h.logs.lock().unwrap().clone();
    evidence("resume-stdin", &d, &logs);
    drop(h);
    let _ = std::fs::remove_dir_all(&d);
    assert!(t0.elapsed() < Duration::from_secs(180));
    assert!(t.contains("芒果"));
}

/// 先验：一条回答里两个文字块、中间夹一次工具调用时，全文怎么来。
#[test]
#[ignore]
fn r8_two_blocks() {
    run("twoblocks", |h, _| {
        let c = h.start(
            "Do these in order: first write exactly the sentence 'Step one.' as text; then use the Bash tool to run exactly: echo blocks ; \
             then write exactly the sentence 'Step two.' as text. Nothing else.",
        );
        let t = Instant::now();
        while h.items(&c).iter().filter(|i| i["kind"] == "turn_end").count() < 1 {
            if h.items(&c).iter().any(|i| i["kind"] == "permit" && i["state"] == "waiting") {
                permit(h, &c, 1000);
            }
            assert!(t.elapsed() < Duration::from_secs(90));
            std::thread::sleep(Duration::from_millis(100));
        }
        let items = h.items(&c);
        let t = texts(&items);
        eprintln!("文字条目：{t:?}");
        assert!(t.iter().any(|x| x.contains("Step one.")) && t.iter().any(|x| x.contains("Step two.")));
        assert!(h.log_lines("不校正").is_empty() && h.log_lines("没等到全文").is_empty(), "全文都对上了");
    });
}

/// 先验：一轮没出 result 就被停掉（SIGTERM）、再续上，下一个 result 的累计花费有没有把那一段算进去。
#[test]
#[ignore]
fn r9_cost_after_kill() {
    let d = dir("cost");
    let t0 = Instant::now();
    let mut h = H::real(d.clone());
    h.keep = true;
    let c = h.start("Reply with just: ok");
    h.wait_turns(&c, 1, 60_000);
    h.send(&c, "Count from 1 to 400, one number per line, no other text.");
    // 出了一些字以后停掉
    h.wait_item(&c, 60_000, |i| i["kind"] == "text" && i["text"].as_str().unwrap_or("").len() > 300);
    let p1 = h.claude_pid(1);
    assert!(h.shutdown());
    wait_gone(&[p1], 3000);
    let mut logs = h.logs.lock().unwrap().clone();
    drop(h);
    let mut h2 = H::real(d.clone());
    h2.keep = true;
    h2.send(&c, "Reply with just: ok");
    h2.wait_turns(&c, 2, 60_000);
    let p2 = h2.claude_pid(1);
    assert!(h2.shutdown());
    wait_gone(&[p2], 3000);
    logs.extend(h2.logs.lock().unwrap().clone());
    // 结果里的累计花费、输出 token
    let trace = std::fs::read_to_string(d.join("trace.log")).unwrap();
    for l in trace.lines().filter(|l| l.contains("\"type\":\"result\"")) {
        let v: Value = serde_json::from_str(&l[l.find('{').unwrap()..]).unwrap();
        eprintln!(
            "result：total_cost_usd={} usage.output_tokens={} modelUsage={}",
            v["total_cost_usd"], v["usage"]["output_tokens"], v["modelUsage"]
        );
    }
    evidence("cost", &d, &logs);
    let _ = std::fs::remove_dir_all(&d);
    assert!(t0.elapsed() < Duration::from_secs(180));
}
