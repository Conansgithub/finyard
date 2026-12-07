//! 示例插件（`finyard.example`，设计说明 E11）。写插件可以照着抄。
//!
//! 一个插件是两样东西：
//! - 界面文件 `plugins/example/ui/main.slint`：长什么样。它的 `Bridge` 里列了插件能设的值和能收到的回调。
//! - 这个程序：主程序把它当一个子进程起起来，经标准输入输出和它说话。小库（`finyard_plugin`）把这些都包好了，
//!   这里只写「收到什么就做什么」。
//!
//! 它做三件事：
//! - 打招呼：人点按钮（或在输入框里按回车），回一句问候，再弹一条通知条。
//! - 一张 1000 行的列表。
//! - 一条动静条：数人点了几下、打了几个字，每 3 秒一格。

use finyard_plugin::proto::Level;
use finyard_plugin::{App, Ctx, Error};
use std::collections::VecDeque;
use std::time::Duration;

/// 动静条一共几格。
const CELLS: usize = 20;
/// 每格管多久。
const CELL: Duration = Duration::from_secs(3);

/// 插件自己记着的东西。整个插件只有一份，所有视图共用。
/// 每个视图各是各的那些（输入框里的字、问候、列表滚到哪），界面自己记着，这里不用管。
struct Example {
    /// 每一格收到了几个回调，从旧到新。最后一格是正在数的这一格。
    counts: VecDeque<u32>,
}

impl Example {
    /// 每一格画几档：0 个是最矮的，1 到 2 个一档，3 到 9 个两档，10 个以上三档。
    fn bars(&self) -> Vec<u32> {
        self.counts
            .iter()
            .map(|&n| match n {
                0 => 0,
                1..=2 => 1,
                3..=9 => 2,
                _ => 3,
            })
            .collect()
    }

    /// 收到一个回调：正在数的那一格加一。档数变了才发给界面，没变就不发。
    fn bump(&mut self, cx: &Ctx<Example>) -> Result<(), Error> {
        let before = self.bars();
        *self.counts.back_mut().unwrap() += 1;
        let now = self.bars();
        if now != before { cx.set_all("bars", now) } else { Ok(()) }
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
        counts: VecDeque::from(vec![0; CELLS]),
    })
    // 一个分区里放进了这个插件：主程序给一个新的视图编号。把这个视图要的值发过去。
    // 处理函数返回以后，小库自己告诉主程序「这个视图好了」。
    .on_open(|s, cx, view, _w, _h| {
        cx.set(view, "bars", s.bars())?;
        cx.list_reset(view, "rows", (1..=1000).map(row).collect::<Vec<_>>())
    })
    // 界面上点了「打个招呼」或按了回车。args[0] 是输入框里的字。
    .on("greet", |s, cx, view, args| {
        let name = args.first().and_then(|v| v.as_str()).unwrap_or("").trim();
        let text = if name.is_empty() {
            "你好。".to_string()
        } else {
            format!("你好，{name}。")
        };
        // 问候只发给点的那个视图：别的视图有它们自己的问候
        cx.set(view, "greeting", text)?;
        // 通知条 10 秒最多 5 条（主程序管）。多出来的主程序不弹，回一条警告，小库记进日志。
        // 这里不用管它：问候照常更新，不重试
        cx.notify(Level::Info, "打过招呼了。这一条 4 秒后自己消失。")?;
        s.bump(cx)
    })
    .on("typed", |s, cx, _view, _args| s.bump(cx))
    // 每 3 秒，动静条往左挪一格。全是 0 的时候不挪也不发：没人动它，它就一条消息都不发。
    // 没有视图开着时 set_all 什么都不发。
    .every(CELL, |s, cx| {
        if s.counts.iter().all(|&n| n == 0) {
            return Ok(());
        }
        s.counts.pop_front();
        s.counts.push_back(0);
        cx.set_all("bars", s.bars())
    })
    .run();
}

#[cfg(test)]
mod tests {
    #[test]
    fn rows_are_stable() {
        assert_eq!(super::row(1), "第 1 行 · 9e37");
        assert_eq!(super::row(1000), super::row(1000));
        assert_ne!(super::row(1), super::row(2));
    }
}
