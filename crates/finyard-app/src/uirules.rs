//! 插件的界面文件和 `ui-check` 共用的两条规则（E6 第 7、8、9 条）：不准用的内置元件、嵌套深度的上限。
//! 主程序（plugui.rs）和 `ui-check`（uicheck.rs）都用这里的函数，不各写一份。
use i_slint_compiler::parser::{NodeOrToken, SyntaxKind, SyntaxNode};

/// 不准直接用的内置元件和原因（名单也写在 docs/protocol.md）。当元件用、`inherits` 它，语法树里都是一个 `Element` 带着这个名字。
/// - `TextInput`、`StyledText`、`Tooltip`：Slint 1.18.1 的软件渲染器画光标、选中的底色、下划线、删除线、行内代码的底色时（`fill_rectangle`），
///   把坐标转成 16 位整数，超过 32767 个物理像素就 panic，主程序跟着退出。元件库的 `TextField` 有字宽上限，到不了那里。
/// - `PopupWindow`、`ContextMenuArea`、`MenuBar`、`SystemTrayIcon`：会开弹出层或者画到主窗口外面，不受分区裁剪，
///   能盖住标题栏、别的分区和真的确认框（任务 17 第 4 份）。`Tooltip` 编译时也被换成一个 `PopupWindow`。
pub const BANNED: &[(&str, &str)] = &[
    ("TextInput", "不能直接用 TextInput，请用元件库的 TextField"),
    (
        "StyledText",
        "不能用 StyledText：它的下划线、删除线在字太长时会让主程序崩溃，请用元件库的 Label",
    ),
    ("Tooltip", "不能用 Tooltip：它的字能带下划线、删除线，字太长时会让主程序崩溃"),
    ("PopupWindow", "不能用 PopupWindow：弹出层会画到分区外面"),
    ("ContextMenuArea", "不能用 ContextMenuArea：右键菜单是弹出层，会画到分区外面"),
    ("MenuBar", "不能用 MenuBar：菜单栏和它的菜单会画到分区外面"),
    ("SystemTrayIcon", "不能用 SystemTrayIcon：它画在主窗口外面（系统的状态栏）"),
];

/// 一个 `Element` 用的是不是不准用的内置元件：是就返回（名字，原因）。
/// 只看元件名里的标识符本身：注释、空白被语法分析器收进了这个节点，不算（审查 4-1）。
/// Slint 里 `_` 和 `-` 是同一个字，比之前换成一样的。
pub fn banned(element: &SyntaxNode) -> Option<(&'static str, &'static str)> {
    if element.kind() != SyntaxKind::Element {
        return None;
    }
    let q = element.children().find(|c| c.kind() == SyntaxKind::QualifiedName)?;
    let parts: Vec<String> = q
        .children_with_tokens()
        .filter_map(|c| match c {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::Identifier => Some(t.text().replace('_', "-")),
            _ => None,
        })
        .collect();
    let [name] = parts.as_slice() else { return None };
    BANNED.iter().find(|(b, _)| b == name).copied()
}

/// 一个界面文件的嵌套深度上限（E6 第 9 条）：`{`、`(`、`[` 合起来数，字符串里的 `\{ … }` 也算一层。
/// 不带括号、语法分析器也会递归一层或者把语法树包深一层的写法也算进去（任务 18 量出来的，见 `too_deep`）。
pub const MAX_DEPTH: usize = 128;
/// 语法树最深这么多层。词法这一关过了的文件到不了它（128 层的各种写法最深约 260 层，见测试），留着做保险：
/// 我们自己的检查是递归着走树的。
pub const MAX_TREE: usize = 1024;

/// 用 Slint 编译器自己的词法分析（不递归）数嵌套深度。超了返回（行，列，说明），行列从 1 数。
/// 字符串和注释里的括号是字符串、注释的一部分，不单独成记号，所以不算。
///
/// 只数括号不够（任务 18 拿发行版 `ui-check` 量过，8000 个就崩，文件只有几十 KB）：
/// - 条件式 `a ? b : c ? d : …`、正负号和 `!` 每个让语法分析器递归一层；
/// - `1 + 1 + …`、`f()()…` 这种连着写的，分析器不递归，但每一个运算符、调用把前面整段包一层，语法树很深，
///   之后走树、释放树都是递归的。
///
/// 所以每一层括号里另记一个数：这一段表达式里的 `?`、运算符、`!`、`.`、紧跟在式子后面的 `(` `[`（调用、取下标），
/// 到 `;`、`,` 或者这层括号关上清零。深度 = 括号层数 + 各层这个数之和。
pub fn too_deep(src: &str) -> Option<(usize, usize, String)> {
    use SyntaxKind as K;
    // 每一层括号里这一段表达式的运算符个数
    let mut levels: Vec<usize> = vec![0];
    let mut prev = K::Whitespace;
    for t in i_slint_compiler::lexer::lex(src) {
        let text = t.text.as_str();
        let (open, close) = match t.kind {
            K::LBrace | K::LParent | K::LBracket => (true, false),
            K::RBrace | K::RParent | K::RBracket => (false, true),
            // 带 `\{` 的字符串：`"a\{` 开一层，`}b"` 关一层，`}b\{` 先关后开
            K::StringLiteral => (text.ends_with("\\{") && text.len() > 1, text.starts_with('}')),
            _ => (false, false),
        };
        if close && levels.len() > 1 {
            levels.pop();
        }
        let wraps = match t.kind {
            K::Question | K::Bang | K::Dot | K::Plus | K::Minus | K::Star | K::Div | K::AndAnd | K::OrOr => true,
            K::EqualEqual | K::NotEqual | K::LessEqual | K::GreaterEqual | K::LAngle | K::RAngle => true,
            K::LParent | K::LBracket => matches!(
                prev,
                K::Identifier | K::RParent | K::RBracket | K::StringLiteral | K::NumberLiteral | K::ColorLiteral
            ),
            _ => false,
        };
        let top = levels.last_mut().expect("至少一层");
        if wraps {
            *top += 1;
        }
        if matches!(t.kind, K::Semicolon | K::Comma) {
            *top = 0;
        }
        if open {
            levels.push(0);
        }
        let depth = levels.len() - 1 + levels.iter().sum::<usize>();
        if depth > MAX_DEPTH {
            let (l, c) = line_col(src, t.offset);
            return Some((l, c, format!("嵌套超过 {MAX_DEPTH} 层（括号、条件式、连着写的运算符合起来数）")));
        }
        if !matches!(t.kind, K::Whitespace | K::Comment) {
            prev = t.kind;
        }
    }
    None
}

/// 语法树超过 [`MAX_TREE`] 层：返回最先超过的那个节点在原文里的字节位置。
pub fn tree_too_deep(root: &SyntaxNode) -> Option<usize> {
    tree_depth(root, MAX_TREE).1
}

/// 语法树最深几层（到 `cap + 1` 就停），和最先超过 `cap` 的节点的字节位置。
/// 不递归：沿着第一个子节点、下一个兄弟、父节点一步步走。
pub fn tree_depth(root: &SyntaxNode, cap: usize) -> (usize, Option<usize>) {
    let mut n = root.node.clone();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if let Some(c) = n.first_child() {
            n = c;
            depth += 1;
            max = max.max(depth);
            if depth > cap {
                return (max, Some(u32::from(n.text_range().start()) as usize));
            }
            continue;
        }
        loop {
            if depth == 1 {
                return (max, None);
            }
            if let Some(s) = n.next_sibling() {
                n = s;
                break;
            }
            match n.parent() {
                Some(p) => n = p,
                None => return (max, None),
            }
            depth -= 1;
        }
    }
}

/// 字节位置 → 行、列（都从 1 数，列按字数）。
pub fn line_col(src: &str, offset: usize) -> (usize, usize) {
    let before = &src[..offset.min(src.len())];
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nest(n: usize) -> String {
        format!("{}{}", "(".repeat(n), ")".repeat(n))
    }

    #[test]
    fn depth_counts_brackets_not_strings_or_comments() {
        assert!(too_deep(&nest(MAX_DEPTH)).is_none());
        assert_eq!(too_deep(&nest(MAX_DEPTH + 1)).map(|e| (e.0, e.1)), Some((1, MAX_DEPTH + 1)));
        let mixed = format!("{}{}", "{[(".repeat(43), ")]}".repeat(43));
        assert!(too_deep(&mixed).is_some(), "三种合起来 129 层没报");
        let quiet = format!("\"{}\" /* {} */ // {}\n", "{".repeat(500), "{".repeat(500), "[".repeat(500));
        assert!(too_deep(&quiet).is_none(), "字符串、注释里的括号算进去了");
        // 字符串里的 `\{ … }` 是表达式，算一层
        let tpl = format!("{}x{}", "\"\\{".repeat(MAX_DEPTH + 1), "}\"".repeat(MAX_DEPTH + 1));
        assert!(too_deep(&tpl).is_some(), "字符串插值一层层套没报");
        assert!(too_deep(&format!("x: {}1;", "-".repeat(MAX_DEPTH))).is_none());
        assert!(too_deep(&format!("x: {}1;", "- ".repeat(MAX_DEPTH + 1))).is_some(), "一串负号没报");
        assert!(too_deep(&format!("x: {}1;", "1 + ".repeat(MAX_DEPTH + 1))).is_some(), "一串加号没报");
        assert!(too_deep(&format!("x: f{};", "()".repeat(MAX_DEPTH + 1))).is_some(), "一串调用没报");
        assert!(too_deep(&format!("x: {}1;", "true ? 1 : ".repeat(MAX_DEPTH + 1))).is_some(), "一串条件式没报");
        // 分号、逗号以后重新数
        assert!(too_deep(&"x: a - -b + -c - !d; ".repeat(1000)).is_none());
        assert!(too_deep(&format!("[{}]", "1 + 1, ".repeat(1000))).is_none());
    }

    fn parsed(src: &str) -> SyntaxNode {
        let mut d = i_slint_compiler::diagnostics::BuildDiagnostics::default();
        let root = i_slint_compiler::parser::parse(src.to_string(), None, &mut d);
        assert!(!d.has_errors(), "{src:.80}… 语法错");
        root
    }

    fn file(body: &str) -> String {
        format!("export global Bridge {{ }}\nexport component Main inherits FocusScope {{\n{body}\n}}\n")
    }

    /// 词法上过得了 128 层的各种写法，语法树都没到 MAX_TREE；连着的算式（不带括号）树很深，要靠 MAX_TREE 挡。
    #[test]
    fn tree_depth_bounded_when_lexer_passes() {
        let n = MAX_DEPTH - 1; // 外面还有 Main 的一层大括号
        // 属性的式子里：再减去 `property <…>` 的两个尖括号（它们和比较的 < > 是同一种记号，也算）
        let k = MAX_DEPTH - 3;
        let cases = [
            ("元件", file(&format!("{}{}", "Rectangle {".repeat(n), "}".repeat(n)))),
            ("圆括号", file(&format!("property <int> x: {}1{};", "(".repeat(k), ")".repeat(k)))),
            ("数组", file(&format!("property <int> x: {}1{};", "[".repeat(k), "]".repeat(k)))),
            ("条件式", file(&format!("property <int> x: {}1;", "true ? 1 : ".repeat(k)))),
            (
                "字符串插值",
                file(&format!("property <string> x: {}\"x\"{};", "\"\\{".repeat(k), "}\"".repeat(k))),
            ),
            ("负号", file(&format!("property <int> x: {}1;", "-".repeat(k)))),
            ("加号", file(&format!("property <int> x: {}1;", "1 + ".repeat(k)))),
            ("调用", file(&format!("property <int> x: f{};", "()".repeat(k - 1)))),
        ];
        for (what, src) in &cases {
            assert!(too_deep(src).is_none(), "{what}：词法上就拒了");
            let (d, over) = tree_depth(&parsed(src), MAX_TREE);
            println!("{what}：语法树最深 {d} 层");
            assert!(over.is_none(), "{what}：语法树 {d} 层，超过 {MAX_TREE}");
        }
        // 保险那一道自己也管用：词法这一关之外，树太深照样拦
        let chain = file(&format!("property <int> x: {}1;", "1 + ".repeat(1000)));
        assert!(tree_too_deep(&parsed(&chain)).is_some(), "连着的 1000 个加号，树的深度没挡住");
    }

    #[test]
    fn line_col_counts_chars() {
        assert_eq!(line_col("ab\n汉字x", 9), (2, 3));
        assert_eq!(line_col("x", 0), (1, 1));
    }
}
