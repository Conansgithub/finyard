//! finyard 主程序：界面这一层。
//!
//! 用法：`finyard [--no-builtin]`
//! 测试入口：`FINYARD_HOME`、`FINYARD_TEST_SCREEN=<屏幕名>`、`FINYARD_CONTROL=1`、`FINYARD_TRACE=1`。

mod bridge;
mod control;
mod layout;
mod macos;
mod notice;
mod picker;
mod plugui;
mod png;
mod uirules;
#[cfg(test)]
mod uitest;
mod wire;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use finyard_core::plugins::{self, Action, Plugins};
use finyard_core::theme::{self, Theme as CoreTheme};
use finyard_core::{home, lock, log::log};
use layout::{Node, Rect, Saved};
use slint::{ComponentHandle, Model, VecModel};

slint::slint! {
    export { MainWindow, Theme, PaneGeom, PaneChrome, PaneSlot, DividerData, LogLine, PickItem, Status, ConfirmData, NoticeData } from "ui/main.slint";
}

pub struct App {
    pub ui: MainWindow,
    pub root: PathBuf,
    pub tree: Node,
    pub focused: u64,
    pub next_pane: u64,
    /// 窗口的逻辑大小。
    pub window: (f32, f32),
    pub theme: CoreTheme,
    /// 分区里放的插件：分区编号 → 插件 id（E2，存进 layout.json）。
    pub panes: BTreeMap<u64, String>,
    /// 正在选「换插件」的分区。
    pub picking: BTreeSet<u64>,
    /// 核心（任务 12）。离屏测试里有的不接核心。
    pub core: Option<wire::Core>,
    /// 放着样张的分区（F1 的 gallery 命令）：分区编号 → 1 或 2。不存进 layout.json。
    pub gallery: std::collections::HashMap<u64, i32>,
    /// 只放界面、不起进程的分区：分区编号 → 视图。只由测试命令 `load-ui` 放进来（任务 8）。
    pub views: std::collections::HashMap<u64, View>,
    choices: Rc<VecModel<PickItem>>,
    geoms: Rc<VecModel<PaneGeom>>,
    chromes: Rc<VecModel<PaneChrome>>,
    slots: Rc<VecModel<PaneSlot>>,
    /// `slots` 每一行是哪个分区，和 `slots` 同步增删。
    slot_ids: Vec<u64>,
    dividers: Rc<VecModel<DividerData>>,
    save_timer: slint::Timer,
    /// 存排法的后台线程：界面线程不等磁盘
    pub saver: Saver,
    /// 通知条（E5）：排着的和显示着的，先来的在前；显示前 3 条
    pub notes: notice::Notes,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// 借用 App 做一件事。正借着时（重入）返回 `None`，调用方要么推迟一轮再来，要么放弃。
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

type Deferred = Box<dyn FnOnce(&mut App)>;

thread_local! {
    /// 样张 2 的回调记下来的事，给离屏测试数。
    pub static GALLERY_EVENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    static QUEUE: RefCell<std::collections::VecDeque<Deferred>> = RefCell::default();
    static QUEUE_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 推迟到下一轮事件循环：Slint 的回调可能在派发事件或排版途中被调来，这时不能借 App、改模型。
/// 按排进来的先后执行。不直接用零延迟定时器：同一时刻到点的几个 Slint 定时器是后排的先跑，
/// 拖分隔线时会先应用最后一个位置、再被前面的位置盖掉。
pub fn later(f: impl FnOnce(&mut App) + 'static) {
    QUEUE.with(|q| q.borrow_mut().push_back(Box::new(f)));
    if !QUEUE_ARMED.replace(true) {
        slint::Timer::single_shot(Duration::ZERO, || {
            QUEUE_ARMED.set(false);
            // 执行途中新排进来的也在这一轮按顺序做完。
            while let Some(f) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
                with_app(f);
            }
        });
    }
}

pub fn trace_on() -> bool {
    std::env::var("FINYARD_TRACE").is_ok_and(|v| v == "1")
}

/// 测试输出：一行一条，写到标准输出。
pub fn out(line: &str) {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

fn main() {
    let mut no_builtin = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--no-builtin" => no_builtin = true,
            _ => {
                eprintln!("用法：finyard [--no-builtin]");
                std::process::exit(64);
            }
        }
    }
    let root = home::root();
    // A3：拿锁之前什么都不读、不写。
    let _lock = match lock::acquire(&root) {
        Ok(Some(f)) => f,
        Ok(None) => {
            eprintln!("已经有一个 finyard 在用 {}", root.display());
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("打不开 {}：{e}", root.join("finyard.lock").display());
            std::process::exit(1);
        }
    };
    finyard_core::log::init(&root);
    // 界面线程记日志只排队，不等磁盘（审查 r3-v1-3）；退出前等排着的写完
    finyard_core::log::nowait_on_this_thread();
    log(&format!("启动，pid {}，根目录 {}", std::process::id(), root.display()));
    let r = run(root, no_builtin);
    match &r {
        Ok(()) => log("正常退出"),
        Err(e) => log(&format!("退出：{e}")),
    }
    finyard_core::log::flush(Duration::from_secs(1));
    if let Err(e) = r {
        eprintln!("finyard：{e}");
        std::process::exit(1);
    }
}

/// 内置插件目录：主程序旁边的 `plugins/`；装成 .app 后在 `Contents/Resources/plugins/`。
fn builtin_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?;
    [dir.join("plugins"), dir.join("../Resources/plugins")].into_iter().find(|d| d.is_dir())
}

fn run(root: PathBuf, no_builtin: bool) -> Result<(), Box<dyn std::error::Error>> {
    let builtin = if no_builtin {
        None
    } else {
        let d = builtin_dir();
        if d.is_none() {
            log("主程序旁边没有 plugins/，不加载内置插件");
        }
        d
    };
    let exe_dir = std::env::current_exe()?.canonicalize()?.parent().map(Path::to_path_buf).unwrap_or_default();
    // 设置、主题、启用记录都由核心读写；界面只照核心交来的主题画（E4）
    let builtin_used = builtin.clone();
    let (plugs, events) = Plugins::start(plugins::Config {
        root: root.clone(),
        watcher: exe_dir.join("finyard-watcher"),
        builtin,
        ui_gate: true,
        // 测试入口才记 call 的次数（F1）
        count_calls: std::env::var("FINYARD_CONTROL").is_ok_and(|v| v == "1"),
    })?;
    let theme = plugs.theme().clone();
    let saved = load_layout(&root, default_layout(builtin_used.as_deref()));

    let test_screen = test_screen_from(std::env::var("FINYARD_TEST_SCREEN").ok());
    if test_screen.is_some() {
        macos::disable_app_nap();
    }
    select_backend(test_screen)?;

    let ui = build(root, theme, saved)?;
    // 点窗口的关闭按钮就是正常退出（存排法、收插件）。不接的话窗口只是藏起来，主程序、插件、claude 都还在，
    // 再开一个会说「已经有一个 finyard 在用」（真窗口里走出来的）
    ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    with_app(|a| a.attach_core(plugs, events));

    let _tick = trace_on().then(|| {
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, Duration::from_millis(16), || {
            out(&format!("TICK {:.1}", finyard_core::procinfo::mono_ms()))
        });
        t
    });
    if std::env::var("FINYARD_CONTROL").is_ok_and(|v| v == "1") {
        control::start();
    }
    ui.show()?;
    slint::run_event_loop_until_quit()?;
    with_app(|app| app.save_now());
    if with_app(|app| app.saver.flush(Duration::from_secs(3))) != Some(true) {
        log("3 秒内排法没存完");
    }
    // 正常退出：让核心收掉全部插件（D5）
    if let Some(mut core) = with_app(|a| a.core.take()).flatten()
        && !core.shutdown_blocking(Duration::from_secs(5))
    {
        log("5 秒内没等到核心说插件都收完了");
    }
    Ok(())
}

/// 建主窗口和 App，放进 APP。真窗口和离屏的测试窗口都走这里。
pub fn build(root: PathBuf, theme: CoreTheme, saved: Saved) -> Result<MainWindow, slint::PlatformError> {
    let ui = MainWindow::new()?;
    let geoms = Rc::new(VecModel::<PaneGeom>::default());
    let chromes = Rc::new(VecModel::<PaneChrome>::default());
    let slots = Rc::new(VecModel::<PaneSlot>::default());
    let dividers = Rc::new(VecModel::<DividerData>::default());
    ui.set_geoms(geoms.clone().into());
    ui.set_chromes(chromes.clone().into());
    ui.set_slots(slots.clone().into());
    ui.set_dividers(dividers.clone().into());
    let choices = Rc::new(VecModel::<PickItem>::default());
    ui.set_choices(choices.clone().into());
    ui.window().set_size(slint::LogicalSize::new(saved.window.0, saved.window.1));
    ui.on_act(|id, name| later(move |app| app.act(id as u64, &name)));
    ui.on_drag(|i, pos| later(move |app| app.drag(i as usize, pos)));
    ui.on_drag_done(|| later(|app| app.changed()));
    ui.on_confirm_answer(|key, button, had_focus| later(move |app| app.confirm_answer(key, button, had_focus)));
    ui.on_notice_close(|key| later(move |app| app.notice_close(key)));
    // 样张 2 里真的控件的回调：测试命令下打一行，离屏测试按它数次数。
    ui.on_gallery_event(|s| {
        GALLERY_EVENTS.with(|e| e.borrow_mut().push(s.to_string()));
        out(&format!("GALLERY {s}"));
    });
    ui.on_resized(|w, h| {
        later(move |app| {
            app.window = (w, h);
            app.relayout();
            app.changed();
        })
    });

    let next_pane = saved.tree.leaves().iter().max().map_or(0, |m| m + 1);
    let app = App {
        ui: ui.clone_strong(),
        root,
        window: saved.window,
        tree: saved.tree,
        focused: saved.focused,
        next_pane,
        theme,
        panes: saved.panes,
        picking: BTreeSet::new(),
        core: None,
        gallery: Default::default(),
        views: Default::default(),
        choices,
        geoms,
        chromes,
        slots,
        slot_ids: vec![],
        dividers,
        save_timer: slint::Timer::default(),
        saver: Saver::start(),
        notes: notice::Notes::new(&ui),
    };
    APP.with(|a| *a.borrow_mut() = Some(app));
    with_app(|app| {
        app.apply_theme();
        app.relayout();
        // layout.json 坏了（E2）：读排法在建窗口之前，到这里才有地方说
        if let Some(text) = LAYOUT_BAD.take() {
            app.notice("finyard", notice::Level::Error, &text);
        }
    });
    Ok(ui)
}

/// 测试用：存排法的线程每次写之前先睡这么多毫秒（装成磁盘慢）。
#[cfg(test)]
pub static SAVE_SLOW_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

enum SaveMsg {
    Write(PathBuf, Vec<u8>),
    Flush(std::sync::mpsc::Sender<()>),
}

/// 存排法的后台线程（q5 第 5 条）：写临时文件、落盘（`sync_all`）、改名可能要等磁盘几百毫秒，不放在界面线程上。
/// 界面线程只生成要写的字节交过来；这边按先后写，排着好几份时只写最后一份（最后一份一定写进去）。
pub struct Saver {
    tx: std::sync::mpsc::Sender<SaveMsg>,
}

impl Saver {
    fn start() -> Saver {
        let (tx, rx) = std::sync::mpsc::channel::<SaveMsg>();
        let run = move || {
            while let Ok(m) = rx.recv() {
                let (mut last, mut acks) = (None, vec![]);
                for m in std::iter::once(m).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                    match m {
                        SaveMsg::Write(p, b) => last = Some((p, b)),
                        SaveMsg::Flush(t) => acks.push(t),
                    }
                }
                if let Some((p, b)) = last {
                    #[cfg(test)]
                    std::thread::sleep(Duration::from_millis(SAVE_SLOW_MS.load(std::sync::atomic::Ordering::Relaxed)));
                    if let Err(e) = home::write_atomic(&p, &b) {
                        log(&format!("存 {} 失败：{e}", p.display()));
                    }
                }
                for t in acks {
                    let _ = t.send(());
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name("finyard-save".into()).spawn(run) {
            log(&format!("存排法的线程起不来，这次运行不存排法：{e}"));
        }
        Saver { tx }
    }

    fn save(&self, path: PathBuf, bytes: Vec<u8>) {
        let _ = self.tx.send(SaveMsg::Write(path, bytes));
    }

    /// 等之前交过来的都写完，最多等 `timeout`。写完了返回 true。
    pub fn flush(&self, timeout: Duration) -> bool {
        let (t, r) = std::sync::mpsc::channel();
        self.tx.send(SaveMsg::Flush(t)).is_ok() && r.recv_timeout(timeout).is_ok()
    }
}

thread_local! {
    /// 读排法时发现 layout.json 坏了：要弹的那条通知的正文。建好窗口后弹（E2）。
    static LAYOUT_BAD: RefCell<Option<String>> = const { RefCell::new(None) };
    /// layout.json 读不出来、也没能改名：这次运行不存排法，不然就把原文件盖掉了。
    static LAYOUT_STUCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 插件管理的 `id`（E10）。
pub const MANAGER: &str = "finyard.manager";

/// 默认排法（E2）：一块分区，放插件管理。`--no-builtin`、内置插件里找不到插件管理：一块空分区。
pub fn default_layout(builtin: Option<&Path>) -> Saved {
    let mut s = Saved::default();
    let has = builtin.and_then(|b| std::fs::read_dir(b).ok()).is_some_and(|rd| {
        rd.flatten()
            .any(|e| finyard_core::manifest::read(&e.path()).is_ok_and(|m| m.is_some_and(|m| m.id == MANAGER)))
    });
    if has {
        s.panes.insert(0, MANAGER.to_string());
    }
    s
}

/// 读排法。没有 `layout.json`（第一次打开）、读不出来、坏了，都用 `default`（E2）。
/// 读不出来、坏了：原文件改名留底，弹通知；改名也失败：这次运行不存排法（和 settings.json 用同一个函数）。
pub fn load_layout(root: &Path, default: Saved) -> Saved {
    let path = root.join("layout.json");
    let r = home::load_or_set_aside(&path, Saved::from_slice);
    LAYOUT_STUCK.set(matches!(r, Err(home::SetAside::Stuck(_))));
    match r {
        Ok(Some(s)) => s,
        Ok(None) => default,
        Err(home::SetAside::Moved(bad)) => {
            LAYOUT_BAD.set(Some(format!("排法文件 layout.json 读不出来，原文件改名为 {}。这次用默认排法。", bad.display())));
            default
        }
        Err(home::SetAside::Stuck(why)) => {
            LAYOUT_BAD.set(Some(format!(
                "排法文件 {} 读不出来，也没能改名留底（{why}）。这次用默认排法，这次运行不存排法。",
                path.display()
            )));
            default
        }
    }
}

impl App {
    pub fn gap(&self) -> f32 {
        self.theme.number("divider-width")
    }

    /// 分区区域：窗口四周各留一条缝宽的桌面（E1）。
    pub fn area(&self) -> Rect {
        let g = self.gap();
        Rect {
            x: g,
            y: g,
            w: (self.window.0 - 2.0 * g).max(0.0),
            h: (self.window.1 - 2.0 * g).max(0.0),
        }
    }

    pub fn arrange(&self) -> (Vec<(u64, Rect)>, Vec<layout::Divider>) {
        self.tree.arrange(self.area(), self.gap())
    }

    /// 把分区树排出来交给界面。行数没变时逐行原地改，只改变了的行。
    pub fn relayout(&mut self) {
        // 分区上「启用」弹的确认框：分区关了、换了插件、插件已经启用了（别处点的），就撤掉（E10「确认框被撤了：什么都不做」）。
        // 文件夹被换掉的那一下列表里会短暂没有它：不撤，留着让答「启用」时由核心核对是不是同一份（任务 18）
        if let Some(c) = self.core.as_mut() {
            let panes = &self.panes;
            let states: Vec<(u64, bool)> = c
                .asks
                .iter()
                .map(|(p, a)| {
                    let enabled = matches!(c.state(&a.id), "starting" | "running" | "unresponsive" | "error" | "enabled");
                    (*p, panes.get(p) == Some(&a.id) && !enabled)
                })
                .collect();
            for (p, keep) in states {
                if !keep {
                    c.asks.remove(&p);
                }
            }
        }
        let (panes, dividers) = self.arrange();
        let geoms: Vec<PaneGeom> = panes
            .iter()
            .map(|(id, r)| PaneGeom {
                id: *id as i32,
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            })
            .collect();
        let chromes: Vec<PaneChrome> = panes.iter().map(|(id, r)| self.chrome(*id, r)).collect();
        sync(&self.chromes, chromes);
        sync(&self.geoms, geoms);
        let ids: Vec<u64> = panes.iter().map(|(id, _)| *id).collect();
        self.sync_slots(&ids);
        let d = dividers
            .iter()
            .map(|d| DividerData {
                x: d.rect.x,
                y: d.rect.y,
                w: d.rect.w,
                h: d.rect.h,
                lr: d.lr,
            })
            .collect();
        sync(&self.dividers, d);
        let choices = self.core.as_ref().map(|c| c.choices()).unwrap_or_default();
        sync(
            &self.choices,
            choices
                .into_iter()
                .map(|(id, name)| PickItem {
                    name: if name.is_empty() { id.clone() } else { name }.into(),
                    id: id.into(),
                })
                .collect(),
        );
        self.note_resizes();
    }

    /// 分区内容现在按哪种显示（`PaneChrome.ui`）。
    pub fn pane_ui(&self, pane: u64) -> i32 {
        self.arrange().0.iter().find(|p| p.0 == pane).map_or(0, |(id, r)| self.chrome(*id, r).ui)
    }

    pub fn chrome(&self, id: u64, r: &Rect) -> PaneChrome {
        let picking = self.picking.contains(&id);
        if let Some(pid) = self.panes.get(&id) {
            return PaneChrome {
                focused: id == self.focused,
                picking,
                ..self.plugin_chrome(id, pid, r)
            };
        }
        let (title, ui, note) = match (self.views.get(&id), self.gallery.get(&id)) {
            (Some(v), _) => match &v.def {
                None => (
                    v.title.clone(),
                    2,
                    v.errors.iter().take(plugui::SHOWN_ERRORS).cloned().collect::<Vec<_>>().join("\n"),
                ),
                Some(_) if r.w < v.min.0 || r.h < v.min.1 => (
                    v.title.clone(),
                    3,
                    format!("这块 {}×{}，插件要至少 {}×{}。把它拉大一点。", r.w, r.h, v.min.0, v.min.1),
                ),
                Some(_) => (v.title.clone(), 1, String::new()),
            },
            (None, Some(1)) => ("元件".into(), 0, String::new()),
            (None, Some(2)) => ("样张 2".into(), 0, String::new()),
            (None, Some(_)) => ("输入框".into(), 0, String::new()),
            (None, None) => ("空分区".into(), 0, String::new()),
        };
        PaneChrome {
            title: title.into(),
            focused: id == self.focused,
            gallery: self.gallery.get(&id).copied().unwrap_or(0),
            ui,
            note: note.into(),
            picking,
            bad: ui == 2,
            head: if ui == 2 { "界面文件有错".into() } else { Default::default() },
            primary: if ui == 2 { "重新加载".into() } else { Default::default() },
            ..Default::default()
        }
    }

    /// 放着插件的分区：内容按插件的状态显示（E1），标题栏是插件名、状态记号和「从几点起」（E3）。
    fn plugin_chrome(&self, pane: u64, pid: &str, r: &Rect) -> PaneChrome {
        let core = self.core.as_ref();
        let rec = core.and_then(|c| c.rec(pid));
        let field = |k: &str| rec.and_then(|r| r[k].as_str()).unwrap_or("").to_string();
        let name = Some(field("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| pid.to_string());
        let state = field("state");
        let reason = field("reason");
        let since = rec
            .and_then(|r| r["state_since_unix_ms"].as_u64())
            .map(|t| format!("{} 起", finyard_core::procinfo::local_since(t, wire::unix_ms())))
            .unwrap_or_default();
        let mark = match state.as_str() {
            "running" => Status::Run,
            "starting" => Status::Start,
            "stopped" => Status::Stopped,
            "discovered" => Status::Ask,
            "unresponsive" => Status::Hang,
            "error" => Status::Error,
            _ => Status::Unusable,
        };
        let ui = core.and_then(|c| c.uis.get(pid));
        let open = core.is_some_and(|c| c.open.contains_key(&pane));
        let min = ui.map_or((0.0, 0.0), |u| u.min);
        let s = |a: &str| a.to_string();
        let (code, head, note, primary, bad) = match state.as_str() {
            "running" | "unresponsive" if open && (r.w < min.0 || r.h < min.1) => (
                3,
                s(""),
                format!("这块 {}×{}，插件要至少 {}×{}。把它拉大一点。", r.w, r.h, min.0, min.1),
                s(""),
                false,
            ),
            "unresponsive" if open => (5, s("没响应"), s("插件 3 秒没有回应，可能在忙。"), s("重启"), false),
            "running" if open => (1, s(""), s(""), s(""), false),
            "running" | "unresponsive" | "starting" => (4, s("启动中"), s("插件正在起来。"), s(""), false),
            "stopped" => (6, s("已停"), s("这个插件停用了。"), s("启用"), false),
            "discovered" => (9, s("还没启用"), s("这个插件还没启用过。"), s("启用"), false),
            "error" if ui.is_some_and(|u| u.def.is_none() && !u.errors.is_empty()) => (
                2,
                s("界面文件有错"),
                ui.map(|u| u.errors.iter().take(plugui::SHOWN_ERRORS).cloned().collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default(),
                s("重新加载"),
                true,
            ),
            "error" => (7, s("出错"), reason, s("重启"), true),
            "gone" => (8, s("不在了"), s("这个插件的文件夹不在了。"), s(""), true),
            "manifest_error" => (9, s("清单有错"), reason, s(""), true),
            "duplicate" => (9, s("重名"), reason, s(""), true),
            "enabled" => (8, s("没有界面"), s("这个插件只有数据，没有界面。"), s(""), false),
            _ if core.is_none_or(|c| !c.scanned) => (4, s("启动中"), s("正在找这个插件。"), s(""), false),
            _ => (8, s("不在了"), format!("找不到 {pid}：它可能被删了，或者还没放进插件目录。"), s(""), true),
        };
        let cf = core
            .and_then(|c| {
                let plugin = c.open.get(&pane).and_then(|o| c.confirms.get(&o.view));
                plugin.map(|p| &p.data).or(c.asks.get(&pane).map(|a| &a.data))
            })
            .cloned()
            .unwrap_or_default();
        PaneChrome {
            title: name.into(),
            ui: code,
            note: note.into(),
            plugin: true,
            mark,
            since: since.into(),
            head: head.into(),
            primary: primary.into(),
            bad,
            cf,
            ..Default::default()
        }
    }

    /// 工厂那张列表只增删行，不整张换：整张换的话每个分区的插件界面都会重造。
    fn sync_slots(&mut self, ids: &[u64]) {
        let mut i = 0;
        while i < self.slot_ids.len() {
            if ids.contains(&self.slot_ids[i]) {
                i += 1;
            } else {
                self.slot_ids.remove(i);
                self.slots.remove(i);
            }
        }
        for (i, id) in ids.iter().enumerate() {
            if self.slot_ids.get(i) == Some(id) {
                continue;
            }
            if self.slot_ids.contains(id) {
                // 切、关不会改已有分区的先后。真改了只能整张重来，界面实例全部重造。
                log("分区的先后变了，插件界面全部重造");
                self.slot_ids = ids.to_vec();
                let rows: Vec<PaneSlot> = ids.iter().map(|id| self.slot(*id)).collect();
                self.slots.set_vec(rows);
                return;
            }
            self.slot_ids.insert(i, *id);
            self.slots.insert(i, self.slot(*id));
        }
    }

    fn slot(&self, id: u64) -> PaneSlot {
        if let Some(c) = &self.core
            && let Some(o) = c.open.get(&id)
            && let Some(def) = c.uis.get(&o.id).and_then(|u| u.def.clone())
        {
            return PaneSlot {
                factory: plugui::live_factory(def, o.live.clone()),
            };
        }
        let factory = match self.views.get(&id) {
            Some(View { def: Some(def), view, .. }) => plugui::factory(def.clone(), id, *view),
            _ => slint::ComponentFactory::default(),
        };
        PaneSlot { factory }
    }

    /// 视图新建、换界面、拿掉时才改工厂那一行。
    pub fn reset_slot(&mut self, id: u64) {
        if let Some(i) = self.slot_ids.iter().position(|x| *x == id) {
            self.slots.set_row_data(i, self.slot(id));
        }
    }

    /// 把一个文件夹里的界面文件查过、编好，放进分区（测试命令 `load-ui`）。不起进程。
    /// 编不过时分区显示错误，返回 `Err`。成功时返回编译用的毫秒数。
    pub fn load_ui(&mut self, id: u64, dir: &Path) -> Result<f64, Vec<String>> {
        if !self.tree.leaves().contains(&id) {
            return Err(vec![format!("没有分区 {id}")]);
        }
        let (title, file, min) = match finyard_core::manifest::ui_part(dir) {
            Ok(Some(m)) => (m.id, m.file, (m.min_width, m.min_height)),
            // 只有界面文件的文件夹：照 B1 的位置找，名字用文件夹名
            Ok(None) => (
                dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                "ui/main.slint".into(),
                (0.0, 0.0),
            ),
            Err(e) => return Err(vec![format!("plugin.toml：{e}")]),
        };
        let view = wire::next_view();
        self.gallery.remove(&id);
        self.panes.remove(&id);
        self.sync_views();
        self.views.insert(
            id,
            View {
                dir: dir.to_path_buf(),
                file,
                title,
                view,
                min,
                def: None,
                errors: vec![],
            },
        );
        self.reload(id)
    }

    /// 重新查、编分区里的界面文件（「重新加载」按钮）。视图编号不变。
    pub fn reload(&mut self, id: u64) -> Result<f64, Vec<String>> {
        let Some(v) = self.views.get_mut(&id) else {
            return Err(vec![format!("分区 {id} 里没有插件界面")]);
        };
        let out = match plugui::compile(&v.title, &v.dir, &v.file) {
            Ok(c) => {
                // 这一步没有插件进程，界面放进分区就算这个视图好了：等下一帧画完打 PRESENTED（F1）
                PRESENT.set(Some(v.view));
                v.def = Some(c.def);
                v.errors.clear();
                Ok(c.ms)
            }
            Err(e) => {
                log(&format!("分区 {id} 的界面文件有错：{}", e.join("；")));
                v.def = None;
                v.errors = e.clone();
                Err(e)
            }
        };
        self.reset_slot(id);
        self.relayout();
        request_frame(self.ui.window());
        out
    }

    pub fn split(&mut self, id: u64, lr: bool) -> bool {
        if !self.tree.can_split(self.area(), self.gap(), id, lr) {
            log(&format!("分区 {id} 太小，不能再切"));
            return false;
        }
        let new = self.next_pane;
        if !self.tree.split(id, new, lr) {
            return false;
        }
        self.next_pane += 1;
        self.relayout();
        self.changed();
        true
    }

    /// 关一块。最后一块关了变成一块新的空分区。
    pub fn close(&mut self, id: u64) -> bool {
        if !self.tree.leaves().contains(&id) {
            return false;
        }
        self.views.remove(&id);
        self.gallery.remove(&id);
        self.panes.remove(&id);
        self.picking.remove(&id);
        self.sync_views();
        match self.tree.remove(id) {
            Some(next) => {
                if self.focused == id {
                    self.focused = next;
                }
            }
            None => {
                self.tree = Node::Leaf(self.next_pane);
                self.focused = self.next_pane;
                self.next_pane += 1;
            }
        }
        self.relayout();
        self.changed();
        true
    }

    pub fn drag(&mut self, index: usize, pos: f32) {
        let (area, gap) = (self.area(), self.gap());
        // 放着插件的分区：清单里的最小尺寸和 160×100 取大的（E1）
        let mins: BTreeMap<u64, (f32, f32)> = self
            .panes
            .iter()
            .filter_map(|(p, id)| Some((*p, self.core.as_ref()?.uis.get(id)?.min)))
            .collect();
        let leaf = |p: u64| {
            let m = mins.get(&p).copied().unwrap_or((0.0, 0.0));
            (m.0.max(layout::MIN_W), m.1.max(layout::MIN_H))
        };
        if self.tree.drag(area, gap, index, pos, &leaf) {
            self.relayout();
        }
    }

    /// 窗口现在看不看得见：藏起来、最小化、尺寸是 0、整个被挡住时没有帧可画（D4 的「到位」这时不等 `PRESENTED`）。
    pub fn window_shown(&self) -> bool {
        shown(self.ui.window())
    }

    pub fn focus(&mut self, id: u64) {
        if id != self.focused && self.tree.leaves().contains(&id) {
            self.focused = id;
            self.relayout();
            self.changed();
        }
    }

    /// 选中跟随点击：(x, y) 是窗口里的逻辑像素，分区区域就是整个窗口。
    pub fn focus_at(&mut self, x: f32, y: f32) {
        let (panes, _) = self.arrange();
        if let Some((id, _)) = panes.iter().find(|(_, r)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h) {
            self.focus(*id);
        }
    }

    fn act(&mut self, id: u64, name: &str) {
        match name {
            "split-lr" => {
                self.split(id, true);
            }
            "split-tb" => {
                self.split(id, false);
            }
            "close" => {
                self.close(id);
            }
            "pick" => {
                if !self.picking.insert(id) {
                    self.picking.remove(&id);
                }
                self.relayout();
            }
            "unpick" => {
                self.picking.remove(&id);
                self.relayout();
            }
            "reload" => match self.panes.get(&id).cloned() {
                Some(pid) => self.reload_plugin(&pid),
                None => {
                    let _ = self.reload(id);
                }
            },
            // 分区说明下面的主要按钮：已停、还没启用 → 启用；出错、没响应 → 重启
            "primary" => {
                if let Some(pid) = self.panes.get(&id).cloned() {
                    let st = self.core.as_ref().map(|c| c.state(&pid).to_string()).unwrap_or_default();
                    match st.as_str() {
                        // 和插件管理里点启用走同一条路：要先问的先问（E10，任务 18）
                        "stopped" | "discovered" => self.enable_from_pane(id, &pid),
                        "error" | "unresponsive" => self.core_act(Action::Restart, &pid),
                        _ => {}
                    }
                }
            }
            _ => match name.strip_prefix("pick:") {
                Some(pid) => {
                    let _ = self.pick(id, pid);
                }
                None => log(&format!("不认识的分区动作：{name}")),
            },
        }
    }

    /// 把一个插件放进分区（E1）。原来的视图发 `view_close`；插件这一代在跑就开新视图。
    pub fn pick(&mut self, pane: u64, pid: &str) -> Result<(), String> {
        if !self.tree.leaves().contains(&pane) {
            return Err(format!("没有分区 {pane}"));
        }
        if !theme::valid_id(pid) {
            return Err(format!("id 不合规则：{pid}"));
        }
        self.gallery.remove(&pane);
        if self.views.remove(&pane).is_some() {
            self.reset_slot(pane);
        }
        self.picking.remove(&pane);
        self.panes.insert(pane, pid.to_string());
        self.sync_views();
        self.relayout();
        self.changed();
        Ok(())
    }

    /// 排法变了：1 秒后存，期间再变就重新计时（E2）。
    pub fn changed(&mut self) {
        self.save_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(1), || {
            with_app(|app| app.save_now());
        });
    }

    pub fn saved(&self) -> Saved {
        let s = self.ui.window().size().to_logical(self.ui.window().scale_factor());
        let window = if s.width >= 100.0 && s.height >= 100.0 {
            (s.width, s.height)
        } else {
            self.window
        };
        let leaves = self.tree.leaves();
        Saved {
            window,
            tree: self.tree.clone(),
            focused: self.focused,
            panes: self.panes.iter().filter(|(p, _)| leaves.contains(p)).map(|(p, id)| (*p, id.clone())).collect(),
        }
    }

    pub fn save_now(&mut self) {
        self.save_timer.stop();
        if LAYOUT_STUCK.get() {
            return;
        }
        let bytes = serde_json::to_vec_pretty(&self.saved().to_json()).unwrap_or_default();
        self.saver.save(self.root.join("layout.json"), bytes);
    }

    /// 照核心交来的主题画：主窗口和每个插件界面实例（E4）。写设置、通知插件是核心的事。
    pub fn use_theme(&mut self, t: CoreTheme) {
        self.theme = t;
        self.apply_theme();
        // 分隔线宽度也来自主题，要重排。
        self.relayout();
    }

    fn apply_theme(&self) {
        use theme::Value as V;
        let g = self.ui.global::<Theme>();
        // 插件的界面实例各有一份 Theme（E4）：记下整套值，设到每一个活着的实例上；以后新建的也先设它。
        plugui::theme_changed(
            self.theme
                .values
                .iter()
                .map(|(k, v)| {
                    let v = match v {
                        V::Color(c) => {
                            slint_interpreter::Value::Brush(slint::Brush::SolidColor(slint::Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, *c as u8)))
                        }
                        V::Number(n) => slint_interpreter::Value::Number(*n as f64),
                        V::Text(t) => slint_interpreter::Value::String(t.as_str().into()),
                        V::Bool(b) => slint_interpreter::Value::Bool(*b),
                    };
                    (k.to_string(), v)
                })
                .collect(),
        );
        for (key, v) in &self.theme.values {
            match v {
                V::Color(c) => match COLOR_KEYS.iter().find(|k| k.0 == *key) {
                    Some(k) => (k.1)(&g, slint::Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, *c as u8)),
                    None => log(&format!("主题项没有对应的界面属性：{key}")),
                },
                V::Number(n) => match NUMBER_KEYS.iter().find(|k| k.0 == *key) {
                    Some(k) => (k.1)(&g, *n),
                    None => log(&format!("主题项没有对应的界面属性：{key}")),
                },
                V::Text(t) if *key == "font-family" => g.set_font_family(t.as_str().into()),
                V::Text(t) if *key == "font-mono" => g.set_font_mono(t.as_str().into()),
                V::Bool(b) if *key == "dark" => g.set_dark(*b),
                _ => log(&format!("主题项没有对应的界面属性：{key}")),
            }
        }
        // 样张 1「颜色」那一块的色号：照色块的先后，取当前主题的值。
        const SWATCHES: [&str; 12] = [
            "desk",
            "sheet",
            "sheet-focus",
            "well",
            "card",
            "border",
            "text",
            "text-2",
            "text-3",
            "ink",
            "call",
            "alert",
        ];
        let hexes: Vec<slint::SharedString> = SWATCHES.iter().map(|k| format!("#{:06X}", self.theme.color(k).unwrap_or(0)).into()).collect();
        self.ui.set_swatch_hexes(Rc::new(VecModel::from(hexes)).into());
    }

    /// 从主窗口的 `Theme` 读回颜色和尺寸，给测试核对用：`desk=#e2ded4 … unit=4 …`。
    pub fn theme_readback(&self) -> String {
        let g = self.ui.global::<Theme>();
        let hex = |c: slint::Color| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue());
        COLOR_KEYS
            .iter()
            .map(|k| format!("{}={}", k.0, hex((k.2)(&g))))
            .chain(NUMBER_KEYS.iter().map(|k| format!("{}={}", k.0, (k.2)(&g))))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// 测试用：把一个分区换成样张 1 或 2（3 只放一个输入框，只给离屏测试用），0 是换回空分区。
    pub fn set_gallery(&mut self, id: u64, which: i32) -> bool {
        if !self.tree.leaves().contains(&id) || !(0..=3).contains(&which) {
            return false;
        }
        if which == 2 && self.ui.get_log().row_count() == 0 {
            let lines = [
                ("10:40:57", "启动，第 7 代"),
                ("10:40:58", "握手完成"),
                ("10:41:02", "每秒 240 条，超过上限 200"),
                ("10:41:02", "结束，第 7 代：发得太多"),
                ("10:41:02", "60 秒内第 3 次，不再重启"),
            ]
            .map(|(t, s)| LogLine {
                time: t.into(),
                text: s.into(),
            });
            self.ui.set_log(Rc::new(VecModel::from(lines.to_vec())).into());
        }
        if self.views.remove(&id).is_some() {
            self.reset_slot(id);
        }
        if which == 0 {
            self.gallery.remove(&id);
        } else {
            self.gallery.insert(id, which);
        }
        self.relayout();
        true
    }
}

/// 分区里的插件界面。
pub struct View {
    pub dir: PathBuf,
    /// 界面文件，相对 `dir`。
    pub file: String,
    pub title: String,
    pub view: u64,
    /// 清单里的最小尺寸。
    pub min: (f32, f32),
    /// 编好的界面；编不过时是 `None`，错误在 `errors`。
    pub def: Option<slint_interpreter::ComponentDefinition>,
    pub errors: Vec<String>,
}

/// 主题的键和主窗口 `Theme` 上的属性一一对应（E4）。
type ColorKey = (&'static str, fn(&Theme<'_>, slint::Color), fn(&Theme<'_>) -> slint::Color);
type NumberKey = (&'static str, fn(&Theme<'_>, f32), fn(&Theme<'_>) -> f32);

macro_rules! keys {
    ($($k:literal $set:ident $get:ident),* $(,)?) => {
        &[$(($k, |g, v| g.$set(v), |g| g.$get())),*]
    };
}

const COLOR_KEYS: &[ColorKey] = keys!(
    "desk" set_desk get_desk, "sheet" set_sheet get_sheet, "sheet-focus" set_sheet_focus get_sheet_focus,
    "well" set_well get_well, "card" set_card get_card, "edge" set_edge get_edge,
    "border" set_border get_border, "border-strong" set_border_strong get_border_strong,
    "text" set_text get_text, "text-2" set_text_2 get_text_2, "text-3" set_text_3 get_text_3,
    "ink" set_ink get_ink, "on-ink" set_on_ink get_on_ink, "on-ink-2" set_on_ink_2 get_on_ink_2,
    "ink-line" set_ink_line get_ink_line, "ink-hover" set_ink_hover get_ink_hover, "ink-press" set_ink_press get_ink_press,
    "call" set_call get_call, "on-call" set_on_call get_on_call, "call-on-ink" set_call_on_ink get_call_on_ink,
    "call-hover" set_call_hover get_call_hover, "call-press" set_call_press get_call_press,
    "alert" set_alert get_alert, "on-alert" set_on_alert get_on_alert, "alert-on-ink" set_alert_on_ink get_alert_on_ink,
    "alert-hover" set_alert_hover get_alert_hover, "alert-press" set_alert_press get_alert_press,
);

const NUMBER_KEYS: &[NumberKey] = keys!(
    "font-small" set_font_small get_font_small, "line-small" set_line_small get_line_small,
    "font-size" set_font_size get_font_size, "line-size" set_line_size get_line_size,
    "font-read" set_font_read get_font_read, "line-read" set_line_read get_line_read,
    "font-strong" set_font_strong get_font_strong, "line-strong" set_line_strong get_line_strong,
    "font-title" set_font_title get_font_title, "line-title" set_line_title get_line_title,
    "font-big" set_font_big get_font_big, "line-big" set_line_big get_line_big,
    "font-line-base" set_font_line_base get_font_line_base,
    "unit" set_unit get_unit, "line-width" set_line_width get_line_width, "edge-width" set_edge_width get_edge_width,
    "radius-ctl" set_radius_ctl get_radius_ctl, "radius-card" set_radius_card get_radius_card,
    "radius-sheet" set_radius_sheet get_radius_sheet, "title-bar-height" set_title_bar_height get_title_bar_height,
    "divider-width" set_divider_width get_divider_width, "row-height" set_row_height get_row_height,
    "row-height-small" set_row_height_small get_row_height_small, "control-height" set_control_height get_control_height,
    "field-height" set_field_height get_field_height,
);

/// 让模型等于 `rows`：同样长时只改变了的行，免得 Slint 重造行元素。
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, r) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&r) {
            model.set_row_data(i, r);
        }
    }
}

// ---- winit：窗口放到指定屏幕、不抢焦点；选中跟随点击 ----

struct WinitHook {
    /// 还没挪过的话，要挪到的屏幕名。
    screen: Option<String>,
    /// 还没排到最前面过（任务 16）。只有测试入口才是 true。
    front: bool,
}

impl WinitHook {
    /// 正式启动（`test_screen` 是 `None`）不挪窗口、不往前排；只有测试入口两样都做。
    fn new(test_screen: Option<String>) -> WinitHook {
        WinitHook {
            front: test_screen.is_some(),
            screen: test_screen,
        }
    }
}

/// `FINYARD_TEST_SCREEN` 的值：没设或是空的都算不是测试入口。
fn test_screen_from(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

impl slint::winit_030::CustomApplicationHandler for WinitHook {
    fn window_event(
        &mut self,
        _: &slint::winit_030::winit::event_loop::ActiveEventLoop,
        _: slint::winit_030::winit::window::WindowId,
        window: Option<&slint::winit_030::winit::window::Window>,
        _: Option<&slint::Window>,
        event: &slint::winit_030::winit::event::WindowEvent,
    ) -> slint::winit_030::EventResult {
        if let Some(window) = window {
            pointer_event(event, window.scale_factor());
            match event {
                slint::winit_030::winit::event::WindowEvent::RedrawRequested => redraw_requested(window),
                slint::winit_030::winit::event::WindowEvent::Occluded(o) => {
                    OCCLUDED.set(*o);
                    // 检查程序靠这一行知道窗口被整个挡住了，量的数作废（任务 16）
                    if trace_on() {
                        out(&format!("OCCLUDED {:.1} {o}", finyard_core::procinfo::mono_ms()));
                    }
                    // 露出来时 Slint 直接画、不经过这里（见 `request_frame`）：向 winit 要一帧，等着的 PRESENTED、到位才走得下去
                    if !*o {
                        window.request_redraw();
                    }
                }
                _ => {}
            }
            // 测试窗口开出来以后排到别的窗口前面，但不把 finyard 变成当前程序，键盘焦点留在别人那里（任务 16）
            if self.front && window.is_visible() == Some(true) {
                self.front = false;
                macos::order_front_regardless(window);
            }
            if let Some(name) = self.screen.take() {
                match macos::screen_top_left(&name) {
                    Some((x, y)) => window.set_outer_position(slint::winit_030::winit::dpi::LogicalPosition::new(x + 60.0, y + 60.0)),
                    None => log(&format!("没有名字含 {name} 的屏幕，窗口留在默认位置")),
                }
            }
        }
        slint::winit_030::EventResult::Propagate
    }
}

/// 要等一帧画完（`PRESENTED`、D4 的到位）时用它要重画，不直接用 `request_redraw`。
/// macOS 14 起 Slint 1.18 的重画由 CADisplayLink 直接画，不经过 winit 的 `RedrawRequested`，
/// 下面的 `redraw_requested` 看不到那些帧（任务 16 后一半在真窗口上查到的）。
/// 所以再直接向 winit 要一帧：winit 交来 `RedrawRequested`，Slint 照常画，打点数得到这一帧。
/// 窗口看不见时不要帧（R1-5）：到位照 D4 走 `arrive_unseen`，不等 `PRESENTED`。
pub fn request_frame(window: &slint::Window) {
    if !shown(window) {
        return;
    }
    window.request_redraw();
    native_redraw(window);
}

/// 直接向 winit 要一帧（见上）。离屏没有 winit 窗口：测试装了替身（`NATIVE_STANDIN`）就算要过。
/// `FRAME_ASKS` 只在这里加（C1）：离屏守护数的是走到原生请求这一步的次数，不是 `request_frame` 被调了几次。
fn native_redraw(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    if window.with_winit_window(|w| w.request_redraw()).is_some() || NATIVE_STANDIN.get() {
        FRAME_ASKS.set(FRAME_ASKS.get() + 1);
    }
}

/// 窗口现在看不看得见：藏起来、最小化、尺寸是 0、整个被挡住时没有帧可画（D4 的「到位」这时不等 `PRESENTED`）。
fn shown(w: &slint::Window) -> bool {
    let s = w.size();
    w.is_visible() && !w.is_minimized() && s.width > 0 && s.height > 0 && !OCCLUDED.get()
}

thread_local! {
    /// 向 winit 要过几次帧（离屏是替身）：离屏检查靠它看要等帧的地方走的是这条路。
    pub static FRAME_ASKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 离屏测试装的替身：没有 winit 窗口时，原生请求那一步也算要过一帧（C1）。正式运行一直是 false。
    pub static NATIVE_STANDIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 等着打 `PRESENTED` 的视图（0 是测试命令 `present on` 武装的，不对应视图）。打过一次就清掉。
    pub static PRESENT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// 窗口整个被挡住了（winit 的 Occluded）：系统不让画，等不到 `PRESENTED`。
    pub static OCCLUDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 测试命令 `slowdraw`：下一次绘制前故意等这么多毫秒（E8 最后一行）。
    pub static SLOW_DRAW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// F1 的 `PRESENTED`：winit 交来 RedrawRequested 时排一个闭包，Slint 处理完这次重画后闭包才跑，跑时打点。
/// 软件渲染器没有「画完了」的通知，这是能量到的最近的点。窗口隐藏、尺寸是 0、最小化时这一帧不算画了，不打。
/// 只放界面的视图（load-ui）照旧由放进分区武装；接着插件进程的视图走 `App::frame_done`。
fn redraw_requested(window: &slint::winit_030::winit::window::Window) {
    let slow = SLOW_DRAW.replace(0);
    if slow > 0 {
        std::thread::sleep(Duration::from_millis(slow));
    }
    let frame = wire::frame_started();
    let size = window.inner_size();
    let drawn = window.is_visible() != Some(false) && window.is_minimized() != Some(true) && size.width > 0 && size.height > 0;
    let _ = slint::invoke_from_event_loop(move || {
        // 接着插件进程的视图：VIEW_READY 之后画完的第一帧打 PRESENTED，再看到位了没有（D4）
        if drawn {
            with_app(|a| a.frame_done(frame));
        }
        if !trace_on() {
            return;
        }
        let Some(view) = PRESENT.get() else { return };
        let alive = view == 0 || with_app(|a| a.views.values().any(|v| v.view == view && v.def.is_some())).unwrap_or(false);
        if drawn && alive {
            PRESENT.set(None);
            out(&format!("PRESENTED {:.1} view={view}", finyard_core::procinfo::mono_ms()));
        }
    });
}

thread_local! {
    /// 最近一次 CursorMoved 的位置（物理像素）。
    static CURSOR: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
}

/// 选中跟随点击（原型 4 报告 11.1）：左键按下时记下落点，推迟一轮再改选中，事件照常交给 Slint。
/// winit 处理器和测试命令 `clickxy` 都走这里。
pub fn pointer_event(event: &slint::winit_030::winit::event::WindowEvent, scale: f64) {
    use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
    match event {
        WindowEvent::CursorMoved { position, .. } => CURSOR.set((position.x, position.y)),
        WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button: MouseButton::Left,
            ..
        } => {
            let (x, y) = CURSOR.get();
            let (x, y) = ((x / scale) as f32, (y / scale) as f32);
            later(move |app| app.focus_at(x, y));
        }
        _ => {}
    }
}

fn select_backend(test_screen: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut sel = slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into());
    if test_screen.is_some() {
        use slint::winit_030::winit::platform::macos::EventLoopBuilderExtMacOS;
        let mut event_loop: slint::winit_030::EventLoopBuilder = slint::winit_030::winit::event_loop::EventLoop::with_user_event();
        event_loop.with_activate_ignoring_other_apps(false);
        sel = sel
            .with_winit_event_loop_builder(event_loop)
            .with_winit_window_attributes_hook(|a| a.with_active(false));
    }
    // 选中跟随点击要看到每个鼠标事件，处理器总是装；不是测试时不挪窗口。
    sel = sel.with_winit_custom_application_handler(WinitHook::new(test_screen));
    sel.select()?;
    Ok(())
}

#[cfg(test)]
mod test_screen_tests {
    use super::*;

    /// 守住「只有带 FINYARD_TEST_SCREEN 才把窗口挪屏、往前排」：正式启动两样都不做。
    #[test]
    fn only_test_entry_orders_front() {
        for v in [None, Some(String::new())] {
            let h = WinitHook::new(test_screen_from(v));
            assert!(!h.front && h.screen.is_none());
        }
        let h = WinitHook::new(test_screen_from(Some("TestDisplay".into())));
        assert!(h.front && h.screen.as_deref() == Some("TestDisplay"));
    }
}
