//! 声明式界面（docs/decl-ui.md）的检查用的两个角色。
//!
//! - `decl`：放在用户目录里、界面是声明式的插件。每 100 毫秒发一棵新的树；收到的事件写在树里，也写进标准错误（插件日志）。
//! - `needprov`：会报「等你定」的提供方，只能摆进内置那一套（`host.coord` 只给内置的）。起来就报三件，
//!   之后每 400 毫秒报一件临时的、再撤掉：待处理那边的单子一直在变。人的回答一行一条写进自己的数据目录 `answers.jsonl`。
use finyard_plugin::proto::CallError;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error, Serve};
use std::io::Write;
use std::time::Duration;

#[derive(Default)]
struct Decl {
    n: u64,
    heard: String,
    /// 下一棵发坏的
    bad: bool,
}

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

impl Decl {
    fn tree(&self) -> Value {
        let button = |text: &str, action: Value| json!({"type": "button", "text": text, "action": action});
        let rows: Vec<Value> = (0..60)
            .map(|i| json!({"type": "row", "key": format!("r{i}"), "text": format!("第 {i} 行"), "since": format!("{}", self.n), "status": "run", "action": act("row", json!([i]))}))
            .collect();
        let mut kids = vec![
            json!({"type": "text", "text": self.n.to_string(), "label": "次数"}),
            json!({"type": "text", "text": self.heard, "label": "收到"}),
            json!({"type": "input", "key": "say", "label": "说的话", "value": self.n.to_string(), "change": act("typed", json!([{"input": "say"}])), "submit": act("send", json!([{"input": "say"}, 7]))}),
            json!({"type": "toolbar", "children": [button("发出去", act("send", json!([{"input": "say"}, 7]))), button("问一下", act("ask", json!([]))), button("发坏树", act("bad", json!([])))]}),
            json!({"type": "list", "key": "l", "label": "长表", "children": rows}),
        ];
        if self.bad {
            let mut deep = json!({"type": "text", "text": "底"});
            (0..20).for_each(|_| deep = json!({"type": "section", "children": [deep]}));
            kids.push(deep);
            kids.push(json!({"type": "webview", "src": "https://example.com"}));
        }
        json!({"type": "page", "children": kids})
    }

    fn show(&mut self, cx: &Ctx<Decl>) -> Result<(), Error> {
        self.n += 1;
        let t = self.tree();
        cx.views().into_iter().try_for_each(|v| cx.ui(v, &t))
    }

    fn hear(&mut self, cx: &Ctx<Decl>, what: String) -> Result<(), Error> {
        eprintln!("HEARD {what}");
        self.heard = what;
        self.show(cx)
    }
}

pub fn decl() {
    App::new(Decl::default())
        .on_open(|m, cx, _, _, _| m.show(cx))
        .every(Duration::from_millis(100), |m, cx| m.show(cx))
        // 打一个字来一次，只进日志：不改树上「收到」那一行
        .on("typed", |_, _, _, a| {
            eprintln!("TYPED {}", a[0]);
            Ok(())
        })
        .on("send", |m, cx, _, a| m.hear(cx, format!("send {}", json!(a))))
        .on("row", |m, cx, _, a| m.hear(cx, format!("row {}", json!(a))))
        .on("bad", |m, cx, _, _| {
            m.bad = true;
            m.show(cx)
        })
        .on("ask", |_, cx, view, _| {
            cx.confirm(view, "问一下", "要不要", &["要", "不要"], None, Some(1), |m, cx, r| {
                m.hear(cx, format!("answer {r:?}"))
            })?;
            Ok(())
        })
        .run();
}

const COORD: &str = "host.coord";

#[derive(Default)]
struct Prov {
    up: bool,
    /// 临时那一件的号
    temp: Option<String>,
}

fn open(cx: &Ctx<Prov>, args: Value, then: impl FnOnce(&mut Prov, String) + 'static) -> Result<(), Error> {
    cx.call_then(COORD, "need_open", args, |m, _, r| {
        match r {
            Ok(v) => then(m, v["req_id"].as_str().unwrap_or("").into()),
            Err(e) => eprintln!("NEED_OPEN {e}"),
        }
        Ok(())
    })?;
    Ok(())
}

fn permit(conv: &str, title: &str, text: &str, options: &[&str]) -> Value {
    json!({"conv": conv, "agent_gen": 1, "turn_seq": 1, "title": title, "text": text, "options": options})
}

pub fn needprov() {
    App::new(Prov::default())
        .serve("agent", |_, _, _| {
            Serve::Now(Err(CallError {
                code: "no_method".into(),
                text: None,
            }))
        })
        .every(Duration::from_millis(400), |m, cx| {
            if !std::mem::replace(&mut m.up, true) {
                cx.call_then(COORD, "watch", json!({"backends": ["demo"]}), |_, _, r| {
                    eprintln!("WATCH {}", r.is_ok());
                    Ok(())
                })?;
                open(
                    cx,
                    permit("conv-a", "要跑 cargo test", "在 shop 里跑", &["允许", "以后都允许", "拒绝"]),
                    |_, _| (),
                )?;
                let long = "以后凡是在这个仓库里跑测试、看状态、看改动都允许，不用再问";
                open(cx, permit("conv-b", "要改 a.txt", "", &["允许这一次", long, "不许"]), |_, _| ())?;
                return open(
                    cx,
                    json!({"conv": "conv-c", "kind": "anomaly", "anomaly": "stuck", "text": "十分钟没出字"}),
                    |_, _| (),
                );
            }
            match m.temp.take() {
                Some(id) => cx
                    .call_then(COORD, "need_close", json!({"req_id": id, "reason": "不用了"}), |_, _, _| Ok(()))
                    .map(|_| ()),
                None => open(cx, permit("conv-t", "临时的一件", "", &["好"]), |m, id| m.temp = Some(id)),
            }
        })
        .on_event(|_, cx, cap, name, d| {
            if (cap, name) != (COORD, "deliver") {
                return Ok(());
            }
            let p = std::path::PathBuf::from(std::env::var_os("FINYARD_DATA_DIR").unwrap_or_default()).join("answers.jsonl");
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).expect("自己的数据目录能写");
            writeln!(f, "{}", json!({"conv": d["conv"], "choice": d["choice"], "note": d["note"]})).expect("写得进去");
            cx.call_then(COORD, "delivered", json!({"id": d["id"]}), |_, _, _| Ok(()))?;
            Ok(())
        })
        .run();
}
