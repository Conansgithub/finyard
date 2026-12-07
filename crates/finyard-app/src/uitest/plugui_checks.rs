//! 任务 8 的离屏检查：E8 表除最后一行以外的每一行，加任务说明第 5 条另列的几条。
//! 每一条都写成「承诺不成立时会失败」。界面文件夹在 `tests/plugui/`。
use std::path::{Path, PathBuf};

use slint_interpreter::{ComponentInstance, Value};

use super::*;
use crate::plugui::{self, COMPILER_CALLS, HOOK_PATHS, INSTANCES_MADE, LIB_PATH, LIB_SRC, MAX_BYTES};

fn folder(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/plugui").join(name)
}

pub(super) fn made() -> u64 {
    INSTANCES_MADE.get()
}

/// 临时目录，测完自己删。
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("fy-plugui-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Temp(p)
    }
    fn write(&self, rel: &str, s: &str) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, s).unwrap();
        p
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 只做语法检查加编译，不放进分区。返回错误和编译器有没有被调用。
fn compile(dir: &Path) -> (Result<f64, Vec<String>>, bool) {
    let before = COMPILER_CALLS.get();
    let r = plugui::compile("t", dir, "ui/main.slint").map(|c| c.ms);
    (r, COMPILER_CALLS.get() != before)
}

/// 每条错误都是「文件:行:列 说明」，行列从 1 起。返回 (文件, 行, 列)。
fn parse_err(e: &str) -> (String, usize, usize) {
    let (head, _) = e.split_once(' ').unwrap_or_else(|| panic!("错误没有说明：{e}"));
    let mut it = head.rsplitn(3, ':');
    let col: usize = it.next().and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("没有列：{e}"));
    let line: usize = it.next().and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("没有行：{e}"));
    let file = it.next().unwrap_or_else(|| panic!("没有文件：{e}")).to_string();
    assert!(line >= 1 && col >= 1, "行列不对：{e}");
    (file, line, col)
}

fn uniq(v: Vec<ElementHandle>) -> Vec<ElementHandle> {
    let mut seen: Vec<Rect> = vec![];
    v.into_iter()
        .filter(|e| {
            let r = Ui::rect(e);
            let new = !seen.contains(&r);
            seen.push(r);
            new
        })
        .collect()
}

fn color(v: Value) -> slint::Color {
    match v {
        Value::Brush(b) => b.color(),
        v => panic!("不是颜色：{v:?}"),
    }
}

fn sheet(i: &ComponentInstance) -> slint::Color {
    color(i.get_global_property("Theme", "sheet").unwrap())
}

fn theme_rgb(dark: bool, key: &str) -> slint::Color {
    let id = if dark { "finyard.dark" } else { "finyard.light" };
    let t = theme::scan(&repo().join("plugins")).into_iter().find(|t| t.id == id).unwrap();
    let c = t.color(key).unwrap();
    slint::Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

impl Ui {
    fn load(&self, pane: u64, dir: &Path) -> Result<f64, Vec<String>> {
        let r = self.app(|a| a.load_ui(pane, dir));
        // 界面实例在排版、画的时候才造
        self.shot();
        r
    }

    pub(super) fn inst(&self, pane: u64) -> ComponentInstance {
        self.shot();
        plugui::instance_of(pane).unwrap_or_else(|| panic!("分区 {pane} 里没有活着的插件界面"))
    }

    pub(super) fn in_inst(&self, pane: u64, label: &str) -> ElementHandle {
        let v: Vec<_> = ElementHandle::find_by_accessible_label(&self.inst(pane), label)
            .filter(|e| self.in_pane(pane, e, false))
            .collect();
        assert!(!v.is_empty(), "分区 {pane} 的插件界面里找不到「{label}」");
        v.into_iter().next().unwrap()
    }

    pub(super) fn pane_rect(&self, pane: u64) -> crate::layout::Rect {
        self.app(|a| a.arrange().0.into_iter().find(|p| p.0 == pane).unwrap().1)
    }

    /// 元件落在这个分区里。按名字查会查遍整个窗口，所以按位置分。`x_only`：列表里滚出去的行竖着在分区外面。
    pub(super) fn in_pane(&self, pane: u64, e: &ElementHandle, x_only: bool) -> bool {
        let r = self.pane_rect(pane);
        let p = Ui::rect(e);
        let (cx, cy) = (p.cx(), p.cy());
        cx >= r.x && cx < r.x + r.w && (x_only || (cy >= r.y && cy < r.y + r.h))
    }

    /// 分区里某种元件（组件名）。
    /// 一个元件在查询里会按它合进去的元素数出现好几次，按位置去重。
    pub(super) fn typed(&self, pane: u64, ty: &str, x_only: bool) -> Vec<ElementHandle> {
        self.inst(pane);
        uniq(self.of_type(ty).into_iter().filter(|e| self.in_pane(pane, e, x_only)).collect())
    }

    /// 插件界面里那个输入框现在的字。
    /// 不按 accessible-label 找：插件文件里给 TextField 设的 accessible-label，解释器编出来读回是空的（编译进主程序的读得到）。
    pub(super) fn field(&self, pane: u64) -> String {
        let v = self.typed(pane, "TextField", false);
        assert_eq!(v.len(), 1, "分区 {pane} 里输入框有 {} 个", v.len());
        v[0].accessible_value().unwrap_or_default().to_string()
    }

    pub(super) fn type_into(&self, pane: u64, s: &str) {
        let r = Ui::rect(&self.typed(pane, "TextField", false)[0]);
        self.click(r.cx(), r.cy());
        self.typing(s);
    }

    /// 插件列表里实际造出来的行号。
    pub(super) fn rows(&self, pane: u64) -> Vec<i32> {
        let mut v: Vec<i32> = self
            .typed(pane, "Row", true)
            .iter()
            .filter_map(|e| e.accessible_value().and_then(|s| s.parse().ok()))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// 在分区的列表上往下滚，直到第 `row` 行造出来。
    pub(super) fn scroll_to(&self, pane: u64, row: i32) {
        let r = Ui::rect(&self.typed(pane, "ListView", false)[0]);
        // 先一下滚到附近（行高 28），再一点点补
        self.scroll(r.cx(), r.cy(), -28.0 * (row - 2) as f32);
        for _ in 0..100 {
            if self.rows(pane).contains(&row) {
                return;
            }
            self.scroll(r.cx(), r.cy(), -112.0);
        }
        panic!("分区 {pane} 滚不到第 {row} 行，现在造出的是 {:?}", self.rows(pane));
    }

    pub(super) fn chrome(&self, pane: u64) -> crate::PaneChrome {
        self.app(|a| {
            let (panes, _) = a.arrange();
            let (id, r) = panes.into_iter().find(|p| p.0 == pane).unwrap();
            a.chrome(id, &r)
        })
    }

    /// 分区内容区里一个点（窗口坐标）。
    pub(super) fn content_point(&self, pane: u64) -> (f32, f32) {
        self.app(|a| {
            let (panes, _) = a.arrange();
            let r = panes.into_iter().find(|p| p.0 == pane).unwrap().1;
            (r.x + r.w / 2.0, r.y + a.theme.number("title-bar-height") + 40.0)
        })
    }
}

// ---------------- 不用窗口的 ----------------

/// 元件库原样交给解释器单独编：编得过。
#[test]
fn plugui_library_compiles_alone() {
    let r = plugui::build(LIB_SRC.to_string(), PathBuf::from(LIB_PATH), Default::default());
    let errors: Vec<String> = r
        .diagnostics()
        .filter(|d| d.level() == slint_interpreter::DiagnosticLevel::Error)
        .map(|d| d.to_string())
        .collect();
    assert!(errors.is_empty() && !r.has_errors(), "元件库单独编不过：{errors:?}");
}

/// 元件库没有分叉：解释器用的内嵌源码和主窗口导入的文件内容一样，主窗口导入的就是这个文件。
#[test]
fn plugui_library_not_forked() {
    let ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui");
    assert_eq!(
        std::fs::read_to_string(ui.join("finyard.slint")).unwrap(),
        LIB_SRC,
        "内嵌的元件库和 ui/finyard.slint 不一样"
    );
    let main = std::fs::read_to_string(ui.join("main.slint")).unwrap();
    assert!(main.contains("from \"finyard.slint\";"), "主窗口不是从 ui/finyard.slint 导入元件库");
    let gallery = std::fs::read_to_string(ui.join("gallery.slint")).unwrap();
    assert!(gallery.contains("from \"finyard.slint\";"));
    // ui/ 里没有第二份元件库
    let libs = std::fs::read_dir(&ui)
        .unwrap()
        .flatten()
        .filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|s| s.contains("export global Theme")))
        .count();
    assert_eq!(libs, 1, "ui/ 里有 {libs} 个文件定义了 Theme");
}

/// E8：钩子收到的 @finyard 路径恰好是虚拟路径，交出内嵌源码能编过；钩子只收到库和插件文件夹里的文件。
#[test]
fn plugui_library_path_mapping() {
    assert!(!Path::new(LIB_PATH).exists(), "{LIB_PATH} 在磁盘上竟然有");
    HOOK_PATHS.with(|h| h.borrow_mut().clear());
    let dir = folder("ok-parts");
    let (r, called) = compile(&dir);
    assert!(called);
    r.unwrap_or_else(|e| panic!("ok-parts 编不过：{e:?}"));
    let paths = HOOK_PATHS.with(|h| h.borrow().clone());
    println!("钩子收到：{paths:?}");
    assert!(paths.iter().any(|p| p == Path::new(LIB_PATH)), "钩子没收到 {LIB_PATH}");
    let canon = dir.canonicalize().unwrap();
    for p in &paths {
        assert!(
            p == Path::new(LIB_PATH) || p.starts_with(&dir) || p.starts_with(&canon),
            "钩子收到了别的路径：{}",
            p.display()
        );
    }
    assert!(paths.iter().any(|p| p.ends_with("ui/main.slint")), "界面文件没经钩子读");
    assert!(paths.iter().any(|p| p.ends_with("ui/parts/footer.slint")), "相对导入的文件没经钩子读");
}

/// E8：钩子返回 Some(Err) 成为编译错误，不去读磁盘（文件在磁盘上，内容也能编）。
#[test]
fn plugui_hook_error_is_compile_error() {
    let t = Temp::new("hookerr");
    let real = t.write("real.slint", "export component Real inherits Rectangle { }\n");
    let before = COMPILER_CALLS.get();
    let src = format!(
        "import {{ Real }} from \"{}\";\nexport component R inherits Window {{ Real {{ }} }}\n",
        real.display()
    );
    let r = plugui::build(src, t.0.join("root.slint"), Default::default());
    assert_eq!(COMPILER_CALLS.get(), before + 1);
    let errors: Vec<String> = r
        .diagnostics()
        .filter(|d| d.level() == slint_interpreter::DiagnosticLevel::Error)
        .map(|d| d.message().to_string())
        .collect();
    println!("{errors:?}");
    assert!(r.has_errors(), "钩子不给的文件，编译器自己去磁盘读了");
    assert!(errors.iter().any(|e| e.contains("不准读这个文件")), "错误不是钩子给的：{errors:?}");
}

/// E8：各种不准的导入、语法错、根不是 FocusScope、没有 Bridge：语法检查报错，带行列，编译器没被调用。
#[test]
fn plugui_bad_folders_are_refused_before_compiling() {
    // 文件夹 → 第一条错误该落在哪个文件的第几行
    let m = "ui/main.slint";
    let want_line = [
        ("bad-std-widgets", m, 2),
        ("bad-std-widgets-local", m, 2),
        ("bad-font", m, 2),
        ("bad-image-url", m, 5),
        ("bad-image-underscore", m, 5),
        ("bad-export-star", m, 3),
        ("bad-dotdot", m, 2),
        ("bad-missing-import", m, 2),
        ("bad-other-library", m, 2),
        ("bad-syntax", m, 5),
        ("bad-not-focusscope", m, 1),
        ("bad-no-bridge", m, 1),
        ("bad-many", m, 6),
        ("bad-own-focusscope", m, 4),
        ("bad-import-focusscope", m, 2),
        ("bad-nested-image", "ui/sub/pic.slint", 3),
        ("bad-nested-font", "ui/txt.slint", 2),
        ("bad-builtin-path", m, 2),
        // E6 第 7 条（任务 15 补一轮）
        ("bad-textinput", m, 6),
        ("bad-inherits-textinput", m, 4),
        ("bad-styledtext", m, 6),
        ("bad-tooltip", m, 6),
        // 任务 18：注释绕过（审查 4-1）、会开弹出层的元件（E6 第 8 条）
        ("bad-textinput-block-comment", m, 6),
        ("bad-textinput-line-comment", m, 6),
        ("bad-textinput-tight-comment", m, 6),
        ("bad-inherits-textinput-comment", m, 4),
        ("bad-popupwindow", m, 6),
        ("bad-contextmenuarea", m, 6),
        ("bad-menubar", m, 5),
        ("bad-systemtrayicon", m, 6),
    ];
    let mut dirs: Vec<String> = std::fs::read_dir(folder(""))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("bad-"))
        .collect();
    dirs.sort();
    assert_eq!(dirs.len(), want_line.len(), "bad- 文件夹和表对不上：{dirs:?}");
    for (name, file_want, line) in want_line {
        let dir = folder(name);
        let src = std::fs::read_to_string(dir.join("ui/main.slint")).unwrap();
        let want = src
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("// 要报："))
            .unwrap_or_else(|| panic!("{name} 第一行没写要报什么"));
        let (r, called) = compile(&dir);
        let errors = r.expect_err(&format!("{name} 竟然编过了"));
        println!("{name}：{errors:?}");
        assert!(!called, "{name}：语法检查没拦住，编译器被调用了");
        assert!(errors.iter().any(|e| e.contains(want)), "{name}：没报「{want}」：{errors:?}");
        for e in &errors {
            parse_err(e);
        }
        let (file, l, _) = parse_err(&errors[0]);
        assert_eq!((file.as_str(), l), (file_want, line), "{name}：第一条错误的位置不对：{}", errors[0]);
    }
}

/// 绝对路径导入插件文件夹外的文件：语法检查拒，编译器没被调用。
#[test]
fn plugui_absolute_path_outside_is_refused() {
    let out = Temp::new("abs-outside");
    let x = out.write("x.slint", "export component X inherits Rectangle { }\n");
    let t = Temp::new("abs");
    t.write(
        "ui/main.slint",
        &format!(
            "import {{ X }} from \"{}\";\nexport global Bridge {{ }}\nexport component Main inherits FocusScope {{ X {{ }} }}\n",
            x.display()
        ),
    );
    let (r, called) = compile(&t.0);
    let e = r.expect_err("绝对路径导入外面的文件竟然编过了");
    println!("{e:?}");
    assert!(!called && e[0].starts_with("ui/main.slint:1:1") && e[0].contains("不在插件文件夹里"), "{e:?}");
}

/// 插件界面用不了 Slint 的实验特性，不管进程的环境变量里有没有 SLINT_ENABLE_EXPERIMENTAL_FEATURES
/// （cargo test 下它是设着的：build.rs 为主窗口设的）。ComponentContainer 语法上没毛病，语法检查过得去，
/// 是在编译那一步被拒的：编译器不认这个元件。
#[test]
fn plugui_experimental_features_are_off() {
    println!(
        "SLINT_ENABLE_EXPERIMENTAL_FEATURES 设着吗：{}",
        std::env::var_os("SLINT_ENABLE_EXPERIMENTAL_FEATURES").is_some()
    );
    let t = Temp::new("experimental");
    t.write(
        "ui/main.slint",
        "export global Bridge { }\nexport component Main inherits FocusScope {\n    ComponentContainer { }\n}\n",
    );
    let (r, called) = compile(&t.0);
    let e = r.expect_err("插件界面里的 ComponentContainer 竟然编过了：实验特性没关");
    println!("{e:?}");
    assert!(called, "该是编译器拒的，不是语法检查");
    assert!(e[0].starts_with("ui/main.slint:3:") && e[0].contains("ComponentContainer"), "{e:?}");
}

/// 注释和字符串里出现 @image-url、import、std-widgets、FocusScope：照常编过。
#[test]
fn plugui_words_in_comments_and_strings_are_fine() {
    let (r, called) = compile(&folder("ok-words"));
    r.unwrap_or_else(|e| panic!("ok-words 被拒了：{e:?}"));
    assert!(called);
}

/// 任务 27：`component Label inherits Label` 包装导入的同名元件，不是自己引用自己：照常编过。
#[test]
fn plugui_wrapper_with_same_name_is_fine() {
    let (r, called) = compile(&folder("ok-wrapper-name"));
    r.unwrap_or_else(|e| panic!("ok-wrapper-name 被拒了：{e:?}"));
    assert!(called);
}

/// 任务 18：自己的元件名字里只是含有 TextInput、PopupWindow，注释、字里写了它们：照常编过。
#[test]
fn plugui_names_containing_banned_are_fine() {
    let (r, called) = compile(&folder("ok-textinput-like"));
    r.unwrap_or_else(|e| panic!("ok-textinput-like 被拒了：{e:?}"));
    assert!(called);
}

/// 任务 18（E6 第 9 条）：嵌套 128 层编得过，129 层、1 万层报「界面文件有错」带行列，编译器没被调用，不崩；
/// 字符串和注释里放 500 个 `{` 照常编过。不带括号也会递归、也会让树很深的几种写法（负号、条件式、连着的加号）同样拦住。
#[test]
fn plugui_nesting_limit() {
    // 主程序的界面线程是进程的主线程，macOS 上栈 8 MB。检查程序默认的线程只有 2 MB，调试版编 128 层的界面会撑爆：
    // 照主线程的大小起一个线程来跑（量的数见任务 18 的报告）
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(nesting_limit_body)
        .unwrap()
        .join()
        .unwrap();
}

/// 量崩溃点（任务 18）：`FY_MEASURE=<层数>:<栈 KB，0 是检查程序自己的线程>[:check|:chain]`，关掉上限，嵌套这么多层的元件交给查、编（带 `check` 只查不编）。
/// 任务 23（R1-4）加了 `chain`：不嵌套，`C0` 到 `C<层数>` 一个套一个地定义（每个只有两层大括号），`Main` 里放最后一个。
/// 还有 `double`：同样一个套一个，但每一层放两个上一层（展开以后 2 的层数次方个元件）。
/// 活下来打 `SURVIVED`；崩了整个进程就没了。由 `scripts/` 外的人手跑，不算检查。
#[test]
#[ignore]
fn plugui_measure_depth_crash() {
    let Some((n, kb, only_check)) = std::env::var("FY_MEASURE").ok().and_then(|v| {
        let mut it = v.split(':');
        let (n, kb, mode) = (
            it.next()?.parse::<usize>().ok()?,
            it.next()?.parse::<usize>().ok()?,
            it.next().map(str::to_string),
        );
        Some((n, kb, mode))
    }) else {
        return;
    };
    let mode = only_check.unwrap_or_default();
    let (only_check, chain, double) = (mode == "check", mode == "chain", mode == "double");
    let run = move || {
        plugui::NO_DEPTH_LIMIT.set(true);
        let t = Temp::new("measure");
        let src = if chain || double {
            comp_chain(n, double)
        } else {
            format!(
                "export global Bridge {{ }}\nexport component Main inherits FocusScope {{\n{}{}\n}}\n",
                "Rectangle {".repeat(n - 1),
                "}".repeat(n - 1)
            )
        };
        t.write("ui/main.slint", &src);
        // 只查不编：语法分析加我们自己的检查；不然接着交给编译器
        let ok = if only_check {
            plugui::check(&t.0, "ui/main.slint").is_ok()
        } else {
            compile(&t.0).0.is_ok()
        };
        println!("SURVIVED {n} {}", if ok { "过了" } else { "报错" });
    };
    if kb == 0 {
        run();
    } else {
        std::thread::Builder::new().stack_size(kb << 10).spawn(run).unwrap().join().unwrap();
    }
}

/// 组件一个套一个（`C0` 到 `C<n>`，`Main` 里放 `C<n>`）。`twice`：每层放两个上一层。
fn comp_chain(n: usize, twice: bool) -> String {
    let mut s = String::from("component C0 inherits Rectangle { }\n");
    for i in 1..=n {
        let k = format!("C{} {{ }}", i - 1);
        let body = if twice { format!("{k} {k}") } else { k };
        s += &format!("component C{i} inherits Rectangle {{ {body} }}\n");
    }
    s + &format!("export global Bridge {{ }}\nexport component Main inherits FocusScope {{ C{n} {{ }} }}\n")
}

/// 任务 23（R1-4）：组件一个引用一个最长 64 层（`Main` 算一层：放 `C62` 正好 64），全部展开以后最多 65536 个元件
/// （每层放两个：放 `C15` 的 `Main` 正好 65536）。超了报错、不交给编译器；原文的 8000 层马上报错。
/// 名字跨文件、带 `as` 改名也照算：`a.slint` 里 40 层，`main.slint` 改名引进来再套 30 层，超了。
#[test]
fn plugui_component_limits() {
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            let t = Temp::new("comps");
            let ok = |t: &Temp, what: &str| {
                let (r, called) = compile(&t.0);
                r.unwrap_or_else(|e| panic!("{what} 被拒了：{e:?}"));
                assert!(called);
            };
            let bad = |t: &Temp, what: &str, want: &str| {
                let t0 = std::time::Instant::now();
                let (r, called) = compile(&t.0);
                let e = r.expect_err(&format!("{what} 竟然编过了"));
                println!("{what}：{:?}，查了 {:.1} ms", e, t0.elapsed().as_secs_f64() * 1e3);
                assert!(!called, "{what}：编译器被调用了");
                assert!(e[0].contains(want), "{what}：{e:?}");
                parse_err(&e[0]);
            };
            t.write("ui/main.slint", &comp_chain(62, false));
            ok(&t, "链 64 层");
            t.write("ui/main.slint", &comp_chain(63, false));
            bad(&t, "链 65 层", "超过 64 层");
            t.write("ui/main.slint", &comp_chain(8000, false));
            bad(&t, "链 8002 层", "超过 64 层");
            let t0 = std::time::Instant::now();
            t.write("ui/main.slint", &comp_chain(15, true));
            ok(&t, "展开 65536 个");
            println!("展开 65536 个：查加编 {:.1} ms", t0.elapsed().as_secs_f64() * 1e3);
            t.write("ui/main.slint", &comp_chain(16, true));
            bad(&t, "展开 131072 个", "超过 65536 个元件");
            t.write("ui/main.slint", &comp_chain(60, true));
            bad(&t, "展开 2 的 61 次方个", "超过 65536 个元件");
            let a = comp_chain(40, false).replace("export global Bridge { }\n", "").replace(
                "export component Main inherits FocusScope { C40 { } }\n",
                "export component Top inherits Rectangle { C40 { } }\n",
            );
            t.write("ui/a.slint", &a);
            let mut m = String::from("import { Top as X } from \"a.slint\";\ncomponent D0 inherits Rectangle { X { } }\n");
            for i in 1..=30 {
                m += &format!("component D{i} inherits Rectangle {{ D{} {{ }} }}\n", i - 1);
            }
            m += "export global Bridge { }\nexport component Main inherits FocusScope { D30 { } }\n";
            t.write("ui/main.slint", &m);
            bad(&t, "跨文件、改名", "超过 64 层");
        })
        .unwrap()
        .join()
        .unwrap();
}

/// 任务 25：组件图照 Slint 的规矩认名字。
/// S2：定义写 `C_0`、引用写 `C-0`（Slint 当成同一个名字），链 2002 层、每层两个的 2 的 17 次方个元件，都要报错。
/// S3：`export { C40 as Top }`、另一个文件 `export { Top as Renamed } from "a.slint"`、主文件 `import { Renamed as X }`，
/// 接上 31 层，一共 73 层要报错；`export *` 转手也一样。别的文件里同一个局部名字指着别的东西，不互相顶掉。
/// S4：16000 个 `component C inherits C {}`，马上报错（不平方地压栈）；环也报错。
/// 任务 27：同一个文件里的「自己引用自己」「互相引用」照 Slint 是 Unknown element，由编译器拒；跨文件的真环由这里拒。
#[test]
fn plugui_graph_names_and_reexports() {
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            let t = Temp::new("graph");
            let bad = |t: &Temp, what: &str, want: &str| -> f64 {
                let t0 = std::time::Instant::now();
                let (r, called) = compile(&t.0);
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                let e = r.expect_err(&format!("{what} 竟然编过了"));
                println!("{what}：{:?}，查了 {ms:.1} ms", e);
                assert!(!called, "{what}：编译器被调用了");
                assert!(e[0].contains(want), "{what}：{e:?}");
                parse_err(&e[0]);
                ms
            };
            // S2
            let mixed = |n: usize, twice: bool| {
                let mut s = String::from("component C_0 inherits Rectangle { }\n");
                for i in 1..=n {
                    let k = format!("C-{} {{ }}", i - 1);
                    let body = if twice { format!("{k} {k}") } else { k };
                    s += &format!("component C_{i} inherits Rectangle {{ {body} }}\n");
                }
                s + &format!("export global Bridge {{ }}\nexport component Main inherits FocusScope {{ C-{n} {{ }} }}\n")
            };
            // 展开的放前面：退化时它交给编译器也很快编完，不像 2002 层要编一分多钟
            t.write("ui/main.slint", &mixed(16, true));
            bad(&t, "S2 名字 _ 和 - 混着写，展开 131072 个", "超过 65536 个元件");
            t.write("ui/main.slint", &mixed(2000, false));
            bad(&t, "S2 名字 _ 和 - 混着写，链 2002 层", "超过 64 层");
            // S3
            let mut a = String::from("component C0 inherits Rectangle { }\n");
            for i in 1..=40 {
                a += &format!("component C{i} inherits Rectangle {{ C{} {{ }} }}\n", i - 1);
            }
            a += "export { C40 as Top }\n";
            t.write("ui/a.slint", &a);
            t.write("ui/relay.slint", "export { Top as Renamed } from \"a.slint\";\n");
            t.write("ui/star.slint", "export * from \"a.slint\";\n");
            // 别的文件里也有个 X，指着一层的组件：名字按文件分开，不能顶掉主文件的 X
            t.write("ui/other.slint", "import { One as X } from \"one.slint\";\nexport component Other inherits Rectangle { X { } }\n");
            t.write("ui/one.slint", "export component One inherits Rectangle { }\n");
            let main = |import: &str| {
                let mut m = format!("{import}\nimport {{ Other }} from \"other.slint\";\ncomponent D0 inherits Rectangle {{ X {{ }} }}\n");
                for i in 1..=30 {
                    m += &format!("component D{i} inherits Rectangle {{ D{} {{ }} }}\n", i - 1);
                }
                m + "export global Bridge { }\nexport component Main inherits FocusScope { D30 { } Other { } }\n"
            };
            t.write("ui/main.slint", &main("import { Renamed as X } from \"relay.slint\";"));
            bad(&t, "S3 导出改名再转手，73 层", "超过 64 层");
            t.write("ui/main.slint", &main("import { Top as X } from \"star.slint\";"));
            bad(&t, "S3 export * 转手，73 层", "超过 64 层");
            // S4
            let mut dup = "component C inherits C { }\n".repeat(16_000);
            dup += "export global Bridge { }\nexport component Main inherits FocusScope { C { } }\n";
            assert!(dup.len() < MAX_BYTES as usize);
            t.write("ui/main.slint", &dup);
            let ms = bad(&t, "S4 16000 个同名自引用", "定义了不止一次");
            // 100 毫秒按发行版判：调试版光语法分析这 40 万字节就要 1 秒多，和图怎么算无关
            assert!(cfg!(debug_assertions) || ms < 100.0, "S4 查了 {ms:.1} ms，超过 100");
            // 任务 27：同一个文件里，组件只看得见它前面定义的，所以下面两个在 Slint 里不是环，是 Unknown element：编译器拒
            let unknown = |t: &Temp, what: &str| {
                let t0 = std::time::Instant::now();
                let (r, called) = compile(&t.0);
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                let e = r.expect_err(&format!("{what} 竟然编过了"));
                println!("{what}：{e:?}，查了 {ms:.1} ms");
                assert!(called, "{what}：该是编译器拒的");
                assert!(e[0].contains("Unknown element"), "{what}：{e:?}");
            };
            t.write("ui/main.slint", "component C inherits C { }\nexport global Bridge { }\nexport component Main inherits FocusScope { C { } }\n");
            unknown(&t, "S4 自己引用自己");
            t.write(
                "ui/main.slint",
                "component A inherits Rectangle { B { } }\ncomponent B inherits Rectangle { A { } }\nexport global Bridge { }\nexport component Main inherits FocusScope { A { } }\n",
            );
            unknown(&t, "S4 两个互相引用");
            // 真的环只能跨文件：两个文件互相导入
            t.write("ui/ca.slint", "import { B } from \"cb.slint\";\nexport component A inherits Rectangle { B { } }\n");
            t.write("ui/cb.slint", "import { A } from \"ca.slint\";\nexport component B inherits Rectangle { A { } }\n");
            t.write("ui/main.slint", "import { A } from \"ca.slint\";\nexport global Bridge { }\nexport component Main inherits FocusScope { A { } }\n");
            bad(&t, "S4 两个文件互相导入", "绕回了自己");
        })
        .unwrap()
        .join()
        .unwrap();
}

fn nesting_limit_body() {
    let file = |body: String| format!("export global Bridge {{ }}\nexport component Main inherits FocusScope {{\n{body}\n}}\n");
    let rects = |n: usize| file(format!("{}{}", "Rectangle {".repeat(n - 1), "}".repeat(n - 1)));
    let t = Temp::new("deep");
    t.write("ui/main.slint", &rects(128));
    let (r, called) = compile(&t.0);
    r.unwrap_or_else(|e| panic!("128 层被拒了：{e:?}"));
    assert!(called);
    let quiet = format!(
        "export global Bridge {{ in property <string> s: \"{}\"; }}\n/* {} */\n// {}\nexport component Main inherits FocusScope {{ }}\n",
        "{".repeat(500),
        "{".repeat(500),
        "{".repeat(500)
    );
    t.write("ui/main.slint", &quiet);
    let (r, called) = compile(&t.0);
    r.unwrap_or_else(|e| panic!("字符串、注释里的括号被算进去了：{e:?}"));
    assert!(called);
    let cases = [
        ("129 层", rects(129), "嵌套超过 128 层"),
        ("1 万层", rects(10_000), "嵌套超过 128 层"),
        ("1 万个负号", file(format!("property <int> x: {}1;", "-".repeat(10_000))), "嵌套超过 128 层"),
        (
            "1 万层条件式",
            file(format!("property <int> x: {}1;", "true ? 1 : ".repeat(10_000))),
            "嵌套超过 128 层",
        ),
        ("1 万个加号", file(format!("property <int> x: {}1;", "1 + ".repeat(10_000))), "嵌套超过 128 层"),
    ];
    for (what, src, want) in cases {
        t.write("ui/main.slint", &src);
        let (r, called) = compile(&t.0);
        let e = r.expect_err(&format!("{what} 竟然编过了"));
        println!("{what}：{e:?}");
        assert!(!called, "{what}：编译器被调用了");
        assert!(e[0].contains(want), "{what}：{e:?}");
        let (file, line, _) = parse_err(&e[0]);
        assert_eq!(file, "ui/main.slint");
        assert!(line <= 3, "{what}：行不对：{}", e[0]);
    }
}

/// E8：软链接指到插件文件夹外；文件夹软链接；总字节数刚超 512 KB 报错，正好 512 KB 不报。
#[test]
fn plugui_symlinks_and_size() {
    let out = Temp::new("outside");
    out.write("x.slint", "export component X inherits Rectangle { }\n");
    let t = Temp::new("links");
    let main = "import { X } from \"link.slint\";\nexport global Bridge { }\nexport component Main inherits FocusScope { X { } }\n";
    t.write("ui/main.slint", main);
    std::os::unix::fs::symlink(out.0.join("x.slint"), t.0.join("ui/link.slint")).unwrap();
    let (r, called) = compile(&t.0);
    let e = r.expect_err("软链接指到外面竟然编过了");
    println!("文件软链接：{e:?}");
    assert!(!called && e[0].contains("软链接") && e[0].starts_with("ui/main.slint:1:1"), "{e:?}");

    let t = Temp::new("dirlink");
    t.write("ui/main.slint", &main.replace("link.slint", "sub/x.slint"));
    std::os::unix::fs::symlink(&out.0, t.0.join("ui/sub")).unwrap();
    let (r, called) = compile(&t.0);
    let e = r.expect_err("文件夹软链接指到外面竟然编过了");
    println!("文件夹软链接：{e:?}");
    assert!(!called && e[0].contains("软链接"), "{e:?}");

    // 指在文件夹里面的软链接可以
    let t = Temp::new("inlink");
    t.write("ui/main.slint", main);
    t.write("ui/real.slint", "export component X inherits Rectangle { }\n");
    std::os::unix::fs::symlink(t.0.join("ui/real.slint"), t.0.join("ui/link.slint")).unwrap();
    let (r, _) = compile(&t.0);
    r.unwrap_or_else(|e| panic!("指在文件夹里面的软链接被拒了：{e:?}"));

    // 两个文件加起来正好 512 KB 和多 1 字节
    for (extra, ok) in [(0u64, true), (1, false)] {
        let t = Temp::new("size");
        let main = "import { X } from \"pad.slint\";\nexport global Bridge { }\nexport component Main inherits FocusScope { X { } }\n";
        t.write("ui/main.slint", main);
        let head = "export component X inherits Rectangle { }\n";
        // 一行长注释把 pad.slint 补到差的字节数
        let pad = (MAX_BYTES + extra) as usize - main.len();
        let s = format!("{head}//{}\n", "x".repeat(pad - head.len() - 3));
        t.write("ui/pad.slint", &s);
        let total = std::fs::metadata(t.0.join("ui/main.slint")).unwrap().len() + std::fs::metadata(t.0.join("ui/pad.slint")).unwrap().len();
        assert_eq!(total, MAX_BYTES + extra);
        let (r, called) = compile(&t.0);
        println!("{total} 字节：{:?}", r.as_ref().map(|_| ()).map_err(|e| e.clone()));
        if ok {
            r.unwrap_or_else(|e| panic!("正好 512 KB 被拒了：{e:?}"));
        } else {
            let e = r.expect_err("超过 512 KB 竟然编过了");
            assert!(!called && e.iter().any(|e| e.contains("512 KB")), "{e:?}");
        }
    }
}

/// E8：Main 里只有一个 Label、没有 forward-focus：编得过，restore-focus() 调得通。
#[test]
fn plugui_label_only_and_restore_focus() {
    let u = Ui::open(false);
    u.load(0, &folder("ok-label")).unwrap();
    let inst = u.inst(0);
    inst.invoke("restore-focus", &[]).expect("restore-focus() 调不通");
    u.pump();
}

/// 编一个界面文件要多久。`cargo test --release -p finyard-app plugui_compile_time -- --nocapture` 量发行版。
#[test]
fn plugui_compile_time() {
    for name in ["ok-label", "ok-field", "ok-parts"] {
        let mut ms = vec![];
        for _ in 0..5 {
            let (r, _) = compile(&folder(name));
            ms.push(r.unwrap());
        }
        ms.sort_by(f64::total_cmp);
        println!("COMPILE_MS {name} 最少 {:.1} 中位 {:.1} 最多 {:.1}", ms[0], ms[2], ms[4]);
    }
}

// ---------------- 离屏窗口里的 ----------------

/// E8：Theme 在新建实例时设进去；一个实例里改了，主窗口和另外两个不变；再换主题，三个都跟着变。
#[test]
fn plugui_theme_per_instance() {
    let u = Ui::open(true);
    assert!(u.app(|a| a.split(0, true)));
    assert!(u.app(|a| a.split(1, false)));
    for p in [0, 1, 2] {
        u.load(p, &folder("e8-theme-poke")).unwrap();
    }
    let dark = theme_rgb(true, "sheet");
    let light = theme_rgb(false, "sheet");
    assert_ne!(dark, light);
    for p in [0, 1, 2] {
        assert_eq!(sheet(&u.inst(p)), dark, "分区 {p}：新建实例时主题没设进去（还是库里的默认值？）");
    }
    let (x, y) = u.content_point(0);
    u.click(x, y);
    let red = slint::Color::from_rgb_u8(255, 0, 0);
    assert_eq!(sheet(&u.inst(0)), red, "插件没能改自己那一份 Theme");
    assert_eq!(sheet(&u.inst(1)), dark, "改了分区 0 的，分区 1 也变了");
    assert_eq!(sheet(&u.inst(2)), dark, "改了分区 0 的，分区 2 也变了");
    assert_eq!(u.ui.global::<crate::Theme>().get_sheet(), dark, "改了插件的，主窗口也变了");
    u.app(|a| a.use_theme(theme_of("finyard.light")));
    for p in [0, 1, 2] {
        assert_eq!(sheet(&u.inst(p)), light, "分区 {p}：换主题没跟着变");
    }
    assert_eq!(u.ui.global::<crate::Theme>().get_sheet(), light);
    // 再换回来，三个都跟着
    u.app(|a| a.use_theme(theme_of("finyard.dark")));
    for p in [0, 1, 2] {
        assert_eq!(sheet(&u.inst(p)), dark, "分区 {p}：第二次换主题没跟着变");
    }
}

/// E8 两行 + F3 第一行里不需要进程的那一半：
/// 两块各打各的字、各滚各的列表；改选中、标题、状态、大小不重造，字还在；关掉第一块，第二块不重造、照常能用。
#[test]
fn plugui_two_views_keep_their_own_state() {
    let u = Ui::open(false);
    assert!(u.app(|a| a.split(0, true)));
    u.load(0, &folder("ok-field")).unwrap();
    u.load(1, &folder("ok-field")).unwrap();
    let n = made();
    assert_eq!(plugui::instances().len(), 2);

    // 打字立刻显示：插件不回写，字在界面本地
    u.type_into(0, "左边");
    assert_eq!(u.field(0), "左边", "打的字没立刻显示");
    u.type_into(1, "right");
    assert_eq!((u.field(0).as_str(), u.field(1).as_str()), ("左边", "right"), "两块的输入框串了");
    u.scroll_to(0, 500);
    u.scroll_to(1, 200);
    let (r0, r1) = (u.rows(0), u.rows(1));
    println!("左边造的行 {:?}…，右边 {:?}…", r0.first(), r1.first());
    assert!(r0.contains(&500) && !r0.contains(&0) && !r0.contains(&200), "左边的行不对：{r0:?}");
    assert!(
        r1.contains(&200) && !r1.contains(&0) && !r1.contains(&500),
        "右边的行不对（跟着左边滚了？）：{r1:?}"
    );

    let same = |u: &Ui, what: &str| {
        assert_eq!(made(), n, "{what}：插件界面重造了");
        assert_eq!((u.field(0).as_str(), u.field(1).as_str()), ("左边", "right"), "{what}：输入框的字没了");
        assert!(u.rows(0).contains(&500) && u.rows(1).contains(&200), "{what}：列表的位置没了");
    };
    // 选中
    u.app(|a| a.focus(1));
    u.app(|a| a.focus(0));
    same(&u, "改选中");
    // 标题
    u.app(|a| {
        a.views.get_mut(&0).unwrap().title = "改过的名字".into();
        a.relayout();
    });
    assert_eq!(u.chrome(0).title, "改过的名字");
    same(&u, "改标题");
    // 大小和状态：拖窄到小于清单里的最小宽度 300 →「太窄」，再拖回来
    let x0 = u.app(|a| a.arrange().1[0].rect.x);
    u.app(|a| a.drag(0, 8.0 + 200.0));
    assert_eq!(u.chrome(0).ui, 3, "比最小尺寸窄却没显示「太窄」");
    assert!(u.chrome(0).note.contains("300"), "{}", u.chrome(0).note);
    u.shot();
    u.app(|a| a.drag(0, x0 + 4.0));
    assert_eq!(u.chrome(0).ui, 1);
    same(&u, "改大小和状态");

    // 关掉第一块：第二块不重造，照常能用
    assert!(u.app(|a| a.close(0)));
    u.shot();
    assert_eq!(made(), n, "关掉第一块，第二块重造了");
    assert_eq!(plugui::instances().len(), 1, "关掉的那块的实例还活着");
    assert_eq!(u.field(1), "right");
    u.type_into(1, "!");
    assert_eq!(u.field(1), "right!", "关掉第一块以后第二块不能打字");
    assert!(u.rows(1).contains(&200));
}

/// E7 + F3「界面文件写错」里不需要进程的那一半：只有它那块显示错误和前 5 条；别的分区字还在、不重造；改对后「重新加载」能用。
#[test]
fn plugui_bad_file_stays_in_its_pane() {
    let u = Ui::open(false);
    assert!(u.app(|a| a.split(0, true)));
    assert!(u.app(|a| a.split(1, false)));
    u.load(0, &folder("ok-field")).unwrap();
    u.load(1, &folder("ok-field")).unwrap();
    u.type_into(0, "甲");
    u.type_into(1, "乙");
    let n = made();

    let t = Temp::new("badui");
    t.write("ui/main.slint", &std::fs::read_to_string(folder("bad-many/ui/main.slint")).unwrap());
    let e = u.load(2, &t.0).expect_err("bad-many 竟然编过了");
    assert_eq!(e.len(), 7, "{e:?}");
    let c = u.chrome(2);
    assert_eq!(c.ui, 2, "分区没显示「界面文件有错」");
    let lines: Vec<&str> = c.note.lines().collect();
    assert_eq!(lines, e[..5].iter().map(String::as_str).collect::<Vec<_>>(), "分区里不是前 5 条");
    assert_eq!(
        uniq(
            u.all("重新加载")
                .into_iter()
                .filter(|e| format!("{:?}", e.accessible_role()) == "Some(Button)")
                .collect()
        )
        .len(),
        1,
        "只有出错的那块该有「重新加载」"
    );
    assert_eq!(u.chrome(0).ui, 1);
    assert_eq!(u.chrome(1).ui, 1);
    assert_eq!(made(), n, "别的分区重造了");
    assert_eq!((u.field(0).as_str(), u.field(1).as_str()), ("甲", "乙"), "别的分区的字没了");
    assert_eq!(uniq(u.all("界面文件有错")).len(), 1, "「界面文件有错」不是只出现在那一块");

    // 改对，点「重新加载」
    t.write("ui/main.slint", &std::fs::read_to_string(folder("ok-field/ui/main.slint")).unwrap());
    let b = Ui::rect(
        &u.all("重新加载")
            .into_iter()
            .find(|e| format!("{:?}", e.accessible_role()) == "Some(Button)")
            .unwrap(),
    );
    u.click(b.cx(), b.cy());
    u.shot();
    assert_eq!(u.chrome(2).ui, 1, "改对以后重新加载还是错");
    assert_eq!(made(), n + 1, "重新加载应该只造它自己那一个");
    assert!(u.all("重新加载").is_empty());
    u.type_into(2, "丙");
    assert_eq!((u.field(0).as_str(), u.field(1).as_str(), u.field(2).as_str()), ("甲", "乙", "丙"));
}

/// 放进分区以后还守风格：用了各种元件的界面，没有事时彩色像素 0 个。
#[test]
fn plugui_parts_have_no_color_at_rest() {
    for dark in [false, true] {
        let u = Ui::open(dark);
        u.load(0, &folder("ok-parts")).unwrap();
        // 确实放进去了：插件界面里的字和按钮在
        u.in_inst(0, "各种元件");
        u.in_inst(0, "主要");
        let s = u.shot();
        if let Ok(d) = std::env::var("FINYARD_DUMP") {
            s.save(&PathBuf::from(d).join(format!("plugui-parts-{}.png", if dark { "dark" } else { "light" })));
        }
        let c = s.pixels();
        println!("{} ok-parts：彩色 {}，底色 {} 种", if dark { "深色" } else { "浅色" }, c.colored, c.big_colors);
        assert_eq!(c.colored, 0, "插件界面没有事时有彩色：{c:?}");
        // 插件界面的根不铺底色：内容区里空着的地方是纸的颜色
        let (x, _) = u.content_point(0);
        let bottom = u.app(|a| a.arrange().0[0].1.y + a.arrange().0[0].1.h) - 10.0;
        assert_eq!(s.at(x, bottom), {
            let c = theme_rgb(dark, "sheet-focus");
            [c.red(), c.green(), c.blue()]
        });
    }
}
