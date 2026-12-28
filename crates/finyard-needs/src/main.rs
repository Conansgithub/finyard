//! 待处理插件（`finyard.needs`）：看待处理、拍板、翻记录。走核心的 `host.needs`（人通道）和 `host.coord`（只读那几样）。
//!
//! - 单子以核心的为准：`changed` 来了就重新 `list`，自己不推算；同一时刻只有一个 `list` 在路上，期间又变了再要一次。
//! - 界面是声明式的（`docs/decl-ui.md`）：每次算出整棵树，变了才发；打的字、滚到哪主程序留着。
//! - 点选项用不等回包的 `call_then`：那一张马上变成「正在送」，别的照常能点；没答成写在那张卡上，能再点。
//! - 答了没送到的，核心留在单子里，这里显示原因和「再送一次」。
//! - 记录一页一页翻，一个视图只留当前这一页，内存不跟着翻的页数涨。

use finyard_needs::ui;
use finyard_needs::view::{Act, Rec, answer_args, dropped_text, need_rows, rec, s, since};
use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

const NEEDS: &str = "host.needs";
const COORD: &str = "host.coord";
/// 没接上的时候隔多久再试
const RETRY: Duration = Duration::from_secs(10);
const PAGE: u64 = 50;

#[derive(Default)]
struct View {
    /// 在看记录（不然是待处理）
    records: bool,
    /// 时间：0 今天、1 近 7 天、2 全部
    period: i64,
    task: String,
    conv: String,
    agent: String,
    /// 筛选条件由插件改过（点「只看…」、清掉）时加一，界面把输入框换成新的
    fseq: u64,
    /// 从哪一条往前翻，`None` 是最新的一页
    before: Option<u64>,
    recs: Vec<Rec>,
    next: Option<u64>,
    /// 点开的那一条
    open: Option<u64>,
    /// 列表下面那一句（空的、读不出来）
    note: String,
    /// 看着这一页时又有新记录了
    fresh: bool,
    /// 要一页加一：迟到的回包不是最后一次要的就不用
    op: u64,
    /// 换了一页加一，界面滚回最上面
    page: u64,
    /// 上次发出去的那棵树
    tree: Value,
}

#[derive(Default)]
struct Needs {
    list: Vec<Value>,
    /// 一次装不下、核心没给的还有几件
    more: u64,
    /// 点了还没有结论的
    acts: HashMap<String, Act>,
    /// 接上了（`watch` 成了、拿到过单子）
    ready: bool,
    /// `list` 在路上；期间又变了
    listing: bool,
    dirty: bool,
    /// 顶上那一行：连不上的原因
    banner: String,
    views: BTreeMap<u64, View>,
    started: bool,
}

fn why(e: &Error) -> String {
    match e {
        Error::Remote(c) => c.text.clone().unwrap_or_else(|| c.code.clone()),
        Error::Timeout => "主程序没回话，不知道办了没有".into(),
        e => e.to_string(),
    }
}

fn arg_str(args: &[Value], i: usize) -> String {
    args.get(i).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn arg_int(args: &[Value], i: usize) -> Option<u64> {
    args.get(i).and_then(Value::as_f64).filter(|n| *n >= 0.0).map(|n| n as u64)
}

impl Needs {
    /// 把一个视图该显示的整棵发出去，没变就不发。
    fn render(&mut self, cx: &Ctx<Needs>, view: u64) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        let n = self.list.len() as u64 + self.more;
        let mut kids = ui::head(&self.banner, n, v.records);
        if v.records {
            kids.extend(ui::records(&ui::Records {
                period: v.period,
                task: &v.task,
                conv: &v.conv,
                agent: &v.agent,
                fseq: v.fseq,
                recs: &v.recs,
                open: v.open,
                note: &v.note,
                older: v.next.is_some(),
                newest: if v.before.is_some() { 1 } else { i32::from(v.fresh) * 2 },
                page: v.page,
            }));
        } else {
            let (ready, more) = (self.ready, self.more);
            kids.extend(ui::needs(&need_rows(&self.list, &self.acts), |hidden| match (ready, n, more + hidden) {
                (false, ..) => "正在接上主程序…".to_string(),
                (_, 0, _) => "没有等你的事".to_string(),
                (_, _, 0) => String::new(),
                (.., more) => format!("还有 {more} 件，处理掉上面的就会出来"),
            }));
        }
        let tree = json!({"type": "page", "children": kids});
        if v.tree != tree {
            cx.ui(view, &tree)?;
            v.tree = tree;
        }
        Ok(())
    }

    fn render_all(&mut self, cx: &Ctx<Needs>) -> Result<(), Error> {
        let views: Vec<u64> = self.views.keys().copied().collect();
        views.into_iter().try_for_each(|v| self.render(cx, v))
    }

    /// 握手以后、没接上隔一会儿：订阅，再要单子（先订再要，中间变了的不会漏）。
    fn start(&mut self, cx: &Ctx<Needs>) -> Result<(), Error> {
        self.started = true;
        cx.call_then(NEEDS, "watch", json!({}), |m, cx, r| match r {
            Ok(_) => m.refresh(cx),
            Err(e) => m.offline(cx, &e),
        })?;
        // 只为了知道记录又多了；接不上不要紧，记录页照样能翻
        cx.call_then(COORD, "watch", json!({}), |_, _, r| {
            if let Err(e) = r {
                eprintln!("订不到新记录的通知，记录页不会提示又有新的：{}", why(&e));
            }
            Ok(())
        })?;
        Ok(())
    }

    fn offline(&mut self, cx: &Ctx<Needs>, e: &Error) -> Result<(), Error> {
        self.ready = false;
        self.banner = format!("待处理拿不到：{}。过一会儿自己再试", why(e));
        self.render_all(cx)
    }

    fn refresh(&mut self, cx: &Ctx<Needs>) -> Result<(), Error> {
        if self.listing {
            self.dirty = true;
            return Ok(());
        }
        self.listing = true;
        let sent = cx.call_then(NEEDS, "list", json!({}), |m, cx, r| {
            m.listing = false;
            match r {
                Ok(v) => {
                    m.list = v["list"].as_array().cloned().unwrap_or_default();
                    m.more = v["more"].as_u64().unwrap_or(0);
                    (m.ready, m.banner) = (true, String::new());
                    let list = &m.list;
                    m.acts.retain(|k, a| *a != Act::Sent && list.iter().any(|n| s(n, "req_id") == k));
                }
                Err(e) => return m.offline(cx, &e),
            }
            if std::mem::take(&mut m.dirty) {
                m.refresh(cx)?;
            }
            m.render_all(cx)
        });
        if let Err(e) = sent {
            self.listing = false;
            return Err(e);
        }
        Ok(())
    }

    /// 点了一个选项。`note` 是另外写的一句，空的不带。
    fn answer(&mut self, cx: &Ctx<Needs>, req: String, choice: u64, note: String) -> Result<(), Error> {
        if matches!(self.acts.get(&req), Some(Act::Sending | Act::Sent)) {
            return Ok(());
        }
        // 点下去的时候它刚好没了：重画就是了
        let Some(n) = self.list.iter().find(|n| s(n, "req_id") == req) else {
            return self.render_all(cx);
        };
        let mut args = answer_args(n, choice);
        if !note.is_empty() {
            args["note"] = json!(note);
        }
        self.acts.insert(req.clone(), Act::Sending);
        let key = req.clone();
        let sent = cx.call_then(NEEDS, "answer", args, move |m, cx, r| {
            match r {
                Ok(_) => {
                    m.acts.insert(key, Act::Sent);
                }
                // 已经了结、换过一代的：不是人能重试的，说一声，拿新的单子
                Err(Error::Remote(c)) if matches!(c.code.as_str(), "gone" | "stale") => {
                    m.acts.remove(&key);
                    cx.notify(Level::Warn, &format!("刚才点的没算数：{}", c.text.unwrap_or(c.code)))?;
                }
                Err(e) => {
                    m.acts.insert(key, Act::Failed(why(&e)));
                }
            }
            m.refresh(cx)?;
            m.render_all(cx)
        });
        if let Err(e) = sent {
            self.acts.insert(req, Act::Failed(why(&e)));
        }
        self.render_all(cx)
    }

    /// 翻一页记录。`before` 空是最新的一页。
    fn records(&mut self, cx: &Ctx<Needs>, view: u64, before: Option<u64>) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        v.op += 1;
        v.note = "正在翻…".into();
        let op = v.op;
        let mut args = json!({"max": PAGE});
        for (k, x) in [("before", before), ("since_ms", since(v.period))] {
            if let Some(x) = x {
                args[k] = json!(x);
            }
        }
        for (k, x) in [("task_id", &v.task), ("conv", &v.conv), ("agent", &v.agent)] {
            if !x.is_empty() {
                args[k] = json!(x);
            }
        }
        cx.call_then(COORD, "records", args, move |m, cx, r| {
            let Some(v) = m.views.get_mut(&view).filter(|v| v.op == op) else {
                return Ok(());
            };
            match r {
                Ok(p) => {
                    v.recs = p["list"].as_array().into_iter().flatten().map(rec).collect();
                    v.next = p["next"].as_u64();
                    (v.before, v.open, v.fresh) = (before, None, false);
                    v.page += 1;
                    v.note = match (v.recs.is_empty(), v.next) {
                        (false, _) => String::new(),
                        (true, None) => "没有符合的记录".into(),
                        (true, Some(_)) => "这一段里没有符合的，可以接着往前翻".into(),
                    };
                }
                Err(e) => v.note = format!("记录读不出来：{}", why(&e)),
            }
            m.render(cx, view)
        })?;
        self.render(cx, view)
    }

    /// 改筛选条件，从最新的一页看起。
    fn filter(&mut self, cx: &Ctx<Needs>, view: u64, f: impl FnOnce(&mut View)) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        f(v);
        self.records(cx, view, None)
    }

    fn event(&mut self, cx: &Ctx<Needs>, cap: &str, data: &Value) -> Result<(), Error> {
        if cap == NEEDS {
            if let Some((bad, text)) = dropped_text(data["dropped"].as_array().map_or(&[], Vec::as_slice)) {
                cx.notify(if bad { Level::Warn } else { Level::Info }, &text)?;
            }
            return self.refresh(cx);
        }
        // 只在头一回亮「有新记录」时发一次，别的不动：人正看着的这一页不自己跳
        let seen: Vec<u64> = self
            .views
            .iter_mut()
            .filter_map(|(k, v)| (v.records && !std::mem::replace(&mut v.fresh, true)).then_some(*k))
            .collect();
        seen.into_iter().try_for_each(|v| self.render(cx, v))
    }
}

fn main() {
    App::new(Needs::default())
        .on_theme(|m, cx, _| if m.started { Ok(()) } else { m.start(cx) })
        .on_open(|m, cx, view, _, _| {
            m.views.insert(view, View::default());
            m.render(cx, view)
        })
        .on_close(|m, _, view| {
            m.views.remove(&view);
            Ok(())
        })
        .on_event(|m, cx, cap, name, data| if name == "changed" { m.event(cx, cap, data) } else { Ok(()) })
        .on("tab", |m, cx, view, args| {
            let Some(v) = m.views.get_mut(&view) else { return Ok(()) };
            v.records = arg_int(args, 0) == Some(1);
            if v.records { m.records(cx, view, None) } else { m.render(cx, view) }
        })
        .on("answer", |m, cx, _, args| match arg_int(args, 1) {
            Some(i) => m.answer(cx, arg_str(args, 0), i, arg_str(args, 2)),
            None => Ok(()),
        })
        .on("set-period", |m, cx, view, args| {
            let p = arg_int(args, 0).unwrap_or(0).min(2) as i64;
            m.filter(cx, view, |v| v.period = p)
        })
        .on("filter", |m, cx, view, args| {
            let (t, c, a) = (arg_str(args, 0), arg_str(args, 1), arg_str(args, 2));
            m.filter(cx, view, |v| (v.task, v.conv, v.agent) = (t, c, a))
        })
        .on("only", |m, cx, view, args| {
            let what = arg_int(args, 0);
            m.filter(cx, view, |v| {
                let Some(r) = v.recs.iter().find(|r| Some(r.seq) == v.open) else { return };
                match what {
                    Some(0) => v.task = r.task.clone(),
                    Some(1) => v.conv = r.conv.clone(),
                    _ => v.agent = r.agent.clone(),
                }
                v.fseq += 1;
            })
        })
        .on("clear", |m, cx, view, _| {
            m.filter(cx, view, |v| {
                (v.task, v.conv, v.agent) = Default::default();
                v.fseq += 1;
            })
        })
        .on("open", |m, cx, view, args| {
            if let Some(v) = m.views.get_mut(&view) {
                let seq = arg_int(args, 0);
                v.open = if v.open == seq { None } else { seq };
            }
            m.render(cx, view)
        })
        .on("load-older", |m, cx, view, _| match m.views.get(&view).and_then(|v| v.next) {
            Some(b) => m.records(cx, view, Some(b)),
            None => Ok(()),
        })
        .on("load-newest", |m, cx, view, _| m.records(cx, view, None))
        .every(RETRY, |m, cx| if m.started && !m.ready { m.start(cx) } else { Ok(()) })
        .run();
}
