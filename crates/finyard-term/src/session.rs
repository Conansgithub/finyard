//! 一个视图一个会话，一个会话一个线程：这个会话的伪终端、shell、仿真器、画布只有它碰。
//! 主循环经命令队列加唤醒管道找它；它经事件队列报目录、报关完了。
//! 远程的会话不起 shell：字节来源是 SSH 插件转交来的连接，读、写、`poll` 和伪终端的主端一样。
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender as Tx, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use finyard_plugin::serde_json::{Map, Value, json};
use finyard_plugin::surface::{Ack, CanvasReply, Surface};
use finyard_plugin::{Error, Sender};

use crate::pty;
use crate::term::{
    FontSet, GridSize, Key, Modifiers, MouseAction, MouseButton, Palette, Renderer, SelectionType, TermMode, Terminal, encode_key, encode_mouse, encode_paste,
    mouse_reporting,
};

/// 往回翻多少行。
const SCROLLBACK: usize = 3000;
/// 两帧之间至少隔多久。
const FRAME_GAP: Duration = Duration::from_millis(8);
/// 改大小合并：100 毫秒最多要一次段。
const RESIZE_GAP: Duration = Duration::from_millis(100);
/// 每一圈读、写伪终端最多多少。
const IO_CHUNK: usize = 64 * 1024;
/// 输入队列上限。
const INPUT_MAX: usize = 1 << 20;
/// 段的上限（W2）：超了缩行数。
const SEG_MAX: u64 = 64 << 20;
/// 每隔多久查一次 shell 的当前文件夹。
const CWD_EVERY: Duration = Duration::from_secs(5);
/// 字号（逻辑像素）。
const FONT_SIZE: f32 = 13.0;
/// 双击、三击的间隔。
const CLICK_GAP: Duration = Duration::from_millis(300);

pub enum Cmd {
    Geom {
        w: u32,
        h: u32,
        scale: f64,
    },
    Buf(CanvasReply),
    Ack(Ack),
    Key {
        name: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    Text(String),
    Paste(String),
    Mouse {
        kind: String,
        button: i64,
        x: f64,
        y: f64,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    Wheel {
        dy: f64,
        x: f64,
        y: f64,
        shift: bool,
    },
    Focus(bool),
    Copy(u64),
    Palette(Arc<Palette>),
    /// 起 shell 用的目录到了（同一块分区上旧会话最后的那份）
    Cwd(Option<PathBuf>),
    /// 远程：SSH 插件转交来的连接，第几次开的
    Conn(OwnedFd, u64),
    /// 远程：没连上、断了，写这一行，之后按回车重开
    Broken(String),
    Close,
}

/// 本地写的一行之前：CAN 打断远端留下的半截转义序列，字色复原
const LOCAL: &str = "\x18\x1b[0m";

/// 接上新连接时：打断半截序列，退出备用屏，关鼠标上报、括号粘贴、光标键的应用模式，显出光标，字色复原
const CONN_RESET: &str = "\x18\x1b[0m\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b[?25h";

pub enum Ev {
    /// 这个会话 shell 的当前文件夹。`last`：关会话第 1 步报的那份（之后不会再有）
    Cwd { pane: String, serial: u64, cwd: PathBuf, last: bool },
    /// 关会话第 1 步，查不到目录时也报一声，主循环好放开等它的新会话
    LastUnknown { pane: String, serial: u64 },
    /// 关完了。`serial`：哪一个会话
    Closed { view: u64, serial: u64, report: String },
    /// 远程：行列变了（主循环调 `resize`）
    Size { view: u64, cols: u32, rows: u32 },
    /// 远程：第几次开的连接读到结尾了
    ConnEnded { view: u64, attempt: u64 },
    /// 远程：断着的时候按了回车
    Reopen { view: u64 },
}

/// 主循环查 `close_check` 用：主端的一份复制、shell 的进程号。会话关主端、shell 退出时先清掉它（不然主端关不干净）。
pub struct Probe {
    pub master: OwnedFd,
    pub shell: i32,
    pub serial: u64,
}

/// 主循环手里的把手。
pub struct Handle {
    tx: Tx<Cmd>,
    wake: OwnedFd,
    pub probe: Arc<Mutex<Option<Probe>>>,
    pub pane: Option<String>,
    pub serial: u64,
    pub remote: bool,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
        // SAFETY: 唤醒管道的写端，不等；写不进（满了）说明它已经有待处理的唤醒。
        unsafe { libc::write(self.wake.as_raw_fd(), b"w".as_ptr().cast(), 1) };
    }
}

/// 字体按缩放倍数共用（会话之间只读）。
fn fonts_for(scale: f64) -> Option<Arc<FontSet>> {
    static CACHE: Mutex<Vec<(u32, Arc<FontSet>)>> = Mutex::new(Vec::new());
    let key = (scale * 100.0).round() as u32;
    let mut c = CACHE.lock().unwrap();
    if let Some((_, f)) = c.iter().find(|(k, _)| *k == key) {
        return Some(f.clone());
    }
    match FontSet::load(None, FONT_SIZE, scale as f32) {
        Ok(f) => {
            let f = Arc::new(f);
            c.push((key, f.clone()));
            Some(f)
        }
        Err(e) => {
            eprintln!("字体加载失败：{e}");
            None
        }
    }
}

pub struct Start {
    pub view: u64,
    pub pane: Option<String>,
    pub serial: u64,
    pub sender: Sender,
    /// `None`：同一块分区上旧会话的最后目录还没到，等 `Cmd::Cwd`（最多 100 毫秒）
    pub cwd: Option<PathBuf>,
    pub palette: Arc<Palette>,
    pub events: Tx<Ev>,
    /// 远程的会话：不起 shell，等 `Cmd::Conn`
    pub remote: bool,
    /// 开头先写的一行（「SSH 插件没开」这类）
    pub note: Option<String>,
}

pub fn start(s: Start) -> Handle {
    let (tx, rx) = channel();
    let mut p = [0; 2];
    // SAFETY: pipe 写进本地数组。
    let ok = unsafe { libc::pipe(p.as_mut_ptr()) } == 0;
    assert!(ok, "建唤醒管道失败");
    // SAFETY: 刚建的两头只归这里。
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
    for fd in [r.as_raw_fd(), w.as_raw_fd()] {
        // SAFETY: 设「执行时关闭」、不等。
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        }
    }
    let probe = Arc::new(Mutex::new(None));
    let h = Handle {
        tx,
        wake: w,
        probe: probe.clone(),
        pane: s.pane.clone(),
        serial: s.serial,
        remote: s.remote,
    };
    let view = s.view;
    std::thread::Builder::new()
        .name(format!("term-{view}"))
        .spawn(move || {
            let note = s.note.clone();
            Session::new(s, rx, r, probe).run(note)
        })
        .expect("起会话线程");
    h
}

struct Session {
    view: u64,
    pane: Option<String>,
    serial: u64,
    tx: Sender,
    events: Tx<Ev>,
    rx: Receiver<Cmd>,
    wake: OwnedFd,
    probe: Arc<Mutex<Option<Probe>>>,
    palette: Arc<Palette>,
    term: Terminal,
    fonts: Option<Arc<FontSet>>,
    renderer: Option<Renderer>,
    surface: Surface,
    /// 要段时用的字体（段到了才换上）
    want_fonts: Option<Arc<FontSet>>,
    /// 合并中的大小：（列，行，字体），到这个时刻再要
    resize: Option<(usize, usize, Arc<FontSet>, Instant)>,
    last_want: Option<Instant>,
    shell: Option<pty::Shell>,
    /// shell 自己退了：退出的说明（按回车重开）
    exited: Option<String>,
    remote: bool,
    /// 远程：转交来的连接，第几次开的
    conn: Option<(OwnedFd, u64)>,
    /// 远程：断着（按回车重开）
    broken: bool,
    /// 远程：报过的行列
    sent_size: Option<(usize, usize)>,
    cwd: Option<PathBuf>,
    cwd_wait: Option<Instant>,
    last_cwd_check: Instant,
    reported_cwd: Option<PathBuf>,
    queue: VecDeque<u8>,
    dropped_note: bool,
    dirty: bool,
    full: bool,
    last_frame: Instant,
    last_cursor: Option<usize>,
    focused: bool,
    motion: Option<bool>,
    selecting: bool,
    pressed: Option<MouseButton>,
    clicks: (Instant, usize, usize, u32),
    last_shell_check: Instant,
}

impl Session {
    fn new(s: Start, rx: Receiver<Cmd>, wake: OwnedFd, probe: Arc<Mutex<Option<Probe>>>) -> Session {
        let now = Instant::now();
        Session {
            view: s.view,
            pane: s.pane,
            serial: s.serial,
            tx: s.sender,
            events: s.events,
            rx,
            wake,
            probe,
            term: Terminal::new(GridSize { cols: 80, rows: 24 }, s.palette.clone(), SCROLLBACK),
            palette: s.palette,
            fonts: None,
            renderer: None,
            surface: Surface::new(s.view, "screen"),
            want_fonts: None,
            resize: None,
            last_want: None,
            shell: None,
            exited: None,
            remote: s.remote,
            conn: None,
            broken: false,
            sent_size: None,
            cwd_wait: s.cwd.is_none().then(|| now + Duration::from_millis(100)),
            cwd: s.cwd,
            last_cwd_check: now,
            reported_cwd: None,
            queue: VecDeque::new(),
            dropped_note: false,
            dirty: false,
            full: true,
            last_frame: now - FRAME_GAP,
            last_cursor: None,
            focused: true,
            motion: None,
            selecting: false,
            pressed: None,
            clicks: (now - CLICK_GAP * 2, usize::MAX, usize::MAX, 0),
            last_shell_check: now,
        }
    }

    fn run(mut self, note: Option<String>) {
        if let Some(n) = note {
            self.term.feed(format!("\x1b[7m{n}\x1b[0m\r\n").as_bytes());
            self.dirty = true;
        }
        loop {
            // 每一圈先看命令，「关」优先
            let mut close = false;
            while let Ok(c) = self.rx.try_recv() {
                if matches!(c, Cmd::Close) {
                    close = true;
                    break;
                }
                self.command(c);
            }
            if close {
                self.close();
                return;
            }
            self.read_pty();
            self.write_pty();
            self.timers();
            self.frame();
            self.wait();
        }
    }

    // ---------------- 命令 ----------------

    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Geom { w, h, scale } => self.geom(w, h, scale),
            Cmd::Buf(r) => self.buf(r),
            Cmd::Ack(a) => {
                if cfg!(feature = "testhooks") && self.surface.inflight() == Some((a.buf, a.seq)) {
                    eprintln!("ACKLAT seq={} view={} us={}", a.seq, self.view, self.last_frame.elapsed().as_micros());
                }
                if self.surface.on_ack(&a) && !a.ok {
                    // 这一帧当没贴上：下一帧整屏（仿真器取脏行时已经清了记录）
                    self.full = true;
                }
            }
            Cmd::Key { name, ctrl, alt, shift } => self.key(&name, ctrl, alt, shift),
            Cmd::Text(t) => {
                self.term.scroll_to_bottom();
                self.input(t.as_bytes());
            }
            Cmd::Paste(t) => {
                self.term.scroll_to_bottom();
                let b = encode_paste(&t, self.term.mode().contains(TermMode::BRACKETED_PASTE));
                self.input(&b);
            }
            Cmd::Mouse {
                kind,
                button,
                x,
                y,
                shift,
                ctrl,
                alt,
            } => self.mouse(&kind, button, x, y, Modifiers { shift, alt, ctrl }),
            Cmd::Wheel { dy, x, y, shift } => self.wheel(dy, x, y, shift),
            Cmd::Focus(f) => {
                self.focused = f;
                self.dirty = true;
            }
            Cmd::Copy(token) => {
                if let Some(t) = self.term.selection_text()
                    && let Err(e) = self.tx.clip(self.view, token, &t)
                {
                    eprintln!("视图 {}：复制没发出去：{e}", self.view);
                }
            }
            Cmd::Palette(p) => {
                self.term.set_palette(p.clone());
                if let Some(r) = self.renderer.as_mut() {
                    r.set_palette(p.clone());
                }
                self.palette = p;
                self.full = true;
            }
            Cmd::Cwd(c) => {
                if self.cwd_wait.take().is_some() {
                    self.cwd = c;
                    self.maybe_spawn();
                }
            }
            Cmd::Conn(fd, attempt) => {
                // SAFETY: 设不等，fd 归这个会话。
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
                // 新的一条连接：上一条远端留下的模式（备用屏、鼠标、括号粘贴、光标键、隐藏光标、字色）清掉，
                // 半截的转义序列打断，不带进这一次的问答
                self.term.feed(CONN_RESET.as_bytes());
                self.conn = Some((fd, attempt));
                self.broken = false;
                self.queue.clear();
                self.dirty = true;
            }
            Cmd::Broken(why) => {
                self.conn = None;
                self.queue.clear();
                self.broken = true;
                self.term.feed(format!("{LOCAL}\r\n\x1b[7m{why}\x1b[0m\r\n").as_bytes());
                self.term.scroll_to_bottom();
                self.dirty = true;
            }
            Cmd::Close => {}
        }
    }

    fn geom(&mut self, w: u32, h: u32, scale: f64) {
        let Some(f) = fonts_for(scale) else { return };
        let cols = (w / f.cell_w).max(2) as usize;
        let rows = (h / f.cell_h).max(1) as usize;
        let at = self.last_want.map_or(Instant::now(), |t| (t + RESIZE_GAP).max(Instant::now()));
        self.resize = Some((cols, rows, f, at));
    }

    /// 合并到点了：要一段。
    fn want(&mut self) -> Result<(), Error> {
        let Some((cols, mut rows, f, at)) = self.resize.clone() else { return Ok(()) };
        if Instant::now() < at {
            return Ok(());
        }
        let row_bytes = cols as u64 * f.cell_w as u64 * 4 * f.cell_h as u64;
        // 超了一段的上限（铺满 5K 屏）：缩行数，下面空着
        let max_rows = (SEG_MAX / row_bytes.max(1)).min(2000) as usize;
        if rows > max_rows {
            eprintln!("视图 {}：{rows} 行超了一段的上限，缩成 {max_rows} 行", self.view);
            rows = max_rows.max(1);
        }
        self.resize = None;
        self.last_want = Some(Instant::now());
        self.want_fonts = Some(f.clone());
        match self.surface.want(&self.tx, cols as u32 * f.cell_w, rows as u32 * f.cell_h, f.cell_h) {
            Err(Error::Full) => {
                // 发出队列满了：下一圈再试
                self.resize = Some((cols, rows, f, Instant::now() + RESIZE_GAP));
                Ok(())
            }
            r => r,
        }
    }

    fn buf(&mut self, r: CanvasReply) {
        let err = r.result.as_ref().err().cloned();
        if !self.surface.on_buf(r) {
            return;
        }
        if let Some((code, text)) = err {
            eprintln!("视图 {}：要段回了 {code}：{text}", self.view);
            // busy：100 毫秒后用最新的大小再要；bad：缩一缩再要
            if let (Some(f), Some(m)) = (self.want_fonts.clone(), self.surface.want_size()) {
                let cols = (m.0 / f.cell_w) as usize;
                let mut rows = (m.1 / f.cell_h) as usize;
                if code == "bad" {
                    rows = (rows * 3 / 4).max(1);
                }
                if self.resize.is_none() {
                    self.resize = Some((cols, rows, f, Instant::now() + RESIZE_GAP));
                }
            }
            return;
        }
        let Some(m) = self.surface.mem.as_ref() else { return };
        let Some(f) = self.want_fonts.clone() else { return };
        let cols = (m.w / f.cell_w) as usize;
        let rows = (m.h / f.cell_h) as usize;
        if self.fonts.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &f)) {
            self.renderer = Some(Renderer::new(f.clone(), self.palette.clone()));
            self.fonts = Some(f.clone());
        }
        self.term.resize(GridSize { cols, rows }, f.cell_w, f.cell_h);
        if let Some(sh) = &self.shell {
            pty::set_size(sh.master.as_raw_fd(), rows as u16, cols as u16);
        }
        if self.remote && self.sent_size != Some((cols, rows)) {
            self.sent_size = Some((cols, rows));
            let _ = self.events.send(Ev::Size {
                view: self.view,
                cols: cols as u32,
                rows: rows as u32,
            });
        }
        self.full = true;
        self.maybe_spawn();
    }

    fn key(&mut self, name: &str, ctrl: bool, alt: bool, shift: bool) {
        let k = match name {
            "enter" => Key::Enter,
            "backspace" => Key::Backspace,
            "tab" => Key::Tab,
            "backtab" => Key::BackTab,
            "escape" => Key::Escape,
            "up" => Key::Up,
            "down" => Key::Down,
            "left" => Key::Left,
            "right" => Key::Right,
            "home" => Key::Home,
            "end" => Key::End,
            "pageup" => Key::PageUp,
            "pagedown" => Key::PageDown,
            "insert" => Key::Insert,
            "delete" => Key::Delete,
            f if f.len() >= 2 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => Key::F(f[1..].parse().unwrap_or(0)),
            c => match c.chars().next() {
                Some(ch) if c.chars().count() == 1 => Key::Char(ch),
                _ => return,
            },
        };
        // 远程断着：按回车重开（同一台）
        if self.broken {
            if k == Key::Enter {
                self.broken = false;
                let _ = self.events.send(Ev::Reopen { view: self.view });
            }
            return;
        }
        // shell 退了：按回车在同一个文件夹重开
        if self.exited.is_some() {
            if k == Key::Enter {
                self.exited = None;
                self.term = Terminal::new(self.term.size(), self.palette.clone(), SCROLLBACK);
                self.full = true;
                self.maybe_spawn();
            }
            return;
        }
        if let Some(b) = encode_key(k, Modifiers { shift, alt, ctrl }, self.term.mode()) {
            self.term.scroll_to_bottom();
            self.input(&b);
        }
    }

    fn cell(&self, x: f64, y: f64) -> Option<(usize, usize, bool)> {
        let f = self.fonts.as_ref()?;
        let (cw, ch) = (f.cell_w as f64, f.cell_h as f64);
        let size = self.term.size();
        let col = ((x.max(0.0) / cw) as usize).min(size.cols - 1);
        let row = ((y.max(0.0) / ch) as usize).min(size.rows - 1);
        Some((col, row, x % cw > cw / 2.0))
    }

    fn mouse(&mut self, kind: &str, button: i64, x: f64, y: f64, mods: Modifiers) {
        let Some((col, row, right)) = self.cell(x, y) else { return };
        let mode = self.term.mode();
        let action = match kind {
            "down" => MouseAction::Press,
            "up" => MouseAction::Release,
            _ => MouseAction::Move,
        };
        if mouse_reporting(mode) && !mods.shift {
            // 画布的移动事件不说按着哪个键：自己记
            let b = match action {
                MouseAction::Move => self.pressed.unwrap_or(MouseButton::None),
                _ => match button {
                    0 => MouseButton::Left,
                    1 => MouseButton::Middle,
                    2 => MouseButton::Right,
                    _ => MouseButton::None,
                },
            };
            self.pressed = match action {
                MouseAction::Press => Some(b),
                MouseAction::Release => None,
                MouseAction::Move => self.pressed,
            };
            if let Some(bytes) = encode_mouse(b, action, col, row, mods, mode) {
                self.input(&bytes);
            }
            return;
        }
        // 选中：按下开始，拖着更新，松开结束；300 毫秒内同一格再按算双击（选词）、三击（选行）
        match action {
            MouseAction::Press if button == 0 => {
                let now = Instant::now();
                let n = if now - self.clicks.0 < CLICK_GAP && (self.clicks.1, self.clicks.2) == (col, row) {
                    self.clicks.3 % 3 + 1
                } else {
                    1
                };
                self.clicks = (now, col, row, n);
                let ty = match n {
                    2 => SelectionType::Semantic,
                    3 => SelectionType::Lines,
                    _ => SelectionType::Simple,
                };
                self.term.select_start(col, row, right, ty);
                if n > 1 {
                    self.term.select_update(col, row, right);
                }
                self.selecting = true;
                self.dirty = true;
            }
            MouseAction::Move if self.selecting => {
                self.term.select_update(col, row, right);
                self.dirty = true;
            }
            MouseAction::Release if self.selecting => {
                self.selecting = false;
                self.term.select_update(col, row, right);
                if self.term.selection_text().is_none() {
                    self.term.clear_selection();
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn wheel(&mut self, dy: f64, x: f64, y: f64, shift: bool) {
        let Some(f) = self.fonts.as_ref() else { return };
        let lines = (dy / f.cell_h as f64).round() as i32;
        let lines = if lines == 0 && dy != 0.0 { dy.signum() as i32 } else { lines };
        if lines == 0 {
            return;
        }
        let mode = self.term.mode();
        if mouse_reporting(mode) && !shift {
            let Some((col, row, _)) = self.cell(x, y) else { return };
            let b = if lines > 0 { MouseButton::WheelUp } else { MouseButton::WheelDown };
            for _ in 0..lines.unsigned_abs() {
                if let Some(bytes) = encode_mouse(b, MouseAction::Press, col, row, Modifiers::default(), mode) {
                    self.input(&bytes);
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN) {
            let k = if lines > 0 { Key::Up } else { Key::Down };
            for _ in 0..lines.unsigned_abs() {
                if let Some(bytes) = encode_key(k, Modifiers::default(), mode) {
                    self.input(&bytes);
                }
            }
        } else {
            self.term.scroll(lines);
            self.full = true;
        }
    }

    /// 输入先进队列；满了新来的丢掉，在终端里提示一次。
    fn input(&mut self, b: &[u8]) {
        if self.io_fd().is_none() {
            return;
        }
        if self.queue.len() + b.len() > INPUT_MAX {
            if !self.dropped_note {
                self.dropped_note = true;
                self.term.feed("\r\n\x1b[7m输入太多，丢了一部分\x1b[0m\r\n".as_bytes());
                self.dirty = true;
            }
            return;
        }
        self.queue.extend(b);
    }

    // ---------------- 伪终端 ----------------

    fn maybe_spawn(&mut self) {
        if self.remote || self.shell.is_some() || self.exited.is_some() || self.cwd_wait.is_some() || self.surface.mem.is_none() {
            return;
        }
        let size = self.term.size();
        let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        let cwd = self.cwd.clone().filter(|c| c.is_dir()).unwrap_or(home);
        let shell = test_shell().unwrap_or_else(pty::shell_path);
        match pty::spawn(&shell, &cwd, size.rows as u16, size.cols as u16) {
            Ok(sh) => {
                eprintln!("视图 {}：起了 {}（进程号 {}），在 {}", self.view, shell.display(), sh.pid, cwd.display());
                // SAFETY: 复制主端给主循环查前台（close_check）；会话关主端之前先清掉它。
                let dup = unsafe { libc::fcntl(sh.master.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
                if dup >= 0 {
                    // SAFETY: 刚复制的，只归 Probe。
                    *self.probe.lock().unwrap() = Some(Probe {
                        master: unsafe { OwnedFd::from_raw_fd(dup) },
                        shell: sh.pid,
                        serial: self.serial,
                    });
                }
                self.shell = Some(sh);
                self.cwd = Some(cwd);
            }
            Err(e) => {
                let msg = format!("起不了 shell（{}）：{e}", shell.display());
                eprintln!("视图 {}：{msg}", self.view);
                self.term.feed(format!("\x1b[31m{msg}\x1b[0m\r\n").as_bytes());
                self.exited = Some(msg);
                self.dirty = true;
            }
        }
    }

    /// 读、写的那一头：本机是伪终端的主端，远程是转交来的连接。
    fn io_fd(&self) -> Option<RawFd> {
        match (&self.shell, &self.conn) {
            (Some(sh), _) => Some(sh.master.as_raw_fd()),
            (None, Some((c, _))) => Some(c.as_raw_fd()),
            _ => None,
        }
    }

    fn read_pty(&mut self) {
        let Some(fd) = self.io_fd() else { return };
        let mut got = 0;
        let mut buf = vec![0u8; 16 * 1024];
        let mut gone = false;
        while got < IO_CHUNK {
            // SAFETY: 读进本地缓冲。
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                got += n as usize;
                let reply = self.term.feed(&buf[..n as usize]);
                if !reply.is_empty() {
                    self.queue.extend(reply);
                }
                self.dirty = true;
            } else if n == 0 {
                gone = true;
                break;
            } else {
                let e = std::io::Error::last_os_error();
                match e.kind() {
                    std::io::ErrorKind::WouldBlock => {}
                    std::io::ErrorKind::Interrupted => continue,
                    _ => gone = true,
                }
                break;
            }
        }
        if gone {
            if self.shell.is_some() {
                self.check_shell(true);
            } else {
                self.conn_ended();
            }
        }
    }

    /// 远程的连接读到结尾（SSH 插件关了、没了）：写一行，按回车重开；告诉主循环（它对账，`peer` 回来了自动重开）。
    fn conn_ended(&mut self) {
        let Some((_, attempt)) = self.conn.take() else { return };
        eprintln!("视图 {}：远程连接（第 {attempt} 次开的）读到结尾", self.view);
        self.queue.clear();
        self.broken = true;
        self.term.feed(format!("{LOCAL}\r\n\x1b[7m[连接断了，按回车重连]\x1b[0m\r\n").as_bytes());
        self.term.scroll_to_bottom();
        self.dirty = true;
        let _ = self.events.send(Ev::ConnEnded { view: self.view, attempt });
    }

    fn write_pty(&mut self) {
        let Some(fd) = self.io_fd() else { return };
        let mut sent = 0;
        while !self.queue.is_empty() && sent < IO_CHUNK {
            let (a, _) = self.queue.as_slices();
            let n = a.len().min(IO_CHUNK - sent);
            // SAFETY: 写本地切片。
            let w = unsafe { libc::write(fd, a.as_ptr().cast(), n) };
            if w <= 0 {
                break;
            }
            self.queue.drain(..w as usize);
            sent += w as usize;
        }
        if self.queue.is_empty() {
            self.dropped_note = false;
        }
    }

    /// shell 退了没有（主端读到结尾、或者定时查）。退了：回收、写一行，按回车重开。
    fn check_shell(&mut self, hangup: bool) {
        let Some(sh) = &self.shell else { return };
        let st = if hangup {
            // 主端读到结尾：shell 多半刚退，等一会儿
            let end = Instant::now() + Duration::from_millis(200);
            loop {
                if let Some(s) = pty::try_wait(sh.pid) {
                    break Some(s);
                }
                if Instant::now() > end {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        } else {
            pty::try_wait(sh.pid)
        };
        let Some(st) = st else { return };
        let what = pty::describe(st);
        eprintln!("视图 {}：shell {} 自己退了：{what}", self.view, sh.pid);
        self.probe.lock().unwrap().take();
        self.shell = None;
        self.queue.clear();
        self.term.feed(format!("\r\n\x1b[7m进程结束了（{what}），按回车重开\x1b[0m\r\n").as_bytes());
        self.term.scroll_to_bottom();
        self.exited = Some(what);
        self.dirty = true;
    }

    fn timers(&mut self) {
        let now = Instant::now();
        if let Err(e) = self.want() {
            eprintln!("视图 {}：要段没发出去：{e}", self.view);
        }
        let before = self.surface.abandoned;
        if let Err(e) = self.surface.tick(&self.tx) {
            eprintln!("视图 {}：{e}", self.view);
        }
        if self.surface.abandoned > before {
            eprintln!("视图 {}：一帧 1 秒没结局，换一段整屏重画", self.view);
            self.full = true;
        }
        if self.cwd_wait.is_some_and(|t| now >= t) {
            self.cwd_wait = None;
            self.maybe_spawn();
        }
        if now - self.last_shell_check >= Duration::from_millis(250) {
            self.last_shell_check = now;
            self.check_shell(false);
        }
        if now - self.last_cwd_check >= CWD_EVERY {
            self.last_cwd_check = now;
            self.report_cwd(false);
        }
        if self.term.sync_deadline().is_some_and(|t| now >= t) {
            self.term.flush_sync();
            self.dirty = true;
        }
    }

    fn report_cwd(&mut self, last: bool) {
        let Some(pane) = self.pane.clone() else { return };
        let got = self.shell.as_ref().and_then(|s| pty::cwd_of(s.pid));
        match got {
            Some(c) => {
                if last || self.reported_cwd.as_ref() != Some(&c) {
                    self.reported_cwd = Some(c.clone());
                    let _ = self.events.send(Ev::Cwd {
                        pane,
                        serial: self.serial,
                        cwd: c,
                        last,
                    });
                }
            }
            // 查失败不发、不覆盖旧的；最后一份查不到也要说一声
            None if last => {
                let _ = match self.reported_cwd.clone() {
                    Some(c) => self.events.send(Ev::Cwd {
                        pane,
                        serial: self.serial,
                        cwd: c,
                        last,
                    }),
                    None => self.events.send(Ev::LastUnknown { pane, serial: self.serial }),
                };
            }
            None => {}
        }
    }

    // ---------------- 出帧 ----------------

    fn frame(&mut self) {
        if !self.dirty && !self.full && !self.surface.full_redraw {
            return;
        }
        if !self.surface.can_draw() || self.renderer.is_none() {
            return;
        }
        if Instant::now() < self.last_frame + FRAME_GAP {
            return;
        }
        // 同步输出中间不出帧（它的超时在 timers 里）
        if self.term.sync_deadline().is_some() {
            return;
        }
        let size = self.term.size();
        let Some(m) = self.surface.mem.as_ref() else { return };
        if m.rows as usize != size.rows {
            return;
        }
        let full = self.full || self.surface.full_redraw;
        let t_draw = Instant::now();
        let renderer = self.renderer.as_mut().expect("上面看过");
        let mut rows = renderer.begin_frame(&mut self.term, full, self.focused);
        let cursor = self.term.cursor();
        for r in [self.last_cursor, cursor.map(|c| c.1)].into_iter().flatten() {
            if r < size.rows && !rows.contains(&r) {
                rows.push(r);
            }
        }
        rows.sort_unstable();
        self.dirty = false;
        if rows.is_empty() {
            return;
        }
        let m = self.surface.mem.as_mut().expect("上面看过");
        for r in &rows {
            renderer.render_row(&self.term, *r, m.row_mut(*r as u32));
        }
        let f = self.fonts.as_ref().expect("有 renderer 就有字体");
        let mut set = Map::new();
        let (cx, cy) = cursor.unwrap_or((0, 0));
        set.insert("cursor-x".into(), json!(cx as u32 * f.cell_w));
        set.insert("cursor-y".into(), json!(cy as u32 * f.cell_h));
        set.insert("cursor-h".into(), json!(f.cell_h));
        let motion = self.term.mode().intersects(TermMode::MOUSE_MOTION);
        if self.motion != Some(motion) {
            set.insert("motion".into(), Value::Bool(motion));
        }
        let rows_u: Vec<u32> = rows.iter().map(|r| *r as u32).collect();
        match self.surface.frame(&self.tx, rows_u, set) {
            Ok(seq) => {
                self.motion = Some(motion);
                self.full = false;
                self.last_frame = Instant::now();
                self.last_cursor = cursor.map(|c| c.1);
                if cfg!(feature = "testhooks") {
                    let text: Vec<String> = rows.iter().map(|r| self.term.row_text(*r)).collect();
                    eprintln!(
                        "FRAME seq={seq} view={} rows={} draw_us={} text={}",
                        self.view,
                        rows.len(),
                        t_draw.elapsed().as_micros(),
                        Value::from(text)
                    );
                }
            }
            Err(Error::Full) => {
                // 发出队列满了：这一帧不发，下一次整屏
                self.full = true;
            }
            Err(e) => {
                eprintln!("视图 {}：帧没发出去：{e}", self.view);
                self.full = true;
            }
        }
    }

    /// 等：伪终端可读、有输入要写时可写、主循环的唤醒，或者最近的到期时刻。
    fn wait(&mut self) {
        let now = Instant::now();
        let mut until = now + Duration::from_millis(250);
        let mut at = |t: Instant| until = until.min(t);
        if let Some(r) = &self.resize {
            at(r.3);
        }
        if (self.dirty || self.full) && self.surface.can_draw() {
            at(self.last_frame + FRAME_GAP);
        }
        if let Some(t) = self.cwd_wait {
            at(t);
        }
        if let Some(t) = self.term.sync_deadline() {
            at(t);
        }
        // 等结局、等段的超时（tick 里处理）
        if self.surface.inflight().is_some() || self.surface.pending_since().is_some() {
            at(now + Duration::from_millis(100));
        }
        let ms = until.saturating_duration_since(now).as_millis().min(1000) as i32;
        let mut fds = vec![libc::pollfd {
            fd: self.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(fd) = self.io_fd() {
            let mut ev = libc::POLLIN;
            if !self.queue.is_empty() {
                ev |= libc::POLLOUT;
            }
            fds.push(libc::pollfd { fd, events: ev, revents: 0 });
        }
        // SAFETY: fds 是本地数组。
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
        if fds[0].revents != 0 {
            drain(self.wake.as_raw_fd());
        }
    }

    // ---------------- 关 ----------------

    /// 关一个会话（Z1「关一个会话」1 到 7 步）。
    fn close(mut self) {
        let t0 = Instant::now();
        // 1. 不再写新的输入；报最后的目录（远程的没有本机目录，不报：不能放开等这块分区上旧本机会话的新会话）
        self.queue.clear();
        if !self.remote {
            self.report_cwd(true);
        }
        self.probe.lock().unwrap().take();
        let Some(sh) = self.shell.take() else {
            // 远程：关掉连接，SSH 插件读到结尾，关远端的 shell（V3）
            let report = match self.conn.take() {
                Some((_, a)) => format!("关了远程连接（第 {a} 次开的）"),
                None if self.remote => "远程，没有连着".to_string(),
                None => format!("没有在跑的 shell（{}）", self.exited.as_deref().unwrap_or("还没起")),
            };
            let _ = self.events.send(Ev::Closed {
                view: self.view,
                serial: self.serial,
                report,
            });
            return;
        };
        let (master, pid) = (sh.master, sh.pid);
        // 2. 追前台：最多 200 毫秒，每 20 毫秒查一次
        let mut fg: Vec<(i32, u64)> = vec![];
        let mut unknown = 0;
        while t0.elapsed() < Duration::from_millis(200) {
            match pty::foreground(master.as_raw_fd()) {
                None => unknown += 1,
                Some(g) if g == pid => {}
                Some(g) => {
                    for p in pty::group_members(g) {
                        if pty::session_of(p) != Some(pid) || fg.iter().any(|f| f.0 == p) {
                            continue;
                        }
                        if let Some(uid) = finyard_plugin::proc_uid(p as u32) {
                            fg.push((p, uid));
                            // SAFETY: 单个进程，刚核对过会话号。
                            unsafe {
                                libc::kill(p, libc::SIGHUP);
                                libc::kill(p, libc::SIGCONT);
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // 3. 前台名单里的：按唯一编号核对还是它、还在这个终端的会话里，才 SIGKILL
        let (mut killed, mut skipped) = (0, 0);
        for (p, uid) in &fg {
            if finyard_plugin::proc_uid(*p as u32) == Some(*uid) && pty::session_of(*p) == Some(pid) {
                // SAFETY: 单个进程，刚核对过。
                unsafe { libc::kill(*p, libc::SIGKILL) };
                killed += 1;
            } else {
                skipped += 1;
            }
        }
        // 4. 关掉主端：shell 收到挂断
        drop(master);
        // 5. 等 shell 退出，到开始后 500 毫秒为止
        let mut st = None;
        while t0.elapsed() < Duration::from_millis(500) {
            st = pty::try_wait(pid);
            if st.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut how = String::new();
        if st.is_none() {
            // SAFETY: 没回收的孩子，号对。
            unsafe { libc::kill(pid, libc::SIGKILL) };
            how.push_str("发了 SIGKILL，");
            let t1 = Instant::now();
            while t1.elapsed() < Duration::from_millis(100) {
                st = pty::try_wait(pid);
                if st.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // 6. 还没退的交给回收线程
        match st {
            Some(s) => how.push_str(&pty::describe(s)),
            None => {
                how.push_str("还没退，交给回收线程");
                let view = self.view;
                let _ = std::thread::Builder::new().name("term-reap".into()).spawn(move || {
                    let mut s = 0;
                    // SAFETY: 只收自己的孩子。
                    unsafe { libc::waitpid(pid, &mut s, 0) };
                    eprintln!("视图 {view}：shell {pid} 后来退了：{}", pty::describe(s));
                });
            }
        }
        // 7. 报关完了
        let report = format!(
            "前台名单收了 {killed} 个、核对不上 {skipped} 个{}；shell {pid} {how}；用了 {} ms",
            if unknown > 0 {
                format!("、查不到前台 {unknown} 次")
            } else {
                String::new()
            },
            t0.elapsed().as_millis()
        );
        let _ = self.events.send(Ev::Closed {
            view: self.view,
            serial: self.serial,
            report,
        });
    }
}

fn drain(fd: RawFd) {
    let mut b = [0u8; 64];
    // SAFETY: 读进本地数组；不等。
    while unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) } > 0 {}
}

/// 检查用：固定的 shell 和它的环境（testhooks 才认）。
fn test_shell() -> Option<PathBuf> {
    if cfg!(feature = "testhooks") {
        std::env::var_os("FINYARD_TERM_TEST_SHELL").map(PathBuf::from)
    } else {
        None
    }
}
