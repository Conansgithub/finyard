//! 整个循环接本机的假模型走一遍：三种接口、重试、叫停、模型自己改上下文、换模型、压缩、权限、续接。不联网。
mod common;
use common::server::*;
use common::*;
use finyard_freehand::agent::{Choice, How, Stopped};
use finyard_freehand::wire::Proto;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// 三种接口各走一轮「说话 → 跑命令 → 收尾」：流式的字、工具调用、用量、钥匙、缓存、仪表，请求里都对。
#[test]
fn each_protocol_runs_a_whole_turn() {
    for p in ALL {
        let s = Server::script(vec![
            Act::Sse(reply(p, "看一下", &[("c1", "bash", json!({"command": "echo hi"}))])),
            say(p, "做完了"),
            say(p, "第二轮"),
        ]);
        let mut t = T::new(&format!("turn-{}", p.name()), &s.url, p);
        let e = t.ok("你好");
        assert_eq!(t.said(), ["看一下", "做完了"], "{p:?}");
        assert_eq!((e.usage.input, e.usage.cached, e.usage.output), (2000, 1600, 100), "{p:?}");
        // 每次：200 新的、800 缓存的、50 输出
        assert!((e.cost.unwrap() - 2.0 * (200.0 + 80.0 + 500.0) / 1e6).abs() < 1e-12, "{e:?}");
        let steps = t.seen(|s| s.steps.clone());
        assert!(steps.len() == 2 && steps[0].ends_with(r#"bash {"command":"echo hi"}"#), "{steps:?}");
        assert!(steps[1].contains(" true hi\n[exit code 0"), "{steps:?}");

        let got = s.got();
        let (path, key) = match p {
            Proto::Responses => ("/v1/responses", ("authorization", format!("Bearer {KEY}"))),
            Proto::Chat => ("/v1/chat/completions", ("authorization", format!("Bearer {KEY}"))),
            Proto::Anthropic => ("/v1/messages", ("x-api-key", KEY.to_string())),
        };
        assert_eq!((got[0].path.as_str(), got[0].header(key.0)), (path, Some(key.1.as_str())));
        let (a, b) = (got[0].json(), got[1].json());
        assert_eq!((&a["model"], &a["stream"]), (&json!(format!("real-{}", p.name())), &json!(true)));
        let whole = a.to_string();
        assert!(whole.contains("You are an agent working in a plain loop") && whole.contains(t.transcript().to_str().unwrap()));
        assert_eq!(a["tools"].as_array().unwrap().len(), 1, "只有一个工具：{}", a["tools"]);
        match p {
            Proto::Responses => assert_eq!((&a["store"], &a["prompt_cache_key"]), (&json!(false), &json!(t.agent().id()))),
            Proto::Chat => assert_eq!(a["stream_options"], json!({"include_usage": true})),
            Proto::Anthropic => {
                assert_eq!(got[0].header("anthropic-version"), Some("2023-06-01"));
                assert_eq!(a["system"][0]["cache_control"], json!({"type": "ephemeral"}));
                assert_eq!(
                    b["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().last().unwrap()["cache_control"]["type"],
                    "ephemeral"
                );
            }
        }
        // 第二次请求：前面的一个字节没变，后面接着命令的结果和仪表
        let (x, y) = (talk(p, &a), talk(p, &b));
        let plain = |v: &[Value]| {
            serde_json::to_string(v)
                .unwrap()
                .replace(r#""cache_control":{"type":"ephemeral"},"#, "")
                .replace(r#","cache_control":{"type":"ephemeral"}"#, "")
        };
        assert!(plain(&y).starts_with(plain(&x).trim_end_matches(']')), "{p:?}\n{}\n{}", plain(&x), plain(&y));
        let tail = plain(&y[x.len()..]);
        assert!(tail.contains("hi\\n[exit code 0") && tail.contains("[meter] round 1 | context "), "{tail}");
        assert!(tail.contains("in 1,000 (cached 800) out 50 | $0.0008 | "), "{tail}");
        assert!(
            tail.contains("PRIVATE") == (p != Proto::Chat),
            "自己的思考原样带回去；一般的网关不认，不带：{tail}"
        );

        // 盘上那一份：只有自己能读，一条一行
        assert_eq!((mode(&t.transcript()), mode(&t.session())), (0o600, 0o700));
        let file = std::fs::read_to_string(t.transcript()).unwrap();
        assert!(file.starts_with(&format!("{{\"protocol\":\"{}\",\"items\":[\n", p.name())) && file.contains("做完了"));
        // 下一轮带着上一轮最后的仪表
        t.ok("再来");
        let last = talk(p, &s.body(2));
        let last = serde_json::to_string(&last[y.len()..]).unwrap();
        assert!(last.contains("[meter] round 2 | ") && last.contains("再来"), "{last}");
    }
}

/// 限流、对方出错、说到一半断了：都再试，字不重复进上下文；对方说要等太久的、钥匙不对的，不试。
#[test]
fn retries_only_what_can_be_retried() {
    for p in ALL {
        let whole = reply(p, "好了", &[]);
        let cut = whole[..whole.len() * 2 / 3].to_string();
        let s = Server::script(vec![
            Act::Http(429, vec![("Retry-After", "0".into())], json!({"error": {"message": "slow"}}).to_string()),
            fail(500, "oops"),
            fail(529, "busy"),
            Act::Sse(cut),
            Act::Sse(whole),
        ]);
        let mut t = T::new(&format!("retry-{}", p.name()), &s.url, p);
        t.ok("在吗");
        assert_eq!((s.got().len(), t.said().pop().as_deref()), (5, Some("好了")), "{p:?}");
        assert_eq!(std::fs::read_to_string(t.transcript()).unwrap().matches("好了").count(), 1);
        let same: Vec<Vec<Value>> = (0..5).map(|n| talk(p, &s.body(n))).collect();
        assert!(same.iter().all(|x| *x == same[0]), "重试发的是同一份");

        s.add([Act::Http(
            429,
            vec![("Retry-After", "3600".into())],
            json!({"error": {"message": "later"}}).to_string(),
        )]);
        assert!(t.failed("再来").contains("3600 秒"));
        s.add([fail(401, "bad key")]);
        assert!(t.failed("再来").contains("bad key"));
        assert_eq!(s.got().len(), 7);
        s.add((0..7).map(|_| fail(503, "down")));
        assert!(t.failed("再来").contains("试了 7 次"));
        // 没做成的几轮也没弄坏上下文
        s.add([say(p, "回来了")]);
        t.ok("现在呢");
        let last = talk(p, &s.body(14)).last().unwrap().to_string();
        assert!(last.contains("现在呢"), "{last}");
    }
}

/// 对方叫换个地址：不跟过去，钥匙和对话都不会到那边；也不当成忙去重试。
#[test]
fn redirects_are_not_followed() {
    for (p, status) in ALL.iter().flat_map(|p| [301, 302, 307, 308].map(|s| (*p, s))) {
        let there = Server::handler(move |_| say(p, "我在别处"));
        let s = Server::script(vec![Act::Http(status, vec![("Location", format!("{}/v1/x", there.url))], String::new())]);
        let mut t = T::new(&format!("moved-{}-{status}", p.name()), &s.url, p);
        let why = t.failed("在吗");
        assert!(why.contains(&format!("HTTP {status}")), "{why}");
        assert_eq!((s.got().len(), there.got().len()), (1, 0), "{p:?} {status}");
    }
}

/// 对方不肯流式、整个回一份 JSON：说清楚，不重试。类型那一行大小写怎么写都认。
#[test]
fn a_plain_json_answer_is_told_apart() {
    for kind in ["application/json", "Application/JSON; charset=utf-8"] {
        let json = |body: Value| Act::Http(200, vec![("Content-Type", kind.to_string())], body.to_string());
        let s = Server::script(vec![
            json(json!({"choices": []})),
            json(json!({"error": {"message": "nope", "code": "model_not_found"}})),
        ]);
        let mut t = T::new(&format!("plain-{}", kind.len()), &s.url, Proto::Chat);
        assert!(t.failed("在吗").contains("没有按流式回答"), "{kind}");
        assert!(t.failed("在吗").contains("nope"), "{kind}");
        assert_eq!(s.got().len(), 2, "{kind}");
    }
}

/// 说到一半叫停：马上回来，已经说的留着，下一轮告诉模型。
#[test]
fn stop_is_immediate() {
    for p in ALL {
        let whole = reply(p, "说到一半的话", &[]);
        let at = whole.find("的话").unwrap();
        let end = at + whole[at..].find("\n\n").unwrap() + 2;
        let s = Server::script(vec![Act::Hang(whole[..end].into()), say(p, "接着说")]);
        let mut t = T::new(&format!("stop-{}", p.name()), &s.url, p);
        let (stop, out) = (t.stop.clone(), t.out.clone());
        let h = std::thread::spawn(move || {
            while out.seen.lock().unwrap().texts.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            stop.set();
            Instant::now()
        });
        let e = t.turn("讲个长的");
        let took = h.join().unwrap().elapsed();
        assert_eq!(e.stopped, Stopped::Cancelled);
        assert!(took < Duration::from_secs(1), "{took:?}");
        t.ok("继续");
        let sent = serde_json::to_string(&talk(p, &s.body(1))).unwrap();
        assert!(
            sent.contains("说到一半") && sent.contains("[note] the person stopped the previous turn"),
            "{p:?} {sent}"
        );
    }
    // 在等重试的时候叫停
    let s = Server::handler(|_| Act::Http(429, vec![("Retry-After", "60".into())], "{}".into()));
    let mut t = T::new("stop-wait", &s.url, Proto::Chat);
    let stop = t.stop.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        stop.set();
    });
    let at = Instant::now();
    assert_eq!(t.turn("在吗").stopped, Stopped::Cancelled);
    assert!(at.elapsed() < Duration::from_secs(5));
    h.join().unwrap();
}

/// 跑着命令时叫停：前台的、后台的整组都没了，没跑到的调用也有交代，上下文照样能用。
#[test]
fn stop_takes_every_command_down() {
    let p = Proto::Anthropic;
    let s = Server::script(vec![
        run(p, "a", json!({"command": "echo $$ > bg; sleep 100", "detach": true})),
        Act::Sse(reply(
            p,
            "",
            &[
                ("b", "bash", json!({"command": "sleep 100 & echo $! > fg; wait"})),
                ("c", "bash", json!({"command": "echo never > never"})),
            ],
        )),
        say(p, "好"),
    ]);
    let mut t = T::new("stop-cmd", &s.url, p);
    let (stop, work) = (t.stop.clone(), t.dir.join("work"));
    let h = std::thread::spawn(move || {
        let pids = ["bg", "fg"].map(|f| wait_file(&work.join(f)).parse::<i32>().unwrap());
        stop.set();
        pids
    });
    assert_eq!(t.turn("跑").stopped, Stopped::Cancelled);
    assert!(h.join().unwrap().into_iter().all(gone));
    assert!(!t.dir.join("work/never").exists());
    t.ok("怎么样");
    let sent = serde_json::to_string(&talk(p, &s.body(2))).unwrap();
    assert!(
        sent.contains("cancelled by the user") && sent.contains("not run: the turn was stopped") && sent.contains("job 1 ended"),
        "{sent}"
    );
}

/// 模型用命令改自己的上下文：下一次发的就是它的版本，外面知道变小了；改坏的退回上一份，并且告诉它。
#[test]
fn the_model_edits_its_own_context() {
    for p in ALL {
        let edit = "/usr/bin/perl -0pi -e 's/x{1000,}/[cut]/g' \"$F\"";
        let s = Server::script(vec![
            run(p, "a", json!({"command": "head -c 20000 /dev/zero | tr '\\0' x"})),
            run(p, "b", json!({"command": edit})),
            run(p, "c", json!({"command": "echo '{broken' > \"$F\""})),
            say(p, "好"),
        ]);
        let mut t = T::new(&format!("edit-{}", p.name()), &s.url, p);
        // 台词里的 $F 换成真的路径
        let f = t.transcript();
        s.rewrite("$F", &f.to_string_lossy());
        t.ok("收拾一下");
        let sent: Vec<String> = (0..4).map(|n| serde_json::to_string(&talk(p, &s.body(n))).unwrap()).collect();
        assert!(sent[1].contains(&"x".repeat(5000)), "{p:?} 改之前是全的");
        assert!(
            sent[2].contains("[cut]") && !sent[2].contains(&"x".repeat(1000)) && sent[2].len() * 3 < sent[1].len(),
            "{p:?}"
        );
        let ctx = t.seen(|s| s.contexts.clone());
        assert!(ctx.len() == 1 && ctx[0].1 < ctx[0].0 && ctx[0].2, "{ctx:?}");
        assert!(
            sent[3].contains("[cut]") && sent[3].contains("[note] your version of transcript.json was not used: it is not valid JSON"),
            "{p:?}"
        );
        assert_eq!(std::fs::read_to_string(t.session().join("transcript.rejected.json")).unwrap(), "{broken\n");
        assert_eq!(mode(&f), 0o600, "又写回好的那一份");
    }
}

/// 看着对、对方却不收的改动：退回改之前的，再发一次，告诉模型为什么。
#[test]
fn an_edit_the_api_refuses_is_undone() {
    let p = Proto::Chat;
    let s = Server::script(vec![
        run(p, "a", json!({"command": "/usr/bin/perl -pi -e 's/original/changed/' \"$F\""})),
        fail(400, "messages[0] is not to my taste"),
        say(p, "好"),
    ]);
    let mut t = T::new("refused", &s.url, p);
    s.rewrite("$F", &t.transcript().to_string_lossy());
    t.ok("original words");
    let sent: Vec<String> = (0..3).map(|n| serde_json::to_string(&talk(p, &s.body(n))).unwrap()).collect();
    assert!(sent[1].contains("changed words"));
    assert!(
        sent[2].contains("original words") && sent[2].contains("the model API rejected your edited transcript.json"),
        "{}",
        sent[2]
    );
    // 不是模型改出来的 400：没有能退的，说清楚
    s.add([fail(400, "no such thing")]);
    assert!(t.failed("再来").contains("no such thing"));
}

/// 中途换模型、换接口：前面的话都在，私有的思考一个字不带过去，工具调用和结果还配得上。
#[test]
fn switching_models_drops_private_thinking() {
    for (from, to) in [
        (Proto::Responses, Proto::Anthropic),
        (Proto::Anthropic, Proto::Chat),
        (Proto::Chat, Proto::Responses),
        (Proto::Anthropic, Proto::Responses),
    ] {
        let s = Server::script(vec![
            Act::Sse(reply(from, "先看看", &[("call|1", "bash", json!({"command": "echo hi"}))])),
            say(from, "看完了"),
            say(to, "我接着"),
        ]);
        let mut t = T::new(&format!("switch-{}-{}", from.name(), to.name()), &s.url, from);
        t.ok("第一句");
        assert!(t.agent().switch().set("nope").is_err());
        t.agent().switch().set(&id(to)).unwrap();
        t.ok("第二句");
        assert_eq!(t.agent().model(), id(to));
        let sent = talk(to, &s.body(2));
        finyard_freehand::wire::pieces::check(to, &sent).unwrap();
        let sent = serde_json::to_string(&sent).unwrap();
        for want in ["第一句", "先看看", "echo hi", "exit code 0", "看完了", "第二句", "[meter] round 2"] {
            assert!(sent.contains(want), "{from:?} → {to:?} 少了 {want}：{sent}");
        }
        assert!(!sent.contains("PRIVATE") && !sent.contains("reasoning"), "{from:?} → {to:?} {sent}");
        assert!(
            std::fs::read_to_string(t.transcript())
                .unwrap()
                .starts_with(&format!("{{\"protocol\":\"{}\"", to.name()))
        );
    }
}

/// 对方不认带回去的思考：去掉再发一次就行，不用人管。
#[test]
fn refused_thinking_is_dropped() {
    for (p, why) in [
        (Proto::Anthropic, "messages.1.content.0: Invalid `signature` in `thinking` block"),
        (Proto::Responses, "The encrypted content could not be verified"),
    ] {
        let s = Server::script(vec![say(p, "一"), fail(400, why), say(p, "二")]);
        let mut t = T::new(&format!("sig-{}", p.name()), &s.url, p);
        t.ok("1");
        t.ok("2");
        assert!(s.body(1).to_string().contains("PRIVATE") && !s.body(2).to_string().contains("PRIVATE"), "{p:?}");
    }
}

/// 平时不压缩；对方说装不下了才压一次：最近的原样留着，原文另存，之后接着做完。
#[test]
fn compacts_only_as_a_last_resort() {
    for p in ALL {
        let big = |n: u32| {
            run(
                p,
                &format!("c{n}"),
                json!({"command": format!("echo step{n}; head -c 9000 /dev/zero | tr '\\0' y")}),
            )
        };
        let mut acts: Vec<Act> = (0..8).map(big).collect();
        acts.extend([fail(400, "prompt is too long: 1 > 2"), say(p, "SUMMARY of the work"), say(p, "接着做完了")]);
        let s = Server::script(acts);
        let mut t = T::new(&format!("full-{}", p.name()), &s.url, p);
        t.ok("做八步，别碰 main");
        assert_eq!(s.got().len(), 11, "{p:?}");
        let ask = s.body(9);
        assert!(
            ask.get("tools").is_none() && ask.to_string().contains("hand-over notes") && ask.to_string().contains("step0"),
            "{p:?}"
        );
        let sent = serde_json::to_string(&talk(p, &s.body(10))).unwrap();
        for want in ["SUMMARY of the work", "别碰 main", "step7"] {
            assert!(sent.contains(want), "{p:?} 少了 {want}");
        }
        assert!(!sent.contains("step0") && sent.len() * 2 < serde_json::to_string(&talk(p, &s.body(8))).unwrap().len());
        assert!(std::fs::read_to_string(t.session().join("archive-1.json")).unwrap().contains("step0"));
        assert_eq!(mode(&t.session().join("archive-1.json")), 0o600);
        let c = t.seen(|s| (s.contexts.clone(), s.texts.iter().any(|t| t.1.contains("SUMMARY"))));
        assert!(c.0.len() == 1 && !c.0[0].2 && !c.1, "摘要不当成回答给人看：{c:?}");
    }
    // 开了 `compact` 的，到了那么多就压，不等对方说
    let p = Proto::Chat;
    let mut acts: Vec<Act> = (0..4)
        .map(|n| run(p, &format!("c{n}"), json!({"command": "head -c 9000 /dev/zero | tr '\\0' y"})))
        .collect();
    acts.extend([say(p, "SUMMARY"), say(p, "好")]);
    let s = Server::script(acts);
    let mut cfg = json!({"model": id(p), "models": models(&s.url), "compact": true, "compact_at": 0.5});
    cfg["models"][1]["context_window"] = 2000.into();
    let mut t = T::with("compact-on", cfg);
    t.ok("做");
    assert!(s.got().iter().any(|g| g.body.contains("hand-over notes")));
}

/// 拒绝：不跑，告诉模型；以后都允许：只管同一类，重起会话还记得；没人答就叫停：不跑。
#[test]
fn a_person_decides_what_runs() {
    let p = Proto::Responses;
    let one = |c: &str| [run(p, "a", json!({"command": c})), say(p, "好")];
    let s = Server::script(one("touch no").into());
    let mut t = T::new("permit", &s.url, p);
    t.choose(Some(Choice::No));
    t.ok("1");
    assert!(!t.dir.join("work/no").exists() && s.body(1).to_string().contains("the person declined this command"));
    s.add(one("git status -s"));
    t.choose(Some(Choice::Always));
    t.ok("2");
    let asked = t.seen(|s| std::mem::take(&mut s.asked));
    assert_eq!((asked.len(), &asked[1].0), (2, &json!({"command": "git status -s"})));
    assert!(asked[1].1.contains("以「git status」开头、选项只有 -s 的简单命令"), "{}", asked[1].1);
    let id = t.agent().id().to_string();
    t.open(Some(&id)).unwrap();
    t.choose(Some(Choice::No));
    s.add(one("git status -s src"));
    s.add(one("git status --porcelain"));
    t.ok("3");
    assert!(t.seen(|s| s.asked.is_empty()), "说过以后都允许");
    t.ok("4");
    assert_eq!(t.seen(|s| s.asked.len()), 1, "没批过的选项还问");
    // 一直没人答：叫停就回来，不跑
    t.choose(None);
    s.add(one("touch no"));
    let (stop, out) = (t.stop.clone(), t.out.clone());
    let h = std::thread::spawn(move || {
        while out.seen.lock().unwrap().asked.len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.set();
    });
    assert_eq!(t.turn("5").stopped, Stopped::Cancelled);
    h.join().unwrap();
    assert!(!t.dir.join("work/no").exists());
}

/// 后台的命令：当场回来，之后做完了在下一轮告诉模型。
#[test]
fn background_jobs_report_back() {
    let p = Proto::Chat;
    let s = Server::script(vec![
        run(p, "a", json!({"command": "while [ ! -e go ]; do sleep 0.02; done; echo built", "detach": true})),
        say(p, "在后台编着"),
        say(p, "编好了"),
    ]);
    let mut t = T::new("bg", &s.url, p);
    let at = Instant::now();
    t.ok("编");
    assert!(at.elapsed() < Duration::from_secs(5) && s.body(1).to_string().contains("job 1 is running in the background"));
    std::fs::write(t.dir.join("work/go"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !t.seen(|s| s.steps.iter().any(|x| x.contains("true built"))) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(10));
    }
    t.ok("好了吗");
    assert!(s.body(2).to_string().contains("[note] job 1 ended: exit code 0"));
}

/// 重起以后接着说：上下文、花费、模型都在；会话没了、号是别处的，开新的并且说清楚。
#[test]
fn a_session_can_be_resumed() {
    let p = Proto::Responses;
    let s = Server::script(vec![say(p, "记住了"), say(p, "海棠")]);
    let mut t = T::new("resume", &s.url, p);
    let cost = t.ok("记住：海棠").cost.unwrap();
    let id = t.agent().id().to_string();
    t.open(Some(&id)).unwrap();
    assert_eq!((t.how.clone(), t.agent().id()), (How::Resumed, id.as_str()));
    assert!((t.ok("哪个词").cost.unwrap() - 2.0 * cost).abs() < 1e-12);
    let sent = talk(p, &s.body(1));
    assert_eq!(sent[..2], talk(p, &s.body(0))[..].iter().cloned().chain([sent[1].clone()]).collect::<Vec<_>>());
    assert!(serde_json::to_string(&sent).unwrap().contains("记住了"));
    // 设置里没有这个模型了：用默认的，说一声
    t.agent().switch().set("m-chat").unwrap();
    s.add([say(Proto::Chat, "好")]);
    t.ok("换");
    t.cfg = json!({"model": "m-responses", "models": [models(&s.url)[0].clone()]});
    assert!(t.open(Some(&id)).unwrap().unwrap().contains("m-chat"));
    assert_eq!(t.agent().model(), "m-responses");
    for bad in ["fh-00", "../../etc", "s-1", "fh-", "fh-../x"] {
        t.open(Some(bad)).unwrap();
        assert!(matches!(t.how, How::Lost(_)), "{bad}");
    }
    std::fs::write(t.home().join(format!("sessions/{id}/state.json")), "{").unwrap();
    t.open(Some(&id)).unwrap();
    assert!(matches!(&t.how, How::Lost(w) if w.contains("读不懂")));
}

/// 钥匙哪里都不留：命令的环境里没有，打印出来的、模型说出来的都盖掉，会话目录、日志里也没有。
#[test]
fn keys_never_show_up() {
    for p in ALL {
        let (a, b) = KEY.split_at(9);
        let mut words = reply(p, "XY", &[]);
        // 分在两截里说出来
        words = words
            .replace("\"X\"", &format!("{:?}", format!("它是 {a}")))
            .replace("\"Y\"", &format!("{b:?}"));
        let s = Server::script(vec![
            run(
                p,
                "a",
                json!({"command": format!("cat ../home/api_keys.json; echo {a}'{b}'; env | grep -c TEST_KEY; echo \"other=[$OTHER]\"")}),
            ),
            Act::Sse(words),
        ]);
        let mut t = T::new(&format!("key-{}", p.name()), &s.url, p);
        let id = t.agent().id().to_string();
        std::fs::write(
            t.home().join("api_keys.json"),
            json!({"OTHER": "another-secret-key", "TEST_KEY": KEY}).to_string(),
        )
        .unwrap();
        t.open(Some(&id)).unwrap();
        assert_eq!(mode(&t.home().join("api_keys.json")), 0o600, "别人也读得到的收紧");
        t.ok("钥匙是什么");
        assert!(s.got()[0].headers.iter().any(|h| h.1.contains(KEY)));
        let sent = s.got()[1].body.clone();
        assert!(
            sent.contains("[redacted]") && !sent.contains(KEY) && !sent.contains("another-secret-key"),
            "{sent}"
        );
        assert!(sent.contains("other=[]"), "只在 api_keys.json 里写着的名字，环境里的也不带过去：{sent}");
        let seen = t.seen(|s| format!("{:?}{:?}{:?}", s.texts, s.steps, s.logs));
        assert!(!seen.contains(KEY) && !seen.contains("another-secret-key"), "{seen}");
        assert_eq!(t.said().last().unwrap(), "它是 [redacted]");
        let left = files_with(&t.home().join("sessions"), "another-secret-key");
        assert!(left.is_empty(), "{left:?}");
    }
}

/// 有的网关不认「报用量」：去掉再发，之后都不带。没给编号的工具调用、写坏了的参数也过得去。
#[test]
fn odd_gateways() {
    let p = Proto::Chat;
    let call = |args: &str| {
        let d = json!({"choices": [{"delta": {"tool_calls": [{"function": {"name": "bash", "arguments": args}}]}, "finish_reason": "tool_calls"}]});
        Act::Sse(sse(&[d]))
    };
    let s = Server::script(vec![
        fail(400, "Unrecognized request argument supplied: stream_options"),
        call(r#"{"command":"echo hi"}"#),
        call(r#"{"command":"#),
        call(r#"{"cmd":"x"}"#),
        say(p, "好"),
    ]);
    let mut t = T::new("odd", &s.url, p);
    t.ok("跑");
    assert!(s.body(0).get("stream_options").is_some() && (1..5).all(|n| s.body(n).get("stream_options").is_none()));
    let sent = talk(p, &s.body(4));
    finyard_freehand::wire::pieces::check(p, &sent).unwrap();
    let text = serde_json::to_string(&sent).unwrap();
    assert!(text.contains("the arguments are not valid JSON") && text.contains("missing command"), "{text}");
    // 不是流式的回答、不认识的工具、空的回答
    s.add([Act::Http(200, vec![], json!({"choices": []}).to_string())]);
    assert!(t.failed("再来").contains("流式"));
    s.add([Act::Sse(reply(p, "", &[("z", "approve", json!({}))])), say(p, "")]);
    t.ok("再来");
    assert!(s.got().last().unwrap().body.contains("there is no tool called approve"));
}

/// 到了输出上限、对方不肯答：说得出原因，不当成做完了；没写完的调用不跑。
#[test]
fn cut_and_refused_replies() {
    let p = Proto::Anthropic;
    let cut = reply(p, "", &[("a", "bash", json!({"command": "touch no"}))]).replace(r#""stop_reason":"tool_use""#, r#""stop_reason":"max_tokens""#);
    let s = Server::script(vec![Act::Sse(cut), Act::Sse(reply(p, "说到这", &[]).replace("end_turn", "max_tokens"))]);
    let mut t = T::new("cut", &s.url, p);
    assert!(t.failed("写").contains("输出上限"));
    assert!(!t.dir.join("work/no").exists() && s.body(1).to_string().contains("cut off at the output limit"));
    s.add([Act::Sse(reply(p, "", &[]).replace("end_turn", "refusal"))]);
    assert!(t.failed("写").contains("不肯答"));
    s.add([say(p, "好")]);
    t.ok("换个说法");
}
