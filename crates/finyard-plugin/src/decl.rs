//! 声明式界面：插件发一棵 JSON 树，主程序用自己编译期就定好的元件画。说明见 `docs/decl-ui.md`。
//!
//! 这里只管「树长什么样、哪些收、哪些不收」。主程序收到一棵树先过 [`parse`]：
//! 层数、节点数、每段字的长短都有上限，超了截断；不认识的类型、放错位置的节点换成一行占位文字；
//! 事件名、参数不合规则的那个控件点不了。不管收到什么都给得出一棵能画的树，或者一句清楚的错，不 panic。

use crate::proto::short_ok;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// 最多几层，根算第 1 层。最深的一种：page → split → list → card → toolbar → button。
pub const MAX_DEPTH: usize = 6;
/// 一棵树最多几个节点，占位的也算。
pub const MAX_NODES: usize = 500;
/// 会换行的字（`text`、`banner`、输入框的 `value`）最多多少字节。
pub const TEXT_BYTES: usize = 16 * 1024;
/// 只占一行的字（标题、按钮、行……）最多多少字节。
pub const LINE_BYTES: usize = 1024;
/// `key` 最多多少字节。
pub const KEY_BYTES: usize = 1024;
/// 一个事件最多带几个参数；写死在树里的一个字符串参数最多多少字节。
pub const MAX_ARGS: usize = 8;
pub const ARG_BYTES: usize = 4 * 1024;
/// 一棵树最多几块画布；一段日志最多几行，再多的只留最后这些。
pub const MAX_CANVASES: usize = 4;
pub const MAX_LOG: usize = 200;
/// 多行输入框里的字（`value`、`offer`）最多多少字节，和元件库的多行输入框一样。
pub const DRAFT_BYTES: usize = 80_000;
/// 消息流里会换行的一段字最多多少字节。比别处宽：批准卡上的命令要让人看全。
pub const FEED_TEXT_BYTES: usize = 256 * 1024;
/// 消息流的一行里最多几个节点。整张多少行、多少字节照 `list` 消息的上限。
pub const FEED_ROW_NODES: usize = 2000;
/// 动静条最多几格。
pub const MAX_BARS: usize = 20;
/// 多行输入框最多露几行，再多在里面滚。
const AREA_LINES: i32 = 8;
/// 一棵树最多报几条问题，再多的不记。
pub const MAX_PROBLEMS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    Page,
    Split,
    /// `split` 的一边。只由 [`parse`] 造，树里不写，也不算节点、不算层。
    Side,
    Header,
    Toolbar,
    Divider,
    Banner,
    #[default]
    Text,
    Kv,
    List,
    Group,
    Row,
    Choice,
    Card,
    Section,
    Input,
    Button,
    Spacer,
    /// 插件自己画像素的一块。`key` 就是 `canvas_size`、`canvas_frame` 里的 `name`
    Canvas,
    Log,
    /// 动静条
    Bars,
    /// 消息流。行不在树里，走 `list` 消息，一行一行过 [`feed_row`]
    Feed,
    /// 下面三种只在消息流里：人说的话、回答、点开才看得到的一段
    User,
    Reply,
    Fold,
}

impl Kind {
    fn from_name(s: &str) -> Option<Kind> {
        Some(match s {
            "page" => Kind::Page,
            "split" => Kind::Split,
            "header" => Kind::Header,
            "toolbar" => Kind::Toolbar,
            "divider" => Kind::Divider,
            "banner" => Kind::Banner,
            "text" => Kind::Text,
            "kv" => Kind::Kv,
            "list" => Kind::List,
            "group" => Kind::Group,
            "row" => Kind::Row,
            "choice" => Kind::Choice,
            "card" => Kind::Card,
            "section" => Kind::Section,
            "input" => Kind::Input,
            "button" => Kind::Button,
            "spacer" => Kind::Spacer,
            "canvas" => Kind::Canvas,
            "log" => Kind::Log,
            "bars" => Kind::Bars,
            "feed" => Kind::Feed,
            "user" => Kind::User,
            "reply" => Kind::Reply,
            "fold" => Kind::Fold,
            _ => return None,
        })
    }

    /// 里面能放什么，按声明式布局层级约束校验。
    fn takes(self, kid: Kind) -> bool {
        use Kind::*;
        let leaf = matches!(kid, Text | Kv | Divider | Banner | Group | Row | Choice | Input | Button);
        match self {
            Header | Toolbar => matches!(kid, Button | Input | Text | Spacer | Bars),
            Card | Section => leaf || kid == Toolbar,
            List => leaf || matches!(kid, Toolbar | Card | Section),
            Side => leaf || matches!(kid, Header | Toolbar | Card | Section | List | Canvas | Log | Feed),
            Page => leaf || matches!(kid, Header | Toolbar | Card | Section | List | Split | Canvas | Log | Feed),
            Feed => matches!(kid, User | Reply | Fold | Card | Toolbar | Text | Banner),
            Reply | Fold => kid == Text,
            _ => false,
        }
    }

    /// `children` 里能放东西的。
    pub fn holds(self) -> bool {
        use Kind::*;
        matches!(self, Page | Header | Toolbar | List | Card | Section | Reply | Fold)
    }

    /// 在一栏里占满剩下的高度。
    pub fn grows(self, lines: i32) -> bool {
        matches!(self, Kind::Split | Kind::Canvas | Kind::Log | Kind::Feed) || (self == Kind::List && lines == 0)
    }
}

/// `text` 的字号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Style {
    #[default]
    Body,
    Small,
    Read,
    Strong,
    Title,
    /// 等宽、能拖着选、能复制
    Code,
}

/// `text` 的深浅。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shade {
    #[default]
    Normal,
    Dim,
    Faint,
}

/// 按钮、卡片头、组名、横幅的种类。颜色由主程序定，插件不能写颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Plain,
    /// 主要的（只给按钮）
    Primary,
    /// 等人回应
    Call,
    /// 出了问题、危险
    Alert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Run,
    Start,
    Stopped,
    Done,
    Ask,
    Hang,
    Error,
    Unusable,
}

/// 事件的一个参数。
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    /// 原样带回的标量：`null`、真假、数、字符串
    Fixed(Value),
    /// `{"input": "<key>"}`：发的那一刻，那个输入框里的字
    Input(String),
    /// `{"take": "<key>"}`：同上，交出去以后那个输入框就空了；没交出去（插件没响应）的不清
    Take(String),
    /// `{"clip": true}`：一张写剪贴板的凭条，拿它回 `clip`
    Clip,
}

/// 点了、改了、按了回车以后发给插件的事件：`{"name": "answer", "args": ["n1", 0]}`。
/// 发出去就是现有的 `cb` 消息，插件用 `App::on(name, …)` 收。
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    pub name: String,
    pub args: Vec<Arg>,
}

impl Action {
    pub fn parse(v: &Value) -> Result<Action, String> {
        let name = v.get("name").and_then(Value::as_str).ok_or("事件要有 name")?;
        if !short_ok(name) {
            return Err("事件名只能用小写字母、数字、. - _，1 到 64 个字节".into());
        }
        let args = match v.get("args") {
            None => vec![],
            Some(Value::Array(a)) if a.len() <= MAX_ARGS => a.iter().map(Action::arg).collect::<Result<_, _>>()?,
            Some(Value::Array(_)) => return Err(format!("事件 {name} 的参数超过 {MAX_ARGS} 个")),
            Some(_) => return Err(format!("事件 {name} 的 args 要是数组")),
        };
        Ok(Action { name: name.into(), args })
    }

    fn arg(v: &Value) -> Result<Arg, String> {
        match v {
            Value::Object(o) => {
                let one = o.iter().next().filter(|_| o.len() == 1);
                match one.map(|(k, v)| (k.as_str(), v)) {
                    Some(("input", Value::String(k))) if key_ok(k) => Ok(Arg::Input(k.clone())),
                    Some(("take", Value::String(k))) if key_ok(k) => Ok(Arg::Take(k.clone())),
                    Some(("clip", Value::Bool(true))) => Ok(Arg::Clip),
                    _ => Err("事件的参数只能是标量、{\"input\": \"输入框的 key\"}、{\"take\": \"输入框的 key\"}、{\"clip\": true}".into()),
                }
            }
            Value::Array(_) => Err("事件的参数不能是数组".into()),
            Value::String(s) if s.len() > ARG_BYTES => Err(format!("事件的一个参数超过 {ARG_BYTES} 字节")),
            v => Ok(Arg::Fixed(v.clone())),
        }
    }

    pub fn to_value(&self) -> Value {
        let args: Vec<Value> = self
            .args
            .iter()
            .map(|a| match a {
                Arg::Fixed(v) => v.clone(),
                Arg::Input(k) => json!({ "input": k }),
                Arg::Take(k) => json!({ "take": k }),
                Arg::Clip => json!({ "clip": true }),
            })
            .collect();
        json!({"name": self.name, "args": args})
    }

    /// 交出去以后要清空的输入框。
    pub fn taken(&self) -> Vec<String> {
        let take = |a: &Arg| if let Arg::Take(k) = a { Some(k.clone()) } else { None };
        self.args.iter().filter_map(take).collect()
    }

    /// 换成真的参数。`input` 交出一个输入框现在的字，没有这个输入框时按空的算。
    /// 凭条这里发不了，照原样留着（参数里只有它是对象），由主程序换成号。
    pub fn resolve(self, input: impl Fn(&str) -> Option<String>) -> (String, Vec<Value>) {
        let args = self
            .args
            .into_iter()
            .map(|a| match a {
                Arg::Fixed(v) => v,
                Arg::Input(k) | Arg::Take(k) => input(&k).unwrap_or_default().into(),
                Arg::Clip => json!({ "clip": true }),
            })
            .collect();
        (self.name, args)
    }
}

/// `row` 右边的开关。画的一直是树里写的：点了只发事件，插件换了树才变。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switch {
    pub on: bool,
    pub enabled: bool,
}

/// `log` 的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub time: String,
    pub text: String,
}

/// 想放进输入框的一句：`seq` 换了一个数时看一次，框空着就放进去、发 `act`，不空就不动。
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub seq: i32,
    pub text: String,
    pub act: Option<Action>,
}

/// 一个收下了的节点。各种类型共用一份字段，用不到的是空的。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    /// 一棵树里不重复。没写的按「上一层/类型和第几个」编一个
    pub key: String,
    pub kind: Kind,
    /// 主要的字：标题、正文、按钮字、`kv` 的名、输入框的占位、列表空着时的那一句
    pub text: String,
    /// 跟在旁边的字：`header` 的徽标、`group` 的数、`row` 的版本、`choice` 的说明、`user` 和 `reply` 前面的小方块
    pub note: String,
    pub sub: String,
    pub hl: String,
    /// `hl` 画在说明后面，不是前面
    pub hl_end: bool,
    pub since: String,
    /// 读屏念的名字和值（测试也靠它们找）。`value` 在 `kv` 里是值，在 `input` 里是插件给的字
    pub label: String,
    pub value: String,
    /// `row` 右边的按钮、开关。只画一样，有开关就不画按钮。`text` 里是改字的那个输入框叫什么
    pub button: String,
    pub switch: Option<Switch>,
    pub style: Style,
    pub shade: Shade,
    pub tone: Tone,
    pub status: Option<Status>,
    pub bold: bool,
    /// 选中的；`input`、`canvas` 是「出来就要焦点」；`page` 是四周不留白；`fold` 是点开了
    pub on: bool,
    pub enabled: bool,
    /// `text`：0 是要几行给几行，正的是正好几行，负的是最多几行（地方不够时先压它，最少一行）。`list`：0 是占满剩下的，别的是最多露几行。
    /// `input`：0 是单行的，别的是多行的、最多露几行
    pub lines: i32,
    /// `list` 变了就回到最上面，`feed` 变了就到最下面；`input` 变了才换成插件给的字；`log` 是第一行是第几行
    pub seq: i32,
    pub log: Vec<Line>,
    pub bars: Vec<i32>,
    pub offer: Option<Offer>,
    /// 点了；`input` 是改了；`list` 是滚到底了
    pub act: Option<Action>,
    /// `row` 右边的按钮、开关点了；`input` 是按了回车；`text` 是改好了（新的字加在参数最后）
    pub act2: Option<Action>,
    pub kids: Vec<Node>,
}

/// 树里的一处问题。`code` 照协议的 `warn`：`type` 是样子不对，`range` 是超了上限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub code: &'static str,
    /// 在哪：节点的 `key`
    pub at: String,
    pub why: String,
}

/// 把插件发来的一棵树收成能画的。根不是 `page` 才算错（调用方留着原来那一棵）。
pub fn parse(root: &Value) -> Result<(Node, Vec<Problem>), String> {
    if root.get("type").and_then(Value::as_str) != Some("page") {
        return Err("最外面一层要是 {\"type\": \"page\"}".into());
    }
    let mut p = Parser::default();
    let node = p.node(root, "page".into(), Kind::Page, 1, MAX_NODES);
    Ok((node, p.problems))
}

/// 消息流的一行。`at` 是这一行叫什么（没写 `key` 时照它编）；`keys` 是别的行用掉的 key，这一行的加进去。
/// 不管收到什么都给得出一行能画的。
pub fn feed_row(v: &Value, at: &str, keys: &mut HashSet<String>) -> (Node, Vec<Problem>) {
    let mut p = Parser {
        keys: std::mem::take(keys),
        in_feed: true,
        ..Parser::default()
    };
    // 消息流最深在第 3 层（页、两栏、它）
    let row = p.kids(std::slice::from_ref(v), at, Kind::Feed, 3, FEED_ROW_NODES).pop();
    *keys = p.keys;
    (row.unwrap_or_default(), p.problems)
}

#[derive(Default)]
struct Parser {
    problems: Vec<Problem>,
    keys: HashSet<String>,
    canvases: usize,
    feeds: usize,
    /// 正在收消息流的一行：一段字的上限宽一些
    in_feed: bool,
}

fn kids_of<'a>(v: &'a Value, field: &str) -> &'a [Value] {
    v.get(field).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// 连自己一共几个节点（算 [`MAX_NODES`] 用）。JSON 的层数由 serde_json 限着（128 层），递归不会太深。
pub fn count(v: &Value) -> usize {
    1 + ["children", "left", "right"].iter().flat_map(|f| kids_of(v, f)).map(count).sum::<usize>()
}

/// 连自己一共几层，数到 `max` 就不往下数了。
fn depth(v: &Value, max: usize) -> usize {
    if max <= 1 {
        return 1;
    }
    let kids = ["children", "left", "right"].into_iter().flat_map(|f| kids_of(v, f));
    1 + kids.map(|k| depth(k, max - 1)).max().unwrap_or(0)
}

/// 把名额分给几个孩子：要得少的先给够，不够分时从要得最多的那几个里截。
/// 这样一张很长的列表撑满了，它下面的一排按钮还在。
fn share(wants: &[usize], mut room: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..wants.len()).collect();
    order.sort_by_key(|&i| wants[i]);
    let mut got = vec![0; wants.len()];
    for (k, &i) in order.iter().enumerate() {
        got[i] = wants[i].min(room / (order.len() - k));
        room -= got[i];
    }
    got
}

/// 树里能写的 key：1 到 [`KEY_BYTES`] 字节，没有控制字符。
fn key_ok(k: &str) -> bool {
    !k.is_empty() && k.len() <= KEY_BYTES && !k.contains(char::is_control)
}

/// 按字的边界截到 `max` 字节以内。
fn clip(s: &str, max: usize) -> &str {
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

impl Parser {
    fn bad(&mut self, code: &'static str, at: &str, why: impl Into<String>) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(Problem {
                code,
                at: at.into(),
                why: why.into(),
            });
        }
    }

    /// 一行占位的字：不认识的、放错位置的、放不下的。
    fn placeholder(&mut self, auto: String, text: String) -> Node {
        let key = self.unique(auto);
        Node {
            key,
            text,
            style: Style::Small,
            shade: Shade::Faint,
            label: "放不下的内容".into(),
            lines: 1,
            enabled: true,
            ..Node::default()
        }
    }

    /// 这块画布收不收。`key` 是它在协议里的名字，编一个没有用，所以不合规矩的整块不画。
    fn canvas(&mut self, v: &Value) -> Result<(), (&'static str, String)> {
        let name_ok = |k: &&str| short_ok(k) && !k.contains('_');
        let Some(key) = v.get("key").and_then(Value::as_str).filter(name_ok) else {
            return Err(("type", "canvas 要写 key：小写字母、数字、. 和 -，1 到 64 个字节".into()));
        };
        if self.keys.contains(key) {
            return Err(("type", format!("canvas 的 key「{key}」重复了")));
        }
        if self.canvases == MAX_CANVASES {
            return Err(("range", format!("一棵树最多 {MAX_CANVASES} 块画布，这一块没画")));
        }
        self.canvases += 1;
        Ok(())
    }

    /// 这段消息流收不收。它的行按 `key` 送来，没有名字就送不到；一棵树只有一段。
    fn feed(&mut self, v: &Value) -> Result<(), (&'static str, String)> {
        let Some(key) = v.get("key").and_then(Value::as_str).filter(|k| key_ok(k)) else {
            return Err(("type", "feed 要写 key，它的行按这个名字送来".into()));
        };
        if self.keys.contains(key) {
            return Err(("type", format!("feed 的 key「{key}」重复了")));
        }
        if self.feeds == 1 {
            return Err(("range", "一棵树最多一段消息流，这一段没画".into()));
        }
        self.feeds += 1;
        Ok(())
    }

    fn bars(&mut self, m: &Value, at: &str) -> Vec<i32> {
        let all = match m.get("bars") {
            None | Some(Value::Null) => return vec![],
            Some(Value::Array(a)) => a,
            Some(_) => {
                self.bad("type", at, "bars 要是数组");
                return vec![];
            }
        };
        if all.len() > MAX_BARS {
            self.bad("range", at, format!("bars 有 {} 格，只画最后 {MAX_BARS} 格", all.len()));
        }
        let last = &all[all.len().saturating_sub(MAX_BARS)..];
        last.iter().map(|b| b.as_i64().unwrap_or(0).clamp(0, 3) as i32).collect()
    }

    /// 输入框里的字：单行的不许有控制字符，多行的原样留着（人自己贴进来的，放回去不能变样）。
    fn draft(&mut self, m: &Value, at: &str, field: &str, multi: bool) -> String {
        if !multi {
            return self.string(m, at, field, true).replace(|c: char| c.is_control(), " ");
        }
        let mut s = self.text(m, at, field, usize::MAX);
        // 截到正好放得下，不加「…」。字数（2 万个看得见的字）这里数不准，由输入框自己判，超了整段不收
        let end = clip(&s, DRAFT_BYTES).len();
        if end < s.len() {
            self.bad("range", at, format!("{field} 太长，最多 {DRAFT_BYTES} 字节，截掉了后面的"));
            s.truncate(end);
        }
        s
    }

    /// 一段日志：每行 `{"time": …, "text": …}`，只留最后 [`MAX_LOG`] 行。
    fn log(&mut self, m: &Value, at: &str, n: &mut Node) {
        n.seq = self.int(m, at, "first", 0);
        let all = kids_of(m, "lines");
        let skip = all.len().saturating_sub(MAX_LOG);
        if skip > 0 {
            self.bad("range", at, format!("日志有 {} 行，只画最后 {MAX_LOG} 行", all.len()));
            n.seq = n.seq.wrapping_add(skip as i32);
        }
        n.log = all[skip..]
            .iter()
            .map(|l| Line {
                time: self.string(l, at, "time", false),
                text: self.string(l, at, "text", false),
            })
            .collect();
    }

    /// 自己编的 key：重了就往后加一截。
    fn unique(&mut self, mut k: String) -> String {
        while !self.keys.insert(k.clone()) {
            k.push('\'');
        }
        k
    }

    fn key(&mut self, m: &Value, auto: String) -> String {
        match m.get("key") {
            None => {}
            Some(Value::String(k)) if key_ok(k) => {
                if self.keys.insert(k.clone()) {
                    return k.clone();
                }
                self.bad("type", k, "key 重复了");
            }
            Some(_) => self.bad("type", &auto, format!("key 要是 1 到 {KEY_BYTES} 字节的字符串，不能有控制字符")),
        }
        self.unique(auto)
    }

    fn string(&mut self, m: &Value, at: &str, field: &str, long: bool) -> String {
        let max = match (long, self.in_feed) {
            (false, _) => LINE_BYTES,
            (true, false) => TEXT_BYTES,
            (true, true) => FEED_TEXT_BYTES,
        };
        let out = self.text(m, at, field, max);
        // 只占一行的字里不许有换行：不然会画到别的行上
        if !long && out.contains(|c: char| c.is_control()) {
            return out.replace(|c: char| c.is_control(), " ");
        }
        out
    }

    fn text(&mut self, m: &Value, at: &str, field: &str, max: usize) -> String {
        let s = match m.get(field) {
            None | Some(Value::Null) => return String::new(),
            Some(Value::String(s)) => s,
            Some(_) => {
                self.bad("type", at, format!("{field} 要是字符串"));
                return String::new();
            }
        };
        let mut out = clip(s, max).to_string();
        if out.len() < s.len() {
            self.bad("range", at, format!("{field} 有 {} 字节，超过 {max}，截掉了后面的", s.len()));
            out.push('…');
        }
        out
    }

    fn flag(&mut self, m: &Value, at: &str, field: &str, or: bool) -> bool {
        match m.get(field) {
            None => or,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                self.bad("type", at, format!("{field} 要是真或假"));
                or
            }
        }
    }

    fn int(&mut self, m: &Value, at: &str, field: &str, or: i32) -> i32 {
        match m.get(field) {
            None => or,
            // 只拿来比「变没变」，太大的按低 32 位算
            Some(v) if v.is_i64() || v.is_u64() => v.as_i64().unwrap_or_default() as i32,
            Some(_) => {
                self.bad("type", at, format!("{field} 要是整数"));
                or
            }
        }
    }

    /// 几选一的字。不认识的按默认的画：以后加了新的样子，老的主程序也画得出来。
    fn pick<T: Copy>(&mut self, m: &Value, at: &str, field: &str, all: &[(&str, T)], or: T) -> T {
        match m.get(field) {
            None | Some(Value::Null) => or,
            Some(v) => match v.as_str().and_then(|s| all.iter().find(|x| x.0 == s)) {
                Some(x) => x.1,
                None => {
                    self.bad("type", at, format!("{field} 不认识，按默认的画"));
                    or
                }
            },
        }
    }

    fn action(&mut self, m: &Value, at: &str, field: &str) -> Option<Action> {
        match Action::parse(m.get(field)?) {
            Ok(a) => Some(a),
            Err(e) => {
                self.bad("type", at, format!("{field}：{e}"));
                None
            }
        }
    }

    fn tone(&mut self, m: &Value, at: &str, field: &str, or: Tone) -> Tone {
        let all = [("plain", Tone::Plain), ("primary", Tone::Primary), ("call", Tone::Call), ("alert", Tone::Alert)];
        self.pick(m, at, field, &all, or)
    }

    /// `room`：连自己在内最多给几个节点，至少 1。
    fn node(&mut self, m: &Value, auto: String, kind: Kind, level: usize, room: usize) -> Node {
        let key = self.key(m, auto);
        let at = key.as_str();
        let mut n = Node {
            kind,
            enabled: true,
            label: self.string(m, at, "label", false),
            ..Node::default()
        };
        match kind {
            Kind::Header => {
                n.text = self.string(m, at, "text", false);
                n.note = self.string(m, at, "badge", false);
            }
            Kind::Banner => {
                n.text = self.string(m, at, "text", true);
                n.tone = self.tone(m, at, "tone", Tone::Plain);
            }
            Kind::Text => {
                n.text = self.string(m, at, "text", true);
                let styles = [
                    ("body", Style::Body),
                    ("small", Style::Small),
                    ("read", Style::Read),
                    ("strong", Style::Strong),
                    ("title", Style::Title),
                    ("code", Style::Code),
                ];
                n.style = self.pick(m, at, "style", &styles, Style::Body);
                let shades = [("normal", Shade::Normal), ("dim", Shade::Dim), ("faint", Shade::Faint)];
                n.shade = self.pick(m, at, "shade", &shades, Shade::Normal);
                n.bold = self.flag(m, at, "bold", false);
                n.lines = self.int(m, at, "lines", 0).clamp(0, 100);
                if n.lines == 0 {
                    n.lines = -self.int(m, at, "max_lines", 0).clamp(0, 100);
                }
                if n.lines == 1 {
                    n.text = n.text.replace(|c: char| c.is_control(), " ");
                }
                n.act = self.action(m, at, "action");
                if let Some(e) = m.get("edit").filter(|e| !e.is_null()) {
                    n.act2 = self.action(e, at, "action");
                    n.button = self.string(e, at, "label", false);
                }
            }
            Kind::Kv => {
                n.text = self.string(m, at, "text", false);
                n.value = self.string(m, at, "value", false);
            }
            Kind::List => {
                n.text = self.string(m, at, "empty", true);
                n.lines = self.int(m, at, "rows", 0).clamp(0, 100);
                n.seq = self.int(m, at, "seq", 0);
                n.act = self.action(m, at, "more");
            }
            Kind::Group => {
                n.text = self.string(m, at, "text", false);
                n.note = self.string(m, at, "count", false);
                n.tone = self.tone(m, at, "tone", Tone::Plain);
            }
            Kind::Row => {
                n.text = self.string(m, at, "text", false);
                n.note = self.string(m, at, "note", false);
                n.sub = self.string(m, at, "sub", false);
                n.hl = self.string(m, at, "hl", false);
                n.hl_end = self.flag(m, at, "hl_end", false);
                n.since = self.string(m, at, "since", false);
                let all = [
                    ("run", Status::Run),
                    ("start", Status::Start),
                    ("stopped", Status::Stopped),
                    ("done", Status::Done),
                    ("ask", Status::Ask),
                    ("hang", Status::Hang),
                    ("error", Status::Error),
                    ("unusable", Status::Unusable),
                ]
                .map(|(s, x)| (s, Some(x)));
                n.status = self.pick(m, at, "status", &all, None);
                n.on = self.flag(m, at, "selected", false);
                n.bars = self.bars(m, at);
                n.act = self.action(m, at, "action");
                if let Some(s) = m.get("switch").filter(|s| !s.is_null()) {
                    n.act2 = self.action(s, at, "action");
                    n.switch = Some(Switch {
                        on: self.flag(s, at, "on", false),
                        enabled: self.flag(s, at, "enabled", true) && n.act2.is_some(),
                    });
                } else if let Some(b) = m.get("button").filter(|b| !b.is_null()) {
                    n.act2 = self.action(b, at, "action");
                    // 点了没有事件可发的按钮不画
                    if n.act2.is_some() {
                        n.button = self.string(b, at, "text", false);
                    }
                }
            }
            Kind::Choice => {
                n.text = self.string(m, at, "text", false);
                n.note = self.string(m, at, "note", false);
                n.on = self.flag(m, at, "selected", false);
                n.act = self.action(m, at, "action");
            }
            Kind::Card => {
                n.text = self.string(m, at, "text", false);
                n.since = self.string(m, at, "since", false);
                n.value = self.string(m, at, "value", false);
                n.tone = self.tone(m, at, "tone", Tone::Call);
            }
            Kind::Input => {
                n.text = self.string(m, at, "placeholder", false);
                let multi = self.flag(m, at, "multiline", false);
                n.lines = if multi { AREA_LINES } else { 0 };
                n.value = self.draft(m, at, "value", multi);
                n.seq = self.int(m, at, "seq", 0);
                if let Some(o) = m.get("offer").filter(|o| !o.is_null()) {
                    n.offer = Some(Offer {
                        seq: self.int(o, at, "seq", 0),
                        text: self.draft(o, at, "text", multi),
                        act: self.action(o, at, "action"),
                    });
                }
                n.on = self.flag(m, at, "focus", false);
                n.enabled = self.flag(m, at, "enabled", true);
                n.act = self.action(m, at, "change");
                n.act2 = self.action(m, at, "submit");
                // 草稿、焦点按 key 记：自己编的 key 会跟着前面的节点变
                if m.get("key").is_none() {
                    self.bad("type", at, "input 要写 key，不然打了一半的字会丢");
                }
            }
            Kind::Button => {
                n.text = self.string(m, at, "text", false);
                n.tone = self.tone(m, at, "tone", Tone::Plain);
                n.act = self.action(m, at, "action");
                n.enabled = self.flag(m, at, "enabled", true) && n.act.is_some();
            }
            Kind::Page => n.on = self.flag(m, at, "flush", false),
            Kind::Canvas => n.on = self.flag(m, at, "focus", false),
            Kind::Log => self.log(m, at, &mut n),
            Kind::Bars => n.bars = self.bars(m, at),
            Kind::Feed => {
                n.text = self.string(m, at, "empty", true);
                n.seq = self.int(m, at, "seq", 0);
            }
            Kind::User => {
                n.text = self.string(m, at, "text", true);
                n.note = self.string(m, at, "badge", false);
                n.since = self.string(m, at, "since", false);
            }
            Kind::Reply => n.note = self.string(m, at, "badge", false),
            Kind::Fold => {
                n.text = self.string(m, at, "text", false);
                n.on = self.flag(m, at, "open", false);
                n.act = self.action(m, at, "action");
            }
            Kind::Split | Kind::Side | Kind::Toolbar | Kind::Divider | Kind::Section | Kind::Spacer => {}
        }
        if kind == Kind::Split {
            let (l, r) = (kids_of(m, "left"), kids_of(m, "right"));
            let sum = |a: &[Value]| a.iter().map(count).sum::<usize>();
            let got = share(&[sum(l), sum(r)], room - 1);
            n.kids = [("left", l, got[0]), ("right", r, got[1])]
                .into_iter()
                .map(|(side, v, room)| {
                    let key = self.unique(format!("{at}/{side}"));
                    let kids = self.kids(v, &key, Kind::Side, level, room);
                    Node {
                        key,
                        kind: Kind::Side,
                        enabled: true,
                        kids,
                        ..Node::default()
                    }
                })
                .collect();
        } else if kind.holds() {
            n.kids = self.kids(kids_of(m, "children"), at, kind, level, room - 1);
        }
        n.key = key;
        n
    }

    /// `parent` 里的一排孩子，最多用 `room` 个节点。
    fn kids(&mut self, all: &[Value], at: &str, parent: Kind, level: usize, mut room: usize) -> Vec<Node> {
        // 放不下的最后留一行说一声
        let mut keep = all;
        let cut = all.len() > room;
        if cut {
            self.bad("range", at, format!("节点太多，一棵树最多 {MAX_NODES} 个，后面的没画"));
            if room == 0 {
                return vec![];
            }
            room -= 1;
            keep = &all[..room];
        }
        let wants: Vec<usize> = keep.iter().map(count).collect();
        let mut out = Vec::with_capacity(keep.len() + 1);
        let mut nth: Map<String, Value> = Map::new();
        for (v, got) in keep.iter().zip(share(&wants, room)) {
            let name = v.get("type").and_then(Value::as_str).unwrap_or("");
            let shown = clip(name, 32);
            let i = nth.get(shown).and_then(Value::as_u64).unwrap_or(0);
            nth.insert(shown.into(), (i + 1).into());
            let auto = format!("{}/{shown}{i}", clip(at, KEY_BYTES));
            let kind = Kind::from_name(name);
            let node = match kind {
                None => {
                    self.bad("type", &auto, format!("不认识的类型「{shown}」"));
                    self.placeholder(auto, format!("（这一版画不出「{shown}」）"))
                }
                Some(_) if level + depth(v, MAX_DEPTH + 1) > MAX_DEPTH => {
                    self.bad("range", &auto, format!("超过 {MAX_DEPTH} 层，这一块没画"));
                    self.placeholder(auto, "（嵌得太深，没有显示）".into())
                }
                Some(k) if !parent.takes(k) => {
                    self.bad("type", &auto, format!("「{shown}」不能放在这里"));
                    self.placeholder(auto, format!("（「{shown}」不能放在这里）"))
                }
                Some(Kind::Canvas) if let Err((code, why)) = self.canvas(v) => {
                    self.bad(code, &auto, why);
                    self.placeholder(auto, "（画布没画出来，原因在日志里）".into())
                }
                Some(Kind::Feed) if let Err((code, why)) = self.feed(v) => {
                    self.bad(code, &auto, why);
                    self.placeholder(auto, "（消息流没画出来，原因在日志里）".into())
                }
                Some(k) => {
                    let mut n = self.node(v, auto, k, level + 1, got);
                    // 横着排的一排里，没写 lines 的字只占一行
                    if matches!(parent, Kind::Header | Kind::Toolbar) && k == Kind::Text && v.get("lines").is_none() {
                        n.lines = 1;
                    }
                    n
                }
            };
            out.push(node);
        }
        if cut {
            let more = all.len() - keep.len();
            out.push(self.placeholder(format!("{at}/more"), format!("（还有 {more} 项，放不下了）")));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(n: &Node) -> usize {
        let own = usize::from(n.kind != Kind::Side);
        own + n.kids.iter().map(nodes).sum::<usize>()
    }

    fn levels(n: &Node) -> usize {
        usize::from(n.kind != Kind::Side) + n.kids.iter().map(levels).max().unwrap_or(0)
    }

    fn page(kids: Value) -> Value {
        json!({"type": "page", "children": kids})
    }

    fn ok(v: &Value) -> Node {
        let (n, bad) = parse(v).unwrap();
        assert_eq!(bad, [], "{v}");
        n
    }

    fn codes(p: &[Problem]) -> Vec<&'static str> {
        p.iter().map(|p| p.code).collect()
    }

    /// 最深的一种正好 6 层，一处问题都没有。
    #[test]
    fn deepest_legal_tree() {
        let t = page(json!([
            {"type": "split",
             "left": [{"type": "list", "key": "l", "children": [
                {"type": "card", "text": "等你", "children": [
                    {"type": "toolbar", "children": [{"type": "button", "text": "好", "action": {"name": "answer", "args": ["n1", 0]}}]}
                ]}
             ]}],
             "right": [{"type": "text", "text": "右"}]}
        ]));
        let n = ok(&t);
        assert_eq!((levels(&n), nodes(&n)), (MAX_DEPTH, 7));
        let b = &n.kids[0].kids[0].kids[0].kids[0].kids[0].kids[0];
        assert_eq!((b.text.as_str(), b.enabled), ("好", true));
        assert_eq!(b.act.clone().unwrap().resolve(|_| None), ("answer".into(), vec!["n1".into(), 0.into()]));
    }

    /// 嵌得再深也只画到 6 层以内，说得出是层数超了，不崩。
    #[test]
    fn too_deep_is_cut() {
        let mut v = json!({"type": "text", "text": "底"});
        for _ in 0..50 {
            v = json!({"type": "section", "children": [v]});
        }
        let (n, bad) = parse(&page(json!([v, {"type": "text", "text": "后面的还在"}]))).unwrap();
        assert!(levels(&n) <= MAX_DEPTH);
        assert_eq!(codes(&bad), ["range"]);
        assert!(bad[0].why.contains("6 层"), "{bad:?}");
        assert_eq!(n.kids[1].text, "后面的还在");
        // 再深的 JSON 在读的时候就读不出来，不是读到一半崩
        let deep = format!("{}{}", "{\"type\":\"section\",\"children\":[".repeat(5000), "]}".repeat(5000));
        assert!(serde_json::from_str::<Value>(&deep).is_err());
    }

    /// 节点多了截到 500 个以内；截的是最长的那张列表，它前后的按钮都还在。
    #[test]
    fn too_many_nodes_cut_the_longest() {
        let rows: Vec<Value> = (0..5000).map(|i| json!({"type": "row", "key": format!("r{i}"), "text": "行"})).collect();
        let bar = json!({"type": "toolbar", "children": [{"type": "button", "text": "更早的", "action": {"name": "older"}}]});
        let (n, bad) = parse(&page(json!([bar, {"type": "list", "children": rows}, bar]))).unwrap();
        assert_eq!(nodes(&n), MAX_NODES);
        assert_eq!(codes(&bad), ["range"]);
        assert_eq!((n.kids[0].kids.len(), n.kids[2].kids.len()), (1, 1), "按钮被截掉了");
        let list = &n.kids[1].kids;
        // 6 = 页、两排、两个按钮、列表自己
        assert_eq!(list.len(), MAX_NODES - 6);
        assert_eq!(list.last().unwrap().text, format!("（还有 {} 项，放不下了）", 5000 - (list.len() - 1)));
        // 正好 500 个的不截
        let exact: Vec<Value> = (0..MAX_NODES - 1).map(|_| json!({"type": "divider"})).collect();
        assert_eq!(nodes(&ok(&page(json!(exact)))), MAX_NODES);
        // 每一层都很宽：总数照样在上限以内
        let wide = |k: Value| json!((0..60).map(|_| k.clone()).collect::<Vec<_>>());
        let t = page(wide(
            json!({"type": "section", "children": wide(json!({"type": "toolbar", "children": wide(json!({"type": "spacer"}))}))}),
        ));
        let (n, bad) = parse(&t).unwrap();
        assert!(nodes(&n) <= MAX_NODES && !bad.is_empty() && bad.len() <= MAX_PROBLEMS);
    }

    /// 不认识的类型、不认识的字段、放错位置的：别的照常画。
    #[test]
    fn unknown_things_degrade() {
        let (n, bad) = parse(&page(json!([
            {"type": "hologram", "children": [{"type": "text", "text": "看不见"}]},
            {"type": "button", "text": "好", "action": {"name": "ok"}, "sparkle": 3, "tone": "rainbow"},
            {"type": "page"},
            {"type": "toolbar", "children": [{"type": "list"}]},
            7,
            {"type": "text", "text": "完"},
        ])))
        .unwrap();
        assert_eq!(n.kids.len(), 6);
        assert_eq!(n.kids[0].text, "（这一版画不出「hologram」）");
        assert_eq!((n.kids[1].tone, n.kids[1].enabled), (Tone::Plain, true));
        assert_eq!(n.kids[2].text, "（「page」不能放在这里）");
        assert_eq!(n.kids[3].kids[0].text, "（「list」不能放在这里）");
        assert_eq!((n.kids[4].kind, n.kids[5].text.as_str()), (Kind::Text, "完"));
        assert_eq!(codes(&bad), ["type"; 5]);
        for root in [json!(null), json!([]), json!("page"), json!({"type": "card"}), json!({})] {
            assert!(parse(&root).is_err(), "{root}");
        }
        // 该是数组的不是数组、该是字的不是字
        let (n, bad) = parse(&page(
            json!([{"type": "list", "children": "x"}, {"type": "text", "text": 5, "bold": "是", "lines": "多"}]),
        ))
        .unwrap();
        assert_eq!((n.kids[0].kids.len(), n.kids[1].text.as_str(), n.kids[1].bold), (0, "", false));
        assert_eq!(codes(&bad), ["type"; 3]);
    }

    /// 很长的字按字的边界截；一行的字里没有换行。
    #[test]
    fn long_text_is_clipped() {
        let big = "汉".repeat(300_000);
        let (n, bad) = parse(&page(json!([{"type": "text", "text": big}, {"type": "row", "text": big, "sub": "a\nb\u{7}c"}]))).unwrap();
        assert!(n.kids[0].text.len() <= TEXT_BYTES + "…".len() && n.kids[0].text.ends_with("汉…"));
        assert!(n.kids[1].text.len() <= LINE_BYTES + "…".len());
        assert_eq!(n.kids[1].sub, "a b c");
        assert_eq!(codes(&bad), ["range"; 2]);
        // 正好到上限的不截
        ok(&page(json!([{"type": "text", "text": "a".repeat(TEXT_BYTES)}])));
    }

    /// 事件名、参数不合规则的：那个控件点不了，别的照常。
    #[test]
    fn bad_actions_are_refused() {
        let bad = [
            json!("answer"),
            json!({}),
            json!({"name": ""}),
            json!({"name": "Answer"}),
            json!({"name": "a b"}),
            json!({"name": "回答"}),
            json!({"name": "a".repeat(65)}),
            json!({"name": "a", "args": "x"}),
            json!({"name": "a", "args": [[1]]}),
            json!({"name": "a", "args": [{"x": 1}]}),
            json!({"name": "a", "args": [{"input": 5}]}),
            json!({"name": "a", "args": [{"input": ""}]}),
            json!({"name": "a", "args": [{"input": "a\nb"}]}),
            json!({"name": "a", "args": [{"input": "k".repeat(KEY_BYTES + 1)}]}),
            json!({"name": "a", "args": vec![0; MAX_ARGS + 1]}),
            json!({"name": "a", "args": ["x".repeat(ARG_BYTES + 1)]}),
        ];
        for a in bad {
            let (n, p) = parse(&page(json!([
                {"type": "button", "text": "点", "action": a},
                {"type": "row", "text": "行", "button": {"text": "开", "action": a}},
            ])))
            .unwrap();
            assert!(n.kids[0].act.is_none() && !n.kids[0].enabled, "{a}");
            assert!(n.kids[1].button.is_empty(), "{a}");
            assert_eq!(codes(&p), ["type"; 2], "{a}");
        }
        // 没写事件的按钮也点不了，不算错
        assert!(!ok(&page(json!([{"type": "button", "text": "点"}]))).kids[0].enabled);
        let a = Action::parse(&json!({"name": "create", "args": [{"input": "branch"}, null, true, 1.5, {"input": "gone"}]})).unwrap();
        assert_eq!(Action::parse(&a.to_value()), Ok(a.clone()), "写回去再读不一样");
        let (name, args) = a.resolve(|k| (k == "branch").then(|| "task/x".into()));
        assert_eq!((name.as_str(), json!(args)), ("create", json!(["task/x", null, true, 1.5, ""])));
    }

    /// key：重复的换一个，不让两个节点撞在一起；自己编的不跟着前面别的类型的节点变。
    #[test]
    fn keys_are_unique() {
        let (n, bad) = parse(&page(json!([
            {"type": "text", "key": "a"},
            {"type": "text", "key": "a"},
            {"type": "text", "key": ""},
            {"type": "text", "key": "k".repeat(KEY_BYTES + 1)},
            {"type": "text", "key": "\u{0}fill"},
            {"type": "input"},
        ])))
        .unwrap();
        let keys: HashSet<&str> = n.kids.iter().map(|k| k.key.as_str()).collect();
        assert_eq!(keys.len(), 6);
        assert!(!keys.contains("\u{0}fill"));
        assert_eq!(codes(&bad), ["type"; 5]);
        let list = json!({"type": "list"});
        let a = ok(&page(json!([list]))).kids[0].key.clone();
        let b = ok(&page(json!([{"type": "banner", "text": "连不上"}, list]))).kids[1].key.clone();
        assert_eq!(a, b, "上面多了一行，列表的 key 就变了");
    }

    /// 画布：key 就是协议里的名字，不合规矩的、重复的、多于 4 块的整块不画；只能放在页和两栏里。
    #[test]
    fn canvas_needs_a_real_name() {
        let c = |k: Value| json!({"type": "canvas", "key": k, "focus": true, "label": "画面"});
        let n = ok(&page(json!([c(json!("screen")), {"type": "split", "left": [c(json!("a.b-1"))], "right": []}])));
        assert_eq!((n.kids[0].kind, n.kids[0].key.as_str(), n.kids[0].on), (Kind::Canvas, "screen", true));
        assert_eq!(n.kids[1].kids[0].kids[0].key, "a.b-1");
        for k in [
            json!(null),
            json!(""),
            json!("Screen"),
            json!("a_b"),
            json!("画"),
            json!("a/b"),
            json!("x".repeat(65)),
            json!(3),
        ] {
            let (n, bad) = parse(&page(json!([c(k), {"type": "text", "text": "还在"}]))).unwrap();
            assert_eq!((n.kids[0].kind, n.kids[1].text.as_str()), (Kind::Text, "还在"), "{:?}", n.kids[0]);
            assert_eq!(codes(&bad), ["type"]);
        }
        let many: Vec<Value> = (0..6).map(|i| c(json!(format!("c{i}")))).chain([c(json!("c0"))]).collect();
        let (n, bad) = parse(&page(json!(many))).unwrap();
        assert_eq!(n.kids.iter().filter(|k| k.kind == Kind::Canvas).count(), MAX_CANVASES);
        assert_eq!(codes(&bad), ["range", "range", "type"]);
        let (_, bad) = parse(&page(json!([{"type": "list", "children": [c(json!("in-list"))]}]))).unwrap();
        assert!(bad[0].why.contains("不能放在这里"), "{bad:?}");
    }

    /// 开关比按钮优先，没有事件的点不了；日志只留最后几行，行号跟着算；`max_lines` 记成负的。
    #[test]
    fn switch_log_and_line_limits() {
        let n = ok(&page(json!([
            {"type": "row", "text": "行", "sub": "说明", "hl": "出错", "hl_end": true,
             "switch": {"on": true, "action": {"name": "toggle", "args": ["k", false]}}, "button": {"text": "用它", "action": {"name": "use"}}},
            {"type": "row", "switch": {"on": true}},
            {"type": "text", "text": "a\nb", "max_lines": 2},
            {"type": "text", "text": "a", "max_lines": 2, "lines": 3},
        ])));
        assert_eq!(n.kids[0].switch, Some(Switch { on: true, enabled: true }));
        assert_eq!((n.kids[0].button.as_str(), n.kids[0].hl_end), ("", true));
        assert_eq!(n.kids[0].act2.as_ref().unwrap().name, "toggle");
        assert_eq!(n.kids[1].switch, Some(Switch { on: true, enabled: false }));
        assert_eq!((n.kids[2].lines, n.kids[2].text.as_str(), n.kids[3].lines), (-2, "a\nb", 3));
        assert!(!n.on && ok(&json!({"type": "page", "flush": true})).on);

        let lines = |n: usize| -> Vec<Value> { (0..n).map(|i| json!({"time": "10:00", "text": format!("第 {i} 行")})).collect() };
        let (n, bad) = parse(&page(json!([{"type": "log", "first": 7, "lines": lines(MAX_LOG + 5)}]))).unwrap();
        assert_eq!((n.kids[0].log.len(), n.kids[0].seq, n.kids[0].log[0].text.as_str()), (MAX_LOG, 12, "第 5 行"));
        assert_eq!(codes(&bad), ["range"]);
        assert_eq!(count(&json!({"type": "log", "lines": lines(100)})), 1, "一段日志只算一个节点");
        let (n, bad) = parse(&page(json!([{"type": "log", "lines": [{"text": "a\nb"}, 5, {"time": 3}]}]))).unwrap();
        assert_eq!((n.kids[0].log[0].text.as_str(), n.kids[0].log.len()), ("a b", 3));
        assert_eq!(codes(&bad), ["type"]);
    }

    fn row(v: Value) -> (Node, Vec<Problem>) {
        feed_row(&v, "chat/0", &mut HashSet::new())
    }

    /// 消息流：在树里只占一个节点，要有名字，一棵树一段；三种行不能放在别处，别的节点也不能随便放进来。
    #[test]
    fn feed_is_one_named_node() {
        let f = |k: &str| json!({"type": "feed", "key": k, "seq": 3, "empty": "说点什么", "children": rows_of(900)});
        assert_eq!(count(&json!({"type": "feed", "key": "chat"})), 1);
        let n = ok(&page(json!([{"type": "feed", "key": "chat", "seq": 3, "empty": "说点什么"}])));
        let c = &n.kids[0];
        assert_eq!((c.kind, c.key.as_str(), c.seq, c.text.as_str()), (Kind::Feed, "chat", 3, "说点什么"));
        assert!(c.kind.grows(0));
        let (n, bad) = parse(&page(json!([{"type": "feed"}, {"type": "feed", "key": "a"}, {"type": "feed", "key": "b"}]))).unwrap();
        assert_eq!(n.kids.iter().filter(|k| k.kind == Kind::Feed).count(), 1);
        assert_eq!(codes(&bad), ["type", "range"]);
        // 行写在 children 里的不收，也不崩
        let (n, _) = parse(&page(json!([f("chat")]))).unwrap();
        assert!(n.kids[0].kids.is_empty());
        for t in ["user", "reply", "fold"] {
            let (n, bad) = parse(&page(json!([{"type": t, "text": "x"}]))).unwrap();
            assert_eq!((n.kids[0].kind, codes(&bad)), (Kind::Text, vec!["type"]), "{t}");
        }
        for t in ["list", "canvas", "input", "row", "feed", "page", "没见过"] {
            let (n, bad) = row(json!({"type": t, "key": "x"}));
            assert_eq!((n.kind, codes(&bad)), (Kind::Text, vec!["type"]), "{t}");
        }
    }

    fn rows_of(n: usize) -> Vec<Value> {
        (0..n).map(|i| json!({"type": "text", "text": format!("{i}")})).collect()
    }

    /// 消息流的一行：字的上限宽到 256 KiB，超了照样截断说一声；节点、层数有上限；key 不和别的行撞。
    #[test]
    fn feed_rows_are_bounded() {
        let long = "a".repeat(FEED_TEXT_BYTES);
        let card = json!({"type": "card", "key": "n1", "text": "等你批准", "children": [
            {"type": "text", "style": "code", "text": long},
            {"type": "toolbar", "children": [{"type": "button", "text": "批准", "tone": "call", "action": {"name": "permit", "args": [1, true]}}]}]});
        let (n, bad) = row(card);
        assert_eq!((bad.len(), n.kids[0].text.len(), n.kids[0].style), (0, FEED_TEXT_BYTES, Style::Code));
        assert!(n.kids[1].kids[0].enabled);
        let (n, bad) = row(json!({"type": "user", "text": "汉".repeat(200_000), "badge": "你", "since": "10:41"}));
        assert!(n.text.len() <= FEED_TEXT_BYTES + "…".len() && n.text.ends_with('…'));
        assert_eq!((codes(&bad), n.note.as_str(), n.since.as_str()), (vec!["range"], "你", "10:41"));
        let (n, bad) = row(json!({"type": "reply", "children": rows_of(5000)}));
        assert_eq!((nodes(&n), codes(&bad)), (FEED_ROW_NODES, vec!["range"]));
        let mut deep = json!({"type": "text", "text": "底"});
        for _ in 0..20 {
            deep = json!({"type": "card", "children": [deep]});
        }
        let (n, bad) = row(deep);
        assert!(levels(&n) <= MAX_DEPTH && codes(&bad) == ["range"], "{bad:?}");
        for v in [json!(null), json!([]), json!(5), json!("x"), json!({})] {
            assert_eq!(codes(&row(v).1), ["type"]);
        }
        let mut keys = HashSet::new();
        let one = json!({"type": "fold", "key": "n1", "text": "读了 2 个文件", "open": true, "action": {"name": "tools", "args": [1]}});
        let (a, x) = feed_row(&one, "chat/0", &mut keys);
        let (b, y) = feed_row(&one, "chat/1", &mut keys);
        assert_eq!((a.key.as_str(), a.on, x.len(), codes(&y)), ("n1", true, 0, vec!["type"]));
        assert_ne!(a.key, b.key);
    }

    /// 多行输入框：留着换行，上限 80 000 字节；单行的照旧。`offer` 一起收。
    #[test]
    fn multiline_input_and_offer() {
        let n = ok(&page(json!([
            {"type": "input", "key": "a", "multiline": true, "value": "一\n二\u{7}", "offer": {"seq": 4, "text": "x\ny", "action": {"name": "took"}}},
            {"type": "input", "key": "b", "value": "一\n二"},
        ])));
        let (a, b) = (&n.kids[0], &n.kids[1]);
        assert_eq!((a.lines, a.value.as_str(), b.lines, b.value.as_str()), (AREA_LINES, "一\n二\u{7}", 0, "一 二"));
        let o = a.offer.as_ref().unwrap();
        assert_eq!((o.seq, o.text.as_str(), o.act.as_ref().unwrap().name.as_str()), (4, "x\ny", "took"));
        assert!(b.offer.is_none());
        ok(&page(
            json!([{"type": "input", "key": "a", "multiline": true, "value": "a\u{301}\u{301}".repeat(DRAFT_BYTES / 5)}]),
        ));
        let (n, bad) = parse(&page(
            json!([{"type": "input", "key": "a", "multiline": true, "value": "𝄞".repeat(DRAFT_BYTES / 4 + 1)}]),
        ))
        .unwrap();
        assert_eq!(n.kids[0].value.len(), DRAFT_BYTES);
        assert_eq!(codes(&bad), ["range"]);
    }

    /// 动静条、能点能改的字、`choice` 的说明、`list` 滚到底的事件；事件里的 `take`、`clip`。
    #[test]
    fn bars_links_and_args() {
        let act = json!({"name": "go", "args": [1]});
        let n = ok(&page(json!([
            {"type": "toolbar", "children": [
                {"type": "text", "text": "标题", "action": act, "edit": {"label": "改名", "action": act}},
                {"type": "bars", "bars": [0, 9, -1, 2, "x"]}]},
            {"type": "list", "more": act, "children": [{"type": "row", "text": "行", "bars": [1, 2]}, {"type": "choice", "text": "甲", "note": "说明"}]},
        ])));
        let (t, l) = (&n.kids[0].kids, &n.kids[1]);
        assert!(t[0].act.is_some() && t[0].act2.is_some() && t[0].button == "改名");
        assert_eq!(t[1].bars, [0, 3, 0, 2, 0]);
        assert_eq!((l.act.is_some(), l.kids[0].bars.len(), l.kids[1].note.as_str()), (true, 2, "说明"));
        let (n, bad) = parse(&page(json!([{"type": "row", "bars": vec![1; 50]}, {"type": "row", "bars": 3}]))).unwrap();
        assert_eq!((n.kids[0].bars.len(), codes(&bad)), (MAX_BARS, vec!["range", "type"]));

        let a = Action::parse(&json!({"name": "send", "args": [{"take": "say"}, {"clip": true}, {"input": "say"}]})).unwrap();
        assert_eq!(Action::parse(&a.to_value()), Ok(a.clone()));
        assert_eq!(a.taken(), ["say"]);
        assert_eq!(json!(a.resolve(|_| Some("字".into())).1), json!(["字", {"clip": true}, "字"]));
        for bad in [
            json!({"take": ""}),
            json!({"take": 1}),
            json!({"clip": false}),
            json!({"clip": true, "take": "a"}),
        ] {
            assert!(Action::parse(&json!({"name": "a", "args": [bad]})).is_err(), "{bad}");
        }
    }
}
