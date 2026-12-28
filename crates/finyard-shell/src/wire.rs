//! 壳层核心业务状态机：插件表与代际跟踪、限流（warn / notify）、出错通知条状态机、
//! 12 态分区卡片推导、到位跟踪、列表配额校验与主循环调度常量。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use finyard_core::log::log;
use finyard_core::proto::Limits;
use serde_json::Value as J;

/// 界面线程每一轮处理插件消息的预算（C10）。
pub const BUDGET: Duration = Duration::from_millis(4);
/// 多久来取一次。有剩下的不等这个，紧接着排下一轮。
pub const PUMP_EVERY: Duration = Duration::from_millis(10);
/// 刚取到过插件消息时（比如对话正在出字）多久取一次：省掉空等的那 10 毫秒。
pub const PUMP_BUSY: Duration = Duration::from_millis(2);
/// 取到消息以后多久之内按 `PUMP_BUSY` 取。
pub const BUSY_FOR: Duration = Duration::from_millis(100);
pub const TICK_EVERY: Duration = Duration::from_millis(250);
/// `view_resize` 在这么长里合并成一条（C3）。
pub const RESIZE_MERGE: Duration = Duration::from_millis(100);
/// 同一个插件同一个名字的 `warn` 每分钟最多一次（C4）。
pub const WARN_EVERY: Duration = Duration::from_secs(60);
/// 限频的表每个插件每一代最多记这么多个名字；满了以后新的名字合成一条「还有很多」。
pub const WARN_NAMES: usize = 256;
/// 名字记进限频的表、写进日志、回给插件之前截到这么多字节。
pub const WARN_NAME_BYTES: usize = 64;
/// 通知条：每个插件 10 秒内最多 5 条（C5）。
pub const NOTIFY_WINDOW: Duration = Duration::from_secs(10);
/// 界面文件编不过时卡片上最多显示几条错误。
pub const SHOWN_ERRORS: usize = 5;

/// 墙上钟，毫秒（从 1970 年起）。
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);

/// 分配全局递增的视图编号（C3）：一次运行里递增、不复用。
pub fn next_view() -> u64 {
    NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed)
}

/// 截到不超过 `max` 字节，不切开 UTF-8 字符边界。
pub fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 一个 JSON 值序列化后的字节数（C4）。
pub fn jlen(v: &J) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

/// 一张列表的 JSON 字节数：两个方括号、行间逗号，加各行字节数。
pub fn list_bytes(rows: &[(usize, u64)]) -> usize {
    2 + rows.iter().map(|r| r.0).sum::<usize>() + rows.len().saturating_sub(1)
}

/// 一张列表的总行数，行里嵌着的节点/子数组也计入。
pub fn list_rows(rows: &[(usize, u64)]) -> u64 {
    rows.len() as u64 + rows.iter().map(|r| r.1).sum::<u64>()
}

/// 协议消息校验错误：`(code, field_or_name, reason)`。
pub type Bad = (&'static str, String, String);

pub fn type_err(name: &str, why: impl Into<String>) -> Bad {
    ("type", name.to_string(), why.into())
}

pub fn range_err(name: &str, why: impl Into<String>) -> Bad {
    ("range", name.to_string(), why.into())
}

/// 检查列表行数、单值字节数和视图总字节数是否超过 `Limits`（C4）。
pub fn check_list(n: &str, rows: u64, bytes: usize, others: usize, l: &Limits) -> Result<(), Bad> {
    if rows > l.list_rows {
        return Err(range_err(n, format!("{rows} 行，超过 {}", l.list_rows)));
    }
    if bytes as u64 > l.value_bytes {
        return Err(range_err(n, format!("{bytes} 字节，超过 {}", l.value_bytes)));
    }
    if (others + bytes) as u64 > l.view_bytes {
        return Err(range_err(n, format!("视图合计 {} 字节，超过 {}", others + bytes, l.view_bytes)));
    }
    Ok(())
}

/// 界面加载原因（声明式插件直接记录最小尺寸）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// 核心要的（启用、重启界面文件有错的）：结果带着 `ask` 回给核心，编过才起进程
    Ask(u64),
    /// 这一代要开视图、手里没有对得上的：编不过就让核心收掉这一代
    View(u64),
    /// 人点了「重新加载」
    Reload,
    /// 窗口出来之前编布局里的内置插件
    Pre,
}

/// 插件状态变了，「出错」那条通知条要怎么办（E5）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrNote {
    Keep,
    /// 从别的变成出错：弹一条（已经有就换字）
    Show,
    /// 离开出错了（到在跑、已停、文件夹没了……）：收掉。重启当中的「启动中」不算离开，又出错时换字
    Close,
}

pub fn err_note(was: &str, now: &str) -> ErrNote {
    match (was == "error", now) {
        (false, "error") => ErrNote::Show,
        (_, "error" | "starting") => ErrNote::Keep,
        _ => ErrNote::Close,
    }
}

/// 一个插件这一代的 `warn` 限频表：名字 → 上次回 `warn` 的时刻；表满了以后的名字共用 `many`。
#[derive(Default, Debug)]
pub struct Warned {
    pub generation: u64,
    pub names: HashMap<String, Instant>,
    many: Option<Instant>,
}

/// 决定是否回发 `HostMsg::Warn` 及附带的名字（C4 限频）。
/// 返回 `Some(name_opt)` 表示本次应当发送 `warn`，`None` 表示被限频抑制。
pub fn check_warn_rate(table: &mut HashMap<String, Warned>, id: &str, generation: u64, raw_name: &str, now: Instant) -> Option<Option<String>> {
    let name = clip_bytes(raw_name, WARN_NAME_BYTES).to_string();
    let w = table.entry(id.to_string()).or_default();
    if w.generation != generation {
        *w = Warned {
            generation,
            ..Default::default()
        };
    }
    let due = |t: Option<&Instant>| !t.is_some_and(|t| now.duration_since(*t) < WARN_EVERY);
    if w.names.contains_key(&name) || w.names.len() < WARN_NAMES {
        if due(w.names.get(&name)) {
            w.names.insert(name.clone(), now);
            Some(Some(name))
        } else {
            None
        }
    } else if due(w.many.as_ref()) {
        w.many = Some(now);
        log(&format!(
            "{id} 第 {generation} 代：名字不对的属性还有很多（超过 {WARN_NAMES} 个），这一分钟里只回一条不带名字的 warn"
        ));
        Some(None)
    } else {
        None
    }
}

/// 插件通知条限频器：每个插件每一代在 10 秒窗口内最多 `Limits::DEFAULT.notify_per_10s` 条（C5）。
/// 旧一代的计数自动作废（D4）。返回 `true` 表示放行，`false` 表示超限应回 `warn busy`。
pub fn allow_plugin_notify(notified: &mut HashMap<(String, u64), VecDeque<Instant>>, id: &str, generation: u64, now: Instant) -> bool {
    notified.retain(|(i, g), _| i != id || *g == generation);
    let q = notified.entry((id.to_string(), generation)).or_default();
    while q.front().is_some_and(|t| now.duration_since(*t) >= NOTIFY_WINDOW) {
        q.pop_front();
    }
    if q.len() as u64 >= Limits::DEFAULT.notify_per_10s {
        return false;
    }
    q.push_back(now);
    true
}

/// 插件记录表与当前代际查找助手。
#[derive(Default, Debug)]
pub struct PluginRegistry {
    /// 核心的插件表，键是 `b/<文件夹>`、`u/<文件夹>`
    pub recs: BTreeMap<String, J>,
    /// 握手完、还没结束的一代
    pub gens: HashMap<String, u64>,
    /// 握手完的这一代是从哪个文件夹起的
    pub gen_dirs: HashMap<String, PathBuf>,
    /// 这一代 `hello` 里声明了支持 `close_check`
    pub close_checks: HashMap<String, u64>,
    /// 第一次扫完了用户插件目录
    pub scanned: bool,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 `id` 找插件记录：重名、清单有错的排在后面，同一个 `id` 有能用的优先返回。
    pub fn rec(&self, id: &str) -> Option<&J> {
        rec_by_id(&self.recs, id)
    }

    pub fn state(&self, id: &str) -> &str {
        self.rec(id).and_then(|r| r["state"].as_str()).unwrap_or("")
    }

    /// 插件可读名称（缺省回退为 `id`）。
    pub fn plugin_name(&self, id: &str) -> String {
        self.rec(id)
            .and_then(|r| r["name"].as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(id)
            .to_string()
    }

    /// 空分区、「换插件」列出的：已启用、有界面的插件（E1）。
    pub fn choices(&self) -> Vec<(String, String)> {
        choices_from(&self.recs)
    }

    /// 供关闭事务使用的 `id -> name` 映射表。
    pub fn display_names(&self) -> HashMap<String, String> {
        display_names_from(&self.recs)
    }
}

pub fn rec_by_id<'a>(recs: &'a BTreeMap<String, J>, id: &str) -> Option<&'a J> {
    let mut best: Option<&'a J> = None;
    for r in recs.values().filter(|r| r["id"].as_str() == Some(id)) {
        let usable = !matches!(r["state"].as_str(), Some("duplicate" | "manifest_error"));
        if usable || best.is_none() {
            best = Some(r);
        }
    }
    best
}

pub fn choices_from(recs: &BTreeMap<String, J>) -> Vec<(String, String)> {
    recs.values()
        .filter(|r| r["kind"] == "ui" && matches!(r["state"].as_str(), Some("starting" | "running" | "unresponsive" | "error")))
        .filter_map(|r| Some((r["id"].as_str()?.to_string(), r["name"].as_str().unwrap_or("").to_string())))
        .collect()
}

pub fn display_names_from(recs: &BTreeMap<String, J>) -> HashMap<String, String> {
    recs.values()
        .filter_map(|r| Some((r["id"].as_str()?.to_string(), r["name"].as_str().filter(|n| !n.is_empty())?.to_string())))
        .collect()
}

/// 分区标题栏状态记号（与 UI 层 `Status` 一一对应）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaneStatus {
    Run,
    Start,
    Stopped,
    Ask,
    Hang,
    Error,
    #[default]
    Unusable,
}

/// 放着插件的分区应该渲染成哪张卡片/视图（E1、E3）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneVisual {
    pub title: String,
    /// 与现有壳层约定的展示模式码：
    /// 1=插件界面, 2=界面文件有错, 3=太窄, 4=启动中/查找中, 5=没响应, 6=已停, 7=出错, 8=不可用/无界面, 9=未启用/清单错/重名
    pub ui_code: i32,
    pub mark: PaneStatus,
    pub since: String,
    pub head: String,
    pub note: String,
    pub primary: String,
    pub bad: bool,
}

/// 根据插件记录、视图打开状态、界面错误与分区尺寸推导出分区的展示模型（12 态卡片规则）。
#[allow(clippy::too_many_arguments)]
pub fn plugin_pane_visual(
    pid: &str,
    rec: Option<&J>,
    scanned: bool,
    open: bool,
    ui_min: (f32, f32),
    ui_has_errors: bool,
    ui_errors: &[String],
    rect_w: f32,
    rect_h: f32,
    now_unix_ms: u64,
) -> PaneVisual {
    let field = |k: &str| rec.and_then(|r| r[k].as_str()).unwrap_or("").to_string();
    let title = Some(field("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| pid.to_string());
    let state = field("state");
    let reason = field("reason");
    let since = rec
        .and_then(|r| r["state_since_unix_ms"].as_u64())
        .map(|t| format!("{} 起", finyard_core::procinfo::local_since(t, now_unix_ms)))
        .unwrap_or_default();
    let mark = match state.as_str() {
        "running" => PaneStatus::Run,
        "starting" => PaneStatus::Start,
        "stopped" => PaneStatus::Stopped,
        "discovered" => PaneStatus::Ask,
        "unresponsive" => PaneStatus::Hang,
        "error" => PaneStatus::Error,
        _ => PaneStatus::Unusable,
    };
    let s = |a: &str| a.to_string();
    let (ui_code, head, note, primary, bad) = match state.as_str() {
        "running" | "unresponsive" if open && (rect_w < ui_min.0 || rect_h < ui_min.1) => (
            3,
            s(""),
            format!("这块 {rect_w}×{rect_h}，插件要至少 {}×{}。把它拉大一点。", ui_min.0, ui_min.1),
            s(""),
            false,
        ),
        "unresponsive" if open => (5, s("没响应"), s("插件 3 秒没有回应，可能在忙。"), s("重启"), false),
        "running" if open => (1, s(""), s(""), s(""), false),
        // 不会有视图，别一直写「正在起来」
        "running" | "unresponsive" | "starting" if field("kind") == "process" => (8, s("没有界面"), s("这个插件没有界面，不用放进分区。"), s(""), false),
        "running" | "unresponsive" | "starting" => (4, s("启动中"), s("插件正在起来。"), s(""), false),
        "stopped" => (6, s("已停"), s("这个插件停用了。"), s("启用"), false),
        "discovered" => (9, s("还没启用"), s("这个插件还没启用过。"), s("启用"), false),
        "error" if ui_has_errors => (
            2,
            s("界面文件有错"),
            ui_errors.iter().take(SHOWN_ERRORS).cloned().collect::<Vec<_>>().join("\n"),
            s("重新加载"),
            true,
        ),
        "error" => (7, s("出错"), reason, s("重启"), true),
        "gone" => (8, s("不在了"), s("这个插件的文件夹不在了。"), s(""), true),
        "manifest_error" => (9, s("清单有错"), reason, s(""), true),
        "duplicate" => (9, s("重名"), reason, s(""), true),
        "enabled" => (8, s("没有界面"), s("这个插件只有数据，没有界面。"), s(""), false),
        _ if !scanned => (4, s("启动中"), s("正在找这个插件。"), s(""), false),
        _ => (8, s("不在了"), format!("找不到 {pid}：它可能被删了，或者还没放进插件目录。"), s(""), true),
    };
    PaneVisual {
        title,
        ui_code,
        mark,
        since,
        head,
        note,
        primary,
        bad,
    }
}

/// 视图到位快照信息（供 [`collect_arrived`] 判定）。
#[derive(Clone, Copy, Debug)]
pub struct OpenArrivalInfo {
    pub generation: u64,
    pub presented: bool,
    pub ready: bool,
    pub opened_at: u64,
}

/// 判定哪些正在等待「到位」的插件新一代已经到位（D4）。
///
/// - `frame`: 刚画完的帧号；窗口不可见时传 `None`（此时不要求 `presented`，只要 `ready` 或太窄即可）；
/// - `narrow`: 当前显示「太窄」卡片的分区集合。
pub fn collect_arrived(
    arrival: &HashMap<String, u64>,
    recover_panes: &HashMap<String, BTreeSet<u64>>,
    panes: &BTreeMap<u64, String>,
    open: &HashMap<u64, OpenArrivalInfo>,
    narrow: &BTreeSet<u64>,
    frame: Option<u64>,
) -> Vec<(String, u64)> {
    arrival
        .iter()
        .filter(|(pid, g)| {
            let only = recover_panes.get(*pid);
            panes.iter().filter(|(p, x)| x == pid && only.is_none_or(|o| o.contains(p))).all(|(pane, _)| {
                open.get(pane).is_some_and(|o| {
                    o.generation == **g
                        && match frame {
                            Some(f) => o.presented || (narrow.contains(pane) && f > o.opened_at),
                            None => o.ready || narrow.contains(pane),
                        }
                })
            })
        })
        .map(|(p, g)| (p.clone(), *g))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn err_note_transitions() {
        assert_eq!(err_note("running", "error"), ErrNote::Show);
        assert_eq!(err_note("error", "error"), ErrNote::Keep);
        assert_eq!(err_note("error", "starting"), ErrNote::Keep);
        assert_eq!(err_note("error", "running"), ErrNote::Close);
        assert_eq!(err_note("error", "stopped"), ErrNote::Close);
        assert_eq!(err_note("running", "starting"), ErrNote::Keep);
    }

    #[test]
    fn warn_rate_limits_and_caps_table() {
        let mut table = HashMap::new();
        let t0 = Instant::now();
        // 同一名字 60 秒内只发一次
        assert_eq!(check_warn_rate(&mut table, "p", 1, "foo", t0), Some(Some("foo".into())));
        assert_eq!(check_warn_rate(&mut table, "p", 1, "foo", t0 + Duration::from_secs(30)), None);
        assert_eq!(check_warn_rate(&mut table, "p", 1, "foo", t0 + WARN_EVERY), Some(Some("foo".into())));
        // 填满 256 个名字后，新名字合并为无名 warn
        for i in 1..WARN_NAMES {
            assert!(check_warn_rate(&mut table, "p", 1, &format!("k{i}"), t0).is_some());
        }
        assert_eq!(table["p"].names.len(), WARN_NAMES);
        assert_eq!(check_warn_rate(&mut table, "p", 1, "overflow1", t0), Some(None));
        assert_eq!(check_warn_rate(&mut table, "p", 1, "overflow2", t0 + Duration::from_secs(1)), None);
        // 换一代后清空重来
        assert_eq!(check_warn_rate(&mut table, "p", 2, "overflow1", t0), Some(Some("overflow1".into())));
        assert_eq!(table["p"].names.len(), 1);
    }

    #[test]
    fn notify_rate_limits_per_generation() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        for _ in 0..Limits::DEFAULT.notify_per_10s {
            assert!(allow_plugin_notify(&mut map, "p", 1, t0));
        }
        assert!(!allow_plugin_notify(&mut map, "p", 1, t0 + Duration::from_secs(1)));
        // 10 秒窗口过去恢复
        assert!(allow_plugin_notify(&mut map, "p", 1, t0 + NOTIFY_WINDOW));
        // 新一代作废旧代计数
        assert!(allow_plugin_notify(&mut map, "p", 2, t0 + NOTIFY_WINDOW));
        assert!(!map.contains_key(&("p".to_string(), 1)));
    }

    #[test]
    fn clip_bytes_respects_utf8_boundaries() {
        assert_eq!(clip_bytes("你好世界", 6), "你好");
        assert_eq!(clip_bytes("你好世界", 7), "你好");
        assert_eq!(clip_bytes("abc", 10), "abc");
    }

    #[test]
    fn pane_visual_covers_key_states() {
        let running = json!({"id": "p.a", "name": "示例", "state": "running", "kind": "ui"});
        let v_ok = plugin_pane_visual("p.a", Some(&running), true, true, (200.0, 120.0), false, &[], 400.0, 300.0, 0);
        assert_eq!(v_ok.ui_code, 1);
        assert_eq!(v_ok.mark, PaneStatus::Run);

        let v_narrow = plugin_pane_visual("p.a", Some(&running), true, true, (500.0, 120.0), false, &[], 400.0, 300.0, 0);
        assert_eq!(v_narrow.ui_code, 3);
        assert!(v_narrow.note.contains("500×120"));

        let err = json!({"id": "p.a", "name": "示例", "state": "error", "reason": "崩了"});
        let v_ui_err = plugin_pane_visual("p.a", Some(&err), true, false, (0.0, 0.0), true, &["第一行".into()], 400.0, 300.0, 0);
        assert_eq!(v_ui_err.ui_code, 2);
        assert_eq!(v_ui_err.primary, "重新加载");
        assert!(v_ui_err.bad);

        let v_missing = plugin_pane_visual("p.none", None, true, false, (0.0, 0.0), false, &[], 400.0, 300.0, 0);
        assert_eq!(v_missing.ui_code, 8);
        assert!(v_missing.bad);
    }

    #[test]
    fn arrival_respects_visible_and_hidden_modes() {
        let arrival = HashMap::from([("p.a".to_string(), 2u64)]);
        let recover = HashMap::new();
        let panes = BTreeMap::from([(0u64, "p.a".to_string())]);
        let open = HashMap::from([(
            0u64,
            OpenArrivalInfo {
                generation: 2,
                presented: false,
                ready: true,
                opened_at: 1,
            },
        )]);
        let narrow = BTreeSet::new();
        // 窗口可见但尚未 presented → 未到位
        assert!(collect_arrived(&arrival, &recover, &panes, &open, &narrow, Some(2)).is_empty());
        // 窗口不可见且 ready → 到位
        assert_eq!(collect_arrived(&arrival, &recover, &panes, &open, &narrow, None), vec![("p.a".into(), 2)]);
        // 太窄且开视图后画过一帧 → 到位
        let narrow_0 = BTreeSet::from([0u64]);
        assert_eq!(collect_arrived(&arrival, &recover, &panes, &open, &narrow_0, Some(2)), vec![("p.a".into(), 2)]);
    }
}
