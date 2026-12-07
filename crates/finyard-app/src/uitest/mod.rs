//! 离屏的测试窗口（任务 7）：不开真窗口，屏幕锁着也能跑。
//! 主窗口的界面在一个自己实现的 Slint 平台上建起来：窗口是 `MinimalSoftwareWindow`，
//! 存图固定 1180×712 逻辑像素、2 倍缩放。能发鼠标和键盘事件、能存图、能量元件的位置和宽高。
//! Slint 的平台是每个线程一份，cargo test 每个测试一个线程，所以每个测试各建各的。
//! 量元件靠调试构建里 slint! 宏带的类型名（build.rs），找元件按 accessible-label。

mod bar_checks;
mod big_checks;
mod card_checks;
mod chat_checks;
mod checks;
mod example_checks;
mod manager_checks;
#[path = "../../../../tools/finyard-probe/src/pixels.rs"]
#[allow(dead_code)]
mod pixels;
mod plugui_checks;
mod select_checks;
mod wire_checks;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::ElementHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};

use crate::layout::{Node, Saved};
use crate::{MainWindow, with_app};
use finyard_core::theme;

pub const W: f32 = 1180.0;
pub const H: f32 = 712.0;
pub const SCALE: f32 = 2.0;

thread_local! {
    // 时间由测试拨：输入框光标的闪烁、存盘的定时器都不会自己走，图是确定的。
    static NOW: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    // 这个线程当前的离屏窗口。一个线程里可以先后开几个。
    static WINDOW: std::cell::RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { std::cell::RefCell::new(None) };
    // 离屏平台自己的剪贴板（第 2 步任务 1）：只在这个线程里，碰不到系统的。两种各一份：⌘C 用的、松开鼠标时 Slint 顺手放的
    pub static CLIPBOARD: std::cell::RefCell<[Option<String>; 2]> = const { std::cell::RefCell::new([None, None]) };
}

fn clip_slot(c: slint::platform::Clipboard) -> usize {
    match c {
        slint::platform::Clipboard::DefaultClipboard => 0,
        _ => 1,
    }
}

struct Offscreen;

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(WINDOW.with(|w| w.borrow().clone()).expect("还没建离屏窗口"))
    }
    fn duration_since_start(&self) -> Duration {
        NOW.get()
    }
    fn set_clipboard_text(&self, text: &str, c: slint::platform::Clipboard) {
        CLIPBOARD.with(|b| b.borrow_mut()[clip_slot(c)] = Some(text.to_string()));
    }
    fn clipboard_text(&self, c: slint::platform::Clipboard) -> Option<String> {
        CLIPBOARD.with(|b| b.borrow()[clip_slot(c)].clone())
    }
}

pub fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// 自带的一套主题（离屏测试不接核心时自己读）。
pub fn theme_of(id: &str) -> theme::Theme {
    theme::scan(&repo().join("plugins")).into_iter().find(|t| t.id == id).expect("找不到自带主题")
}

/// 一张图：RGBA，物理像素。
pub struct Shot {
    pub rgba: Vec<u8>,
    pub w: usize,
    pub h: usize,
}

impl Shot {
    pub fn px(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y * self.w + x) * 4;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2]]
    }
    /// 逻辑坐标处的颜色（取那个逻辑像素左上的物理像素再往里半格，落在整像素中间）。
    pub fn at(&self, x: f32, y: f32) -> [u8; 3] {
        self.px((x * SCALE) as usize, (y * SCALE) as usize)
    }
    pub fn pixels(&self) -> pixels::Count {
        pixels::count(&pixels::Image {
            rgba: &self.rgba,
            w: self.w,
            h: self.h,
        })
    }
    pub fn save(&self, path: &std::path::Path) {
        let f = std::fs::File::create(path).unwrap_or_else(|e| panic!("{}：{e}", path.display()));
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), self.w as u32, self.h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&self.rgba).unwrap();
    }
    pub fn load(path: &std::path::Path) -> Shot {
        let dec = png::Decoder::new(std::io::BufReader::new(
            std::fs::File::open(path).unwrap_or_else(|e| panic!("{}：{e}", path.display())),
        ));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
            t => panic!("不认识的颜色格式 {t:?}"),
        };
        Shot {
            rgba,
            w: info.width as usize,
            h: info.height as usize,
        }
    }
}

/// 元件的位置和宽高，逻辑像素。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn cx(&self) -> f32 {
        self.x + self.w / 2.0
    }
    pub fn cy(&self) -> f32 {
        self.y + self.h / 2.0
    }
}

pub struct Ui {
    pub window: Rc<MinimalSoftwareWindow>,
    pub ui: MainWindow,
    /// 测完要删的临时目录（自己建的才删）
    home: Option<PathBuf>,
}

impl Ui {
    /// 一块空分区的主窗口，1180×712、2 倍缩放。`dark` 选自带的深色主题。
    pub fn open(dark: bool) -> Ui {
        let home = std::env::temp_dir().join(format!("fy-uitest-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let id = if dark { "finyard.dark" } else { "finyard.light" };
        let saved = Saved {
            window: (W, H),
            tree: Node::Leaf(0),
            focused: 0,
            panes: Default::default(),
        };
        let mut u = Ui::open_at(home.clone(), theme_of(id), saved, SCALE);
        u.home = Some(home);
        u
    }

    /// 在 `home` 上开主窗口。`home` 归调用方管，这里不删。
    pub fn open_at(home: PathBuf, t: theme::Theme, saved: Saved, scale: f32) -> Ui {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        WINDOW.with(|w| *w.borrow_mut() = Some(window.clone()));
        crate::NATIVE_STANDIN.set(true);
        // 同一个线程第二次开时平台已经在了，照用。
        let _ = slint::platform::set_platform(Box::new(Offscreen));
        let (w, h) = saved.window;
        let ui = crate::build(home.clone(), t, saved).unwrap();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        window.set_size(PhysicalSize::new((w * scale) as u32, (h * scale) as u32));
        ui.show().unwrap();
        let u = Ui { window, ui, home: None };
        u.pump();
        u
    }

    /// 把离屏时钟拨到 `t`（不往回拨）。
    pub fn set_now(&self, t: Duration) {
        if t > NOW.get() {
            NOW.set(t);
        }
    }

    /// 让推迟到下一轮的事做完、界面排好。
    pub fn pump(&self) {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    }

    /// 把时间往前拨（定时器、动画）。
    pub fn advance(&self, d: Duration) {
        NOW.set(NOW.get() + d);
        self.pump();
    }

    pub fn shot(&self) -> Shot {
        self.pump();
        let img = self.ui.window().take_snapshot().expect("take_snapshot");
        Shot {
            rgba: img.as_bytes().to_vec(),
            w: img.width() as usize,
            h: img.height() as usize,
        }
    }

    pub fn app<R>(&self, f: impl FnOnce(&mut crate::App) -> R) -> R {
        let r = with_app(f).expect("App 正借着");
        self.pump();
        r
    }

    pub fn gallery(&self, pane: u64, which: i32) {
        assert!(self.app(|a| a.set_gallery(pane, which)));
    }

    // ---- 找元件 ----

    pub fn all(&self, label: &str) -> Vec<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label).collect()
    }

    pub fn find(&self, label: &str) -> ElementHandle {
        let v = self.all(label);
        assert_eq!(v.len(), 1, "accessible-label「{label}」找到 {} 个", v.len());
        v.into_iter().next().unwrap()
    }

    pub fn rect(e: &ElementHandle) -> Rect {
        let p = e.absolute_position();
        let s = e.size();
        Rect {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        }
    }

    pub fn rect_of(&self, label: &str) -> Rect {
        Ui::rect(&self.find(label))
    }

    /// 某个类型的元件（组件名），按在树里的先后。
    pub fn of_type(&self, name: &str) -> Vec<ElementHandle> {
        i_slint_backend_testing::ElementQuery::from_root(&self.ui)
            .match_descendants()
            .match_type_name(name)
            .find_all()
    }

    // ---- 鼠标和键盘 ----

    pub fn move_to(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
        self.pump();
    }

    pub fn press(&self, x: f32, y: f32) {
        self.move_to(x, y);
        self.window.dispatch_event(WindowEvent::PointerPressed {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
        self.pump();
    }

    pub fn release(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
        self.pump();
    }

    pub fn click(&self, x: f32, y: f32) {
        self.press(x, y);
        self.release(x, y);
    }

    pub fn key(&self, k: impl Into<slint::SharedString>) {
        let t: slint::SharedString = k.into();
        self.window.dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
        self.window.dispatch_event(WindowEvent::KeyReleased { text: t });
        self.pump();
    }

    pub fn tab(&self) {
        self.key(Key::Tab);
    }

    pub fn typing(&self, s: &str) {
        for c in s.chars() {
            self.key(c.to_string());
        }
    }

    pub fn scroll(&self, x: f32, y: f32, dy: f32) {
        self.window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x: 0.0,
            delta_y: dy,
        });
        self.pump();
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        // 先放掉 App（它拿着界面和定时器），再删临时的 FINYARD_HOME。
        crate::APP.with(|a| a.borrow_mut().take());
        if let Some(h) = &self.home {
            let _ = std::fs::remove_dir_all(h);
        }
    }
}
