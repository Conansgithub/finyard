//! ui-check 的规则（设计说明 E9「查界面文件怎么查」）。用 Slint 自己的语法分析器读成语法树再查，不在原文里搜字。
//! 自己会动的写法三种都不准：`Timer`、无限循环的 `animate`、`animation-tick()`。
//! 名字先归一：下划线当成短横。例外按语法位置认：
//! - 元件库（文件名 finyard.slint）里 `Icon` 的线宽 1.5px、字重 400 和 600、`global Theme` 里的默认值；
//! - 样张（文件名 gallery.slint，只给检查和看图用）不查「库外彩色」「库外状态图标」：它要摆出调色板和全部图标；
//! - 主窗口（文件名 main.slint）里 id 是 `scrim` 的元素的 `background: Theme.desk.with-alpha(0.78)`（确认框遮罩）。
//!
//! 管样子的属性的值只准由这几样拼成：`Theme` 的键、数字 0、乘除用的纯数字、`transparent`、在这几样之间选的条件式。
//! 值里引用了自己声明的属性时，这个属性在文件里的每一处赋值也照同样的规矩查（防止先存进别的属性再拿去用）。
use std::collections::{HashMap, HashSet};
use std::path::Path;

use i_slint_compiler::diagnostics::BuildDiagnostics;
use i_slint_compiler::parser::{NodeOrToken, SyntaxKind, SyntaxNode, parse};

pub struct Violation {
    pub line: usize,
    pub col: usize,
    pub rule: &'static str,
    pub msg: String,
}

/// 管样子的属性（E9 最后一条）。宽、高、位置这些排法不在里面。
const STYLE: &[&str] = &[
    "background",
    "color",
    "border-color",
    "border-width",
    "border-radius",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "font-size",
    "font-family",
    "font-weight",
    "padding",
    "padding-left",
    "padding-right",
    "padding-top",
    "padding-bottom",
    "spacing",
    "spacing-horizontal",
    "spacing-vertical",
    "stroke",
    "stroke-width",
    "fill",
    "selection-background-color",
    "selection-foreground-color",
    "letter-spacing",
];

/// 彩色的 10 个键：只准在元件库里用。
const CALL_ALERT: &[&str] = &[
    "call",
    "on-call",
    "call-on-ink",
    "call-hover",
    "call-press",
    "alert",
    "on-alert",
    "alert-on-ink",
    "alert-hover",
    "alert-press",
];

/// 8 种状态的形状（「做完」就是对勾，库外准用）：库外只准经 StatusMark 用。
const STATUS_ICONS: &[&str] = &["run", "start", "idle", "ask", "hang", "error", "warn"];

const FONT_SIZES: &[&str] = &["font-small", "font-size", "font-read", "font-strong", "font-title", "font-big"];

fn norm(s: &str) -> String {
    s.trim().replace('_', "-")
}

pub fn dump(src: &str) -> String {
    if let Some((line, col, msg)) = crate::uirules::too_deep(src) {
        return format!("{line}:{col} {msg}\n");
    }
    let mut d = BuildDiagnostics::default();
    let root = parse(src.to_string(), None, &mut d);
    let mut out = String::new();
    fn walk(n: &SyntaxNode, depth: usize, out: &mut String) {
        out.push_str(&format!("{}{:?}\n", "  ".repeat(depth), n.kind()));
        for c in n.children_with_tokens() {
            match c {
                NodeOrToken::Node(c) => walk(&c, depth + 1, out),
                NodeOrToken::Token(t) => {
                    if !t.text().trim().is_empty() {
                        out.push_str(&format!("{}{:?} {:?}\n", "  ".repeat(depth + 1), t.kind(), t.text()));
                    }
                }
            }
        }
    }
    walk(&root, 0, &mut out);
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    /// 管样子的属性的值
    Style,
    /// 乘除的另一边：只准纯数字
    Factor,
}

struct Ctx<'a> {
    src: &'a str,
    lib: bool,
    main: bool,
    // 样张（gallery.slint）：只给检查和看图用。它要把调色板和 13 个图标原样摆出来，
    // 所以只有「库外彩色」「库外状态图标」这两条不查；别的规矩照查。
    gallery: bool,
    out: Vec<Violation>,
    /// 文件里声明过的属性名（归一后）
    decls: HashSet<String>,
    /// 属性名 → 文件里给它赋值的每一处表达式
    bindings: HashMap<String, Vec<SyntaxNode>>,
    pending: Vec<(String, Mode)>,
    done: HashSet<(String, Mode)>,
}

impl Ctx<'_> {
    fn at(&self, n: &SyntaxNode) -> (usize, usize) {
        let off = usize::from(n.text_range().start()).min(self.src.len());
        let before = &self.src[..off];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line, col)
    }

    fn report(&mut self, n: &SyntaxNode, rule: &'static str, msg: String) {
        let (line, col) = self.at(n);
        self.out.push(Violation { line, col, rule, msg });
    }
}

fn first_ident(n: &SyntaxNode) -> Option<String> {
    n.children_with_tokens().find_map(|c| match c {
        NodeOrToken::Token(t) if t.kind() == SyntaxKind::Identifier => Some(t.text().to_string()),
        _ => None,
    })
}

fn child(n: &SyntaxNode, k: SyntaxKind) -> Option<SyntaxNode> {
    n.children().find(|c| c.kind() == k)
}

fn segments(q: &SyntaxNode) -> Vec<String> {
    q.children_with_tokens()
        .filter_map(|c| match c {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::Identifier => Some(norm(t.text())),
            _ => None,
        })
        .collect()
}

fn compact(n: &SyntaxNode) -> String {
    n.text().to_string().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 表达式本身：剥掉 BindingExpression、只包一层的 Expression 和括号。
fn core(n: &SyntaxNode) -> Option<SyntaxNode> {
    let mut n = n.clone();
    loop {
        match n.kind() {
            SyntaxKind::BindingExpression => n = child(&n, SyntaxKind::Expression)?,
            SyntaxKind::Expression => match n.children().next() {
                Some(c) if n.children().count() == 1 => n = c,
                _ => return Some(n),
            },
            _ => return Some(n),
        }
    }
}

/// 数字字面量：(数值, 有没有单位)。
fn number(tok: &str) -> Option<(f64, bool)> {
    let end = tok.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(tok.len());
    tok[..end].parse().ok().map(|v| (v, end < tok.len()))
}

/// Expression 节点里唯一的那个字面量（没有子节点时）。
fn literal(n: &SyntaxNode) -> Option<(SyntaxKind, String)> {
    if n.kind() != SyntaxKind::Expression || n.children().next().is_some() {
        return None;
    }
    n.children_with_tokens().find_map(|c| match c {
        NodeOrToken::Token(t) if !t.text().trim().is_empty() => Some((t.kind(), t.text().to_string())),
        _ => None,
    })
}

fn binary_op(n: &SyntaxNode) -> Option<SyntaxKind> {
    n.children_with_tokens().find_map(|c| match c {
        NodeOrToken::Token(t) if !t.text().trim().is_empty() => Some(t.kind()),
        _ => None,
    })
}

/// 查一个值。不合规时报到 `n` 上，返回 false。
fn value_ok(cx: &mut Ctx, expr: &SyntaxNode, mode: Mode, prop: &str) -> bool {
    let Some(n) = core(expr) else { return true };
    let bad = |cx: &mut Ctx, rule: &'static str| {
        cx.report(&n, rule, format!("{prop}: {}", compact(&n)));
        false
    };
    if let Some((kind, text)) = literal(&n) {
        return match kind {
            SyntaxKind::NumberLiteral => {
                let (v, unit) = number(&text).unwrap_or((1.0, true));
                if v == 0.0 || (mode == Mode::Factor && !unit) {
                    true
                } else {
                    bad(cx, "写死长度")
                }
            }
            SyntaxKind::ColorLiteral => bad(cx, "写死颜色"),
            _ => bad(cx, "不从主题取"),
        };
    }
    match n.kind() {
        SyntaxKind::Expression => {
            // 带括号的一层
            match child(&n, SyntaxKind::Expression) {
                Some(inner) => value_ok(cx, &inner, mode, prop),
                None => bad(cx, "不从主题取"),
            }
        }
        SyntaxKind::QualifiedName => {
            let segs = segments(&n);
            match segs.first().map(String::as_str) {
                Some("Theme") if mode == Mode::Style && segs.len() == 2 => true,
                Some("transparent") if mode == Mode::Style && segs.len() == 1 => true,
                Some("Theme") | Some("transparent") => bad(cx, "不从主题取"),
                _ => {
                    // 引用自己声明的属性：那个属性的每一处赋值也要守规矩
                    let last = segs.last().cloned().unwrap_or_default();
                    if cx.decls.contains(&last) {
                        if cx.done.insert((last.clone(), mode)) {
                            cx.pending.push((last, mode));
                        }
                        true
                    } else if segs.len() == 1 && csscolor(&last) {
                        bad(cx, "写死颜色")
                    } else {
                        bad(cx, "不从主题取")
                    }
                }
            }
        }
        SyntaxKind::UnaryOpExpression => match child(&n, SyntaxKind::Expression) {
            Some(inner) => value_ok(cx, &inner, mode, prop),
            None => bad(cx, "不从主题取"),
        },
        SyntaxKind::ConditionalExpression => {
            let parts: Vec<_> = n.children().filter(|c| c.kind() == SyntaxKind::Expression).collect();
            parts.len() == 3 && {
                let a = value_ok(cx, &parts[1], mode, prop);
                let b = value_ok(cx, &parts[2], mode, prop);
                a && b
            }
        }
        SyntaxKind::BinaryExpression => {
            let parts: Vec<_> = n.children().filter(|c| c.kind() == SyntaxKind::Expression).collect();
            if parts.len() != 2 {
                return bad(cx, "不从主题取");
            }
            match binary_op(&n) {
                Some(SyntaxKind::Plus) | Some(SyntaxKind::Minus) => {
                    let a = value_ok(cx, &parts[0], mode, prop);
                    let b = value_ok(cx, &parts[1], mode, prop);
                    a && b
                }
                Some(SyntaxKind::Star) => {
                    // 一边是纯数字；另一边照原来的规矩
                    let a_factor = is_factor(cx, &parts[0]);
                    let (num, other) = if a_factor { (&parts[0], &parts[1]) } else { (&parts[1], &parts[0]) };
                    let a = value_ok(cx, num, Mode::Factor, prop);
                    let b = value_ok(cx, other, mode, prop);
                    a && b
                }
                Some(SyntaxKind::Div) => {
                    let a = value_ok(cx, &parts[0], mode, prop);
                    let b = value_ok(cx, &parts[1], Mode::Factor, prop);
                    a && b
                }
                _ => bad(cx, "不从主题取"),
            }
        }
        _ => bad(cx, "不从主题取"),
    }
}

/// 不报错地看一眼：这一边像不像纯数字（没有单位的数字、只含这些的条件式和括号）。
fn is_factor(cx: &Ctx, e: &SyntaxNode) -> bool {
    let Some(n) = core(e) else { return false };
    if let Some((SyntaxKind::NumberLiteral, t)) = literal(&n) {
        return number(&t).is_some_and(|(_, unit)| !unit);
    }
    match n.kind() {
        SyntaxKind::ConditionalExpression => {
            let parts: Vec<_> = n.children().filter(|c| c.kind() == SyntaxKind::Expression).collect();
            parts.len() == 3 && is_factor(cx, &parts[1]) && is_factor(cx, &parts[2])
        }
        SyntaxKind::Expression => child(&n, SyntaxKind::Expression).is_some_and(|i| is_factor(cx, &i)),
        SyntaxKind::QualifiedName => {
            let segs = segments(&n);
            segs.first().is_some_and(|s| s != "Theme") && segs.last().is_some_and(|l| cx.decls.contains(l))
        }
        _ => false,
    }
}

fn csscolor(s: &str) -> bool {
    matches!(
        s,
        "red"
            | "green"
            | "blue"
            | "black"
            | "white"
            | "gray"
            | "grey"
            | "yellow"
            | "orange"
            | "purple"
            | "pink"
            | "cyan"
            | "magenta"
            | "brown"
            | "teal"
            | "navy"
            | "lime"
    )
}

/// 一处给属性赋值：按名字查。`el` 是它所在的元素（找 id、所在的组件用）。
fn check_binding(cx: &mut Ctx, name: &str, expr: &SyntaxNode, comp: &str, el_id: Option<&str>) {
    if name.starts_with("drop-shadow") {
        cx.report(expr, "阴影", name.to_string());
        return;
    }
    match name {
        "font-size" | "font-weight" | "font-family" if !cx.lib => {
            cx.report(expr, "库外设字", format!("{name}: {}", compact(expr)));
            return;
        }
        "font-size" => {
            return font_choice(cx, expr, name, &|s: &[String]| {
                s.len() == 2 && s[0] == "Theme" && FONT_SIZES.contains(&s[1].as_str())
            });
        }
        "font-family" => {
            return font_choice(cx, expr, name, &|s: &[String]| {
                s.len() == 2 && s[0] == "Theme" && (s[1] == "font-family" || s[1] == "font-mono")
            });
        }
        "font-weight" => return weight(cx, expr),
        _ => {}
    }
    if !STYLE.contains(&name) {
        return;
    }
    // 例外：元件库 Icon 里的线宽
    if cx.lib && comp == "Icon" && name == "stroke-width" && compact(expr).trim_end_matches(';').trim() == "1.5px" {
        return;
    }
    // 例外：主窗口确认框遮罩的 78%
    if cx.main && el_id == Some("scrim") && name == "background" {
        let t: String = compact(expr).chars().filter(|c| !c.is_whitespace() && *c != ';').collect();
        if norm(&t) == "Theme.desk.with-alpha(0.78)" {
            return;
        }
    }
    value_ok(cx, expr, Mode::Style, name);
}

fn font_choice(cx: &mut Ctx, expr: &SyntaxNode, name: &str, ok: &dyn Fn(&[String]) -> bool) {
    let Some(n) = core(expr) else { return };
    match n.kind() {
        SyntaxKind::QualifiedName if ok(&segments(&n)) => {}
        SyntaxKind::ConditionalExpression => {
            for p in n.children().filter(|c| c.kind() == SyntaxKind::Expression).skip(1) {
                font_choice(cx, &p, name, ok);
            }
        }
        _ => cx.report(&n, "字不从主题取", format!("{name}: {}", compact(&n))),
    }
}

fn weight(cx: &mut Ctx, expr: &SyntaxNode) {
    let Some(n) = core(expr) else { return };
    match (n.kind(), literal(&n)) {
        (_, Some((SyntaxKind::NumberLiteral, t))) if t == "400" || t == "600" => {}
        (SyntaxKind::ConditionalExpression, _) => {
            for p in n.children().filter(|c| c.kind() == SyntaxKind::Expression).skip(1) {
                weight(cx, &p);
            }
        }
        _ => cx.report(&n, "字重不对", format!("font-weight: {}", compact(&n))),
    }
}

/// 第一遍：收集声明过的属性和每个名字的每一处赋值。
fn collect(n: &SyntaxNode, cx: &mut Ctx) {
    match n.kind() {
        SyntaxKind::PropertyDeclaration => {
            if let Some(id) = child(n, SyntaxKind::DeclaredIdentifier).and_then(|d| first_ident(&d)) {
                let id = norm(&id);
                cx.decls.insert(id.clone());
                if let Some(b) = child(n, SyntaxKind::BindingExpression) {
                    cx.bindings.entry(id).or_default().push(b);
                }
            }
        }
        SyntaxKind::Binding => {
            if let (Some(name), Some(b)) = (first_ident(n), child(n, SyntaxKind::BindingExpression)) {
                cx.bindings.entry(norm(&name)).or_default().push(b);
            }
        }
        SyntaxKind::StatePropertyChange => {
            if let (Some(q), Some(b)) = (child(n, SyntaxKind::QualifiedName), child(n, SyntaxKind::BindingExpression))
                && let Some(last) = segments(&q).last()
            {
                cx.bindings.entry(last.clone()).or_default().push(b);
            }
        }
        _ => {}
    }
    for c in n.children() {
        collect(&c, cx);
    }
}

/// 第二遍：逐个节点查。`comp` 是所在组件的名字；`theme_global` 为真时在元件库的 `global Theme` 里（默认值不查）。
fn walk(n: &SyntaxNode, cx: &mut Ctx, comp: &str, theme_global: bool) {
    let mut comp = comp.to_string();
    let mut theme_global = theme_global;
    match n.kind() {
        SyntaxKind::Component => {
            comp = child(n, SyntaxKind::DeclaredIdentifier).and_then(|d| first_ident(&d)).unwrap_or_default();
            theme_global = first_ident(n).as_deref() == Some("global") && comp == "Theme";
        }
        SyntaxKind::ImportSpecifier => {
            for id in n.descendants().filter(|d| d.kind() == SyntaxKind::ImportIdentifier) {
                let ext = child(&id, SyntaxKind::ExternalName).and_then(|e| first_ident(&e)).map(|s| norm(&s));
                if ext.as_deref() == Some("Theme") && child(&id, SyntaxKind::InternalName).is_some() {
                    cx.report(&id, "Theme别名", compact(&id));
                }
            }
        }
        // 每帧都变的钟：用它就是自己循环的动画，和 Timer、无限循环的 animate 一类。元件库里也不准。
        SyntaxKind::QualifiedName if segments(n) == ["animation-tick"] => {
            cx.report(n, "animation-tick", compact(n));
        }
        SyntaxKind::QualifiedName if !cx.lib && !cx.gallery => {
            let segs = segments(n);
            if segs.len() >= 2 && segs[0] == "Theme" && CALL_ALERT.contains(&segs[1].as_str()) {
                cx.report(n, "库外彩色", compact(n));
            }
            if segs.len() >= 2 && segs[0] == "IconName" && STATUS_ICONS.contains(&segs[1].as_str()) {
                cx.report(n, "库外状态图标", compact(n));
            }
        }
        SyntaxKind::AtGradient => cx.report(n, "渐变", compact(n)),
        SyntaxKind::PropertyAnimation => {
            for b in n.children().filter(|c| c.kind() == SyntaxKind::Binding) {
                if first_ident(&b).map(|s| norm(&s)).as_deref() == Some("iteration-count") {
                    let t = b
                        .children()
                        .find(|c| c.kind() == SyntaxKind::BindingExpression)
                        .map(|e| compact(&e))
                        .unwrap_or_default();
                    if t.trim_end_matches(';').trim().starts_with('-') {
                        cx.report(&b, "无限循环动画", compact(&b));
                    }
                }
            }
            return;
        }
        SyntaxKind::Element => {
            let ty = child(n, SyntaxKind::QualifiedName).map(|q| segments(&q).join(".")).unwrap_or_default();
            let el_id = n
                .parent()
                .filter(|p| p.kind() == SyntaxKind::SubElement)
                .and_then(|p| first_ident(&p))
                .map(|s| norm(&s));
            if ty == "Timer" {
                cx.report(n, "Timer", "Timer 元素".into());
            }
            let named: HashSet<String> = n
                .children()
                .filter(|c| matches!(c.kind(), SyntaxKind::Binding | SyntaxKind::TwoWayBinding))
                .filter_map(|c| first_ident(&c).map(|s| norm(&s)))
                .collect();
            if ty == "StatusMark" {
                if !named.contains("status") {
                    cx.report(n, "StatusMark漏种类", "没写 status".into());
                }
                if !named.contains("since") {
                    cx.report(n, "StatusMark漏多久", "没写 since".into());
                }
            }
            if !theme_global {
                for b in n.children().filter(|c| c.kind() == SyntaxKind::Binding) {
                    if let (Some(name), Some(e)) = (first_ident(&b), child(&b, SyntaxKind::BindingExpression)) {
                        check_binding(cx, &norm(&name), &e, &comp, el_id.as_deref());
                    }
                }
                for s in n.descendants().filter(|c| c.kind() == SyntaxKind::StatePropertyChange) {
                    // 只查直接属于这个元素的 states
                    if ancestors(&s).iter().find(|a| a.kind() == SyntaxKind::Element).map(|a| a.text_range()) != Some(n.text_range()) {
                        continue;
                    }
                    if let (Some(q), Some(e)) = (child(&s, SyntaxKind::QualifiedName), child(&s, SyntaxKind::BindingExpression)) {
                        let name = segments(&q).last().cloned().unwrap_or_default();
                        check_binding(cx, &name, &e, &comp, el_id.as_deref());
                    }
                }
            }
        }
        _ => {}
    }
    for c in n.children_with_tokens() {
        match c {
            NodeOrToken::Node(c) => walk(&c, cx, &comp, theme_global),
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::ColorLiteral && !theme_global => {
                let parent = t.parent();
                cx.report(&parent, "写死颜色", t.text().to_string());
            }
            _ => {}
        }
    }
}

/// 查一个界面文件。路径只用来认它是元件库（finyard.slint）还是主窗口（main.slint）。
/// 插件的界面文件也常叫 main.slint：在某个插件文件夹的 `ui/` 下（上一级有 plugin.toml）的不算主窗口。
pub fn check(path: &Path, src: &str) -> Vec<Violation> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let in_plugin = path.ancestors().skip(1).any(|d| d.join("plugin.toml").is_file());
    let mut cx = Ctx {
        src,
        lib: name == "finyard.slint",
        main: name == "main.slint" && !in_plugin,
        gallery: name == "gallery.slint",
        out: vec![],
        decls: Default::default(),
        bindings: Default::default(),
        pending: vec![],
        done: Default::default(),
    };
    // E6 第 9 条：语法分析是递归的，太深的文件先不交给它（和主程序加载插件界面文件时一样，uirules.rs）
    if let Some((line, col, msg)) = crate::uirules::too_deep(src) {
        cx.out.push(Violation {
            line,
            col,
            rule: "嵌套太深",
            msg,
        });
        return cx.out;
    }
    let mut d = BuildDiagnostics::default();
    let root = parse(src.to_string(), Some(path), &mut d);
    if d.has_errors() {
        for e in d.iter() {
            let (line, col) = e.line_column();
            cx.out.push(Violation {
                line,
                col,
                rule: "语法错",
                msg: e.message().to_string(),
            });
        }
        return cx.out;
    }
    if let Some(at) = crate::uirules::tree_too_deep(&root) {
        let (line, col) = crate::uirules::line_col(src, at);
        cx.out.push(Violation {
            line,
            col,
            rule: "嵌套太深",
            msg: format!("写得太深：语法树超过 {} 层", crate::uirules::MAX_TREE),
        });
        return cx.out;
    }
    collect(&root, &mut cx);
    walk(&root, &mut cx, "", false);
    // 被样子引用到的属性：它的每一处赋值也照规矩查
    while let Some((name, mode)) = cx.pending.pop() {
        let exprs = cx.bindings.get(&name).cloned().unwrap_or_default();
        for e in exprs {
            // 元件库 global Theme 里的默认值不查
            if in_theme_global(&e) {
                continue;
            }
            value_ok(&mut cx, &e, mode, &name);
        }
    }
    // E6 第 7、8 条：元件库以外不准用名单里的内置元件（名单和主程序加载插件界面文件时查的是同一份，uirules.rs）
    if !cx.lib {
        banned_elements(&root, &mut cx);
    }
    cx.out.sort_by_key(|v| (v.line, v.col));
    cx.out.dedup_by(|a, b| a.line == b.line && a.col == b.col && a.rule == b.rule);
    cx.out
}

fn banned_elements(n: &SyntaxNode, cx: &mut Ctx) {
    if let Some((name, _)) = crate::uirules::banned(n) {
        cx.report(n, "不准用的内置元件", format!("不能直接用 {name}，请用元件库的元件"));
    }
    for c in n.children() {
        banned_elements(&c, cx);
    }
}

fn ancestors(n: &SyntaxNode) -> Vec<SyntaxNode> {
    let mut v = vec![];
    let mut p = n.parent();
    while let Some(a) = p {
        p = a.parent();
        v.push(a);
    }
    v
}

fn in_theme_global(n: &SyntaxNode) -> bool {
    ancestors(n).iter().any(|a| {
        a.kind() == SyntaxKind::Component
            && first_ident(a).as_deref() == Some("global")
            && child(a, SyntaxKind::DeclaredIdentifier).and_then(|d| first_ident(&d)).as_deref() == Some("Theme")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn run(p: &Path) -> Vec<Violation> {
        check(p, &std::fs::read_to_string(p).unwrap())
    }

    fn show(v: &[Violation]) -> String {
        v.iter()
            .map(|v| format!("{}:{} {} {}", v.line, v.col, v.rule, v.msg))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 正式的界面文件：0 处违反。
    #[test]
    fn shipped_ui_files_are_clean() {
        let mut n = 0;
        for e in std::fs::read_dir(dir().join("ui")).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "slint") {
                let v = run(&p);
                assert!(v.is_empty(), "{}：\n{}", p.display(), show(&v));
                n += 1;
            }
        }
        assert!(n >= 3, "只查到 {n} 个文件");
    }

    /// 合规的小文件不报。
    #[test]
    fn compliant_files_pass() {
        for f in ["finyard.slint", "main.slint"] {
            let p = dir().join("tests/uicheck/ok").join(f);
            let v = run(&p);
            assert!(v.is_empty(), "{f}：\n{}", show(&v));
        }
    }

    /// 任务 8 的界面文件夹里合规的那些（`tests/plugui/ok-*`）：0 处违反。
    #[test]
    fn plugin_test_folders_pass() {
        fn slint_files(d: &Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    slint_files(&p, out);
                } else if p.extension().is_some_and(|x| x == "slint") {
                    out.push(p);
                }
            }
        }
        let mut files = vec![];
        for e in std::fs::read_dir(dir().join("tests/plugui")).unwrap().flatten() {
            if e.file_name().to_string_lossy().starts_with("ok-") {
                slint_files(&e.path(), &mut files);
            }
        }
        assert!(files.len() >= 4, "只查到 {} 个文件", files.len());
        for p in files {
            let v = run(&p);
            assert!(v.is_empty(), "{}：\n{}", p.display(), show(&v));
        }
    }

    /// 任务 18：注释绕过、会开弹出层的元件。用主程序加载时查的同一批文件夹（`tests/plugui/bad-*`），报在同一行。
    #[test]
    fn banned_elements_same_folders_as_loader() {
        let cases = [
            ("bad-textinput", 6),
            ("bad-inherits-textinput", 4),
            ("bad-textinput-block-comment", 6),
            ("bad-textinput-line-comment", 6),
            ("bad-textinput-tight-comment", 6),
            ("bad-inherits-textinput-comment", 4),
            ("bad-styledtext", 6),
            ("bad-tooltip", 6),
            ("bad-popupwindow", 6),
            ("bad-contextmenuarea", 6),
            ("bad-menubar", 5),
            ("bad-systemtrayicon", 6),
        ];
        for (name, line) in cases {
            let p = dir().join("tests/plugui").join(name).join("ui/main.slint");
            let v: Vec<_> = run(&p).into_iter().filter(|v| v.rule == "不准用的内置元件").collect();
            println!("{name}：{}", show(&v));
            assert!(v.iter().any(|v| v.line == line), "{name}：第 {line} 行没报：\n{}", show(&v));
        }
        // 名字里只是含有这些字的自己的元件、注释和字里写的：不报（`plugin_test_folders_pass` 也查它）
        let p = dir().join("tests/plugui/ok-textinput-like/ui/main.slint");
        assert!(run(&p).is_empty());
    }

    /// 任务 18：嵌套 128 层过，129 层报；1 万层报、不崩；字符串和注释里的 500 个 `{` 不算。
    #[test]
    fn nesting_limit() {
        let file = |n: usize| {
            format!(
                "export global Bridge {{ }}\nexport component Main inherits FocusScope {{\n{}{}\n}}\n",
                "Rectangle {".repeat(n - 1),
                "}".repeat(n - 1)
            )
        };
        let p = Path::new("main-deep.slint");
        assert!(check(p, &file(128)).is_empty(), "128 层报了：{}", show(&check(p, &file(128))));
        for n in [129, 10_000] {
            let v = check(p, &file(n));
            assert!(v.iter().any(|v| v.rule == "嵌套太深"), "{n} 层没报：{}", show(&v));
            println!("{n} 层：{}", show(&v));
        }
        let quiet = format!(
            "export global Bridge {{ in property <string> s: \"{}\"; }}\n/* {} */\n// {}\nexport component Main inherits FocusScope {{ }}\n",
            "{".repeat(500),
            "{".repeat(500),
            "{".repeat(500)
        );
        assert!(check(p, &quiet).is_empty(), "字符串、注释里的括号算进去了：{}", show(&check(p, &quiet)));
    }

    /// 每一种违反各一个小文件，第一行注释写着要报的规则：都要报出来。
    #[test]
    fn each_violation_is_reported() {
        let mut files: Vec<_> = std::fs::read_dir(dir().join("tests/uicheck/bad"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        assert!(files.len() >= 15, "负例只有 {} 个", files.len());
        for p in files {
            let src = std::fs::read_to_string(&p).unwrap();
            let want = src
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("// 要报："))
                .expect("第一行要写「// 要报：规则」")
                .trim();
            let path = match src.lines().nth(1).and_then(|l| l.strip_prefix("// 当作：")) {
                Some(name) => p.with_file_name(name.trim()),
                None => p.clone(),
            };
            let v = check(&path, &src);
            assert!(v.iter().any(|v| v.rule == want), "{} 没报「{want}」，报了：\n{}", p.display(), show(&v));
            println!("{}：{}", p.file_name().unwrap().to_string_lossy(), show(&v).replace('\n', "；"));
        }
    }
}
