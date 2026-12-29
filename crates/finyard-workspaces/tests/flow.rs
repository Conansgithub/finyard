//! 工作区总览插件的进程级测试：测试自己当主程序和两个 `agent` 提供方（一个 v1、一个 v1.1）。
//! `host.worktree` 的调用转给核心的实现，在临时仓库里真的跑 `git`。
#[path = "../../finyard-chat/tests/common/mod.rs"]
mod common;
use common::*;
use finyard_chat::fleet::Id;
use finyard_chat::jump::{self, Jump};
use finyard_plugin::serde_json::{self, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_finyard-workspaces");
const V1: &str = "mock.v1";
const ACP: &str = "finyard.acp";
const WT: &str = "host.worktree";

/// `host.worktree` 真的跑 `git`，别的（`agent` 的调用）留给测试。
fn real_git(r: &mut Rig) {
    r.auto = Some(Box::new(|m| (m["cap"] == WT).then(|| (worktree(m), vec![]))));
}

fn start(tmp: &Tmp) -> Rig {
    std::fs::create_dir_all(tmp.0.join("data/finyard.chat")).unwrap();
    let mut r = Rig::start(BIN, "finyard.workspaces", Some(&tmp.0.join("data/finyard.workspaces")));
    real_git(&mut r);
    r
}

/// 直接写好登记再起，省得每个测试都点一遍。
fn start_with(tmp: &Tmp, roots: &[&Path]) -> Rig {
    let dir = tmp.0.join("data/finyard.workspaces");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("repos.json"), json!({"v": 1, "repos": roots}).to_string()).unwrap();
    start(tmp)
}

fn sum(conv: &str, cwd: &str, extra: Value) -> Value {
    let mut v = json!({"conv": conv, "title": format!("对话 {conv}"), "cwd": cwd, "state": "idle", "updated_ms": finyard_chat::now_ms(),
        "rev": 1, "bars": [], "queued": [], "turns": 2, "total_usd": 0.5, "bg": 0});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn come_up(r: &mut Rig, id: &str, sums: Vec<Value>) {
    let (name, info) = if id == V1 {
        ("Mock V1", json!({"today_usd": 1.25, "version": "2.1", "models": []}))
    } else {
        let caps = json!({"resume": true, "set_model": false, "budget_usd": false, "choices": false, "mcp_inject": true, "idle_stop_cfg": true});
        (
            "ACP",
            json!({"provider": "acp", "backends": ["agy", "freehand"], "today_usd": 0, "models": [], "capabilities": caps}),
        )
    };
    r.peer(id, name, "up");
    let l = r.call(id, "list");
    r.ok(&l, json!({"list": sums, "rev": 1, "more": false}));
    let s = r.call(id, "sessions");
    r.ok(&s, json!(null));
    r.emit(id, "info", info);
    r.drain(400);
}

/// 等到 `f` 说行，再等插件把手上这一轮发完：画一次要发好几条，行到了，详情可能还在路上。
fn wait(r: &mut Rig, what: &str, ms: u64, f: impl FnMut(&Rig) -> bool) {
    r.until(what, ms, f);
    r.drain(0);
}

/// 列表的样子：组名写成「#名字 几个」，别的写成「标题|带颜色的字|第二行」。
fn rows(r: &Rig, view: u64) -> Vec<String> {
    let t = |v: &Value, k: &str| v[k].as_str().unwrap().to_string();
    r.prop(view, "rows")
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| {
                    if x["group"] == true {
                        format!("#{} {}", t(x, "gtext"), t(x, "gcount"))
                    } else {
                        format!("{}|{}|{}", t(x, "title"), t(x, "hl"), t(x, "sub"))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn key_of(r: &Rig, view: u64, title: &str) -> String {
    let rows = r.prop(view, "rows");
    let row = rows.as_array().unwrap().iter().find(|x| x["title"] == title);
    row.unwrap_or_else(|| panic!("没有 {title} 这一行：{rows:?}"))["key"].as_str().unwrap().into()
}

fn kv(r: &Rig, view: u64, k: &str) -> String {
    let d = r.prop(view, "d");
    d["kvs"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["k"] == k))
        .map_or("（没有）".into(), |x| x["v"].as_str().unwrap().into())
}

fn select(r: &mut Rig, view: u64, title: &str) {
    let k = key_of(r, view, title);
    r.cb(view, "select", json!([k]));
    wait(r, "选中", 3000, |r| {
        r.prop(view, "rows").as_array().unwrap().iter().any(|x| x["sel"] == true && x["title"] == title)
    });
}

fn act(r: &mut Rig, view: u64, what: &str) {
    let acts = r.prop(view, "d")["acts"].clone();
    assert!(acts.as_array().unwrap().iter().any(|a| a["key"] == what), "详情里没有 {what} 这个按钮：{acts}");
    r.cb(view, "act", json!([what]));
}

/// 到现在为止发出去的 `method` 调用的参数。
fn sent(r: &Rig, method: &str) -> Vec<Value> {
    r.log
        .iter()
        .filter(|m| m["t"] == "call" && m["cap"] == WT && m["method"] == method)
        .map(|m| m["args"].clone())
        .collect()
}

fn branches(root: &Path) -> String {
    git(root, &["branch", "--format=%(refname:short)"])
}

/// 整个闭环：登记（从子文件夹选）→ 新建 → 看改动、领先落后 → 清理（有改动先拦，确认了才删）→ 分支还在。
#[test]
fn register_create_inspect_clean() {
    let tmp = Tmp::new("loop");
    let root = repo(&tmp, "shop");
    std::fs::create_dir_all(root.join("src/deep")).unwrap();
    let mut r = start(&tmp);
    r.open(1);
    r.cb(1, "show", json!([1]));
    // 不在 git 里的不登记
    r.cb(1, "add-repo", json!([]));
    r.pick(Some(&tmp.path("data")));
    wait(&mut r, "说不在 git 里", 3000, |r| r.notes().iter().any(|t| t.contains("不在 git 仓库里")));
    r.cb(1, "add-repo", json!([]));
    r.pick(Some(&tmp.path("shop/src/deep")));
    wait(&mut r, "登记好", 5000, |r| rows(r, 1) == ["#shop 1", "main||干净"]);
    let saved: Value = serde_json::from_slice(&std::fs::read(tmp.0.join("data/finyard.workspaces/repos.json")).unwrap()).unwrap();
    assert_eq!(saved, json!({"v": 1, "repos": [tmp.path("shop")]}));

    // 新建：打字时看到会建在哪；空的不给建
    r.cb(1, "form-open", json!([]));
    r.cb(1, "create", json!(["  ", "", false]));
    wait(&mut r, "要写分支名", 3000, |r| r.prop(1, "form")["err"] == "写一个分支名");
    r.cb(1, "form-edit", json!(["task/login"]));
    wait(&mut r, "看到路径", 3000, |r| r.prop(1, "form")["path"] == tmp.path("shop-task-login"));
    r.cb(1, "create", json!(["task/login", "", false]));
    wait(&mut r, "建好", 8000, |r| rows(r, 1) == ["#shop 2", "main||干净", "task/login||干净"]);
    let wt = tmp.0.join("shop-task-login");
    assert!(wt.join("a.txt").is_file());
    assert_eq!(r.prop(1, "form")["open"], false);
    assert_eq!(
        (r.prop(1, "d")["name"].clone(), kv(&r, 1, "分支")),
        (json!("shop/task/login"), "task/login".into())
    );
    assert_eq!(kv(&r, 1, "和上游"), "没有上游分支");

    // 建过的分支再给起点：说清楚，表还开着
    r.cb(1, "form-open", json!([]));
    r.cb(1, "create", json!(["task/login", "main", false]));
    wait(&mut r, "说分支有了", 5000, |r| {
        r.prop(1, "form")["err"].as_str().unwrap().contains("已经有了")
    });
    assert_eq!(
        (r.prop(1, "form")["open"].clone(), r.prop(1, "form")["busy"].clone()),
        (json!(true), json!(false))
    );
    r.cb(1, "form-close", json!([]));

    // 改动、领先落后
    git(&wt, &["branch", "-q", "--set-upstream-to=main"]);
    std::fs::write(wt.join("b.txt"), "b").unwrap();
    git(&wt, &["add", "b.txt"]);
    git(&wt, &["commit", "-q", "-m", "work"]);
    std::fs::write(root.join("c.txt"), "c").unwrap();
    git(&root, &["add", "c.txt"]);
    git(&root, &["commit", "-q", "-m", "other"]);
    std::fs::write(wt.join("a.txt"), "changed").unwrap();
    std::fs::write(wt.join("new.txt"), "new").unwrap();
    r.cb(1, "refresh", json!([]));
    wait(&mut r, "看到改动", 5000, |r| rows(r, 1)[2] == "task/login||有改动 2 · 领先 1 · 落后 1");
    select(&mut r, 1, "task/login");
    assert_eq!(
        (kv(&r, 1, "改动"), kv(&r, 1, "和上游")),
        ("没暂存 1、没跟踪 1".into(), "main · 领先 1 · 落后 1".into())
    );

    // 清理：第一个框取消，什么都不调
    act(&mut r, 1, "clean");
    let c = r.confirm(Some(1));
    assert!(
        c["text"].as_str().unwrap().contains(&tmp.path("shop-task-login")) && c["danger"].is_null(),
        "{c}"
    );
    r.drain(100);
    assert!(sent(&r, "remove").is_empty());
    // 第一个框答了，核心说有改动：弹危险的第二个；取消就留着
    act(&mut r, 1, "clean");
    r.confirm(Some(0));
    let c = r.confirm(Some(1));
    assert!(c["danger"] == 0 && c["text"].as_str().unwrap().contains("没暂存 1、没跟踪 1"), "{c}");
    r.drain(100);
    assert_eq!(sent(&r, "remove").iter().map(|a| a["force"].clone()).collect::<Vec<_>>(), [json!(false)]);
    assert!(wt.join("new.txt").is_file(), "没答应就删了");
    // 框开着的时候又多了改动：不照旧的答案删，重新问
    act(&mut r, 1, "clean");
    r.confirm(Some(0));
    wait(&mut r, "第二个框", 5000, |r| r.confirms() == 5);
    std::fs::write(wt.join("late.txt"), "late").unwrap();
    r.confirm(Some(0));
    wait(&mut r, "重新问", 5000, |r| r.confirms() == 6);
    assert!(wt.is_dir() && sent(&r, "remove").iter().all(|a| a["force"] == false));
    let c = r.confirm(Some(0));
    assert!(c["text"].as_str().unwrap().contains("没跟踪 2"), "{c}");
    wait(&mut r, "删掉", 8000, |r| rows(r, 1) == ["#shop 1", "main||干净"]);
    assert!(!wt.exists());
    assert_eq!(sent(&r, "remove").iter().filter(|a| a["force"] == true).count(), 1);
    assert!(branches(&root).contains("task/login"), "分支要留着");

    // 干净的：一个普通确认就清掉；再建同名分支是签出它
    r.cb(1, "form-open", json!([]));
    r.cb(1, "create", json!(["task/login", "", false]));
    wait(&mut r, "签出旧分支", 8000, |r| rows(r, 1).len() == 3);
    assert!(wt.join("b.txt").is_file(), "应该是原来那个分支");
    wait(&mut r, "选中新的", 3000, |r| r.prop(1, "d")["name"] == "shop/task/login");
    // 忽略的文件不算改动，核心不拦：确认框里要先说会一起删
    std::fs::write(root.join(".git/info/exclude"), ".env\n").unwrap();
    std::fs::write(wt.join(".env"), "x").unwrap();
    act(&mut r, 1, "clean");
    let c = r.confirm(Some(0));
    assert!(c["text"].as_str().unwrap().contains("被 git 忽略的文件"), "{c}");
    wait(&mut r, "清掉", 8000, |r| rows(r, 1).len() == 2);
    assert_eq!((r.confirms(), wt.exists()), (7, false));
    // 不在任何分支上的：第一个框就是危险的，说清楚提交会找不到
    git(&root, &["worktree", "add", "-q", "--detach", &tmp.path("shop-loose")]);
    r.cb(1, "refresh", json!([]));
    wait(&mut r, "游离的", 5000, |r| rows(r, 1).len() == 3 && rows(r, 1)[2].ends_with("||干净"));
    let loose = rows(&r, 1)[2].split('|').next().unwrap().to_string();
    assert!(loose.starts_with("游离 "), "{loose}");
    select(&mut r, 1, &loose);
    act(&mut r, 1, "clean");
    let c = r.confirm(Some(1));
    assert!(c["danger"] == 0 && c["text"].as_str().unwrap().contains("不在任何分支上"), "{c}");
    // 主工作区没有清理按钮，硬调也不删
    select(&mut r, 1, "main");
    let acts = r.prop(1, "d")["acts"].clone();
    assert!(!acts.to_string().contains("clean"));
    r.cb(1, "act", json!(["clean"]));
    r.drain(150);
    assert_eq!(r.confirms(), 8);
    assert!(root.join("a.txt").is_file());
    assert!(r.rejected.is_empty(), "{:?}", r.rejected);
}

/// 三个视图同时在一个仓库里各建一个工作区：路径不撞、分支各是各的；各挂一个会话，改一个不影响别的。
#[test]
fn three_worktrees_at_once_stay_apart() {
    let tmp = Tmp::new("three");
    let root = repo(&tmp, "shop");
    // 前两个都会排成 `shop-a-b`，撞了要让开
    let names = ["a/b", "a-b", "a_b"];
    let mut r = start_with(&tmp, &[&root]);
    for v in 1..=3 {
        r.open(v);
        r.cb(v, "show", json!([1]));
    }
    wait(&mut r, "读到仓库", 5000, |r| rows(r, 1) == ["#shop 1", "main||干净"]);
    r.drain(100);
    // 这几个调用自己回：同时真的跑
    r.auto = None;
    for (i, b) in names.iter().enumerate() {
        r.cb(i as u64 + 1, "form-open", json!([]));
        r.cb(i as u64 + 1, "create", json!([b, "", false]));
    }
    wait(&mut r, "先来两个", 5000, |r| r.calls.len() == 2);
    r.drain(200);
    assert_eq!(r.calls.len(), 2, "同时最多占核心两个位置");
    let two: Vec<Value> = std::mem::take(&mut r.calls);
    let done: Vec<Value> = std::thread::scope(|s| {
        let all: Vec<_> = two
            .iter()
            .map(|c| s.spawn(move || worktree(c).unwrap_or_else(|e| panic!("{c}：{e:?}"))))
            .collect();
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_ne!(two[0]["args"]["path"], two[1]["args"]["path"]);
    real_git(&mut r);
    for (c, v) in two.iter().zip(done) {
        r.ok(c, v);
    }
    wait(&mut r, "三个都好了", 10_000, |r| {
        rows(r, 1).len() == 5 && rows(r, 1).iter().filter(|x| x.ends_with("||干净")).count() == 4
    });
    let list = worktree(&json!({"method": "list", "args": {"repo_root": root}})).unwrap();
    let mine: Vec<(String, String, PathBuf)> = names
        .iter()
        .map(|b| {
            let w = list["list"]
                .as_array()
                .unwrap()
                .iter()
                .find(|w| w["branch"] == *b)
                .unwrap_or_else(|| panic!("没有 {b}：{list}"));
            (b.to_string(), w["wt_id"].as_str().unwrap().into(), PathBuf::from(w["path"].as_str().unwrap()))
        })
        .collect();
    let ids: std::collections::BTreeSet<&String> = mine.iter().map(|x| &x.1).collect();
    assert_eq!(ids.len(), 3);

    // 两个挂 v1.1 的会话（带 wt_id），一个挂 v1 的（只有文件夹，而且是子文件夹）
    let at = |i: usize| mine[i].2.to_str().unwrap().to_string();
    let v11 = |i: usize, b: &str| json!({"worktree": mine[i].1, "backend": b, "state_5": "working", "branch": mine[i].0});
    come_up(&mut r, ACP, vec![sum("s0", &at(0), v11(0, "agy")), sum("s1", &at(1), v11(1, "freehand"))]);
    come_up(&mut r, V1, vec![sum("s2", &format!("{}/sub", at(2)), json!({"state": "waiting"}))]);
    let sub = |r: &Rig, b: &str| rows(r, 1).into_iter().find(|x| x.starts_with(&format!("{b}|"))).unwrap();
    assert_eq!(sub(&r, names[0]), format!("{}||干净 · 1 个在干活", names[0]));
    assert_eq!(sub(&r, names[1]), format!("{}||干净 · 1 个在干活", names[1]));
    assert_eq!(sub(&r, names[2]), format!("{}||干净 · 1 个等你", names[2]));
    // 改第一个里的文件：别的两个、主工作区还是干净的
    std::fs::write(mine[0].2.join("a.txt"), "x").unwrap();
    r.cb(1, "refresh", json!([]));
    wait(&mut r, "看到改动", 5000, |r| sub(r, names[0]).contains("有改动 1"));
    r.drain(300);
    assert!(sub(&r, names[1]).contains("||干净") && sub(&r, names[2]).contains("||干净") && sub(&r, "main").contains("||干净"));
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
    // 详情里列着它自己的会话，点了在总览里选中
    select(&mut r, 1, names[2]);
    let here = r.prop(1, "d")["here"].clone();
    assert_eq!((here.as_array().unwrap().len(), &here[0]["title"]), (1, &json!("对话 s2")));
    assert_eq!((&here[0]["hl"], &here[0]["sub"]), (&json!("等你"), &json!("Mock V1 · $0.50")));
    r.cb(1, "find", json!([here[0]["key"]]));
    wait(&mut r, "总览里选中", 3000, |r| {
        r.prop(1, "tab") == 0 && r.prop(1, "d")["name"] == "对话 s2"
    });
    assert_eq!(kv(&r, 1, "工作区"), format!("shop/{}", names[2]));
    // 有会话正忙着时清理：第一个框就是危险的
    r.cb(1, "act", json!(["goto"]));
    wait(&mut r, "到工作区", 3000, |r| r.prop(1, "tab") == 1);
    act(&mut r, 1, "clean");
    let c = r.confirm(Some(1));
    assert!(c["danger"] == 0 && c["text"].as_str().unwrap().contains("1 个会话正在里面干活或者等着"), "{c}");
}

/// 5 态：事件来了换组；从在干活停下来时重看它那个工作区；提供方进程没了，名下全是已停，回来再对。
#[test]
fn five_states_follow_events_and_exits() {
    let tmp = Tmp::new("states");
    let root = repo(&tmp, "shop");
    let mut r = start_with(&tmp, &[&root]);
    r.open(1);
    let at = root.to_str().unwrap();
    let st = |rev: u64, st: &str| sum("x", at, json!({"state_5": st, "backend": "agy", "rev": rev}));
    come_up(&mut r, V1, vec![sum("old", "/elsewhere/lib", json!({"state": "off"}))]);
    come_up(&mut r, ACP, vec![st(1, "idle")]);
    assert_eq!(
        rows(&r, 1),
        [
            "#空闲 1",
            "对话 x||shop/main · agy（ACP） · 常驻 · 2 轮",
            "#已停 1",
            "对话 old||lib · Mock V1 · 已回收 · $0.50"
        ]
    );
    let looks = |r: &Rig| sent(r, "status").len();
    for (i, (s5, group)) in [
        ("waiting_human", "#等你 1"),
        ("working", "#在干活 1"),
        ("waiting_agent", "#等别的代理 1"),
        ("working", "#在干活 1"),
        ("idle", "#空闲 1"),
        ("stopped", "#已停 2"),
    ]
    .iter()
    .enumerate()
    {
        let was = rows(&r, 1)[0].clone();
        let before = looks(&r);
        r.emit(ACP, "summaries", json!({"list": [st(i as u64 + 2, s5)]}));
        wait(&mut r, group, 2000, |r| rows(r, 1)[0] == *group);
        r.drain(100);
        assert_eq!(looks(&r) - before, usize::from(was.starts_with("#在干活")), "{was} → {group}");
        // 几点进的状态从换的那一刻算，不看摘要的时间
        let since = r.prop(1, "rows")[1]["since"].clone();
        assert!(*s5 == "stopped" || since.as_str().unwrap().starts_with("0 秒"), "{since}");
    }
    // 倒计时、花费、后台命令都写出来
    let soon = finyard_chat::now_ms() + 12 * 60_000 + 30_000;
    let mut x = st(20, "idle");
    (x["idle_deadline_ms"], x["bg"]) = (json!(soon), json!(1));
    r.emit(ACP, "summaries", json!({"list": [x]}));
    wait(&mut r, "倒计时", 2000, |r| {
        rows(r, 1)[1] == "对话 x||shop/main · agy（ACP） · 12 分钟后回收 · 后台 1 个命令 · 2 轮"
    });
    select(&mut r, 1, "对话 x");
    assert_eq!(
        (kv(&r, 1, "进程"), kv(&r, 1, "代理"), kv(&r, 1, "用量")),
        ("12 分钟后回收".into(), "agy（ACP）".into(), "2 轮".into())
    );
    // 提供方的进程退了：马上全是已停，别的提供方不动
    r.emit(ACP, "summaries", json!({"list": [st(21, "working")]}));
    wait(&mut r, "在干活", 2000, |r| rows(r, 1)[0] == "#在干活 1");
    let t = Instant::now();
    r.peer(ACP, "ACP", "down");
    wait(&mut r, "已停", 2000, |r| rows(r, 1)[0] == "#已停 2");
    assert!(t.elapsed() < Duration::from_millis(600), "退出 {:?} 以后才显示", t.elapsed());
    assert_eq!(r.str(1, "banner"), "ACP 插件在重启");
    assert!(
        rows(&r, 1).iter().any(|x| x.starts_with("对话 x||shop/main · agy（ACP） · 插件没在跑")),
        "{:?}",
        rows(&r, 1)
    );
    come_up(&mut r, ACP, vec![st(1, "waiting_human")]);
    assert_eq!(
        (rows(&r, 1)[0].as_str(), rows(&r, 1)[1].as_str()),
        ("#等你 1", "对话 x||shop/main · agy（ACP） · 2 轮")
    );
    // v1 的接不上单独说
    r.emit(
        V1,
        "summaries",
        json!({"list": [sum("old", "/elsewhere/lib", json!({"state": "broken", "rev": 9}))]}),
    );
    wait(&mut r, "接不上", 2000, |r| {
        rows(r, 1).contains(&"对话 old|接不上|lib · Mock V1 · $0.50".to_string())
    });
}

/// 一键打开、在工作区里开新对话：写进对话插件的收件箱；没人拿时告诉人去开一个对话分区。
#[test]
fn jumps_to_the_chat_plugin() {
    let tmp = Tmp::new("jump");
    let root = repo(&tmp, "shop");
    let inbox = tmp.0.join("data/finyard.chat");
    let mut r = start_with(&tmp, &[&root]);
    r.open(1);
    come_up(
        &mut r,
        ACP,
        vec![sum("x/1", root.to_str().unwrap(), json!({"state_5": "waiting_human", "backend": "agy"}))],
    );
    let key = key_of(&r, 1, "对话 x/1");
    r.cb(1, "open", json!([key]));
    r.drain(50);
    assert_eq!(jump::take(&inbox), Some(Jump::Open(Id::new(ACP, "x/1"))));
    // 拿走了就不啰嗦
    r.drain(1900);
    assert!(r.notes().is_empty(), "{:?}", r.notes());
    select(&mut r, 1, "对话 x/1");
    act(&mut r, 1, "chat");
    wait(&mut r, "提醒", 4000, |r| r.notes().iter().any(|t| t.contains("选「对话」")));
    assert_eq!(jump::take(&inbox), Some(Jump::New { cwd: tmp.path("shop") }));
    // 建好就开：收件箱里是新工作区
    r.cb(1, "form-open", json!([]));
    r.cb(1, "create", json!(["go", "", true]));
    wait(&mut r, "建好", 8000, |_| jump::waiting(&inbox));
    assert_eq!(jump::take(&inbox), Some(Jump::New { cwd: tmp.path("shop-go") }));
    // 别的文件夹里的会话：能顺手登记它的仓库
    let lib = repo(&tmp, "lib");
    r.emit(
        ACP,
        "summaries",
        json!({"list": [sum("y", lib.to_str().unwrap(), json!({"state_5": "idle", "rev": 5}))]}),
    );
    r.cb(1, "show", json!([0]));
    wait(&mut r, "新会话", 3000, |r| rows(r, 1).iter().any(|x| x.starts_with("对话 y|")));
    select(&mut r, 1, "对话 y");
    act(&mut r, 1, "adopt");
    wait(&mut r, "登记了", 5000, |r| rows(r, 1).iter().any(|x| x.starts_with("#lib")));
}

/// 核心说占满了（`busy`）：过一会儿自己再来。没开视图时一个 `git` 都不问。
#[test]
fn waits_when_busy_and_stays_quiet_without_views() {
    let tmp = Tmp::new("busy");
    let root = repo(&tmp, "shop");
    let mut r = start_with(&tmp, &[&root]);
    r.auto = None;
    r.no_call(WT, "list", 600);
    r.open(1);
    for _ in 0..3 {
        let c = r.call(WT, "list");
        r.err(&c, "busy", "");
    }
    let c = r.call(WT, "list");
    r.ok(&c, worktree(&c).unwrap());
    let c = r.call(WT, "status");
    r.err(&c, "git_failed", "坏了");
    r.cb(1, "show", json!([1]));
    wait(&mut r, "看不了", 3000, |r| rows(r, 1) == ["#shop 1", "main||看不了"]);
    r.close(1);
    r.calls.clear();
    r.no_call(WT, "list", 500);
}

/// 重启以后登记还在；读不出来的仓库留一行，能取消登记，磁盘上的东西不动。
#[test]
fn registrations_survive_and_can_be_dropped() {
    let tmp = Tmp::new("keep");
    let (a, b) = (repo(&tmp, "x/app"), repo(&tmp, "y/app"));
    let mut r = start_with(&tmp, &[&a, &b, &tmp.0.join("gone")]);
    r.open(1);
    r.cb(1, "show", json!([1]));
    wait(&mut r, "读完", 5000, |r| rows(r, 1).len() == 6 && !rows(r, 1).iter().any(|x| x.contains('…')));
    let got = rows(&r, 1);
    assert_eq!(&got[..4], ["#x/app 1", "main||干净", "#y/app 1", "main||干净"], "同名的带上一级");
    assert!(got[4].starts_with("#gone") && got[5].starts_with("gone|读不出来|"), "{got:?}");
    select(&mut r, 1, "gone");
    act(&mut r, 1, "forget");
    wait(&mut r, "去掉", 3000, |r| rows(r, 1).len() == 4);
    // 第二个 main 是 y/app 的
    let key = r.prop(1, "rows")[3]["key"].clone();
    r.cb(1, "select", json!([key]));
    wait(&mut r, "选中", 3000, |r| r.prop(1, "d")["name"] == "y/app/main");
    act(&mut r, 1, "forget");
    wait(&mut r, "去掉", 3000, |r| rows(r, 1) == ["#app 1", "main||干净"]);
    assert!(b.join("a.txt").is_file());
    drop(r);
    let mut r = start(&tmp);
    r.open(1);
    r.cb(1, "show", json!([1]));
    wait(&mut r, "登记还在", 5000, |r| rows(r, 1) == ["#app 1", "main||干净"]);
}

/// W4「代理管理」视图进程级回归：验证 `catalog` 加载、无 SHA-256 安装前强制模态确认、离线本机探测与设默认热联动。
#[test]
fn agent_manager_unverified_install_confirm_and_refresh_flow() {
    let tmp = Tmp::new("w4-agents-flow");
    let mut r = start(&tmp);
    // 打开带 context.mode == "agents" 的声明式视图
    r.send(json!({
        "t": "view_open",
        "view": 5,
        "w": 960,
        "h": 720,
        "context": { "mode": "agents" }
    }));
    r.drain(150);

    // 模拟 finyard.acp 上线并响应 catalog
    let caps = json!({"resume": true, "set_model": true, "budget_usd": false, "choices": false, "mcp_inject": true, "idle_stop_cfg": true});
    r.peer(ACP, "外部代理", "up");
    let l = r.call(ACP, "list");
    r.ok(&l, json!({"list": [], "rev": 1, "more": false}));
    let s = r.call(ACP, "sessions");
    r.ok(&s, json!(null));
    r.emit(
        ACP,
        "info",
        json!({"provider": "acp", "backends": ["pi-acp", "freehand"], "today_usd": 0, "models": [], "capabilities": caps}),
    );

    let cat_req = r.call(ACP, "catalog");
    let sample_catalog = json!({
        "default_backend": null,
        "path_ready": true,
        "registry_cached_at": 1766979000u64,
        "max_backends": 32,
        "active_count": 2,
        "items": [
            {
                "id": "pi-acp",
                "title": "Pi",
                "source": "path_detected",
                "installed": true,
                "enabled": true,
                "bin_path": "/usr/local/bin/pi-acp",
                "is_default": false,
                "can_install": false,
                "has_sha256": false
            },
            {
                "id": "goose",
                "title": "Goose",
                "source": "registry",
                "installed": false,
                "enabled": false,
                "version": "1.0.0",
                "can_install": true,
                "has_sha256": false
            },
            {
                "id": "freehand",
                "title": "freehand",
                "source": "builtin_fallback",
                "installed": true,
                "enabled": true,
                "is_default": false
            }
        ]
    });
    r.ok(&cat_req, sample_catalog.clone());
    r.drain(150);

    // 1. 安装无 SHA-256 的注册表项：必须先弹模态确认框，未确认绝不调 install_backend
    r.cb(5, "ag-install", json!(["goose", false]));
    wait(&mut r, "无 SHA-256 确认框", 3000, |r| r.confirms() == 1);
    r.no_call(ACP, "install_backend", 250);
    // 点取消（按钮 1）：不安装
    let cf_cancel = r.confirm(Some(1));
    assert!(cf_cancel["title"].as_str().unwrap_or("").contains("SHA-256"), "{cf_cancel}");
    r.no_call(ACP, "install_backend", 250);

    // 再次点击并确认（按钮 0）：此时才发 install_backend 且显式携带 allow_unverified: true
    r.cb(5, "ag-install", json!(["goose", false]));
    wait(&mut r, "二次确认框", 3000, |r| r.confirms() == 2);
    r.confirm(Some(0));
    let inst = r.call(ACP, "install_backend");
    assert_eq!(inst["args"], json!({"id": "goose", "allow_unverified": true}));
    r.ok(&inst, json!({"id": "goose", "bin_path": "/tmp/goose", "catalog": sample_catalog}));
    r.drain(100);

    // 2. 离线本机探测：必须传 fetch_registry: false
    r.cb(5, "ag-refresh-local", json!([]));
    let ref_req = r.call(ACP, "refresh_catalog");
    assert_eq!(ref_req["args"], json!({"fetch_registry": false}));
    r.ok(&ref_req, json!({"fetched_registry": false, "catalog": sample_catalog}));
    r.drain(100);

    // 3. 设默认代理：发 configure_backend(set_default)
    r.cb(5, "ag-set-default", json!(["pi-acp"]));
    let cfg_req = r.call(ACP, "configure_backend");
    assert_eq!(cfg_req["args"], json!({"op": "set_default", "id": "pi-acp"}));
    r.ok(&cfg_req, json!({"op": "set_default", "default_backend": "pi-acp", "catalog": sample_catalog}));
    r.drain(100);
    assert!(r.rejected.is_empty(), "{:?}", r.rejected);
}
