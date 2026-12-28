//! 通知条队列（C8、E5）：最多同时显示 3 条，新的在下；先来的先显示，多出来的排队。
//! `info` 4 秒、`warn` 8 秒自动消失，`error` 需人工关闭。计时从首次显示那一刻开始，一次性的。

use std::collections::VecDeque;
use std::time::Duration;

use finyard_core::log::log;

pub use finyard_core::proto::Level;

/// 同时显示的条数上限。
pub const SHOWN: usize = 3;
/// 正文最多显示多少个字符：防止插件超长消息卡住界面线程。
pub const MAX_CHARS: usize = 500;

/// 某条通知对应的自动消失时长；`Error` 返回 `None`（需手动关闭）。
pub const fn auto_close_after(level: Level) -> Option<Duration> {
    match level {
        Level::Info => Some(Duration::from_secs(4)),
        Level::Warn => Some(Duration::from_secs(8)),
        Level::Error => None,
    }
}

/// 队列中的一条通知。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeItem {
    pub key: i32,
    pub from: String,
    pub text: String,
    pub level: Level,
    /// 是否已经进入前 `SHOWN` 个可见槽并启动过计时。
    pub shown: bool,
}

/// 一次队列变更后需要同步给界面壳层的增量信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticeChange {
    /// 刚刚进入可见槽的通知，界面壳层需要为非 `None` 项安装一次性定时器。
    pub newly_shown: Vec<(NoticeItem, Option<Duration>)>,
    /// 当前可见的前 `SHOWN` 条通知快照（按从上到下顺序）。
    pub visible: Vec<NoticeItem>,
}

/// 截断超长文本并附加省略号（按字符数计数）。
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// GUI 无关的 3 槽通知条队列状态机。
#[derive(Clone, Debug)]
pub struct NoticeQueue {
    pub list: VecDeque<NoticeItem>,
    next: i32,
}

impl Default for NoticeQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl NoticeQueue {
    pub fn new() -> Self {
        Self {
            list: VecDeque::new(),
            next: 1,
        }
    }

    /// 压入一条通知，返回它的 `key` 和同步给界面的变更。
    pub fn push(&mut self, from: &str, level: Level, text: &str) -> (i32, NoticeChange) {
        let key = self.next;
        self.next += 1;
        log(&format!("通知条 {key}（{from}，{level:?}）：{text}"));
        self.list.push_back(NoticeItem {
            key,
            from: from.to_string(),
            text: clip(text, MAX_CHARS),
            level,
            shown: false,
        });
        let change = self.promote();
        (key, change)
    }

    /// 替换仍在队列中的某条通知正文。若该条已不存在返回 `None`。
    pub fn retext(&mut self, key: i32, text: &str) -> Option<NoticeChange> {
        let n = self.list.iter_mut().find(|n| n.key == key)?;
        n.text = clip(text, MAX_CHARS);
        log(&format!("通知条 {key} 换字：{text}"));
        Some(self.promote())
    }

    /// 关闭一条通知（用户点关或定时器到期）。若原先存在则返回变更（可能把排队的第 4 条顶进前 3 条）。
    pub fn close(&mut self, key: i32) -> Option<NoticeChange> {
        let before = self.list.len();
        self.list.retain(|n| n.key != key);
        if self.list.len() == before {
            return None;
        }
        Some(self.promote())
    }

    /// 当前可见的前 `SHOWN` 条通知。
    pub fn visible(&self) -> impl Iterator<Item = &NoticeItem> {
        self.list.iter().take(SHOWN)
    }

    /// 将前 `SHOWN` 条中尚未标记 `shown` 的项晋升为已显示，并返回需要安装的定时器与可见快照。
    fn promote(&mut self) -> NoticeChange {
        let mut newly_shown = Vec::new();
        for n in self.list.iter_mut().take(SHOWN).filter(|n| !n.shown) {
            n.shown = true;
            newly_shown.push((n.clone(), auto_close_after(n.level)));
        }
        let visible = self.list.iter().take(SHOWN).cloned().collect();
        NoticeChange { newly_shown, visible }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_counts_chars() {
        assert_eq!(clip("一二三", 2), "一二…");
        assert_eq!(clip("一二", 2), "一二");
        assert_eq!(clip("", 2), "");
    }

    #[test]
    fn three_slot_queue_promotes_and_schedules_once() {
        let mut q = NoticeQueue::new();
        let (k1, c1) = q.push("finyard", Level::Info, "第一条");
        assert_eq!(c1.visible.len(), 1);
        assert_eq!(c1.newly_shown.len(), 1);
        assert_eq!(c1.newly_shown[0].1, Some(Duration::from_secs(4)));

        let (k2, c2) = q.push("p", Level::Warn, "第二条");
        assert_eq!(c2.newly_shown.len(), 1);
        assert_eq!(c2.newly_shown[0].1, Some(Duration::from_secs(8)));

        let (k3, c3) = q.push("p", Level::Error, "第三条");
        assert_eq!(c3.newly_shown.len(), 1);
        assert_eq!(c3.newly_shown[0].1, None);
        assert_eq!(c3.visible.len(), 3);

        // 第 4 条先排队，不触发 newly_shown
        let (k4, c4) = q.push("p", Level::Info, "第四条");
        assert!(c4.newly_shown.is_empty());
        assert_eq!(c4.visible.len(), 3);
        assert_eq!(q.list.len(), 4);
        assert!(!q.list[3].shown);

        // 换字不重复计时
        let cr = q.retext(k3, "第三条改字").unwrap();
        assert!(cr.newly_shown.is_empty());
        assert_eq!(cr.visible[2].text, "第三条改字");
        assert!(q.retext(999, "无").is_none());

        // 关掉第 1 条，第 4 条顶进可见槽并首次触发计时
        let cc = q.close(k1).unwrap();
        assert_eq!(cc.visible.iter().map(|n| n.key).collect::<Vec<_>>(), [k2, k3, k4]);
        assert_eq!(cc.newly_shown.len(), 1);
        assert_eq!(cc.newly_shown[0].0.key, k4);
        assert_eq!(cc.newly_shown[0].1, Some(Duration::from_secs(4)));

        // 重复关闭返回 None
        assert!(q.close(k1).is_none());
    }
}
