//! 不带界面的测试用主程序。只给 `tests/lifecycle.rs` 用，不发行。
//!
//! 用法：`FINYARD_HOME=<目录> testhost <finyard-watcher 的路径> [--builtin <内置插件目录>]`
//! 不给 `--builtin` 就是不加载内置插件。用户插件目录 `<根>/plugins/` 照 A4 监听。
//! 环境变量 `TESTHOST_USER_SLINT=1`：用户目录里带 `.slint` 界面的也收（正式的主程序一律不收）。
//! 标准输入一行一条命令：
//!   start <id> <可执行文件> [参数…] 不经插件表直接起；插件文件夹是可执行文件所在的目录
//!   enable <id> | disable <id> | again <id> 人点启用、停用、重启
//!   theme <id>                         人换主题
//!   list                               打 `LIST <json>`：核心的插件表
//!   cb <id> <名字> <json 参数>          给这个插件当前这一代发一条 `cb`
//!   stop <id> | restart <id> | quit
//!   panic                              在主线程上 panic（发行版下整个进程立刻死掉，F4）
//!   blast <id> <条数> <字节>           每毫秒给这个插件当前这一代发一条 `cb`（「不读输入」用）
//!   slowpop <n>                        每轮最多取 n 条消息（「旧一代的东西」用）
//!   stats                              打 `STATS threads=… fds=… stuck=… tickgap=… loopgap=…`
//! 标准输出一行一件事，开头是单调钟毫秒数。主线程当界面线程：每 10 毫秒一轮取消息，每 250 毫秒叫一次 `tick`。
use finyard_core::host::{Event, Request, Spec};
use finyard_core::plugins::{self, Action, Plugins};
use finyard_core::procinfo::{fds, mono_ms, threads};
use finyard_core::theme::Theme;
use finyard_plugin::proto::{HostMsg, PluginMsg};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn say(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{:.1} {s}", mono_ms());
    let _ = o.flush();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let watcher = PathBuf::from(args.get(1).expect("要 finyard-watcher 的路径"));
    let builtin = args.iter().position(|a| a == "--builtin").map(|i| PathBuf::from(&args[i + 1]));
    let root = finyard_core::home::root();
    // A3：先拿单实例锁，再起看门进程和插件
    let Some(_lock) = finyard_core::lock::acquire(&root).expect("开锁文件") else {
        eprintln!("已经有一个 finyard 在用 {}", root.display());
        std::process::exit(2);
    };
    finyard_core::log::init(&root);
    let _ = Theme::builtin_light;
    let (plugs, events) = Plugins::start(plugins::Config {
        root: root.clone(),
        watcher,
        builtin,
        ui_gate: false,
        user_slint: std::env::var("TESTHOST_USER_SLINT").is_ok_and(|v| v == "1"),
        count_calls: false,
    })
    .expect("起核心");
    let host = plugs.host().clone();
    say(&format!("PID host {}", std::process::id()));

    let (ctx, crx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            if ctx.send(l).is_err() {
                return;
            }
        }
        // 输入关了：照正常退出收尾
        let _ = ctx.send("quit".into());
    });

    let mut gens: BTreeMap<String, u64> = BTreeMap::new();
    let mut blasts: Vec<(String, u64, usize, String)> = vec![];
    let mut last_tick = Instant::now();
    let mut max_gap = Duration::ZERO;
    let mut loop_gap = Duration::ZERO;
    let mut last_round = Instant::now();
    let mut per_round = usize::MAX;
    loop {
        let round = Instant::now();
        loop_gap = loop_gap.max(round - last_round);
        last_round = round;
        if round - last_tick >= Duration::from_millis(250) {
            max_gap = max_gap.max(round - last_tick);
            last_tick = round;
            host.tick();
        }
        while let Ok(cmd) = crx.try_recv() {
            let w: Vec<&str> = cmd.split_whitespace().collect();
            match w.as_slice() {
                // `startkeep`：清单写了 detached = "keep" 的那种，不跟后代
                [cmd @ ("start" | "startkeep"), id, exe, args @ ..] => {
                    let exe = PathBuf::from(exe);
                    let track = *cmd == "start";
                    host.request(Request::Start(Spec {
                        id: id.to_string(),
                        dir: exe.parent().unwrap().to_path_buf(),
                        exe,
                        args: args.iter().map(|a| a.to_string()).collect(),
                        wait_arrival: false,
                        track,
                    }))
                }
                // F4：主线程 panic。发行版是 panic = "abort"，进程立刻死掉，看门进程收掉插件
                ["panic"] => panic!("测试命令 panic"),
                ["stop", id] => host.request(Request::Stop(id.to_string())),
                ["restart", id] => host.request(Request::Restart(id.to_string())),
                ["enable", id] => plugs.act(Action::Enable, id),
                ["enable_copy", id, copy] => plugs.enable_copy(id, copy),
                ["disable", id] => plugs.act(Action::Disable, id),
                ["again", id] => plugs.act(Action::Restart, id),
                ["theme", id] => plugs.set_theme(id),
                ["list"] => match plugs.list() {
                    Some(l) => say(&format!("LIST {}", serde_json::Value::Array(l))),
                    None => say("LIST_TIMEOUT"),
                },
                ["cb", id, name, rest @ ..] => {
                    let g = gens.get(*id).copied().unwrap_or(0);
                    let args = serde_json::from_str(&rest.join(" ")).unwrap_or_else(|_| serde_json::json!([]));
                    let args = match args {
                        serde_json::Value::Array(a) => a,
                        v => vec![v],
                    };
                    host.send(
                        id,
                        g,
                        &HostMsg::Cb {
                            view: 1,
                            name: name.to_string(),
                            args,
                        },
                    );
                }
                ["quit"] => {
                    say("QUIT");
                    plugs.shutdown()
                }
                ["blast", id, n, bytes] => {
                    let g = gens.get(*id).copied().unwrap_or(0);
                    blasts.push((id.to_string(), g, n.parse().unwrap(), "y".repeat(bytes.parse().unwrap())));
                }
                ["slowpop", n] => per_round = n.parse().unwrap(),
                // 经通道递 n 个管道的写端（各带一条 `serve`，能力 test.fd），递一个失败就停。
                // 每个成功递过去的，读端读到结尾时打 `FDLINE <id> <第几个> <读到的>`（什么都没读到是 `FDEOF`）
                ["sendfd", id, method, rest @ ..] => {
                    let g = gens.get(*id).copied().unwrap_or(0);
                    let n: usize = rest.first().and_then(|n| n.parse().ok()).unwrap_or(1);
                    let (mut ok, mut err) = (0, None);
                    for k in 0..n {
                        let (mut r, w) = std::io::pipe().expect("建管道");
                        let msg = HostMsg::Serve {
                            id: 9000 + k as u64,
                            from: "testhost".into(),
                            from_gen: 0,
                            cap: "test.fd".into(),
                            method: method.to_string(),
                            args: serde_json::json!({}),
                            sub: false,
                            conn: false,
                        };
                        match host.send_fd(id, g, &msg, std::os::fd::AsFd::as_fd(&w)) {
                            Ok(()) => {
                                ok += 1;
                                let id = id.to_string();
                                std::thread::spawn(move || {
                                    let mut got = String::new();
                                    let _ = std::io::Read::read_to_string(&mut r, &mut got);
                                    match got.trim() {
                                        "" => say(&format!("FDEOF {id} {k}")),
                                        l => say(&format!("FDLINE {id} {k} {l}")),
                                    }
                                });
                            }
                            Err(e) => {
                                err = Some(format!("{:?} {e}", e.raw_os_error()));
                                break;
                            }
                        }
                    }
                    say(&format!("SENDFD {id} ok={ok} err={}", err.unwrap_or_else(|| "-".into())));
                }
                ["stats"] => {
                    let me = std::process::id() as i32;
                    say(&format!(
                        "STATS threads={} fds={} stuck={} tickgap={} loopgap={}",
                        threads(me).map_or(-1, |n| n as i64),
                        fds(me).map_or(-1, |n| n as i64),
                        host.thread_stuck(),
                        max_gap.as_millis(),
                        loop_gap.as_millis()
                    ));
                }
                _ => say(&format!("BADCMD {cmd}")),
            }
        }
        // 一轮 10 毫秒，发 10 条：平均每毫秒一条
        for (id, g, n, pad) in &mut blasts {
            for _ in 0..10.min(*n) {
                *n -= 1;
                host.send(
                    id,
                    *g,
                    &HostMsg::Cb {
                        view: 1,
                        name: "tick".into(),
                        args: vec![pad.clone().into()],
                    },
                );
            }
        }
        blasts.retain(|b| b.2 > 0);
        let mut popped = 0;
        while popped < per_round
            && let Some((id, g, m)) = plugs.pop_msg()
        {
            popped += 1;
            // 没见过的代：它的握手事件已经在通道里，先把事件读完
            if gens.get(&id) != Some(&g) {
                while let Ok(e) = events.try_recv() {
                    if let plugins::Event::Host(Event::Handshake { id, generation, .. }) = &e {
                        gens.insert(id.clone(), *generation);
                    }
                    say(&pline(&e));
                }
            }
            // 界面线程应用的那一刻核对代次（D2）
            if gens.get(&id) != Some(&g) {
                say(&format!("DROP_OLD {id} {g}"));
                continue;
            }
            let short = match &m {
                PluginMsg::Set { name, value, .. } if name == "flood" => {
                    let _ = value;
                    continue;
                }
                m => serde_json::to_string(m).unwrap_or_default(),
            };
            say(&format!("MSG {id} {g} {short}"));
        }
        while let Ok(e) = events.try_recv() {
            match &e {
                plugins::Event::Host(Event::Handshake { id, generation, .. }) => {
                    gens.insert(id.clone(), *generation);
                }
                plugins::Event::Host(Event::ShutdownDone) => {
                    say("SHUTDOWN_DONE");
                    return;
                }
                _ => {}
            }
            say(&pline(&e));
        }
        std::thread::sleep(Duration::from_millis(10).saturating_sub(round.elapsed()));
    }
}

fn pline(e: &plugins::Event) -> String {
    match e {
        plugins::Event::Host(e) => line(e),
        plugins::Event::Changed(v) => format!(
            "PLUGIN {} {} {} gen={} since={} {v}",
            v["key"].as_str().unwrap_or(""),
            v["id"].as_str().unwrap_or("-"),
            v["state"].as_str().unwrap_or("removed"),
            v["generation"],
            v["state_since_unix_ms"]
        ),
        plugins::Event::Scan(why) => format!("SCANNED {why}"),
        plugins::Event::Watch(w) => format!("WATCH {w:?}"),
        plugins::Event::Theme(t) => format!("THEME {}", t.id),
        plugins::Event::ThemeMissing(id) => format!("THEME_MISSING {id}"),
        plugins::Event::SettingsBad(finyard_core::home::SetAside::Moved(p)) => format!("SETTINGS_BAD {}", p.display()),
        plugins::Event::SettingsBad(finyard_core::home::SetAside::Stuck(why)) => format!("SETTINGS_STUCK {why}"),
        plugins::Event::Refused { what, id, why } => format!("REFUSED {what} {id} {why}"),
        plugins::Event::NeedUi { id, dir, ask } => format!("NEED_UI {id} {} ask={ask}", dir.display()),
        plugins::Event::NeedsCount(n) => format!("NEEDS_COUNT {n}"),
    }
}

fn line(e: &Event) -> String {
    use finyard_core::keeper::WatcherEvent as W;
    match e {
        Event::State { id, generation, state } => format!("STATE {id} {generation} {state:?}"),
        Event::Spawned { id, generation, pid } => format!("SPAWNED {id} {generation} {pid}"),
        Event::Released { id, generation, ms } => format!("RELEASED {id} {generation} ms={ms:.1}"),
        Event::Handshake { id, generation, ms, .. } => format!("HANDSHAKE {id} {generation} ms={ms:.1}"),
        Event::FirstPong { id, generation, ms } => format!("PONG1 {id} {generation} ms={ms:.1}"),
        Event::GenEnd {
            id,
            generation,
            reason,
            crash,
            at,
        } => format!("GEN_END {id} {generation} crash={crash} at={at:.1} {reason}"),
        Event::Exited { id, generation, at, status } => format!("EXITED {id} {generation} at={at:.1} {status}"),
        Event::Reaped { ids, report } => format!("REAPED {} | {}", ids.join(","), report.line()),
        Event::Track { id, generation, why } => format!("TRACK {id} {generation} {why}"),
        Event::ThreadStuck { id, generation } => format!("THREAD_STUCK {id} {generation}"),
        Event::ShutdownDone => "SHUTDOWN_DONE".into(),
        Event::Watcher(w) => match w {
            W::Spawned { wgen, pid } => format!("WATCHER_SPAWNED {wgen} {pid}"),
            W::Ready { wgen, pid, ms } => format!("WATCHER_READY {wgen} {pid} ms={ms:.1}"),
            W::Down { wgen, why } => format!("WATCHER_DOWN {wgen} {why}"),
            W::Up { wgen, regs, ms } => format!("WATCHER_UP {wgen} regs={regs} ms={ms:.1}"),
            W::GaveUp { unwatched } => format!("WATCHER_GAVEUP unwatched={unwatched}"),
            W::Unwatched(ids) => format!("WATCHER_UNWATCHED {}", ids.iter().map(|i| i.pid.to_string()).collect::<Vec<_>>().join(",")),
            W::Exited => "WATCHER_EXITED".into(),
        },
    }
}
