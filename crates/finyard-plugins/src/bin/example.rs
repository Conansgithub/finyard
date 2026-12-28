//! 示例插件（`finyard.example`，设计说明 E11）。写插件可以照着抄：内置的、自己放进来的，写法一样。
//!
//! 一个插件是两样东西：
//! - 清单 `plugins/example/plugin.toml`：叫什么、起哪个程序、界面最小多大。界面写 `mode = "declarative"`，不用带界面文件。
//! - 这个程序：主程序把它当一个子进程起起来，经标准输入输出和它说话。小库（`finyard_plugin`）把这些都包好了，
//!   这里只写「收到什么就做什么」。
//!
//! 界面是一棵 JSON 树（`docs/decl-ui.md`）：这里说要显示什么，主程序来画，颜色、字号、间距都跟着主题走。
//! 东西变了就整棵再发一次，主程序自己比出哪里变了；打了一半的字、列表滚到哪，主程序替插件记着，不会被冲掉。
//!
//! 它做三件事：
//! - 打招呼：人点按钮（或在输入框里按回车），回一句问候，再弹一条通知条。
//! - 一张 200 行的列表，点哪一行就选中哪一行。
//! - 一条动静条：数人点了几下、打了几个字，每 3 秒一格。

use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// 动静条一共几格。
const CELLS: usize = 20;
/// 每格管多久。
const CELL: Duration = Duration::from_secs(3);
/// 列表几行。一棵树最多 500 个节点，更长的要分页：放一个「更早的」按钮，点了换一批。
const ROWS: u32 = 200;

/// 一个视图自己的东西。同一个插件可以同时放在几个分区里，每个分区是一个视图。
#[derive(Default)]
struct View {
    /// 输入框下面那句话
    said: String,
    /// 选中的是第几行，0 是没选
    picked: u32,
}

/// 插件自己记着的东西。整个插件只有一份。
struct Example {
    views: HashMap<u64, View>,
    /// 每一格收到了几个事件，从旧到新。最后一格是正在数的这一格。所有视图共用。
    counts: VecDeque<u32>,
}

impl Example {
    /// 动静条画成一行字，一格一个：0 个是最矮的，1 到 2 个一档，3 到 9 个两档，10 个以上三档。
    fn bars(&self) -> String {
        self.counts
            .iter()
            .map(|&n| match n {
                0 => '▁',
                1..=2 => '▃',
                3..=9 => '▅',
                _ => '█',
            })
            .collect()
    }

    /// 一个视图现在该是什么样。从头到尾就这一个地方管「长什么样」。
    fn page(&self, v: &View) -> Value {
        // 事件：名字，加几个参数。`{"input": "name"}` 在发出去的那一刻换成那个输入框里的字
        let greet = json!({"name": "greet", "args": [{"input": "name"}]});
        // 写上 key，主程序才认得出「还是那一行」，改一行就只动那一行
        let rows: Vec<Value> = (1..=ROWS)
            .map(|n| {
                json!({"type": "choice", "key": format!("row{n}"), "text": row(n), "selected": v.picked == n,
                    "action": {"name": "pick", "args": [n]}})
            })
            .collect();
        json!({"type": "page", "children": [
            {"type": "text", "text": "名字", "style": "small", "shade": "faint"},
            {"type": "toolbar", "children": [
                // 输入框一定要写 key：打的字是按它记的。label 是读屏念的名字
                {"type": "input", "key": "name", "label": "名字", "placeholder": "打一个名字",
                    "change": {"name": "typed"}, "submit": greet},
                {"type": "button", "text": "打个招呼", "tone": "primary", "action": greet}
            ]},
            // 没打过招呼时字是空的，这一行照样占着位置，下面的东西不跳
            {"type": "text", "key": "said", "label": "问候", "text": v.said, "style": "read", "lines": 1},
            {"type": "toolbar", "children": [
                {"type": "text", "text": "动静", "style": "small", "shade": "faint"},
                {"type": "text", "key": "bars", "label": "动静条", "text": self.bars(), "shade": "faint"}
            ]},
            {"type": "group", "text": "列表", "count": format!("{ROWS} 行")},
            {"type": "list", "key": "rows", "label": "列表", "children": rows}
        ]})
    }

    /// 把一个视图的树发过去。没开着的视图不管。
    fn show(&self, cx: &Ctx<Example>, view: u64) -> Result<(), Error> {
        self.views.get(&view).map_or(Ok(()), |v| cx.ui(view, self.page(v)))
    }

    fn show_all(&self, cx: &Ctx<Example>) -> Result<(), Error> {
        self.views.keys().try_for_each(|v| self.show(cx, *v))
    }

    /// 收到一个事件：正在数的那一格加一。档数变了才重发，没变就不发。
    fn bump(&mut self, cx: &Ctx<Example>) -> Result<(), Error> {
        let before = self.bars();
        *self.counts.back_mut().unwrap() += 1;
        if self.bars() != before { self.show_all(cx) } else { Ok(()) }
    }
}

/// 列表第 n 行（从 1 数）的字。那 4 位十六进制由行号算出来，每次都一样：
/// 行号乘一个大的单数，取最低 16 位。这样相邻的行看起来不一样。
fn row(n: u32) -> String {
    format!("第 {n} 行 · {:04x}", n.wrapping_mul(40503) & 0xffff)
}

fn main() {
    // 第一件事就建 App：它接管标准输入输出。之后 println! 写进日志，不会弄坏协议。
    App::new(Example {
        views: HashMap::new(),
        counts: VecDeque::from(vec![0; CELLS]),
    })
    // 一个分区里放进了这个插件：主程序给一个新的视图编号。把这个视图的树发过去。
    // 处理函数返回以后，小库自己告诉主程序「这个视图好了」。
    .on_open(|s, cx, view, _w, _h| {
        s.views.insert(view, View::default());
        s.show(cx, view)
    })
    .on_close(|s, _cx, view| {
        s.views.remove(&view);
        Ok(())
    })
    // 点了「打个招呼」或按了回车。args[0] 是输入框里的字。
    .on("greet", |s, cx, view, args| {
        let name = args.first().and_then(|v| v.as_str()).unwrap_or("").trim();
        let said = if name.is_empty() {
            "你好。".to_string()
        } else {
            format!("你好，{name}。")
        };
        // 问候只改点的那个视图：别的视图有它们自己的问候
        s.views.entry(view).or_default().said = said;
        s.show(cx, view)?;
        // 通知条 10 秒最多 5 条（主程序管）。多出来的主程序不弹，回一条警告，小库记进日志。
        // 这里不用管它：问候照常更新，不重试
        cx.notify(Level::Info, "打过招呼了。这一条 4 秒后自己消失。")?;
        s.bump(cx)
    })
    // 点了列表的一行。args[0] 是写在那一行的事件里的行号，原样回来。
    .on("pick", |s, cx, view, args| {
        s.views.entry(view).or_default().picked = args.first().and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        s.show(cx, view)?;
        s.bump(cx)
    })
    .on("typed", |s, cx, _view, _args| s.bump(cx))
    // 每 3 秒，动静条往左挪一格。全是 0 的时候不挪也不发：没人动它，它就一条消息都不发。
    .every(CELL, |s, cx| {
        if s.counts.iter().all(|&n| n == 0) {
            return Ok(());
        }
        s.counts.pop_front();
        s.counts.push_back(0);
        s.show_all(cx)
    })
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_stable() {
        assert_eq!(super::row(1), "第 1 行 · 9e37");
        assert_ne!(super::row(1), super::row(2));
    }

    /// 发出去的树主程序一处都不用降级。
    #[test]
    fn page_is_clean() {
        let s = Example {
            views: HashMap::new(),
            counts: VecDeque::from(vec![0, 1, 3, 10]),
        };
        let v = View {
            said: "你好。".into(),
            picked: 3,
        };
        let (page, bad) = finyard_plugin::decl::parse(&s.page(&v)).unwrap();
        assert_eq!(bad, []);
        assert_eq!(page.kids[3].kids[1].text, "▁▃▅█");
        assert!(page.kids[5].kids[2].on && !page.kids[5].kids[3].on);
    }
}
