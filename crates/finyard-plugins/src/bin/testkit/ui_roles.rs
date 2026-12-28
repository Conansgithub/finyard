//! 带界面的测试辅助角色。用小库写；故意不守规矩的消息用 `send` 直接发，绕过小库自己的核对。
use finyard_plugin::proto::{ListOp, PluginMsg};
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Sender};
use std::collections::HashMap;
use std::time::Duration;

/// 每 100 毫秒把 `seq` 加一，发给全部视图。
pub fn ticker() {
    let app = App::new(());
    let tx: Sender = app.sender();
    std::thread::spawn(move || {
        let mut n = 0u64;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if tx.views().is_empty() {
                continue;
            }
            n += 1;
            if tx.set_all("seq", n).is_err() {
                return;
            }
        }
    });
    app.on_open(|_, cx, view, _, _| cx.set(view, "seq", 0)).on_theme(on_theme).run();
}

pub fn burst() {
    App::new(())
        .on_open(|_, cx, view, _, _| (1..=50).try_for_each(|n| cx.set(view, "seq", n)))
        .run();
}

/// 收到的主题写回成属性：换主题的检查看它。
fn on_theme<S>(_: &mut S, cx: &finyard_plugin::Ctx<S>, t: &finyard_plugin::serde_json::Map<String, Value>) -> Result<(), finyard_plugin::Error> {
    cx.set_all("dark", t.get("dark").cloned().unwrap_or(Value::Bool(false)))
}

fn items(n: usize) -> Vec<Value> {
    (0..n).map(|i| json!({"i": i, "t": ""})).collect()
}

/// 调用方经属性设输入框的字：`flood` 设 1 万个汉字；打的字含「错」就设调用方的错；打招呼。
pub fn longset() {
    App::new(())
        .on("flood", |_, cx, view, _| cx.set(view, "preset", "汉".repeat(10_000)))
        .on("typed", |_, cx, view, args| {
            let s = args[0].as_str().unwrap_or("");
            cx.set(view, "err", if s.contains('错') { "调用方的错：不要打「错」字" } else { "" })
        })
        .on("greet", |_, cx, view, args| {
            cx.set(view, "greeting", format!("你好，{}。", args[0].as_str().unwrap_or("")))
        })
        .run();
}

/// 输入框、按钮、1000 行列表，加各种类型的属性。回调把收到的东西写回属性。
pub fn form() {
    App::new(HashMap::<u64, u64>::new())
        .on_open(|_, cx, view, _, _| {
            cx.set(view, "title", format!("v{view}"))?;
            cx.list_reset(view, "rows", items(1000))
        })
        .on_theme(on_theme)
        .on("edited", |_, cx, view, args| {
            cx.set(view, "echo", format!("{view}:{}", args[0].as_str().unwrap_or("")))
        })
        .on("clicked", |n, cx, view, _| {
            let k = n.entry(view).or_default();
            *k += 1;
            cx.set(view, "got", format!("view={view} n={k}"))
        })
        // 结论写进插件日志（视图关了以后 echo 设不上），开着就也写进 echo
        .on("pickfile", |_, cx, view, _| {
            cx.pick_file(view, "选一个文件", None, move |_, cx, r| {
                eprintln!("PICKED file view={view} {r:?}");
                let _ = cx.set(view, "echo", format!("file:{r:?}"));
                Ok(())
            })?;
            Ok(())
        })
        .on("pickfolder", |_, cx, view, _| {
            cx.pick_folder(view, "选一个文件夹", None, move |_, cx, r| {
                eprintln!("PICKED folder view={view} {r:?}");
                let _ = cx.set(view, "echo", format!("folder:{r:?}"));
                Ok(())
            })?;
            Ok(())
        })
        .on("whereami", |_, cx, view, _| cx.set(view, "echo", format!("pane={:?}", cx.pane_of(view))))
        .on("types", |_, cx, view, _| {
            cx.set(view, "count", 42)?;
            cx.set(view, "ratio", 1.5)?;
            cx.set(view, "flag", true)?;
            cx.set(view, "tint", "#0d6e66")?;
            cx.set(view, "pair", json!({"a": 7, "b": "字"}))?;
            cx.set(view, "nums", [1, 2, 3])?;
            cx.set(view, "title", "类型")
        })
        // 一口气发一批合法的（不到收进队列的 1024 条）：10 次 1000 行的换整张，各跟 100 条设属性。
        // 界面线程要分好几轮做完，每轮到 4 毫秒就停
        .on("burst", |_, cx, view, _| {
            for k in 0..10 {
                cx.list_reset(view, "rows", items(1000))?;
                (1..=100).try_for_each(|i| cx.set(view, "count", k * 100 + i))?;
            }
            Ok(())
        })
        // R1：往后加两行；再加 2000 行（加完超过 2000 行，整条丢掉、回 warn range）；再加一行
        .on("append", |_, cx, view, _| {
            cx.list_append(view, "rows", [json!({"i": 300, "t": "p"}), json!({"i": 301, "t": "q"})])?;
            let many: Vec<Value> = (0..2000).map(|i| json!({"i": i, "t": ""})).collect();
            cx.list_append(view, "rows", many)?;
            cx.list_append(view, "rows", [json!({"i": 302, "t": "r"})])
        })
        // 换整张紧跟改一行：发出时列表还是空的，改第 0 行要等前一条换整张应用了才不越界（C4「应用时才核对」）
        .on("lists", |_, cx, view, _| {
            cx.list_reset(view, "rows", Vec::<Value>::new())?;
            cx.list_reset(view, "rows", [json!({"i": 0, "t": "a"}), json!({"i": 1, "t": "b"}), json!({"i": 2, "t": "c"})])?;
            raw(
                cx,
                view,
                "rows",
                ListOp::Row {
                    row: 0,
                    value: json!({"i": 100, "t": "z"}),
                },
            );
            raw(
                cx,
                view,
                "rows",
                ListOp::Row {
                    row: 2,
                    value: json!({"i": 200, "t": "y"}),
                },
            );
            Ok(())
        })
        .run();
}

fn raw(tx: &Sender, view: u64, name: &str, op: ListOp) {
    let _ = tx.send(&PluginMsg::List { view, name: name.into(), op });
}

fn raw_set(tx: &Sender, view: u64, name: &str, value: Value) {
    let _ = tx.send(&PluginMsg::Set {
        view,
        name: name.into(),
        value,
    });
}

/// 第一代的视图一开，连发 1 万条 `set`，名字各不相同、都在 Bridge 里没有、每个 200 多字节。
/// 每条之间停 1 毫秒（不超速率）。发完往标准错误写 `BADNAMES_DONE`。之后的一代（数据目录里有记号）不发。
pub fn badnames() {
    App::new(())
        .on_open(|_, cx, view, _, _| {
            let mark = std::path::Path::new(&std::env::var_os("FINYARD_DATA_DIR").unwrap_or_default()).join("badnames-done");
            if mark.exists() {
                return Ok(());
            }
            let _ = std::fs::write(&mark, "");
            let tx = (**cx).clone();
            std::thread::spawn(move || {
                let pad = "n".repeat(200);
                for i in 0..10_000 {
                    raw_set(&tx, view, &format!("bad-{i}-{pad}"), json!(0));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                eprintln!("BADNAMES_DONE");
            });
            Ok(())
        })
        .run();
}

/// 视图一开就逐种发坏消息，最后发一条正确的（F3 第二行里界面这一半）。
pub fn badmsg() {
    App::new(())
        .on_open(|_, cx, view, _, _| {
            // 类型不对：int 给字符串；结构少字段；Bridge 里没有的名字
            raw_set(cx, view, "count", json!("x"));
            raw_set(cx, view, "pair", json!({"a": 1}));
            raw_set(cx, view, "nope", json!(1));
            // 越界的行：列表是空的
            raw(
                cx,
                view,
                "rows",
                ListOp::Row {
                    row: 5,
                    value: json!({"i": 5, "t": ""}),
                },
            );
            // 2001 行（换一个名字，免得和上一条共用「每分钟一次」的 warn）
            raw(
                cx,
                view,
                "nums",
                ListOp::Reset {
                    reset: (0..2001).map(|i| json!(i)).collect(),
                },
            );
            // 视图超 4 MiB：前四条各约 900 KiB，都合法；第五条让合计超过 4 MiB。都是界面上不显示的属性
            let big = "b".repeat(900 * 1024);
            for name in ["echo", "stale", "big", "spare"] {
                raw_set(cx, view, name, json!(big));
            }
            raw_set(cx, view, "flood", json!(big));
            raw_set(cx, view, "ok", json!("好"));
            Ok(())
        })
        .run();
}

/// 第一代：视图一开就发 200 条设属性，然后自杀。之后的一代只发一条带自己进程号的。
pub fn stale() {
    App::new(())
        .on_open(|_, cx, view, _, _| {
            let me = std::process::id();
            let mark = std::path::Path::new(&std::env::var_os("FINYARD_DATA_DIR").unwrap_or_default()).join("stale-ui");
            if mark.exists() {
                return cx.set(view, "stale", format!("new {me}"));
            }
            let _ = std::fs::write(&mark, "");
            for i in 0..200 {
                raw_set(cx, view, "stale", json!(format!("old {me} {i}")));
            }
            cx.flush(Duration::from_secs(1));
            // SAFETY: 对自己发信号。
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            Ok(())
        })
        .run();
}

/// 确认框、通知条。`ask` 发各种确认框，`note` 发各种通知条；回答写回成属性，也写进日志（标准错误）。
pub fn asker() {
    use finyard_plugin::Answer;
    use finyard_plugin::proto::Level;
    use std::cell::Cell;
    use std::rc::Rc;
    App::new(HashMap::<(u64, &'static str), u64>::new())
        .on_open(|_, cx, view, _, _| cx.set(view, "title", format!("v{view}")))
        .on_theme(on_theme)
        .on("edited", |_, cx, view, args| {
            cx.set(view, "echo", format!("{view}:{}", args[0].as_str().unwrap_or("")))
        })
        .on("clicked", |n, cx, view, _| {
            let k = n.entry((view, "got")).or_default();
            *k += 1;
            cx.set(view, "got", format!("view={view} n={k}"))
        })
        .on("corner-clicked", |n, cx, view, _| {
            let k = n.entry((view, "corner")).or_default();
            *k += 1;
            cx.set(view, "corner", format!("n={k}"))
        })
        .on("ask", |_, cx, view, args| {
            let kind = args.first().and_then(Value::as_str).unwrap_or("");
            // 不存在的视图：小库自己会拦，所以直接发
            if kind == "ghost" {
                let req = 900_000 + view;
                eprintln!("ASKED view={view} req={req} ghost");
                cx.set(view, "asked", req)?;
                return cx.send(&PluginMsg::Confirm {
                    req,
                    view: 999_999,
                    title: "没有这个视图".into(),
                    text: String::new(),
                    buttons: vec!["好".into()],
                    danger: None,
                    cancel: None,
                });
            }
            let long_title = "很长的标题".repeat(60);
            let long_text = "很长的正文，一共三千二百字。".repeat(229);
            // 每个按钮 20 个字
            let four: Vec<String> = (1..=5).map(|i| format!("第{i}个按钮{}", "长".repeat(15))).collect();
            let four: Vec<&str> = four.iter().map(String::as_str).collect();
            let (title, buttons, danger, cancel): (&str, &[&str], _, _) = match kind {
                "long" => (&long_title, &["好", "算了"], None, Some(1)),
                "four" => ("选一个？", &four[..4], Some(0), Some(3)),
                "five" => ("选一个？", &four[..], None, None),
                "none" => ("没有按钮", &[], None, None),
                "danger" => ("删除这一行？", &["删除", "取消"], Some(0), Some(1)),
                "nocancel" => ("要继续吗？", &["是", "否"], None, None),
                // 只有一个按钮、又是危险的；cancel 指向危险按钮
                "dangeronly" => ("删除全部？", &["删除全部"], Some(0), None),
                "dangercancel" => ("删除这一行？", &["删除", "保留"], Some(0), Some(0)),
                _ => ("要保存吗？", &["好", "算了"], None, Some(1)),
            };
            // 连发两个：第二个该立刻回 busy
            let times = if kind == "two" { 2 } else { 1 };
            for _ in 0..times {
                let req = Rc::new(Cell::new(0));
                let r2 = req.clone();
                let text = if kind == "long" {
                    long_text.as_str()
                } else {
                    "这是 asker 发的确认框。"
                };
                let got = cx.confirm(view, title, text, buttons, danger, cancel, move |_, cx, a| {
                    let a = match a {
                        Answer::Button(i) => format!("a={i}"),
                        Answer::Busy => "busy".into(),
                        Answer::ViewClosed => "view_closed".into(),
                        Answer::Invalid => "invalid".into(),
                        Answer::Other(r) => format!("other {r:?}"),
                    };
                    eprintln!("ANSWER view={view} req={} {a}", r2.get());
                    cx.set(view, "last", format!("{} {a}", r2.get()))
                })?;
                req.set(got);
                eprintln!("ASKED view={view} req={got} {kind}");
                cx.set(view, "asked", got)?;
            }
            Ok(())
        })
        .on("note", |_, cx, _, args| {
            let kind = args.first().and_then(Value::as_str).unwrap_or("");
            let (level, n) = match kind {
                "warn" => (Level::Warn, 1),
                "error" => (Level::Error, 1),
                "error4" => (Level::Error, 4),
                "info6" => (Level::Info, 6),
                _ => (Level::Info, 1),
            };
            // 3 条各 600 字
            if kind == "long3" {
                return (1..=3).try_for_each(|i| {
                    let text: String = format!("长{i}{}", "很长的通知".repeat(120)).chars().take(600).collect();
                    cx.notify(Level::Error, &text)
                });
            }
            (1..=n).try_for_each(|i| cx.notify(level, &format!("{kind} 第 {i} 条")))
        })
        .run();
}
