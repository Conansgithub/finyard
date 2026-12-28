//! 终端核心：alacritty_terminal 的封装、按键编码、字体加载与逐行光栅化。
//!
//! 不依赖任何 UI 框架：渲染结果是紧密排列的 RGBA 像素行，由上层自己贴到界面上。

mod color;
mod font;
mod input;
mod render;

pub use alacritty_terminal::selection::SelectionType;
pub use alacritty_terminal::term::TermMode;
pub use color::Palette;
pub use font::{FontError, FontSet};
pub use input::{Key, Modifiers, MouseAction, MouseButton, encode_key, encode_mouse, encode_paste, mouse_reporting};
pub use render::Renderer;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point, Side};
use alacritty_terminal::selection::Selection;
use alacritty_terminal::term::{Config, Term, viewport_to_point};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

/// 终端网格尺寸（列 × 行）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// 收集终端要回写给远端的数据（例如设备属性查询的应答）。
///
/// `Term` 要能跨线程移动，所以这里用 `Arc<Mutex>`；实际只有会话任务一个使用者，不会争用。
#[derive(Clone)]
pub struct Listener {
    pty_out: Arc<Mutex<Vec<u8>>>,
    window: Arc<Mutex<WindowSize>>,
    palette: Arc<Mutex<Arc<Palette>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let reply = match event {
            Event::PtyWrite(s) => s,
            Event::TextAreaSizeRequest(f) => f(*self.window.lock().unwrap()),
            Event::ColorRequest(i, f) => f(self.palette.lock().unwrap().rgb(i)),
            _ => return,
        };
        self.pty_out.lock().unwrap().extend_from_slice(reply.as_bytes());
    }
}

/// 一个终端会话的完整状态：网格、回看历史、选择、模式。
pub struct Terminal {
    term: Term<Listener>,
    parser: Processor<StdSyncHandler>,
    listener: Listener,
}

impl Terminal {
    /// `scrollback` 是回看保留的行数；125 列时每 1000 行约占 4.4 MB 内存。
    pub fn new(size: GridSize, palette: Arc<Palette>, scrollback: usize) -> Self {
        let listener = Listener {
            pty_out: Arc::default(),
            window: Arc::new(Mutex::new(window_size(size, 0, 0))),
            palette: Arc::new(Mutex::new(palette)),
        };
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        let term = Term::new(config, &size, listener.clone());
        Self {
            term,
            parser: Processor::new(),
            listener,
        }
    }

    /// 喂入远端输出，返回需要回写给远端的数据（通常为空）。
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.term, bytes);
        std::mem::take(&mut *self.listener.pty_out.lock().unwrap())
    }

    /// 同步更新（DEC 2026）的超时时刻；到点后必须调用 [`Self::flush_sync`]，否则画面会卡住。
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    pub fn flush_sync(&mut self) {
        self.parser.stop_sync(&mut self.term);
    }

    pub fn size(&self) -> GridSize {
        GridSize {
            cols: self.term.columns(),
            rows: self.term.screen_lines(),
        }
    }

    pub fn resize(&mut self, size: GridSize, cell_w: u32, cell_h: u32) {
        *self.listener.window.lock().unwrap() = window_size(size, cell_w, cell_h);
        if size != self.size() {
            self.term.resize(size);
        }
    }

    /// 运行中修改回看行数（减少时丢掉最旧的部分）。
    pub fn set_scrollback(&mut self, lines: usize) {
        self.term.set_options(Config {
            scrolling_history: lines,
            ..Config::default()
        });
    }

    /// 换配色（切换主题时）；之后需要整屏重画。
    pub fn set_palette(&mut self, palette: Arc<Palette>) {
        *self.listener.palette.lock().unwrap() = palette;
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// 正数向上翻历史，负数向下。
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.term.grid().display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// 从视口坐标开始一次选择；`right_half` 表示点在格子右半边。
    pub fn select_start(&mut self, col: usize, row: usize, right_half: bool, ty: SelectionType) {
        let point = self.viewport_point(col, row);
        self.term.selection = Some(Selection::new(ty, point, side(right_half)));
    }

    pub fn select_update(&mut self, col: usize, row: usize, right_half: bool) {
        let point = self.viewport_point(col, row);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side(right_half));
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// 选中的文本；没有选中或只是单击时返回 `None`。
    pub fn selection_text(&self) -> Option<String> {
        let selection = self.term.selection.as_ref()?;
        if selection.is_empty() {
            return None;
        }
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    /// 光标在视口中的位置（列、行）；光标被滚出视口时返回 `None`。
    pub fn cursor(&self) -> Option<(usize, usize)> {
        let cursor = self.term.renderable_content().cursor;
        let row = cursor.point.line.0 + self.display_offset() as i32;
        let row = usize::try_from(row).ok().filter(|r| *r < self.size().rows)?;
        Some((cursor.point.column.0, row))
    }

    /// 视口第 `row` 行的字（宽字符后面的占位去掉，行尾空格去掉）。检查和日志用（finyard 加）。
    pub fn row_text(&self, row: usize) -> String {
        let line = alacritty_terminal::index::Line(row as i32 - self.display_offset() as i32);
        let cells = &self.term.grid()[line];
        let mut s = String::new();
        for col in 0..self.size().cols {
            let cell = &cells[Column(col)];
            if cell
                .flags
                .intersects(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER | alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            s.push(cell.c);
        }
        s.trim_end().to_string()
    }

    fn viewport_point(&self, col: usize, row: usize) -> Point {
        let size = self.size();
        let point = Point::new(row.min(size.rows - 1), Column(col.min(size.cols - 1)));
        viewport_to_point(self.display_offset(), point)
    }
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

fn window_size(size: GridSize, cell_w: u32, cell_h: u32) -> WindowSize {
    WindowSize {
        num_lines: size.rows as u16,
        num_cols: size.cols as u16,
        cell_width: cell_w as u16,
        cell_height: cell_h as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Line;
    use alacritty_terminal::term::cell::Flags;

    fn terminal(cols: usize, rows: usize) -> Terminal {
        Terminal::new(GridSize { cols, rows }, Arc::new(Palette::default()), 100)
    }

    #[test]
    fn cjk_takes_two_columns() {
        let mut t = terminal(20, 3);
        t.feed("a中b".as_bytes());
        let row = &t.term.grid()[Line(0)];
        assert_eq!(row[Column(0)].c, 'a');
        assert_eq!(row[Column(1)].c, '中');
        assert!(row[Column(1)].flags.contains(Flags::WIDE_CHAR));
        assert!(row[Column(2)].flags.contains(Flags::WIDE_CHAR_SPACER));
        assert_eq!(row[Column(3)].c, 'b');
        assert_eq!(t.cursor(), Some((4, 0)));
    }

    #[test]
    fn device_attributes_query_gets_a_reply() {
        let mut t = terminal(20, 3);
        let reply = t.feed(b"\x1b[c");
        assert!(reply.starts_with(b"\x1b[?"), "{reply:?}");
    }

    /// 双击选词、三击选行（finyard 加，Z1「怎么测」）。
    #[test]
    fn double_and_triple_click_select_word_and_line() {
        let mut t = terminal(20, 2);
        t.feed(b"hello world");
        t.select_start(7, 0, false, SelectionType::Semantic);
        t.select_update(7, 0, false);
        assert_eq!(t.selection_text().as_deref(), Some("world"));
        t.select_start(2, 0, false, SelectionType::Lines);
        t.select_update(2, 0, false);
        assert_eq!(t.selection_text().as_deref().map(str::trim_end), Some("hello world"));
        assert_eq!(t.row_text(0), "hello world");
    }

    #[test]
    fn selection_copies_text_and_scrollback_works() {
        let mut t = terminal(10, 2);
        t.feed(b"one\r\ntwo\r\nthree");
        t.scroll(1);
        assert_eq!(t.display_offset(), 1);
        t.scroll_to_bottom();
        t.select_start(0, 1, false, SelectionType::Simple);
        t.select_update(4, 1, true);
        assert_eq!(t.selection_text().as_deref(), Some("three"));
    }
}
