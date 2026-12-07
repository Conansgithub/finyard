//! 插件的界面文件：运行时查、编、造实例（设计说明 E6、E7，做法 A）。
//!
//! 编之前先按语法查每一个会被读进来的文件，查过的内容留在内存里；编译器读文件全部经钩子，
//! 钩子只交出元件库和这些查过的内容，别的一律报错。语法检查不过时编译器根本不调。
#![allow(deprecated)] // slint::ComponentFactory 被标成「误公开的实验类型」，做法 A 就靠它

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use i_slint_compiler::diagnostics::BuildDiagnostics;
use i_slint_compiler::parser::{NodeOrToken, SyntaxKind, SyntaxNode, parse};
use i_slint_compiler::pathutils::{clean_path, dirname, join};
use slint::ComponentHandle;
use slint_interpreter::{ComponentDefinition, ComponentInstance, Value};

/// 元件库的源码。主窗口（`ui/main.slint` 经 `slint!` 宏）导入的是同一个文件，不分叉。
pub const LIB_SRC: &str = include_str!("../ui/finyard.slint");
/// `@finyard` 在解释器里映射到的路径。磁盘上没有它，钩子收到恰好这个路径时交出 `LIB_SRC`。
pub const LIB_PATH: &str = "/__finyard__/lib.slint";
/// 一次编译读进来的插件文件加起来的上限（E6 第 5 条）。
pub const MAX_BYTES: u64 = 512 * 1024;
/// 分区里列出的错误条数（E7）。
pub const SHOWN_ERRORS: usize = 5;
/// 组件一个引用一个，最长多少层（任务 23，R1-4）。实测 1000 层编 11 秒、2000 层 90 秒，都不崩，但界面线程卡住；
/// 250 层不到 1 秒。定 64，写在 `docs/protocol.md`。
pub const MAX_CHAIN: u64 = 64;
/// 组件全部展开以后一共多少个元件（任务 23）。每层放两个上一层的写法，链很短，元件数却是 2 的层数次方：
/// 实测 13 万个编 0.10 秒、26 万个 0.42 秒、100 万个 1.7 秒（内存 600 MB）。定 65536，编在 200 毫秒以内。
pub const MAX_ELEMENTS: u64 = 1 << 16;

/// 编出来的插件界面。
pub struct Compiled {
    pub def: ComponentDefinition,
    /// 从查第一个文件到编完，毫秒。
    pub ms: f64,
}

thread_local! {
    /// 调了几次编译器。测试用它证明「语法检查不过时编译器没被调用」。
    pub static COMPILER_CALLS: Cell<u64> = const { Cell::new(0) };
    /// 钩子收到过的路径，按先后。测试用。
    pub static HOOK_PATHS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// 只给量崩溃点用（任务 18）：关掉嵌套深度的上限，看没有它时多深会崩。正式路径上永远是 false
    pub static NO_DEPTH_LIMIT: Cell<bool> = const { Cell::new(false) };
    /// 造过几个界面实例（和 `INSTANCE_NEW` 一一对应）。
    pub static INSTANCES_MADE: Cell<u64> = const { Cell::new(0) };
    /// 活着的界面实例：(分区, 视图, 实例)。实例归 ComponentContainer 管，这里只拿弱引用。
    static INSTANCES: RefCell<Vec<(u64, u64, slint::Weak<ComponentInstance>)>> = const { RefCell::new(Vec::new()) };
    /// 当前整套主题，按 `Theme` 的属性名。新建实例时先设它。
    static THEME: RefCell<Vec<(String, Value)>> = const { RefCell::new(Vec::new()) };
}

/// 查、编一个插件的界面。`id` 只用来给包装源码起名。出错时返回给人看的错误，每条「文件:行:列 说明」。
pub fn compile(id: &str, dir: &Path, ui_file: &str) -> Result<Compiled, Vec<String>> {
    let t = std::time::Instant::now();
    let checked = check(dir, ui_file)?;
    let root_path = PathBuf::from(format!("/__finyard__/root-{}.slint", safe_name(id)));
    let src = wrapper(&checked.main)?;
    let r = build(src, root_path, checked.files);
    let errors: Vec<String> = r
        .diagnostics()
        .filter(|d| d.level() == slint_interpreter::DiagnosticLevel::Error)
        .map(|d| {
            let (line, col) = d.line_column();
            let file = d.source_file().map_or_else(String::new, |f| shown(&checked.dir, f));
            format!("{file}:{line}:{col} {}", d.message())
        })
        .collect();
    if !errors.is_empty() || r.has_errors() {
        return Err(if errors.is_empty() {
            vec!["编译失败，没有说明".into()]
        } else {
            errors
        });
    }
    let def = r.component("PluginRoot").ok_or_else(|| vec!["包装源码里没有 PluginRoot".to_string()])?;
    Ok(Compiled {
        def,
        ms: t.elapsed().as_secs_f64() * 1e3,
    })
}

/// 包装源码（E6）：`Theme` 只从 `@finyard` 导入再导出，插件冒不了名；`Main` 直接继承 `FocusScope`，所以 `restore-focus()` 一定编得过。
/// 根是 `Window`：ComponentContainer 只在嵌入的根是 Window 时把宽高绑到容器上（原型 3 第 8 节第 1 条）。
fn wrapper(main: &Path) -> Result<String, Vec<String>> {
    let p = main.to_str().ok_or_else(|| vec![format!("{}：路径不是 UTF-8", main.display())])?;
    if p.chars().any(char::is_control) {
        return Err(vec![format!("{p}：路径里有控制字符")]);
    }
    let p = p.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "import {{ Theme }} from \"@finyard\";\n\
         import {{ Main, Bridge }} from \"{p}\";\n\
         export {{ Theme, Bridge }}\n\
         export component PluginRoot inherits Window {{\n\
         \x20   background: transparent;\n\
         \x20   public function restore-focus() {{ main.focus(); }}\n\
         \x20   main := Main {{ x: 0; y: 0; width: root.width; height: root.height; }}\n\
         }}\n"
    ))
}

/// 交给编译器。钩子只认 `LIB_PATH` 和查过的文件；别的返回 `Some(Err)`：返回 `None` 编译器会自己去读磁盘。
pub fn build(src: String, root_path: PathBuf, files: HashMap<PathBuf, String>) -> slint_interpreter::CompilationResult {
    let mut c = slint_interpreter::Compiler::default();
    let config = c.compiler_configuration(i_slint_core::InternalToken);
    // 实验特性一律关：配置默认照进程的环境变量 SLINT_ENABLE_EXPERIMENTAL_FEATURES 开，
    // 而 build.rs 为主窗口设的这个变量，cargo run、cargo test 运行时也带着；用户的环境里也可能有。
    config.enable_experimental = false;
    // 离屏测试按名字找插件界面里的元件，要带调试信息。只限测试：任务 12 的检查用发行版构建量时间，也要找元件
    config.debug_info = cfg!(test);
    c.set_include_paths(vec![]);
    c.set_library_paths(HashMap::from([("finyard".to_string(), PathBuf::from(LIB_PATH))]));
    let files = Rc::new(files);
    c.set_file_loader(move |p| {
        HOOK_PATHS.with(|h| h.borrow_mut().push(p.to_path_buf()));
        let r = if p == Path::new(LIB_PATH) {
            Ok(LIB_SRC.to_string())
        } else if let Some(s) = files.get(p) {
            Ok(s.clone())
        } else {
            Err(std::io::Error::other(format!("不准读这个文件：{}", p.display())))
        };
        Box::pin(std::future::ready(Some(r)))
    });
    COMPILER_CALLS.set(COMPILER_CALLS.get() + 1);
    spin(c.build_from_source(src, root_path))
}

/// 钩子是同步的，编译的 future 一轮就完，不用真的执行器。
fn spin<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn safe_name(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' })
        .collect()
}

/// 错误里显示的文件名：插件文件夹里的写相对路径。
fn shown(dir: &Path, f: &Path) -> String {
    f.strip_prefix(dir).unwrap_or(f).display().to_string()
}

// ---------------- 语法检查（E6 的 5 条） ----------------

pub struct Checked {
    /// 插件文件夹，绝对路径，没解开软链接（和编译器算路径的方式一样）。
    pub dir: PathBuf,
    /// 界面文件，同上。
    pub main: PathBuf,
    /// 查过的全部文件：编译器会用的路径 → 内容。
    pub files: HashMap<PathBuf, String>,
}

struct Checker {
    dir: PathBuf,
    dir_canon: PathBuf,
    errors: Vec<String>,
    bytes: u64,
    /// 每个组件定义：名字、在文件里的位置、里面每个元件的类型名（`inherits` 的那个也算）、在哪个文件
    comps: Vec<(String, usize, Vec<String>, PathBuf)>,
    /// 每个文件里的名字怎么找（任务 25，S3）。名字都照 Slint 归一过（S2）
    scopes: HashMap<PathBuf, Scope>,
}

/// 一个文件里的名字（任务 25，S3）：照 Slint 的规矩，先找本文件定义的，再找导入的；别的文件导入时只看导出的。
#[derive(Default)]
struct Scope {
    /// 本文件定义的组件 → `comps` 里的号
    local: HashMap<String, usize>,
    /// `import { A as B } from "f"`：B → (f, A)
    imports: HashMap<String, (PathBuf, String)>,
    /// 导出名 → 本文件里的名字（`export component X`、`export { A as B }`），或者别的文件导出的名字（`export { A as B } from "f"`）
    exports: HashMap<String, (Option<PathBuf>, String)>,
    /// `export * from "f"`
    star: Option<PathBuf>,
    /// 最后一个组件：没写导出时 Slint 照旧把它导出（已不推荐）
    last: Option<String>,
    /// 报过同名定义了
    dup: bool,
}

/// 从界面文件开始，顺着导入和重新导出把会读进来的文件都查一遍。
pub fn check(dir: &Path, ui_file: &str) -> Result<Checked, Vec<String>> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let dir = clean_path(&join(&cwd, dir).unwrap_or_else(|| dir.to_path_buf()));
    let dir_canon = dir.canonicalize().map_err(|e| vec![format!("{}：{e}", dir.display())])?;
    let mut ck = Checker {
        dir: dir.clone(),
        dir_canon,
        errors: vec![],
        bytes: 0,
        comps: vec![],
        scopes: HashMap::new(),
    };
    let main = match join(&dir, Path::new(ui_file)).map(|p| clean_path(&p)) {
        Some(p) => p,
        None => return Err(vec![format!("{ui_file}：路径不对")]),
    };
    if let Err(e) = ck.inside(&main) {
        return Err(vec![format!("{ui_file}：{e}")]);
    }
    let mut files = HashMap::new();
    let mut queue = vec![main.clone()];
    while let Some(path) = queue.pop() {
        if files.contains_key(&path) {
            continue;
        }
        let name = shown(&dir, &path);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        // 先算字节数再读，免得把一个大文件整个读进来
        ck.bytes += size;
        if ck.bytes > MAX_BYTES {
            ck.errors
                .push(format!("{name}:1:1 界面文件加起来超过 512 KB（到这个文件已有 {} 字节）", ck.bytes));
            break;
        }
        let src = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                ck.errors.push(format!("{name}:1:1 读不出来：{e}"));
                continue;
            }
        };
        // E6 第 9 条：语法分析是递归的，嵌套太深会把界面线程的栈撑爆。先用不递归的词法分析数一遍，超了不交给它
        if let Some((line, col, why)) = crate::uirules::too_deep(&src).filter(|_| !NO_DEPTH_LIMIT.get()) {
            ck.errors.push(format!("{name}:{line}:{col} {why}"));
            files.insert(path, src);
            continue;
        }
        let mut d = BuildDiagnostics::default();
        let root = parse(src.clone(), Some(&path), &mut d);
        if d.has_errors() {
            for e in d.iter() {
                let (line, col) = e.line_column();
                ck.errors.push(format!("{name}:{line}:{col} 语法错：{}", e.message()));
            }
        } else if let Some(at) = crate::uirules::tree_too_deep(&root).filter(|_| !NO_DEPTH_LIMIT.get()) {
            // 连着的算式不带括号，语法树也会很深；下面的检查是递归着走树的
            let (line, col) = crate::uirules::line_col(&src, at);
            ck.errors
                .push(format!("{name}:{line}:{col} 写得太深：语法树超过 {} 层", crate::uirules::MAX_TREE));
        } else {
            ck.walk(&root, &path, &name, &src, &mut queue);
            if path == main {
                ck.main_exports(&root, &name);
            }
        }
        files.insert(path, src);
    }
    if ck.errors.is_empty() && !NO_DEPTH_LIMIT.get() {
        ck.graph_limits(&files);
    }
    if ck.errors.is_empty() {
        Ok(Checked { dir, main, files })
    } else {
        Err(ck.errors)
    }
}

impl Checker {
    /// 路径按字面在插件文件夹里，是普通文件，并且从文件夹往下每一级解开软链接后都还在文件夹里。
    fn inside(&self, p: &Path) -> Result<(), String> {
        let rel = p.strip_prefix(&self.dir).map_err(|_| "不在插件文件夹里".to_string())?;
        let mut cur = self.dir.clone();
        for part in rel.components() {
            cur.push(part);
            let c = cur.canonicalize().map_err(|e| format!("找不到（{e}）"))?;
            if !c.starts_with(&self.dir_canon) {
                return Err("解开软链接后不在插件文件夹里".into());
            }
        }
        if !cur.is_file() {
            return Err("不是普通文件".into());
        }
        Ok(())
    }

    fn walk(&mut self, n: &SyntaxNode, path: &Path, name: &str, src: &str, queue: &mut Vec<PathBuf>) {
        match n.kind() {
            SyntaxKind::ImportSpecifier => {
                if child(n, SyntaxKind::ImportIdentifierList).is_none() {
                    // 不顺着去读：那是字体之类，不是 .slint
                    self.err(name, src, n, "不准导入字体或别的文件：import 要带 { 名字 }".into());
                } else if let Some(from) = self.source(n, path, name, src, queue) {
                    for i in n.descendants().filter(|i| i.kind() == SyntaxKind::ImportIdentifier) {
                        let get = |k| child(&i, k).and_then(|d| ident(&d));
                        if let Some(ext) = get(SyntaxKind::ExternalName) {
                            let int = get(SyntaxKind::InternalName).unwrap_or_else(|| ext.clone());
                            self.scope(path).imports.insert(int, (from.clone(), ext));
                        }
                    }
                }
            }
            SyntaxKind::ExportsList => {
                let from = child(n, SyntaxKind::ExportModule).map(|m| (self.source(&m, path, name, src, queue), m));
                if let Some((Some(f), m)) = &from
                    && m.children_with_tokens().any(|t| t.kind() == SyntaxKind::Star)
                {
                    self.scope(path).star = Some(f.clone());
                }
                for e in n.children().filter(|e| e.kind() == SyntaxKind::ExportSpecifier) {
                    let get = |k| child(&e, k).and_then(|d| ident(&d));
                    if let Some(int) = get(SyntaxKind::ExportIdentifier) {
                        let ext = get(SyntaxKind::ExportName).unwrap_or_else(|| int.clone());
                        match &from {
                            None => self.scope(path).exports.insert(ext, (None, int)),
                            Some((Some(f), _)) => self.scope(path).exports.insert(ext, (Some(f.clone()), int)),
                            // 从元件库转手的：不认识的元件
                            Some((None, _)) => None,
                        };
                    }
                }
                if let Some(c) = child(n, SyntaxKind::Component)
                    .and_then(|c| child(&c, SyntaxKind::DeclaredIdentifier))
                    .and_then(|d| ident(&d))
                {
                    self.scope(path).exports.insert(c.clone(), (None, c));
                }
            }
            // `Main inherits FocusScope` 得是 Slint 自带的那个：换成别的，包装源码里交还焦点的那一句编不过（E5、E6 第 4 条）
            SyntaxKind::ImportIdentifier | SyntaxKind::Component => {
                let local = [SyntaxKind::InternalName, SyntaxKind::DeclaredIdentifier, SyntaxKind::ExternalName]
                    .into_iter()
                    .find_map(|k| child(n, k))
                    .and_then(|d| ident(&d));
                if local.as_deref() == Some("FocusScope") {
                    self.err(
                        name,
                        src,
                        n,
                        "不准自己定义或导入叫 FocusScope 的元件：Main 要继承 Slint 自带的 FocusScope，主程序才能把键盘焦点交还给它".into(),
                    );
                }
            }
            _ => {}
        }
        // 任务 23（R1-4）：记下组件之间的引用，读完全部文件以后不递归地算（graph_limits）
        match n.kind() {
            SyntaxKind::Component if ident(n).as_deref() != Some("global") => {
                if let Some(cname) = child(n, SyntaxKind::DeclaredIdentifier).and_then(|d| ident(&d)) {
                    let types = n
                        .descendants()
                        .filter(|e| e.kind() == SyntaxKind::Element)
                        .filter_map(|e| child(&e, SyntaxKind::QualifiedName).and_then(|q| ident(&q)))
                        .collect();
                    // 只记位置，报错时才算行列：每个都从头数行，组件多时是平方的（任务 25）
                    let at = usize::from(n.text_range().start());
                    // 任务 25（S4）：同一个文件里同名定义两次算错（Slint 只警告、后一个顶掉前一个），图里每个名字只有一个
                    let i = self.comps.len();
                    let sc = self.scope(path);
                    sc.last = Some(cname.clone());
                    // 每个文件只报第一处
                    if sc.local.insert(cname.clone(), i).is_some() && !std::mem::replace(&mut sc.dup, true) {
                        self.err(name, src, n, format!("组件 {cname} 在这个文件里定义了不止一次"));
                    }
                    self.comps.push((cname, at, types, path.to_path_buf()));
                }
            }
            _ => {}
        }
        match n.kind() {
            SyntaxKind::AtImageUrl => self.err(name, src, n, "不准用 @image-url：第 1 步没有图片".into()),
            // E6 第 7、8 条：名单和 ui-check 共用（uirules.rs）
            SyntaxKind::Element => {
                if let Some((_, msg)) = crate::uirules::banned(n) {
                    self.err(name, src, n, msg.into());
                }
            }
            _ => {}
        }
        for c in n.children() {
            self.walk(&c, path, name, src, queue);
        }
    }

    fn scope(&mut self, path: &Path) -> &mut Scope {
        self.scopes.entry(path.to_path_buf()).or_default()
    }

    /// 导入、重新导出的来源（E6 第 1 条）。是插件自己的文件就返回它的路径。
    fn source(&mut self, n: &SyntaxNode, path: &Path, name: &str, src: &str, queue: &mut Vec<PathBuf>) -> Option<PathBuf> {
        let lit = n.children_with_tokens().find_map(|c| match c {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::StringLiteral => Some(t.text().to_string()),
            _ => None,
        })?;
        let Some(spec) = i_slint_compiler::literals::unescape_string(&lit) else {
            self.err(name, src, n, format!("来源 {lit} 读不懂"));
            return None;
        };
        let spec = spec.as_str();
        if spec == "@finyard" {
            return None;
        }
        if spec.starts_with('@') {
            self.err(name, src, n, format!("只准从 @finyard 导入库，不准 \"{spec}\""));
            return None;
        }
        let base = Path::new(spec).file_name().and_then(|f| f.to_str()).unwrap_or("");
        // 这些名字编译器认成自带的库，不经过钩子
        if ["std-widgets.slint", "std-widgets-impl.slint", "style-base.slint"].contains(&base) || spec.contains(':') {
            self.err(name, src, n, format!("不准导入 Slint 自带的库 \"{spec}\""));
            return None;
        }
        let Some(p) = join(&dirname(path), Path::new(spec)).map(|p| clean_path(&p)) else {
            self.err(name, src, n, format!("\"{spec}\" 路径不对"));
            return None;
        };
        match self.inside(&p) {
            Ok(()) => {
                queue.push(p.clone());
                Some(p)
            }
            Err(e) => {
                self.err(name, src, n, format!("\"{spec}\" {e}"));
                None
            }
        }
    }

    /// E6 第 4 条：界面文件导出 `component Main inherits FocusScope` 和 `global Bridge`。
    fn main_exports(&mut self, root: &SyntaxNode, name: &str) {
        let mut main = None;
        let mut bridge = false;
        for e in root.children().filter(|c| c.kind() == SyntaxKind::ExportsList) {
            let Some(comp) = child(&e, SyntaxKind::Component) else { continue };
            let declared = child(&comp, SyntaxKind::DeclaredIdentifier).and_then(|d| ident(&d));
            let global = ident(&comp).as_deref() == Some("global");
            match declared.as_deref() {
                Some("Bridge") if global => bridge = true,
                Some("Main") if !global => {
                    let base = child(&comp, SyntaxKind::Element)
                        .and_then(|el| child(&el, SyntaxKind::QualifiedName))
                        .map(|q| q.text().to_string());
                    let inherits = comp
                        .children_with_tokens()
                        .any(|c| matches!(&c, NodeOrToken::Token(t) if t.text() == "inherits"));
                    main = Some(inherits && base.as_deref().map(str::trim) == Some("FocusScope"));
                }
                _ => {}
            }
        }
        match main {
            None => self.errors.push(format!("{name}:1:1 没有导出 component Main")),
            Some(false) => self
                .errors
                .push(format!("{name}:1:1 Main 要直接继承 FocusScope：export component Main inherits FocusScope")),
            Some(true) => {}
        }
        if !bridge {
            self.errors.push(format!("{name}:1:1 没有导出 global Bridge"));
        }
    }

    /// 组件一个引用一个最长多少层、全部展开以后多少个元件（任务 23，R1-4）。Slint 编译器展开组件是递归的，
    /// 这两样太大时会把界面线程卡很久。这里不递归：先照 Slint 的规矩把每个元件的类型名找到具体哪个定义（`resolve`），
    /// 再用自己的栈按依赖顺序算。每个组件进栈时就标上，只算一次，时间和内存跟组件数加引用数成正比（任务 25，S4）。
    /// 找不到的（自带元件、元件库的、解析不出来的）算 1 个、0 层。绕回自己的（环）算错。
    fn graph_limits(&mut self, files: &HashMap<PathBuf, String>) {
        let at = |i: usize| {
            let (_, off, _, f) = &self.comps[i];
            let (line, col) = crate::uirules::line_col(files.get(f).map_or("", |s| s.as_str()), *off);
            format!("{}:{line}:{col}", shown(&self.dir, f))
        };
        let mut cache = HashMap::new();
        let edges: Vec<Vec<Option<usize>>> = (0..self.comps.len())
            .map(|i| {
                let (_, _, types, file) = &self.comps[i];
                let sc = &self.scopes[file];
                // 任务 27：Slint 先解析组件、再登记它的名字，所以组件里只认它前面定义的本地组件，自己和后面的看导入的
                let first = |t: &String| match sc.local.get(t) {
                    Some(&j) if j < i => Some(j),
                    _ => sc.imports.get(t).and_then(|(f, n)| self.resolve(&mut cache, f, n, true)),
                };
                types.iter().map(first).collect()
            })
            .collect();
        let n = self.comps.len();
        // (链长, 展开后的元件数)
        let mut memo: Vec<Option<(u64, u64)>> = vec![None; n];
        let mut open = vec![false; n];
        for start in 0..n {
            if memo[start].is_some() {
                continue;
            }
            // (组件, 下一条看哪个引用)
            let mut stack = vec![(start, 0usize)];
            open[start] = true;
            while let Some((i, k)) = stack.last_mut() {
                let i = *i;
                if let Some(e) = edges[i].get(*k) {
                    *k += 1;
                    if let Some(j) = *e {
                        if open[j] {
                            let e = format!("{} 组件 {} 绕回了自己（{}）", at(i), self.comps[i].0, self.comps[j].0);
                            self.errors.push(e);
                            return;
                        }
                        if memo[j].is_none() {
                            open[j] = true;
                            stack.push((j, 0));
                        }
                    }
                    continue;
                }
                let (mut chain, mut size) = (0u64, 0u64);
                for e in &edges[i] {
                    let (c, s) = e.and_then(|j| memo[j]).unwrap_or((0, 1));
                    chain = chain.max(c);
                    size = size.saturating_add(s);
                }
                memo[i] = Some((chain + 1, size));
                open[i] = false;
                stack.pop();
            }
        }
        let worst = |k: fn(&(u64, u64)) -> u64| (0..n).filter_map(|i| memo[i].map(|m| (k(&m), i))).max();
        if let Some((c, i)) = worst(|m| m.0).filter(|w| w.0 > MAX_CHAIN) {
            let e = format!("{} 组件一个引用一个超过 {MAX_CHAIN} 层（{} 往下有 {c} 层）", at(i), self.comps[i].0);
            self.errors.push(e);
        }
        if let Some((s, i)) = worst(|m| m.1).filter(|w| w.0 > MAX_ELEMENTS) {
            let s = if s == u64::MAX { "很多".to_string() } else { s.to_string() };
            let e = format!("{} 组件全部展开以后超过 {MAX_ELEMENTS} 个元件（{} 展开有 {s} 个）", at(i), self.comps[i].0);
            self.errors.push(e);
        }
    }

    /// 文件 `file` 里写的名字 `name` 是哪个组件（任务 25，S3）。`export` 为真时找的是它导出的名字。照 Slint：本文件定义的（文件读完时的）、导入的；
    /// 导入时到那个文件的导出里找：本文件的名字、`export … from` 转手、`export *`，都没有再看没写导出时默认导出的最后一个。
    /// 不递归，绕圈了就当找不到。找过的（文件、名字、是不是导出）都记进 `cache`，每样只走一次。
    fn resolve(&self, cache: &mut HashMap<(PathBuf, String, bool), Option<usize>>, file: &Path, name: &str, export: bool) -> Option<usize> {
        let (mut f, mut name, mut export) = (file.to_path_buf(), name.to_string(), export);
        let mut path = vec![];
        let mut seen = std::collections::HashSet::new();
        let found = loop {
            let key = (f.clone(), name.clone(), export);
            if let Some(r) = cache.get(&key) {
                break *r;
            }
            if !seen.insert(key.clone()) {
                break None;
            }
            path.push(key);
            let Some(sc) = self.scopes.get(&f) else { break None };
            let next = if !export {
                if let Some(&i) = sc.local.get(&name) {
                    break Some(i);
                }
                sc.imports.get(&name).map(|(p, n)| (p.clone(), n.clone(), true))
            } else if let Some((from, n)) = sc.exports.get(&name) {
                Some((from.clone().unwrap_or_else(|| f.clone()), n.clone(), from.is_some()))
            } else if let Some(p) = &sc.star {
                Some((p.clone(), name.clone(), true))
            } else if sc.last.as_ref() == Some(&name) {
                Some((f.clone(), name.clone(), false))
            } else {
                None
            };
            let Some(next) = next else { break None };
            (f, name, export) = next;
        };
        for k in path {
            cache.insert(k, found);
        }
        found
    }

    fn err(&mut self, name: &str, src: &str, n: &SyntaxNode, msg: String) {
        let off = usize::from(n.text_range().start()).min(src.len());
        let before = &src[..off];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        self.errors.push(format!("{name}:{line}:{col} {msg}"));
    }
}

fn child(n: &SyntaxNode, k: SyntaxKind) -> Option<SyntaxNode> {
    n.children().find(|c| c.kind() == k)
}

/// 第一个标识符，照 Slint 归一（任务 25，S2：`_` 和 `-` 算同一个字）。
fn ident(n: &SyntaxNode) -> Option<String> {
    i_slint_compiler::parser::identifier_text(n).map(Into::into)
}

// ---------------- 实例和主题 ----------------

/// 给 ComponentContainer 的工厂：每造一个实例，先设当前整套主题，再记下来、打 `INSTANCE_NEW`。
pub fn factory(def: ComponentDefinition, pane: u64, view: u64) -> slint::ComponentFactory {
    slint::ComponentFactory::new(move |ctx| {
        let inst = match def.create_embedded(ctx) {
            Ok(i) => i,
            Err(e) => {
                finyard_core::log::log(&format!("造插件界面失败（分区 {pane}）：{e}"));
                return None;
            }
        };
        THEME.with(|t| set_theme(&inst, &t.borrow()));
        INSTANCES.with(|v| {
            let mut v = v.borrow_mut();
            v.retain(|(_, _, w)| w.upgrade().is_some());
            v.push((pane, view, inst.as_weak()));
        });
        INSTANCES_MADE.set(INSTANCES_MADE.get() + 1);
        if crate::trace_on() {
            crate::out(&format!("INSTANCE_NEW {:.1} view={view} pane={pane}", finyard_core::procinfo::mono_ms()));
        }
        Some(inst)
    })
}

/// 换了主题：记下整套值，设到每个活着的实例上。
pub fn theme_changed(values: Vec<(String, Value)>) {
    THEME.with(|t| *t.borrow_mut() = values);
    for inst in instances() {
        THEME.with(|t| set_theme(&inst.2, &t.borrow()));
    }
}

fn set_theme(inst: &ComponentInstance, values: &[(String, Value)]) {
    for (k, v) in values {
        if let Err(e) = inst.set_global_property("Theme", k, v.clone()) {
            finyard_core::log::log(&format!("插件界面的 Theme.{k} 设不进去：{e}"));
        }
    }
}

/// 活着的实例：(分区, 视图, 实例)。
pub fn instances() -> Vec<(u64, u64, ComponentInstance)> {
    INSTANCES.with(|v| v.borrow().iter().filter_map(|(p, view, w)| w.upgrade().map(|i| (*p, *view, i))).collect())
}

/// 某个分区里活着的实例。
#[cfg(test)]
pub fn instance_of(pane: u64) -> Option<ComponentInstance> {
    instances().into_iter().find(|i| i.0 == pane).map(|i| i.2)
}

// ---------------- 接着插件进程的视图（任务 12） ----------------

thread_local! {
    /// 没响应期间界面自己触发、被丢掉的回调（C7）。
    pub static CB_DROPPED: Cell<u64> = const { Cell::new(0) };
    /// 发给插件进程的回调，不管哪个（输入框太长不收时，查插件有没有收到 `typed`）。
    pub static CB_SENT: Cell<u64> = const { Cell::new(0) };
}

/// 回调发给谁：插件、代次、视图。
pub struct CbTarget {
    pub host: finyard_core::host::Host,
    pub id: String,
    pub generation: u64,
    pub names: Vec<String>,
}

/// 一个视图在界面这边的全部状态。实例归 ComponentContainer 管，可能晚一点才造、也可能重造，
/// 所以值存在这里：列表是主程序自己拿着的模型（C10），别的属性存当前值，造实例时一并设进去。
pub struct Live {
    pub pane: u64,
    pub view: u64,
    pub lists: HashMap<String, Rc<slint::VecModel<Value>>>,
    pub scalars: RefCell<HashMap<String, Value>>,
    pub inst: RefCell<Option<slint::Weak<ComponentInstance>>>,
    pub cb: Option<CbTarget>,
    /// 插件没响应：界面自己触发的回调丢掉
    pub unresponsive: Rc<Cell<bool>>,
}

impl Live {
    pub fn instance(&self) -> Option<ComponentInstance> {
        self.inst.borrow().as_ref().and_then(|w| w.upgrade())
    }
}

/// 视图的工厂：造实例时先设主题，再把列表模型（只设这一次）、当前值、回调接上。
pub fn live_factory(def: ComponentDefinition, live: Rc<Live>) -> slint::ComponentFactory {
    slint::ComponentFactory::new(move |ctx| {
        let inst = match def.create_embedded(ctx) {
            Ok(i) => i,
            Err(e) => {
                finyard_core::log::log(&format!("造插件界面失败（视图 {}）：{e}", live.view));
                return None;
            }
        };
        THEME.with(|t| set_theme(&inst, &t.borrow()));
        for (name, m) in &live.lists {
            if let Err(e) = inst.set_global_property("Bridge", name, Value::Model(slint::ModelRc::from(m.clone()))) {
                finyard_core::log::log(&format!("视图 {} 的列表 {name} 设不进去：{e}", live.view));
            }
        }
        for (name, v) in live.scalars.borrow().iter() {
            let _ = inst.set_global_property("Bridge", name, v.clone());
        }
        if let Some(cb) = &live.cb {
            for name in &cb.names {
                let (host, id, generation, view, name2) = (cb.host.clone(), cb.id.clone(), cb.generation, live.view, name.clone());
                let flag = live.unresponsive.clone();
                let r = inst.set_global_callback("Bridge", name, move |args| {
                    if flag.get() {
                        CB_DROPPED.set(CB_DROPPED.get() + 1);
                        host.cb_dropped(&id, generation);
                        return Value::Void;
                    }
                    let msg = finyard_core::proto::HostMsg::Cb {
                        view,
                        name: name2.clone(),
                        args: args.iter().map(crate::bridge::to_json).collect(),
                    };
                    host.send(&id, generation, &msg);
                    CB_SENT.set(CB_SENT.get() + 1);
                    Value::Void
                });
                if let Err(e) = r {
                    finyard_core::log::log(&format!("视图 {view} 的回调 {name} 接不上：{e}"));
                }
            }
        }
        *live.inst.borrow_mut() = Some(inst.as_weak());
        INSTANCES.with(|v| {
            let mut v = v.borrow_mut();
            v.retain(|(_, _, w)| w.upgrade().is_some());
            v.push((live.pane, live.view, inst.as_weak()));
        });
        INSTANCES_MADE.set(INSTANCES_MADE.get() + 1);
        if crate::trace_on() {
            crate::out(&format!(
                "INSTANCE_NEW {:.1} view={} pane={}",
                finyard_core::procinfo::mono_ms(),
                live.view,
                live.pane
            ));
        }
        Some(inst)
    })
}
