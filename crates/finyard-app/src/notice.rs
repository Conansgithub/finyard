//! 通知条（C8、E5）：窗口右下角，最多同时 3 条，新的在下；先来的先显示，多出来的排着。
//! `info` 4 秒、`warn` 8 秒自己消失，`error` 要人点掉。计时从显示出来那一刻起，一次性的。
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use finyard_core::log::log;
use slint::VecModel;

pub use finyard_core::proto::Level;

use crate::{App, MainWindow, NoticeData, later, out, trace_on};

/// 同时显示几条。
pub const SHOWN: usize = 3;
/// 正文最多显示多少个字：插件一行能有 1 MiB，全排版会卡住界面线程。
const MAX_CHARS: usize = 500;

pub struct Note {
    pub key: i32,
    pub from: String,
    pub text: String,
    pub level: Level,
    /// 显示出来了：到点自己消失的定时器（error 没有）。放掉就取消
    timer: Option<slint::Timer>,
    pub shown: bool,
}

pub struct Notes {
    pub list: VecDeque<Note>,
    model: Rc<VecModel<NoticeData>>,
    next: i32,
}

impl Notes {
    pub fn new(ui: &MainWindow) -> Notes {
        let model = Rc::new(VecModel::default());
        ui.set_notices(model.clone().into());
        Notes {
            list: VecDeque::new(),
            model,
            next: 1,
        }
    }
}

/// 太长的字截断，后面加省略号。
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

impl App {
    /// 弹一条通知，返回它的 key。`from` 是来源：插件名由主程序按管道填，主程序自己的写「finyard」。
    pub fn notice(&mut self, from: &str, level: Level, text: &str) -> i32 {
        let n = &mut self.notes;
        let key = n.next;
        n.next += 1;
        log(&format!("通知条 {key}（{from}，{level:?}）：{text}"));
        n.list.push_back(Note {
            key,
            from: from.to_string(),
            text: clip(text, MAX_CHARS),
            level,
            timer: None,
            shown: false,
        });
        self.show_notes();
        key
    }

    /// 换掉还在的那一条的字。那一条已经没了（人点掉了）返回 false。
    pub fn notice_retext(&mut self, key: i32, text: &str) -> bool {
        let Some(n) = self.notes.list.iter_mut().find(|n| n.key == key) else {
            return false;
        };
        n.text = clip(text, MAX_CHARS);
        log(&format!("通知条 {key} 换字：{text}"));
        self.show_notes();
        true
    }

    /// 关掉一条（人点了关闭，或者到点了）。
    pub fn notice_close(&mut self, key: i32) {
        let before = self.notes.list.len();
        self.notes.list.retain(|n| n.key != key);
        if self.notes.list.len() != before {
            if trace_on() {
                out(&format!("NOTICE_GONE {:.1} key={key}", finyard_core::procinfo::mono_ms()));
            }
            self.show_notes();
        }
    }

    /// 前 3 条显示出来：刚显示的开始计时。
    fn show_notes(&mut self) {
        for n in self.notes.list.iter_mut().take(SHOWN).filter(|n| !n.shown) {
            n.shown = true;
            if trace_on() {
                out(&format!(
                    "NOTICE_SHOW {:.1} key={} {:?} from={} {}",
                    finyard_core::procinfo::mono_ms(),
                    n.key,
                    n.level,
                    n.from,
                    n.text
                ));
            }
            let after = match n.level {
                Level::Info => Duration::from_secs(4),
                Level::Warn => Duration::from_secs(8),
                Level::Error => continue,
            };
            let key = n.key;
            let t = slint::Timer::default();
            t.start(slint::TimerMode::SingleShot, after, move || later(move |a| a.notice_close(key)));
            n.timer = Some(t);
        }
        let rows = self
            .notes
            .list
            .iter()
            .take(SHOWN)
            .map(|n| NoticeData {
                key: n.key,
                from: n.from.as_str().into(),
                text: n.text.as_str().into(),
                alert: n.level == Level::Error,
            })
            .collect();
        crate::sync(&self.notes.model, rows);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn clip_counts_chars() {
        assert_eq!(super::clip("一二三", 2), "一二…");
        assert_eq!(super::clip("一二", 2), "一二");
    }
}
