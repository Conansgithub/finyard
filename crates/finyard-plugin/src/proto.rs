//! 消息的样子和上限（C2–C9）。主程序也用这一部分，所以这里不碰小库的运行部分。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 协议版本（C2）。只加可选字段不改它；改了已有字段的意思才加一。
pub const PROTOCOL: u32 = 1;

/// 壳层向已打开视图下发最新工作台上下文时约定的保留回调名（经 `HostMsg::Cb` 传递）。
pub const HOST_CONTEXT_CB: &str = "_host_context";

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// C5 的上限。主程序在 `hello` 的 `limits` 里发给插件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// 插件发来的一行，含换行。
    pub line_bytes: u64,
    /// 收进来还没应用的，每个插件。
    pub inbox_msgs: u64,
    pub inbox_bytes: u64,
    /// 收进来还没应用的，全部插件合起来。
    pub inbox_total_bytes: u64,
    /// 插件发来的速率：每秒多少条，一下子最多多少条。
    pub rate_per_sec: u64,
    pub rate_burst: u64,
    /// 一个属性的当前值（JSON 字节）。
    pub value_bytes: u64,
    /// 一个视图全部属性的当前值（JSON 字节）。
    pub view_bytes: u64,
    /// 一张列表的行数，嵌着的数组各层相加。
    pub list_rows: u64,
    /// 要发给插件还没写出去的，每个插件。
    pub outbox_msgs: u64,
    pub outbox_bytes: u64,
    /// 主程序发出的一条。
    pub host_line_bytes: u64,
    /// 同时在等回包的 `call`，每个插件。
    pub calls: u64,
    /// 同时开着的确认框，每个视图。
    pub confirms_per_view: u64,
    /// 通知条：每个插件每 10 秒最多几条。
    pub notify_per_10s: u64,
    /// 标准错误一行。
    pub stderr_line_bytes: u64,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        line_bytes: MIB,
        inbox_msgs: 1024,
        inbox_bytes: 8 * MIB,
        inbox_total_bytes: 32 * MIB,
        rate_per_sec: 2000,
        rate_burst: 4000,
        value_bytes: 1000 * KIB,
        view_bytes: 4 * MIB,
        list_rows: 2000,
        outbox_msgs: 128,
        outbox_bytes: MIB,
        host_line_bytes: 256 * KIB,
        calls: 16,
        confirms_per_view: 1,
        notify_per_10s: 5,
        stderr_line_bytes: 8 * KIB,
    };
}

impl Default for Limits {
    fn default() -> Self {
        Limits::DEFAULT
    }
}

/// 主程序 → 插件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum HostMsg {
    Hello {
        protocol: u32,
        host: String,
        plugin_id: String,
        limits: Limits,
        theme: Map<String, Value>,
    },
    Bye,
    Ping {
        n: u64,
    },
    ViewOpen {
        view: u64,
        w: u32,
        h: u32,
        /// 「布局号-分区号」。老的主程序不带
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<String>,
        /// 工作台壳层下发的初始上下文（如侧栏模式、工作台模式、终端绑定目录等）。老的主程序不带
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Value>,
    },
    ViewResize {
        view: u64,
        w: u32,
        h: u32,
    },
    ViewClose {
        view: u64,
    },
    Cb {
        view: u64,
        name: String,
        args: Vec<Value>,
    },
    Warn {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// 设计说明只写了 `{"t":"theme",…}`，这里和 `hello` 一样放在 `theme` 字段里。
    Theme {
        theme: Map<String, Value>,
    },
    ConfirmResult {
        req: u64,
        /// 点了第几个按钮；`null` 时看 `reason`。
        answer: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 带 `"conn":true` 的是转交连接的回包，只走通道、带着连接。
    Reply {
        id: u64,
        #[serde(flatten)]
        result: Outcome,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        conn: bool,
    },
    /// 文件夹选择框的回答（R2）。`path` 是 `null` 时看 `reason`：`cancel`、`busy`、`view_closed`、`invalid`。
    PickResult {
        req: u64,
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// `host.plugins` 的事件带 `cap`、不带 `sub`；订阅的事件带 `sub`、不带 `cap`（P2）。
    Event {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        cap: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub: Option<u64>,
        name: String,
        data: Value,
    },
    /// 订阅断了（P2）。发给使用方时 `sub` 是它自己编的号，发给提供方时是核心编的号。
    Unsub {
        sub: u64,
        reason: String,
    },
    /// 提供方现在怎么样（P4）。
    Peer {
        id: String,
        name: String,
        caps: Vec<String>,
        state: String,
    },
    /// 有人调你（提供方收，P2）。`id` 是核心编的号；订阅多带 `"sub":true`。
    /// `from_gen` 是使用方的代次，核心填；要连接的多带 `"conn":true`，只走通道、带着连接的一头。
    Serve {
        id: u64,
        from: String,
        #[serde(default)]
        from_gen: u64,
        cap: String,
        method: String,
        args: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        sub: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        conn: bool,
    },
    /// 画布的物理像素宽高和缩放倍数。
    CanvasGeom {
        view: u64,
        name: String,
        w: u32,
        h: u32,
        scale: f64,
    },
    /// 回 `canvas_size`（W2）。成功的经通道带着共享内存的描述符来，带 `buf` 和段的几何；失败的经标准输入来，带 `err`、`text`。
    CanvasBuf {
        view: u64,
        name: String,
        req: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        buf: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        w: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        h: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row_h: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        err: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// 一帧的结局（W2）。`ok` 是 `false` 时 `why`：`bad`、`busy`、`stale`、`closed`。
    CanvasAck {
        view: u64,
        name: String,
        buf: u64,
        seq: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// 关之前问一声（W3）：插件回 `close_guard`，同样的 `view`、`req`。
    CloseCheck {
        view: u64,
        req: u64,
    },
}

/// 插件 → 主程序。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum PluginMsg {
    Hello {
        protocol: u32,
        sdk: String,
        /// 关的时候愿意被问（W3 `on_close_check`）
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        close_check: bool,
    },
    Pong {
        n: u64,
    },
    Set {
        view: u64,
        name: String,
        value: Value,
    },
    List {
        view: u64,
        name: String,
        #[serde(flatten)]
        op: ListOp,
    },
    /// 声明式界面：整棵树（`docs/decl-ui.md`）。只给清单里写了 `[ui] mode = "declarative"` 的插件。
    Ui {
        view: u64,
        root: Value,
    },
    ViewReady {
        view: u64,
    },
    Confirm {
        req: u64,
        view: u64,
        title: String,
        text: String,
        buttons: Vec<String>,
        /// 哪个按钮是危险的。可以没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        danger: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel: Option<u32>,
    },
    Notify {
        level: Level,
        text: String,
    },
    /// 请主程序弹系统的选择框（R2）。`kind`：`folder`；加了 `file`。
    Pick {
        req: u64,
        view: u64,
        kind: String,
        #[serde(default)]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start: Option<String>,
    },
    /// 带 `to` 是调插件（P2），不带是调核心（C9）。带 `"conn":true` 是要一条转交的连接。
    Call {
        id: u64,
        cap: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        method: String,
        args: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        conn: bool,
    },
    /// 订阅（使用方发，P2）。`id` 和 `call` 的用同一个号段。`conn` 只为了认出来回 `bad_args`（订阅不能要连接，V3）。
    Sub {
        id: u64,
        cap: String,
        to: String,
        method: String,
        args: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        conn: bool,
    },
    /// 不要这个订阅了（使用方发，不带 `reason`），或者提供方结束一个订阅（带 `reason`）。
    Unsub {
        sub: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 提供方回 `serve`。
    Served {
        id: u64,
        #[serde(flatten)]
        result: Outcome,
    },
    /// 提供方给一个已经接了的订阅发事件。
    Emit {
        sub: u64,
        name: String,
        data: Value,
    },
    /// 要一段共享内存当画布（W2）。`req` 插件自己编，回答原样带回。
    CanvasSize {
        view: u64,
        name: String,
        req: u64,
        w: u32,
        h: u32,
        row_h: u32,
    },
    /// 一帧（W2）：`rows` 是画了的条号，`set` 是和画面一起变的属性。主程序的读线程直接认，不进收进队列。
    CanvasFrame {
        view: u64,
        name: String,
        buf: u64,
        seq: u64,
        rows: Vec<u32>,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        set: Map<String, Value>,
    },
    /// 写剪贴板（W3）：`token` 是人按 ⌘C 时主程序给的凭条号。
    Clip {
        view: u64,
        token: u64,
        text: String,
    },
    /// 回 `close_check`（W3）。`text` 是 `null`：这一刻没有在跑的；`unknown`：查不出。
    CloseGuard {
        view: u64,
        req: u64,
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unknown: bool,
    },
    /// 插件请求工作台壳层执行定向导航（如选中工作区、打开会话、新建对话、跳代理管理）。
    Navigate {
        action: String,
        #[serde(default)]
        payload: Value,
    },
}

/// 列表消息的三种：换整张、改一行、往后加（R1）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ListOp {
    Reset { reset: Vec<Value> },
    Row { row: u32, value: Value },
    Append { append: Vec<Value> },
}

/// `reply` 里二选一：`ok` 或 `err`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Value),
    Err(CallError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallError {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// 插件给插件的上限（P5）。不在 `hello` 的 `limits` 里：两头都按这几个数。
pub mod p2p {
    /// 一条里的内容（`args`、`ok`、`err`、`data`），按 JSON 字节。
    pub const CONTENT_BYTES: usize = 192 * 1024;
    /// 使用方的订阅，含还没接通的。
    pub const SUBS: usize = 32;
    /// 提供方同时还没回的 `serve`，各个使用方加起来。
    pub const SERVES: usize = 64;
    /// 核心等提供方回 `serve` 多久（秒）。
    pub const SERVE_SECS: u64 = 60;
    /// 转发只在对方发出队列不到这么多条、加上这一条不到这么多字节时才放。
    pub const ROOM_MSGS: usize = 64;
    pub const ROOM_BYTES: usize = 512 * 1024;
    /// 小库收进来还没处理的订阅事件（P8）。
    pub const SUB_BACKLOG_MSGS: usize = 1024;
    pub const SUB_BACKLOG_BYTES: usize = 8 * 1024 * 1024;
}

/// 短字符串（`method`、事件名、`unsub` 的 `reason`、`err.code`）和能力名的规则（P1、P2）：
/// 小写字母、数字、`.`、`-`、`_`，1 到 64 个字节。
pub fn short_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'))
}

/// 一个值换成 JSON 有多少字节。
pub fn json_len(v: &Value) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

/// 一个值里嵌着的数组共有多少行，各层相加（C4）。
pub fn rows(v: &Value) -> u64 {
    match v {
        Value::Array(a) => a.len() as u64 + a.iter().map(rows).sum::<u64>(),
        Value::Object(o) => o.values().map(rows).sum(),
        _ => 0,
    }
}
