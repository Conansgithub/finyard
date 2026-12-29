//! 端到端：真的核心、`finyard-acp`、`finyard-mcp`、待处理、对话、工作区插件，外部代理是 `fake-acp`（不连网、不花钱）。
//! 人点的都经插件的界面回调，代理调的都经它自己起的 `finyard-mcp`。三条闭环：权限卡、派活、多工作区多提供方。
#[path = "../../finyard-chat/tests/common/mod.rs"]
mod common;
mod host;
use common::*;
use finyard_core::coord::event::{DIR, Event, Kind};
use finyard_core::reap::{self, Look};
use finyard_plugin::serde_json::{self, Value, json};
use host::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

/// 几项不同时跑：各自都要数进程，机器也轻一点。
static ONE: Mutex<()> = Mutex::new(());

/// 一项测试的目录。短：代理通道的套接字放在它下面，路径长度有上限。
struct Base {
    tmp: Tmp,
    shop: PathBuf,
    _one: MutexGuard<'static, ()>,
}

/// `fake-acp` 记会话的地方。起法是环境变量给的，几项只能用同一个；每一项完了清掉。
fn state() -> PathBuf {
    PathBuf::from(format!("/tmp/fye-state-{}", std::process::id()))
}

impl Base {
    fn new(name: &str) -> Base {
        let b = Self::bare(name);
        static ENV: Once = Once::new();
        ENV.call_once(|| {
            // SAFETY: 别的测试都在 `ONE` 外面等着，没有别的线程在读环境变量。
            unsafe {
                // 不等本机登录 shell 的启动脚本；协调工具桥只许从摆好的那一套里找
                std::env::set_var("SHELL", "");
                std::env::remove_var("FINYARD_MCP_BIN");
            }
        });
        std::fs::create_dir_all(state()).unwrap();
        // 在隔离数据目录的 agents.json 里显式配置两个模拟 ACP 代理（primary 为默认、worker 为协作方），
        // 连同末尾兜底 freehand 一同验收跨代理交办、权限审批与切换（零硬编码一等公民）。
        let acp_data = b.dir().join("home/data").join(ACP);
        std::fs::create_dir_all(&acp_data).unwrap();
        let fake_args = json!(["--fake-state", state(), "--fake-log", state().join("log")]);
        let agents_cfg = json!({
            "default_backend": "primary",
            "agents": [
                {
                    "id": "primary",
                    "name": "Primary",
                    "command": bin("fake-acp"),
                    "args": fake_args
                },
                {
                    "id": "worker",
                    "name": "Worker",
                    "command": bin("fake-acp"),
                    "args": ["--fake-state", state(), "--fake-log", state().join("log")]
                }
            ]
        });
        std::fs::write(acp_data.join("agents.json"), agents_cfg.to_string()).unwrap();
        b
    }

    /// 不换掉外部代理：用本机真的那几个。
    fn bare(name: &str) -> Base {
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let d = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("fye-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let tmp = Tmp(d);
        let shop = repo(&tmp, "shop");
        Base { tmp, shop, _one: one }
    }

    fn dir(&self) -> &Path {
        &self.tmp.0
    }

    /// 起核心，等对话插件看到两种代理。
    fn core(&self) -> Core {
        let mut c = Core::start(self.dir(), &[ACP, NEEDS, CHAT, WS]);
        new_chat(&mut c, 1, &self.shop);
        c
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        for p in self.bg() {
            reap::sig(p, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(state());
    }
}

impl Base {
    /// `fake:bg…` 起过的后台命令。
    fn bg(&self) -> Vec<i32> {
        let t = std::fs::read_to_string(self.shop.join("bg.pid")).unwrap_or_default();
        t.lines().filter_map(|l| l.parse().ok()).collect()
    }
}

/// 在视图 `view` 里开一个 `cwd` 的新对话，还没说话。
fn new_chat(c: &mut Core, view: u64, cwd: &Path) {
    if view > 1 {
        c.open(CHAT, view);
    }
    c.cb_in(CHAT, view, "folder", json!([cwd]));
    // 顶上能选代理：两种都从 `finyard.acp` 那里看到了；认出了工作区
    c.until("新对话认出代理和工作区", |c| {
        let bar = c.prop_in(CHAT, view, "bar").to_string();
        bar.contains("\"kind\":1") && bar.contains("工作区 ") && bar.contains("空闲 ")
    });
}

fn say(c: &Core, view: u64, text: &str) {
    c.cb_in(CHAT, view, "send", json!([text]));
}

/// 对话里现在的字。
fn lines(c: &Core, view: u64) -> String {
    c.prop_in(CHAT, view, "lines").to_string()
}

/// 待处理插件里的卡片（组名那一行不算）。
fn cards(c: &Core) -> Vec<Value> {
    let l = c.prop(NEEDS, "needs");
    l.as_array().into_iter().flatten().filter(|r| r["group"] == false).cloned().collect()
}

/// 等到只有一张卡，返回它。
fn card(c: &mut Core, title: &str) -> Value {
    c.until(&format!("待处理：{title}"), |c| {
        let l = cards(c);
        l.len() == 1 && l[0]["title"].as_str().unwrap().contains(title) && l[0]["note"] == ""
    });
    cards(c).remove(0)
}

fn opts(card: &Value) -> Vec<&str> {
    card["opts"].as_array().unwrap().iter().map(|o| o["text"].as_str().unwrap()).collect()
}

fn click(c: &Core, card: &Value, choice: u64) {
    c.cb(NEEDS, "answer", json!([card["req"], choice]));
}

/// 事件流里的全部事件，按先后。
fn events(c: &Core) -> Vec<Event> {
    let mut all = files(&c.root.join(DIR));
    all.sort();
    let text: String = all.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
    // 正在写的最后一行可能只有一半
    let whole = text.rfind('\n').map_or("", |i| &text[..i]);
    whole.lines().map(|l| Event::from_line(l).unwrap()).collect()
}

/// 这一种事件的内容。
fn of(c: &Core, kind: Kind) -> Vec<Value> {
    events(c).into_iter().filter(|e| e.kind == kind).map(|e| e.payload).collect()
}

/// 一个会话结束过几轮。
fn turns(c: &Core, conv: &str) -> usize {
    of(c, Kind::TurnEnded).iter().filter(|p| p["conv"] == conv).count()
}

/// 会话列表里的摘要（`finyard.acp` 写的索引，和它发给界面的一样）。
fn sums(c: &Core) -> Vec<Value> {
    let p = c.root.join("data").join(ACP).join("convs.json");
    let v: Value = std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    v["convs"].as_object().into_iter().flatten().map(|(_, x)| x["sum"].clone()).collect()
}

fn sum(c: &Core, f: impl Fn(&Value) -> bool) -> Option<Value> {
    sums(c).into_iter().find(f)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

/// 命令行里有这段字的进程（僵尸不算）。
fn pids(pat: &str) -> Vec<i32> {
    let out = Command::new("/bin/ps").args(["-axwwo", "pid=,stat=,command="]).output().unwrap();
    let me = std::process::id() as i32;
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    let hit = out.lines().filter(|l| l.contains(pat)).filter_map(|l| {
        let mut w = l.split_whitespace();
        let pid: i32 = w.next()?.parse().ok()?;
        (!w.next()?.contains('Z') && pid != me).then_some(pid)
    });
    hit.collect()
}

/// 现在开着的外部代理。
fn agents() -> Vec<i32> {
    pids(&state().display().to_string())
}

fn alive(pid: i32) -> bool {
    matches!(reap::look(pid), Look::Found(_)) && !reap::exited_by(pid, Instant::now())
}

/// 主程序的数据目录里（日志、对话记录、事件流都在）没有协调令牌；代理那头是真的收到过的。
fn no_token_left(c: &Core) {
    let has = |p: &Path| String::from_utf8_lossy(&std::fs::read(p).unwrap_or_default()).contains("fyc1.");
    assert!(has(&state().join("log")), "代理没收到令牌，这一项没测到东西");
    let leaked: Vec<PathBuf> = files(&c.root).into_iter().filter(|p| has(p)).collect();
    assert_eq!(leaked, Vec::<PathBuf>::new());
}

// ───────────── 权限卡

/// 代理要权限 → 待处理里看得到 → 人点了 → 交给代理 → 这一轮做完。允许、拒绝、以后都允许各走一次；
/// 在对话里先答了的、代理没了的，待处理里自己撤掉；答晚了的不交给代理，告诉人没用上。
#[test]
fn permits_go_round() {
    let b = Base::new("permit");
    let mut c = b.core();
    say(&c, 1, "fake:permit");
    let k = card(&mut c, "echo hi");
    assert_eq!(opts(&k), ["允许", "拒绝"]);
    click(&c, &k, 0);
    c.until("允许了，做完", |c| lines(c, 1).contains("allowed") && cards(c).is_empty());
    say(&c, 1, "fake:permit");
    let k = card(&mut c, "echo hi");
    click(&c, &k, 1);
    c.until("拒绝了", |c| lines(c, 1).contains("rejected") && cards(c).is_empty());
    // 代理给了 5 个选项
    say(&c, 1, "fake:permitmany");
    let k = card(&mut c, "echo hi");
    assert_eq!(opts(&k), ["允许", "以后都允许", "拒绝"]);
    assert!(k["text"].as_str().unwrap().contains("echo 开头的命令以后都允许"), "{k}");
    click(&c, &k, 1);
    c.until("以后都允许", |c| lines(c, 1).contains("picked: cmd") && cards(c).is_empty());
    let answered = |c: &Core| of(c, Kind::NeedClosed).len();
    c.until("三张都了结了", |c| answered(c) == 3);
    assert_eq!((of(&c, Kind::NeedOpened).len(), of(&c, Kind::NeedWithdrawn).len()), (3, 0));

    // 代理进程没了：卡自己撤掉
    say(&c, 1, "fake:permit");
    card(&mut c, "echo hi");
    let pid = agents()[0];
    reap::sig(pid, libc::SIGKILL);
    c.until("代理没了，卡撤掉", |c| cards(c).is_empty() && of(c, Kind::NeedWithdrawn).len() == 1);
    assert_eq!(of(&c, Kind::NeedWithdrawn)[0]["reason"], "代理进程没了");

    // 答晚了：插件卡住的那一会儿里，先打断了这一轮、又在待处理里点了允许
    say(&c, 1, "fake:permit");
    let k = card(&mut c, "echo hi");
    let plugin = pids(&b.dir().join("app/plugins/acp/bin/finyard-acp").display().to_string());
    assert_eq!(plugin.len(), 1, "{plugin:?}");
    reap::sig(plugin[0], libc::SIGSTOP);
    c.cb(CHAT, "stop", json!([]));
    c.run(200);
    click(&c, &k, 0);
    c.until("点了，在送", |c| of(c, Kind::NeedAnswered).len() == 4);
    c.notes.clear();
    reap::sig(plugin[0], libc::SIGCONT);
    c.until("晚了的回答撤掉", |c| cards(c).is_empty() && of(c, Kind::NeedWithdrawn).len() == 2);
    c.until("告诉人没用上", |c| c.notes.iter().any(|n| n.starts_with(NEEDS) && n.contains("没能送到")));
    assert_eq!(answered(&c), 3, "没算成答到了");
    c.until("这一轮算打断", |c| {
        of(c, Kind::TurnEnded).last().is_some_and(|p| p["result"] == "interrupted")
    });
    assert_eq!(lines(&c, 1).matches("allowed").count(), 1, "没有交给代理");
    no_token_left(&c);
    c.stop();
    assert_eq!(agents(), [0; 0]);
}

// ───────────── 派活

/// A（agy）经它挂的协调工具交办给 worker：核心新开一个一次性会话 B。B 汇报进展不叫醒 A，交回以后结果送回 A，
/// B 的进程马上停，连同它起的协调工具桥、脱离出去的后台命令，一个不剩。
#[test]
fn assign_goes_round() {
    let b = Base::new("assign");
    let mut c = b.core();
    let body = [
        "看一下仓库。",
        "fake:mcpcall report_progress {\"task_id\":\"$TASK\",\"text\":\"看了一半\"}",
        "fake:bgorphan 300",
        "fake:sleep 3000",
        "fake:mcpcall report_result {\"task_id\":\"$TASK\",\"summary\":\"只有一个文件 a.txt\",\"evidence\":[\"a.txt:1\"]}",
    ];
    let args = json!({"to": "worker", "title": "看仓库", "body": body.join("\n")});
    say(&c, 1, &format!("fake:mcpcall assign {args}"));
    c.until("B 汇报了进展", |c| of(c, Kind::TaskProgress).len() == 1);
    // 索引晚一秒写
    c.until("A 进了会话列表", |c| sum(c, |s| s["backend"] == "primary").is_some());
    let a = sum(&c, |s| s["backend"] == "primary").unwrap()["conv"].as_str().unwrap().to_string();
    c.until("A 那一轮完了", |c| turns(c, &a) == 1);
    let delivered = of(&c, Kind::TaskDelivered);
    let bee = delivered[0]["conv"].as_str().unwrap().to_string();
    assert_ne!(a, bee);
    c.run(600);
    assert_eq!((turns(&c, &a), turns(&c, &bee)), (1, 0), "汇报进展没有叫醒 A");
    c.until("A 在等别的代理", |c| {
        sum(c, |s| s["conv"] == a).is_some_and(|s| s["state_5"] == "waiting_agent")
    });
    assert_eq!(agents().len(), 2, "A、B 各一个");
    // 从插件文件夹往上两层，主程序旁边那个
    let bridge = b.dir().join("app/plugins/acp/../../finyard-mcp").display().to_string();
    assert_eq!(pids(&bridge).len(), 2, "协调工具桥各起一个");
    let orphan = b.bg()[0];
    assert!(alive(orphan));

    c.until("交回了", |c| of(c, Kind::TaskReturned).len() == 1);
    let t = Instant::now();
    c.until("B 停了", |c| {
        sum(c, |s| s["conv"] == bee).is_some_and(|s| s["state_5"] == "stopped") && agents().len() == 1
    });
    assert!(t.elapsed() < Duration::from_secs(3), "交回以后 {:?} 才停", t.elapsed());
    c.until("没有孤儿", |_| !alive(orphan) && pids(&bridge).len() == 1);
    c.until("脱离出去的那个是请主程序收的", |c| c.logs().contains("主程序又收了"));
    c.until("结果送到 A", |c| {
        lines(c, 1).contains("只有一个文件 a.txt") && of(c, Kind::TaskReplied).len() == 1
    });
    c.until("A 说完", |c| turns(c, &a) == 2);
    c.run(500);
    assert_eq!((turns(&c, &a), turns(&c, &bee)), (2, 1), "A 只为结果多了一轮，B 一轮做完");
    assert!(cards(&c).is_empty(), "没有什么要人管：{:?}", cards(&c));
    let kinds: Vec<Kind> = events(&c).into_iter().filter(|e| e.task_id.is_some()).map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            Kind::TaskSent,
            Kind::TaskDelivered,
            Kind::TaskWorking,
            Kind::TaskProgress,
            Kind::TaskReturned,
            Kind::TaskReplied
        ]
    );
    // 会话列表里 B 也在，记录留着
    assert_eq!(sums(&c).len(), 2);
    no_token_left(&c);
    c.stop();
    assert_eq!(agents(), [0; 0]);
}

/// 一次性会话问了人就结束这一轮：进程停了，交办不算失败、问题不撤。人答了把它叫醒，接着做、交回。
/// 做到一半代理崩了的：进待处理，人定「不做了」，A 收到没做成。
#[test]
fn a_stopped_one_shot_wakes_for_the_answer() {
    let b = Base::new("ask");
    let mut c = b.core();
    let ask = [
        "fake:next fake:mcpcall report_result {\"task_id\":\"$TASK\",\"summary\":\"照人说的做了\"}",
        "fake:mcpcall ask {\"question\":\"用哪一种？\",\"options\":[\"甲\",\"乙\"]}",
    ];
    let args = json!({"to": "worker", "title": "要问人的", "body": ask.join("\n")});
    say(&c, 1, &format!("fake:mcpcall assign {args}"));
    let k = card(&mut c, "用哪一种");
    assert_eq!(opts(&k), ["甲", "乙"]);
    let is_b = |s: &Value| s["backend"] == "worker";
    c.until("B 停了，等人", |c| {
        sum(c, is_b).is_some_and(|s| s["state_5"] == "stopped") && agents().len() == 1
    });
    c.run(300);
    assert_eq!((cards(&c).len(), of(&c, Kind::TaskFailed).len()), (1, 0), "问题还在，交办没判失败");
    click(&c, &k, 1);
    c.until("醒来交回了", |c| of(c, Kind::TaskReturned).len() == 1 && cards(c).is_empty());
    c.until("结果送到 A", |c| lines(c, 1).contains("照人说的做了"));
    assert_eq!(sums(&c).len(), 2, "是原来那个会话接着做的");
    c.until("B 又停了", |_| agents().len() == 1);

    let args = json!({"to": "worker", "title": "会崩的", "body": "fake:crash"});
    say(&c, 1, &format!("fake:mcpcall assign {args}"));
    let k = card(&mut c, "会崩的");
    assert!(k["title"].as_str().unwrap().contains("退了"), "{k}");
    assert_eq!(opts(&k).len(), 2, "{k}");
    click(&c, &k, 1);
    c.until("A 知道没做成", |c| lines(c, 1).contains("没做成") && cards(c).is_empty());
    let fails = of(&c, Kind::TaskFailed);
    assert_eq!((fails.len(), &fails[0]["why"]), (1, &json!("human")));
    c.stop();
    assert_eq!(agents(), [0; 0]);
}

// ───────────── 多工作区、多提供方

/// 建一个工作区、在里面用另一种代理开对话：工作区总览按工作区、按 5 态看得到它；空闲时长改了马上生效；
/// 闲够了自己停，再说一句唤醒。
#[test]
fn worktrees_backends_and_idle() {
    let b = Base::new("wt");
    let data = b.dir().join("home/data");
    std::fs::create_dir_all(data.join(WS)).unwrap();
    std::fs::create_dir_all(data.join(ACP)).unwrap();
    std::fs::write(data.join(WS).join("repos.json"), json!({"v": 1, "repos": [b.shop]}).to_string()).unwrap();
    // 默认闲 3 秒就停
    let own = json!({"policy": {"idle_stop_secs": 3, "unload_secs": 300}, "backends": {}});
    std::fs::write(data.join(ACP).join("acp.json"), own.to_string()).unwrap();
    let mut c = b.core();
    c.cb(WS, "show", json!([1]));
    c.until("读到仓库", |c| c.row("main").is_some_and(|r| r["sub"] == "干净"));
    c.cb(WS, "form-open", json!([]));
    c.cb(WS, "create", json!(["task/e2e", "", true]));
    let path = b.tmp.path("shop-task-e2e");
    c.until("对话插件换到新工作区", |c| {
        c.prop(CHAT, "bar").to_string().contains("工作区 task/e2e")
    });
    // 选另一种代理
    c.cb(CHAT, "pick-open", json!([1]));
    c.until("三种配置代理都在", |c| {
        c.prop(CHAT, "picks").as_array().is_some_and(|p| {
            ["primary", "worker", "freehand"]
                .iter()
                .all(|want| p.iter().any(|x| x["value"].as_str().is_some_and(|v| v.ends_with(&format!("/{want}")))))
        })
    });
    let worker = c
        .prop(CHAT, "picks")
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["value"].as_str().unwrap().contains("worker"))
        .unwrap()["value"]
        .clone();
    c.cb(CHAT, "pick", json!([worker]));
    say(&c, 1, "fake:sleep 1200");
    let row = |c: &Core| c.row("task/e2e").map(|r| (r["status"].clone(), r["sub"].as_str().unwrap().to_string()));
    c.until("工作区那一行在干活", |c| {
        row(c).is_some_and(|(st, sub)| st == 0 && sub.contains("1 个在干活"))
    });
    c.until("会话开在新工作区里", |c| sum(c, |s| s["cwd"] == json!(path)).is_some());
    let s = sum(&c, |s| s["cwd"] == json!(path)).unwrap();
    assert_eq!((&s["backend"], &s["provider"]), (&json!("worker"), &json!("acp")));
    assert_eq!(s["worktree"], json!(finyard_core::worktree::wt_id(Path::new(&path))));
    c.until("说完了", |c| lines(c, 1).contains("slept"));

    // 改成 5 分钟：马上照新的算，3 秒的不作数了
    c.until("闲着，有倒计时", |c| {
        sum(c, |s| s["cwd"] == json!(path)).is_some_and(|s| s["state_5"] == "idle")
    });
    let left = |s: &Value| s["idle_deadline_ms"].as_u64().unwrap().saturating_sub(now_ms());
    assert!(left(&sum(&c, |s| s["cwd"] == json!(path)).unwrap()) <= 3000);
    c.cb(CHAT, "pick-open", json!([2]));
    c.cb(CHAT, "pick", json!(["300"]));
    c.until("倒计时照新的", |c| {
        sum(c, |s| s["cwd"] == json!(path)).is_some_and(|s| s["state_5"] == "idle" && (290_000..=300_000).contains(&left(&s)))
    });
    assert!(c.prop(CHAT, "bar").to_string().contains("空闲 5 分钟后停"), "{}", c.prop(CHAT, "bar"));
    c.run(3500);
    assert_eq!(agents().len(), 1, "过了原来的 3 秒，没停");
    c.until("工作区那一行空闲", |c| {
        row(c).is_some_and(|(st, sub)| st == 2 && sub.contains("1 个空闲"))
    });

    // 另一个对话在主工作区里，用默认的 3 秒：到点自己停，两边互不相干
    new_chat(&mut c, 2, &b.shop);
    say(&c, 2, "你好");
    c.until("第二个对话说完", |c| lines(c, 2).contains("echo: 你好"));
    c.until("默认的闲够就停", |c| {
        sum(c, |s| s["cwd"] == json!(b.shop)).is_some_and(|s| s["state_5"] == "stopped") && agents().len() == 1
    });
    c.cb(WS, "show", json!([0]));
    c.until("总览按 5 态分组", |c| {
        let rows = c.prop(WS, "rows").to_string();
        rows.contains("\"gtext\":\"空闲\"") && rows.contains("\"gtext\":\"已停\"")
    });
    say(&c, 2, "醒醒");
    c.until("唤醒，接上原来的会话", |c| {
        let l = lines(c, 2);
        l.contains("echo: 醒醒") && l.contains("接上了原来的会话")
    });
    c.stop();
    assert_eq!(agents(), [0; 0]);
}

// ───────────── 真的外部代理

/// 真的 `agy` 经它自己起的 `finyard-mcp` 调一次协调工具：待处理里看得到它问的，答了送回去。要联网、用本机的登录和额度，默认不跑：
/// `cargo build --workspace && cargo test -p finyard-workspaces --test coord -- --ignored --nocapture real`
#[test]
#[ignore = "真的 agy，要联网和额度"]
fn a_real_agent_uses_the_bridge() {
    let b = Base::bare("real");
    let mut c = b.core();
    say(
        &c,
        1,
        "调用 MCP 工具 finyard-coord 的 ask，参数 question 填「选哪个颜色」，options 填 [\"红\",\"蓝\"]。只调这一次，不要用别的工具，调完就结束这一轮。",
    );
    // 它可能先为这次工具调用要一次权限
    let t = Instant::now();
    let asked = loop {
        c.run(300);
        assert!(t.elapsed() < Duration::from_secs(120), "两分钟没问：{}\n{}", lines(&c, 1), c.logs());
        let l = cards(&c);
        if let Some(k) = l
            .iter()
            .find(|k| k["title"].as_str().unwrap().contains("选哪个颜色") && opts(k) == ["红", "蓝"])
        {
            break k.clone();
        }
        if let Some(k) = l.iter().find(|k| k["note"] == "" && opts(k)[0] == "允许") {
            println!("要权限：{k}");
            click(&c, k, 0);
        }
    };
    println!("问了：{asked}");
    let conv = |c: &Core| sum(c, |_| true).unwrap()["conv"].as_str().unwrap().to_string();
    let end = Instant::now() + Duration::from_secs(120);
    while of(&c, Kind::TurnEnded).is_empty() {
        assert!(Instant::now() < end, "第一轮没完");
        c.run(200);
    }
    click(&c, &asked, 1);
    c.until("回答送到了", |c| of(c, Kind::NeedClosed).iter().any(|p| p["conv"] == json!(conv(c))));
    while of(&c, Kind::TurnEnded).len() < 2 {
        assert!(Instant::now() < end, "第二轮没完：{}", lines(&c, 1));
        c.run(200);
    }
    println!("对话：{}", lines(&c, 1));
    let bridge = b.dir().join("app/plugins/acp/../../finyard-mcp").display().to_string();
    assert_eq!(pids(&bridge).len(), 1);
    c.stop();
    assert_eq!(pids(&bridge), [0; 0], "停完了，协调工具桥也没了");
}
