//! 引擎和外部代理之间的接口。引擎（会话、排队、底账、空闲回收、订阅）只认这里的 [`Driver`] 和 [`Event`]，
//! 不知道对面是一个讲 ACP 的子进程、一个直连的 HTTP API，还是别的。
//!
//! 加一种接法：写一个 [`Driver`]，再在 `backend.rs` 的表里加一行，[`Opener`] 指到它。引擎不用改。
use finyard_plugin::agent::CoordEnv;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// 回给使用方的错：`docs/protocol.md` 里的 `err.code` 和给人看的字。
#[derive(Debug, Clone, PartialEq)]
pub struct Err {
    pub code: String,
    pub text: String,
}

pub fn err(code: &str, text: impl Into<String>) -> Err {
    Err {
        code: code.into(),
        text: text.into(),
    }
}

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// 驱动从自己的线程上把事件交给引擎。第二个数是这件事占多少字节：不是 0 的，引擎积压太多时会在这里等
/// （驱动停下不读，代理就慢下来，插件的内存不涨）；是 0 的马上交，不等。
pub type Emit = Arc<dyn Fn(Event, usize) + Send + Sync>;

/// 起一个代理。马上返回，接没接上看之后的 [`Event::Ready`]、[`Event::StartFailed`]。
pub type Opener = fn(Open) -> Result<Box<dyn Driver>, String>;

/// 起一个代理要的全部。
pub struct Open {
    /// 写日志、报错时叫它什么：「对话 c1 的 agy」
    pub who: String,
    /// 给人看的代理名
    pub title: String,
    pub bin: PathBuf,
    pub args: Vec<String>,
    /// 在去掉宿主环境变量之后再设的
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// 要续上的会话号。没有就开新的
    pub session: Option<String>,
    /// 续不上时不管什么原因都开新的（上一次已经失败过一回）
    pub give_up: bool,
    /// 人选过的模型
    pub model: Option<String>,
    pub coord: Option<Mount>,
    /// 没登录时告诉人怎么办
    pub login: String,
    pub waits: Waits,
    pub log: Log,
    pub emit: Emit,
    /// 代理退了以后，请主程序再收一遍它的后代
    pub reap: Option<Reap>,
}

/// 一个代理进程退了：（进程号，唯一编号）。请主程序收掉它脱离出去的后代，不等回音。
pub type Reap = Arc<dyn Fn(i32, u64) + Send + Sync>;

/// 要挂给代理的协调工具桥：可执行文件，和只能交给它的令牌、端点。
pub struct Mount {
    pub bridge: PathBuf,
    pub env: CoordEnv,
}

/// 停一个代理时各步等多久。
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// 关标准输入以后等它自己退
    pub stdin: Duration,
    /// `SIGTERM` 以后等多久再先冻后杀
    pub term: Duration,
    /// 同上，插件收到 `bye` 时，从叫停那一刻算：核心一共只给两秒
    pub bye: Duration,
    /// 一行写了这么久还写不进去，算它不读输入
    pub write: Duration,
}

/// 停得多急。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Halt {
    /// 先关标准输入，等它自己收拾完退
    Gentle,
    /// 直接 `SIGTERM`
    Now,
    /// 直接 `SIGTERM`，等得更短
    Bye,
}

/// 会话是怎么接上的。
#[derive(Debug, Clone, PartialEq)]
pub enum How {
    New,
    Resumed,
    /// 原来的会话续不上（为什么），开了一个新的：代理不记得前面的话
    Lost(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub value: String,
    pub name: String,
    pub description: String,
}

/// 接上了，能说话了。
#[derive(Debug, Clone)]
pub struct Ready {
    pub session: String,
    pub how: How,
    pub version: String,
    /// 代理没给列表就是空的
    pub models: Vec<Model>,
    /// 现在用的模型
    pub model: String,
    /// 起来时要换成人选的那个模型，没换成的原因
    pub model_err: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

/// 一个工具调用新开了，或者有了变化。没变的字段是 `None`。
#[derive(Debug, Clone, Default)]
pub struct ToolUp {
    pub id: String,
    /// 是「新开一个」，不是「改一个」
    pub new: bool,
    pub name: Option<String>,
    pub summary: Option<String>,
    /// 给人看的输入、输出，和有没有截短
    pub input: Option<(String, bool)>,
    pub output: Option<(String, bool)>,
    pub state: Option<ToolState>,
}

/// 权限卡上能选的一样。代理给的选项再多也归到这三样里：待处理一件最多三个选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// 允许这一次
    Once,
    /// 以后同类的都允许。只有人明着选了才算，不替人升级
    Always,
    No,
}

impl Pick {
    pub fn label(self) -> &'static str {
        match self {
            Pick::Once => "允许",
            Pick::Always => "以后都允许",
            Pick::No => "拒绝",
        }
    }
}

/// 代理要一个权限。
#[derive(Debug, Clone)]
pub struct Ask {
    /// 回它时用的号，这个驱动里不重复
    pub key: String,
    /// 是哪个工具调用（[`ToolUp::id`]），没有就是空的
    pub tool: String,
    pub name: Option<String>,
    pub summary: Option<String>,
    pub input: Option<(String, bool)>,
    /// 能选哪几样。拒绝总是有
    pub picks: Vec<Pick>,
    /// 选「以后都允许」是允许什么：代理自己的说法
    pub always: Option<String>,
}

/// 一轮怎么结束的。
#[derive(Debug, Clone, PartialEq)]
pub enum Stopped {
    Done,
    Cancelled,
    /// 没做完：为什么
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub stopped: Stopped,
    /// 这一轮的（输入，输出）token
    pub tokens: Option<(u64, u64)>,
    /// 这个会话到现在累计花了多少美元
    pub cost_usd: Option<f64>,
}

#[derive(Debug)]
pub enum Event {
    Ready(Ready),
    /// 接不上。驱动自己会停，之后还有一条 [`Event::Gone`]
    StartFailed(String),
    /// 回答的一段字。`msg` 换了就是另一段回答
    Text {
        msg: Option<String>,
        text: String,
    },
    Tool(ToolUp),
    Ask(Ask),
    /// 在动，但没有要给人看的（在想、在排计划）
    Active,
    TurnEnd(TurnEnd),
    /// [`Driver::set_model`] 的结果
    ModelSet(Result<String, String>),
    /// 代理自己换了模型
    ModelNow(String),
    Title(String),
    /// 用不了了（不读输入、关了输出），驱动自己在停它：为什么
    Dying(String),
    /// 全没了：进程退了，后代收了。最后一条。退出状态给人看
    Gone(String),
}

/// 一个接着的代理。方法都从引擎线程上调，都不等：写不进去、对面没反应都从 [`Event`] 里说。
/// 丢掉它等于 `shutdown(Halt::Now)`。
pub trait Driver: Send {
    /// 说一句话，开始一轮。一次只有一轮。`Err`：没说出去，这个代理在停
    fn start_turn(&mut self, text: &str) -> Result<(), String>;
    /// 打断这一轮。还没答的权限一并按取消回掉
    fn cancel(&mut self);
    /// 答一个权限（[`Ask::key`]）。`Err` 时没有答，卡片还在
    fn reply_permission(&mut self, key: &str, pick: Pick) -> Result<(), Err>;
    /// 换模型。结果看 [`Event::ModelSet`]。这个代理不能换就当场 `Err`
    fn set_model(&mut self, model: &str) -> Result<(), Err>;
    /// 停掉。全收完了发 [`Event::Gone`]。再调一次、更急的，就加快
    fn shutdown(&mut self, how: Halt);
    /// 这个时刻（Unix 微秒）以后起的东西现在还有没有在跑。引擎拿它核对一个没收尾的工具调用是不是真的还在做
    fn working_since(&self, unix_us: u64) -> bool {
        let _ = unix_us;
        false
    }
}
