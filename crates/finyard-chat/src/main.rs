//! 对话插件（`finyard.chat`，第 2 步工序 5）。经核心用全部提供 `agent` 能力的插件（Q2、Q3；v1.1 见 `docs/protocol.md`）。
//!
//! - 一个视图是会话列表、选文件夹、或者一个对话。新开的视图先是会话列表。
//! - 提供方按 `peer` 发现，会话列表合在一起（`finyard_chat::fleet`）：每个提供方先 `list` 拿第一页，再订 `sessions`；往下滚再 `list` 下一页（R3）。
//! - 新对话能选用哪个代理、在仓库的哪个工作区、空闲多久停；提供方在 `info` 里没说支持的不显示，也不发给它。
//! - 一个对话只订阅一次，几个视图各发一份、各自守自己的这一屏（R3）：`history` 拿最后那些，再订 `conv`。
//! - 调提供方一律用不等的 `call_to_then`、`sub_then`，界面回调里不等。
//! - 提供方换了一代（`peer` 经过 `down`、`off`、`gone` 再 `up`）：它的条目和 `rev` 作废，从头拿（Q3 第 4 步）；别的提供方不动。
//! - 每个视图记着上次发出去的树，没变就不再发；对话的行不在树里，只发变了的（改一行、往后加）。树怎么拼见 `ui.rs`。
use finyard_chat::fleet::{self, Agent, Fleet, Id, Moved, Owner, PAGE, STABLE};
use finyard_chat::inline::{self, InlineAct};
use finyard_chat::jump::{self, Jump};
use finyard_chat::place::{Place, git_root, wt_name};
use finyard_chat::*;
use finyard_plugin::agent::{CAP, IDLE_STOP_PRESETS, SetPolicy, StartExt, State5, SummaryExt};
use finyard_plugin::proto::{HOST_CONTEXT_CB, Level};
use finyard_plugin::serde_json::{self, Value, json};
use finyard_plugin::{App, Ctx, Error, Peer};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WORKTREE: &str = "host.worktree";
const NEEDS: &str = "host.needs";
const COORD: &str = "host.coord";
/// 问核心「这个文件夹在哪个工作区」最多等多久：人已经按了回车时，到点就不绑工作区照样开
const PLACE_WAIT: Duration = Duration::from_millis(1500);
/// 新对话里能选的工作区最多列几个，多的去工作区总览里开
const PLACES: usize = 12;
/// 一条 `list` 往后加的消息最多带多少字节，免得一行超过上限
const APPEND_BYTES: usize = 600 * 1024;
/// 全部对话记着的条目合起来最多多少（按 JSON 字节，每条另算 512 字节的零头）。超了放掉没有视图在放的旧条目，翻回去时再拿（R3、插件 20 MB）
const CACHE_BYTES: usize = 4 * 1024 * 1024;
/// 「复制整条」最多多少字节：放进一条 `clip`（C5 一行 1 MiB）
const COPY_MAX: usize = 1000 * 1024 - 4096;
/// 写剪贴板的凭条管 2 秒（W3），留一点给路上
const CLIP_FOR: Duration = Duration::from_millis(1800);
/// 会话列表一屏最多几行，组名也算（一棵树最多 500 个节点）
const SESS_ROWS: usize = 300;
/// 会话列表往后换一屏时，留上一屏最后几个在最前面
const SESS_KEEP: usize = 6;
/// 多久看一次收件箱（`finyard_chat::jump`）
const INBOX_EVERY: Duration = Duration::from_millis(400);

#[derive(Clone, PartialEq)]
enum Mode {
    List,
    /// 工作台模式下尚未打开具体会话时的干净引导空态（不再展示旧式会话列表首屏）
    Welcome,
    Folder,
    /// `None` 是选好了文件夹、还没发第一句的新对话
    Conv(Option<Id>),
}

/// 对话顶上展开着的那张选择卡片。号也是 `pick-open` 带的值。
const CARD_AGENT: i64 = 1;
const CARD_IDLE: i64 = 2;
const CARD_PLACE: i64 = 3;

struct View {
    mode: Mode,
    /// 是否运行在固定工作台主舞台模式（`context.mode == "workbench"`）
    workbench: bool,
    wb_repo_root: Option<String>,
    wb_wt_id: Option<String>,
    wb_cwd: Option<String>,
    wb_branch: Option<String>,
    /// 新对话的文件夹
    cwd: String,
    /// 新对话：选了哪个代理。`None` 是还没选，用默认的
    agent: Option<Agent>,
    /// 新对话：选了空闲多久停（秒）。`None` 是用提供方的默认
    idle: Option<u64>,
    /// 新对话：`cwd` 在哪个工作区里
    place: Option<Place>,
    /// 正在问核心 `place`
    placing: bool,
    /// 问一次加一：迟到的回包对不上就丢掉
    place_op: u64,
    /// 第一句已经按了回车，等 `place` 有了结论再发
    held: bool,
    /// 展开着哪张选择卡片（`CARD_*`），0 是没有
    card: i64,
    /// 最近用过的先后（越大越近）
    used: u64,
    /// 这一屏放哪些条目：`lo..=hi`，`hi` 是 `None` 时跟着最新（R3）
    lo: u64,
    hi: Option<u64>,
    open_tools: BTreeSet<u64>,
    models_open: bool,
    /// 新对话第一句发出去了、`start` 还没回
    starting: bool,
    /// 新对话第一句：按了回车、还没成为条目
    pend_new: Vec<(String, u64)>,
    /// 换一次这一屏（`show`）加一：迟到的 `start` 回包看它还是不是发的时候那一屏
    op: u64,
    /// 会话列表这一屏从排好的第几个起、放了几个；换一屏加一（从头看起）
    sess_lo: usize,
    sess_n: usize,
    sess_seq: i64,
    /// 上次发出去的树
    sent_page: Value,
    /// 上次发出去的行。不在对话里时消息流不在树里，主程序那边没有行，这里也清空
    sent_lines: Vec<Value>,
    /// `sent_lines` 按主程序的数法有几行、多少字节（一步一步改行时算中间超没超）
    sent_rows: usize,
    sent_size: usize,
    /// 点一次「复制整条」加一：补页回来时不是最后一次点的就不复制（q4 第 10 条）
    copy_op: u64,
    /// 最后一次点「复制整条」：凭条、什么时候点的、哪一轮
    copy_by: Option<(u64, Instant, u64)>,
    /// 拿全了、凭条却过期了的那一轮：再点一次马上就能复制
    copy_late: Option<(u64, String)>,
    /// 没发出去的话，按先后（「换回」一句一句拿走）。不用一个槽：连着两句发不出去时前一句会被盖掉（q4 第 4 条）
    unsent: Vec<String>,
    /// 请主程序放进输入框的那几次：第几次、哪一句。放没放由主程序定（框里有字就不放），放了会回 `took`
    offers: Vec<(i64, String)>,
    /// 最后那次还没回话
    offering: bool,
    bottom_seq: i64,
}

impl View {
    fn new(used: u64) -> View {
        View {
            mode: Mode::List,
            workbench: false,
            wb_repo_root: None,
            wb_wt_id: None,
            wb_cwd: None,
            wb_branch: None,
            cwd: String::new(),
            agent: None,
            idle: None,
            place: None,
            placing: false,
            place_op: 0,
            held: false,
            card: 0,
            used,
            lo: 0,
            hi: None,
            open_tools: BTreeSet::new(),
            models_open: false,
            starting: false,
            pend_new: vec![],
            op: 0,
            sess_lo: 0,
            sess_n: 0,
            sess_seq: 0,
            sent_page: Value::Null,
            sent_lines: vec![],
            sent_rows: 0,
            sent_size: 0,
            copy_op: 0,
            copy_by: None,
            copy_late: None,
            unsent: vec![],
            offers: vec![],
            offering: false,
            bottom_seq: 0,
        }
    }

    fn show(&mut self, mode: Mode) {
        self.mode = mode;
        self.lo = 0;
        self.hi = None;
        self.open_tools.clear();
        self.models_open = false;
        self.card = 0;
        self.bottom_seq += 1;
        self.op += 1;
    }

    /// 请主程序把这一句放进输入框。放进去了才从 `unsent` 里去掉。
    fn offer(&mut self, text: String) {
        let seq = self.offers.last().map_or(1, |o| o.0 + 1);
        self.offers.push((seq, text));
        // 前面几次的回话可能还在路上
        if self.offers.len() > 4 {
            self.offers.remove(0);
        }
        self.offering = true;
    }

    /// 主程序放进去了第 `seq` 次的那一句。
    fn took(&mut self, seq: i64) {
        self.offering &= self.offers.last().is_some_and(|o| o.0 != seq);
        let Some((_, text)) = self.offers.iter().find(|o| o.0 == seq) else { return };
        if let Some(i) = self.unsent.iter().position(|u| u == text) {
            self.unsent.remove(i);
        }
    }

    fn conv(&self) -> Option<&Id> {
        match &self.mode {
            Mode::Conv(Some(c)) => Some(c),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Conv {
    /// 这一份是第几份（插件里全局编号）。放掉再打开同一个对话是新的一份，旧的回调对不上就丢掉
    inst: u64,
    /// 手里的条目。最新的那一段一直接着（订阅往后加）；往前翻拿到的可能是隔开的几段，按 `n` 连着才算接得上
    items: BTreeMap<u64, Value>,
    /// `items` 合起来多大（`cost`）
    bytes: usize,
    rev: u64,
    sub: Option<u64>,
    /// 订阅什么时候接通的（`slow` 断了时看稳定了多久）
    sub_at: Option<Instant>,
    /// 正在拿 `history` 或者在订
    busy: bool,
    /// 往前翻的那一页在路上（点几下也只拿一次）
    paging: bool,
    /// 点开的工具行在补全文（一次一页）
    tools_busy: bool,
    /// 已知最早的条目号（`history` 说前面没有了）。0 是还不知道，按 1 算（Q4 从 1 起）
    floor: u64,
    /// 收到过 `history` 了
    loaded: bool,
    /// 手里没有的条目，号不大于它的是没拿过、或者放掉了的旧条目（订阅送来改它们的不收）；大于它的是拿快照以后新出的，一律收。
    /// 拿快照时是快照里最新那条，放掉条目时跟着涨。不用手里最大的号：重订时先送来的新条目会把它顶上去（q4 第 1 条）
    cut: u64,
    /// 放掉了全文、只留摘要的工具（插件自己的记号；条目里的 `cut` 是提供方说的「输出截短过」，两个意思不混）。
    /// `put` 换上新的条目时去掉
    thin: BTreeSet<u64>,
    choices: BTreeMap<u64, ChoiceSel>,
    /// 按了回车、还没成为条目的你的话
    pending: Vec<(String, u64)>,
    /// `slow` 断了以后什么时候再订、下次等多久（Q3 第 4 步）
    retry: Option<Instant>,
    backoff: Duration,
    /// 空闲多久停（秒），提供方回的实际值
    idle: Option<u64>,
    /// 问过提供方空闲多久停了（在路上的也算）
    idle_asked: bool,
    /// 提供方说改不了
    idle_no: bool,
}

#[derive(Default)]
struct Chat {
    /// 全部提供方、它们的会话摘要
    fleet: Fleet,
    /// 提供方的默认空闲时间（秒），新对话没选时显示它。`None` 是问过了、不知道
    idle_defaults: HashMap<String, Option<u64>>,
    /// 壳层「设置 → 常规与回收」显式下发的目标空闲回收秒数（供 `finyard.acp` 尚未就绪时补发）
    pending_idle_stop: Option<u64>,
    /// 本次运行是否已将提供方持久化空闲策略回同步给壳层
    idle_synced_from_provider: bool,
    /// 给每一份 `Conv` 编号
    next_gen: u64,
    convs: HashMap<Id, Conv>,
    views: BTreeMap<u64, View>,
    used: u64,
    /// 收件箱在哪。不是主程序起的（测试）没有
    inbox: Option<PathBuf>,
    ticks: u64,
    /// `inline-all`：`host.needs` 与 `host.coord` 订阅状态
    coord_started: bool,
    needs_list: Vec<Value>,
    need_acts: HashMap<String, InlineAct>,
    needs_listing: bool,
    needs_dirty: bool,
    coord_records: HashMap<String, Vec<Value>>,
}

impl Owner for Chat {
    fn fleet(&mut self) -> &mut Fleet {
        &mut self.fleet
    }

    fn fleet_changed(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        self.ask_idles(cx)?;
        self.render_all(cx)
    }
}

impl Chat {
    // ---------------- 一个对话（Q3「对话插件打开一个对话」） ----------------

    fn conv_start(&mut self, cx: &Ctx<Chat>, id: &Id) -> Result<(), Error> {
        let ok = self.fleet.up(&id.prov);
        self.next_gen += 1;
        let fresh = self.next_gen;
        let c = self.convs.entry(id.clone()).or_default();
        if c.inst == 0 {
            c.inst = fresh;
        }
        if !ok || c.busy || c.sub.is_some() {
            return Ok(());
        }
        c.busy = true;
        c.retry = None;
        let (ep, g) = (self.fleet.epoch(&id.prov), c.inst);
        let id = id.clone();
        cx.call_to_then(
            &id.prov.clone(),
            CAP,
            "history",
            json!({"conv": id.conv, "max": PAGE}),
            move |m: &mut Chat, cx, r| {
                if m.fleet.epoch(&id.prov) != ep {
                    return Ok(());
                }
                // 放掉过再打开的是新的一份：旧的回包不算
                let Some(c) = m.convs.get_mut(&id).filter(|c| c.inst == g) else {
                    return Ok(());
                };
                match r {
                    Ok(v) => {
                        let its = v["items"].as_array().cloned().unwrap_or_default();
                        // 快照里已经有的你的话，不再挂着
                        c.pending.retain(|p| !its.iter().any(|it| s(it, "kind") == "user" && s(it, "text") == p.0));
                        c.items.clear();
                        c.thin.clear();
                        c.bytes = 0;
                        c.floor = if v["more"] == true { 0 } else { its.first().map_or(1, |f| n(f, "n")) };
                        c.cut = its.last().map_or(0, |l| n(l, "n"));
                        for it in its {
                            c.put(n(&it, "n"), it);
                        }
                        c.rev = n(&v, "rev");
                        c.loaded = true;
                        let rev = c.rev;
                        // 换了一份快照：看这个对话的视图都回到跟着最新（原来往前翻的那一段可能已经不在手里）
                        for v in m.views.values_mut().filter(|v| v.conv() == Some(&id)) {
                            v.lo = 0;
                            v.hi = None;
                            v.bottom_seq += 1;
                        }
                        m.conv_sub(cx, &id, rev)?;
                    }
                    Err(e) => {
                        c.busy = false;
                        eprintln!("拿对话 {} 的条目没成：{}", id.conv, why(&e));
                        if code(&e) != "no_conv" {
                            c.later();
                        }
                    }
                }
                m.ask_idles(cx)?;
                m.render_conv(cx, &id)
            },
        )?;
        Ok(())
    }

    /// 订 `conv`，从 `since` 往后补。
    fn conv_sub(&mut self, cx: &Ctx<Chat>, id: &Id, since: u64) -> Result<(), Error> {
        let ep = self.fleet.epoch(&id.prov);
        let id = id.clone();
        let Some(c) = self.convs.get_mut(&id) else { return Ok(()) };
        c.busy = true;
        let g = c.inst;
        cx.sub_then(
            &id.prov.clone(),
            CAP,
            "conv",
            json!({"conv": id.conv, "since": since}),
            move |m: &mut Chat, cx, r| {
                let alive = m.fleet.epoch(&id.prov) == ep && m.convs.get(&id).is_some_and(|c| c.inst == g);
                if !alive {
                    // 订的时候那一份已经放掉了（或者换了一代）：接通了也撤掉，不占名额
                    if let Ok(sub) = r {
                        cx.unsub(sub)?;
                    }
                    return Ok(());
                }
                let c = m.convs.get_mut(&id).expect("刚查过");
                c.busy = false;
                match r {
                    Ok(sub) => {
                        c.sub = Some(sub);
                        c.sub_at = Some(Instant::now());
                    }
                    // 拿和订之间变得太多：从第 1 步重来
                    Err(e) if code(&e) == "too_far" => {
                        c.loaded = false;
                        m.conv_start(cx, &id)?;
                    }
                    Err(e) => {
                        eprintln!("订对话 {} 没成：{}", id.conv, why(&e));
                        c.later();
                    }
                }
                m.render_conv(cx, &id)
            },
        )?;
        Ok(())
    }

    /// 往前翻：这一屏前面紧挨着的已经在手里就往前放，没有就 `history` 再拿一页。
    /// 游标是这一屏最上面那条的 `n`，不是手里最小的 `n`：订阅送来的旧条目、放掉以后隔开的几段都不算接得上。
    fn older(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        let Some(id) = self.views.get(&view).and_then(|v| v.conv()).cloned() else {
            return Ok(());
        };
        let ok = self.fleet.up(&id.prov);
        let Some(c) = self.convs.get(&id) else { return Ok(()) };
        let v = self.views.get_mut(&view).expect("有");
        // lo 是 0 时这一屏从最新那一段的头起：先定下来
        if v.lo == 0 {
            v.lo = c.tail_start();
        }
        let top = v.lo;
        let mut k = top;
        while k > 1 && top - k < PAGE && c.items.contains_key(&(k - 1)) {
            k -= 1;
        }
        if k < top {
            if v.hi.is_none() {
                v.hi = Some(c.top());
            }
            v.lo = k;
            return self.render(cx, view);
        }
        if top <= c.floor.max(1) || c.paging || !ok {
            return Ok(());
        }
        let (ep, g) = (self.fleet.epoch(&id.prov), c.inst);
        if let Some(c) = self.convs.get_mut(&id) {
            c.paging = true;
        }
        let args = json!({"conv": id.conv, "before": top, "max": PAGE});
        cx.call_to_then(&id.prov.clone(), CAP, "history", args, move |m: &mut Chat, cx, r| {
            if m.fleet.epoch(&id.prov) != ep {
                return Ok(());
            }
            let Some(c) = m.convs.get_mut(&id).filter(|c| c.inst == g) else {
                return Ok(());
            };
            c.paging = false;
            match r {
                Ok(page) => {
                    // 往前翻拿到的 rev 不拿来改订阅用的游标（Q2）
                    let its = page["items"].as_array().cloned().unwrap_or_default();
                    if page["more"] != true {
                        c.floor = its.first().map_or(top, |f| n(f, "n"));
                    }
                    for it in its {
                        let k = n(&it, "n");
                        if !c.items.contains_key(&k) {
                            c.put(k, it);
                        }
                    }
                    // 回来的接不上这一屏（不该有）：当成前面没有了，免得一直拿
                    if !c.items.contains_key(&(top - 1)) {
                        c.floor = top;
                    }
                    m.older(cx, view)?;
                    m.trim_cache();
                    Ok(())
                }
                Err(e) => {
                    eprintln!("往前翻没成：{}", why(&e));
                    Ok(())
                }
            }
        })?;
        Ok(())
    }

    /// 手里的条目合起来超了 `CACHE_BYTES`：放掉没有视图在放的旧条目。
    /// 留着的：每个视图这一屏（`lo..=hi`，跟着最新的到最后），和每个对话最新的那 800 KiB（回到最新时要用）。
    /// 先把工具的全文放掉（只留摘要要的；这一屏点开着、整段放着的不放），点开时再拿：收起的工具不画全文，
    /// 不然几百个收起的工具会让「这一屏」大到没边，整段受保护的全放不掉（q4 第 2 条）。
    fn trim_cache(&mut self) {
        let total: usize = self.convs.values().map(|c| c.bytes).sum();
        if total <= CACHE_BYTES {
            return;
        }
        let mut over = total - CACHE_BYTES;
        for (id, c) in self.convs.iter_mut() {
            let full: BTreeSet<u64> = self
                .views
                .values()
                .filter(|v| v.conv() == Some(id))
                .flat_map(|v| shown_tools(&c.items, v.lo, v.hi, &v.open_tools))
                .collect();
            let strip: Vec<u64> = c
                .items
                .iter()
                .filter(|(k, it)| s(it, "kind") == "tool" && !c.thin.contains(k) && !full.contains(k))
                .map(|(k, _)| *k)
                .collect();
            for k in strip {
                if over == 0 {
                    return;
                }
                let mut it = c.items[&k].clone();
                if let Some(o) = it.as_object_mut() {
                    o.remove("input");
                    o.remove("output");
                }
                let was = c.bytes;
                c.put(k, it);
                c.thin.insert(k);
                over = over.saturating_sub(was.saturating_sub(c.bytes));
            }
        }
        for (id, c) in self.convs.iter_mut() {
            let keep: Vec<(u64, u64)> = self
                .views
                .values()
                .filter(|v| v.conv() == Some(id))
                .map(|v| (v.lo, v.hi.unwrap_or(u64::MAX)))
                .collect();
            let mut newest = u64::MAX;
            let mut acc = 0;
            for (k, it) in c.items.iter().rev() {
                acc += cost(it);
                if acc > MAX_BYTES {
                    break;
                }
                newest = *k;
            }
            let drop: Vec<u64> = c
                .items
                .keys()
                .copied()
                .filter(|k| *k < newest && !keep.iter().any(|(a, b)| a <= k && k <= b))
                .collect();
            let mut gone = 0;
            for k in drop {
                if over == 0 {
                    break;
                }
                if let Some(it) = c.items.remove(&k) {
                    let sz = cost(&it);
                    c.cut = c.cut.max(k);
                    c.bytes = c.bytes.saturating_sub(sz);
                    over = over.saturating_sub(sz);
                    gone += 1;
                }
            }
            if gone > 0 {
                eprintln!("条目超了 {CACHE_BYTES} 字节：对话 {} 放掉 {gone} 条旧的，翻回去时再拿", id.conv);
            }
            if over == 0 {
                break;
            }
        }
    }

    /// 这一屏点开的工具行里要整段放、手里只留了摘要的：向提供方拿，从前往后一次一页（`history` 一页最多 160 KiB，几条工具就满）。
    fn fetch_tools(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        const N: u64 = 6;
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        let Some(id) = v.conv().cloned() else { return Ok(()) };
        let ok = self.fleet.up(&id.prov);
        let Some(c) = self.convs.get_mut(&id) else { return Ok(()) };
        let want = shown_tools(&c.items, v.lo, v.hi, &v.open_tools).into_iter().find(|k| c.thin.contains(k));
        let Some(k) = want.filter(|_| ok && !c.tools_busy) else { return Ok(()) };
        c.tools_busy = true;
        let (ep, g) = (self.fleet.epoch(&id.prov), c.inst);
        let args = json!({"conv": id.conv, "before": k + N, "max": N});
        cx.call_to_then(&id.prov.clone(), CAP, "history", args, move |m: &mut Chat, cx, r| {
            let same = m.fleet.epoch(&id.prov) == ep;
            let Some(c) = m.convs.get_mut(&id).filter(|c| c.inst == g && same) else {
                return Ok(());
            };
            c.tools_busy = false;
            let its = r.map(|p| p["items"].as_array().cloned().unwrap_or_default()).unwrap_or_default();
            let mut got = false;
            for it in its {
                let x = n(&it, "n");
                if c.items.get(&x).is_some_and(|old| c.thin.contains(&x) && n(old, "rev") <= n(&it, "rev")) {
                    got |= x == k;
                    c.put(x, it);
                }
            }
            // 要的那条拿到了、这个视图还在这个对话上才接着拿下一页（拿不到就停，免得一直拿）；
            // 那一行收起了，fetch_tools 算出来没有要整段放的，自己就停
            if got && m.views.get(&view).is_some_and(|v| v.conv() == Some(&id)) {
                m.fetch_tools(cx, view)?;
            }
            m.render_conv(cx, &id)
        })?;
        Ok(())
    }

    /// 没有视图在看的对话：不订了，条目放掉。
    fn gc(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let shown: BTreeSet<Id> = self.views.values().filter_map(|v| v.conv().cloned()).collect();
        let gone: Vec<Id> = self.convs.keys().filter(|k| !shown.contains(*k)).cloned().collect();
        for k in gone {
            if let Some(c) = self.convs.remove(&k)
                && let Some(sub) = c.sub
            {
                cx.unsub(sub)?;
            }
        }
        Ok(())
    }

    // ---------------- 订阅的事件 ----------------

    fn event(&mut self, cx: &Ctx<Chat>, sub: u64, name: &str, data: &Value) -> Result<(), Error> {
        if self.fleet.event(sub, name, data).is_some() {
            return self.fleet_changed(cx);
        }
        let Some(id) = self.convs.iter().find(|(_, c)| c.sub == Some(sub)).map(|(k, _)| k.clone()) else {
            return Ok(());
        };
        let c = self.convs.get_mut(&id).expect("刚找到");
        match name {
            "items" => {
                for it in data["items"].as_array().cloned().unwrap_or_default() {
                    let k = n(&it, "n");
                    let rev = n(&it, "rev");
                    c.rev = c.rev.max(rev);
                    if s(&it, "kind") == "user"
                        && let Some(i) = c.pending.iter().position(|p| p.0 == s(&it, "text"))
                    {
                        c.pending.remove(i);
                    }
                    // 手里有的换新的；没有的只收拿快照以后新出的（号大于 cut）。改的是没拿过的旧条目就不收：
                    // 收了会在手里留一个隔开的点，往前翻时以为接得上（拿的时候 history 给的就是最新的样子）
                    let take = match c.items.get(&k) {
                        Some(old) => n(old, "rev") < rev,
                        None => k > c.cut,
                    };
                    if take {
                        if s(&it, "kind") != "choice" || s(&it, "state") != "waiting" {
                            c.choices.remove(&k);
                        }
                        c.put(k, it);
                    }
                }
            }
            "delta" => {
                trace(&format!("RX {}", s(data, "text")));
                let (k, rev) = (n(data, "n"), n(data, "rev"));
                c.rev = c.rev.max(rev);
                if let Some(it) = c.items.get_mut(&k)
                    && n(it, "rev") < rev
                {
                    let t = format!("{}{}", s(it, "text"), s(data, "text"));
                    it["text"] = json!(t);
                    it["rev"] = json!(rev);
                    c.bytes += bytes(&data["text"]).saturating_sub(2);
                }
            }
            "summaries" => {
                self.fleet.put_sums(&id.prov, data);
                return self.render_all(cx);
            }
            _ => {}
        }
        let r = self.render_conv(cx, &id);
        if name == "delta" {
            trace("TX");
        } else {
            self.trim_cache();
        }
        r
    }

    fn unsub(&mut self, cx: &Ctx<Chat>, sub: u64, reason: &str) -> Result<(), Error> {
        if self.fleet.unsub(sub, reason).is_some() {
            return self.render_all(cx);
        }
        let Some((id, c)) = self.convs.iter_mut().find(|(_, c)| c.sub == Some(sub)) else {
            return Ok(());
        };
        let slow = reason == "slow" && self.fleet.up(&id.prov);
        c.sub = None;
        if slow {
            // 读得慢断的：手里的 rev 还算数，等一会儿从收到过的最大 rev 接着订
            if c.sub_at.is_some_and(|t| t.elapsed() >= STABLE) {
                c.backoff = Duration::ZERO;
            }
            c.later();
        } else {
            // down 或者别的：rev 作废，等提供方 up 了从第 1 步重来
            c.loaded = false;
            c.retry = None;
        }
        self.render_all(cx)
    }

    fn peer(&mut self, cx: &Ctx<Chat>, p: &Peer) -> Result<(), Error> {
        let Some(moved) = self.fleet.peer(p) else { return Ok(()) };
        let mine: Vec<Id> = self.convs.keys().filter(|id| id.prov == p.id).cloned().collect();
        match moved {
            // 换了一代：手里这个提供方的全作废，从头拿（Q3「修订号」最后一条）
            Moved::Fresh => {
                self.idle_defaults.remove(&p.id);
                for v in self.views.values_mut() {
                    v.sess_lo = 0;
                }
                for id in &mine {
                    self.convs.insert(id.clone(), Conv::default());
                }
                fleet::start(self, cx, &p.id)?;
                for id in &mine {
                    self.conv_start(cx, id)?;
                }
            }
            // 订阅已经断了（核心另发 unsub down）
            Moved::Lost => {
                for id in &mine {
                    let c = self.convs.get_mut(id).expect("刚找到");
                    c.sub = None;
                    c.loaded = false;
                    c.busy = false;
                }
            }
            Moved::Same => {}
        }
        self.render_all(cx)
    }

    /// 每秒：到点重订的；「等了 N 秒」「N 秒前」跟着走。
    fn tick(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        fleet::tick(self, cx)?;
        let now = Instant::now();
        let due: Vec<Id> = self
            .convs
            .iter()
            .filter(|(_, c)| c.retry.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for id in due {
            let c = self.convs.get_mut(&id).expect("有");
            c.retry = None;
            if c.loaded {
                let rev = c.rev;
                self.conv_sub(cx, &id, rev)?;
            } else {
                self.conv_start(cx, &id)?;
            }
        }
        // 有等你的、在干活的才每秒重画（「等了 40 秒」「3 秒前」）；只有空闲倒计时的 15 秒一次（它按分钟写）
        self.ticks += 1;
        let every = |sm: &Value, st| match st {
            State5::WaitingHuman | State5::Working | State5::WaitingAgent => 1,
            State5::Idle if !sm["idle_deadline_ms"].is_null() => 15,
            _ => 0,
        };
        let live = self
            .fleet
            .sessions()
            .map(|(_, p, sm)| every(sm, Fleet::state5(p, sm)))
            .any(|k| k > 0 && self.ticks.is_multiple_of(k));
        if live { self.render_all(cx) } else { Ok(()) }
    }

    // ---------------- 空闲多久停（`set_policy`） ----------------

    /// 开着的对话、新对话用到的提供方，还没问过空闲多久停的问一次（两个时间都不写是只问不改）。不支持的提供方不问。
    fn ask_idles(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let can = |f: &Fleet, prov: &str| f.up(prov) && f.caps(prov).idle_stop_cfg;
        let convs: Vec<Id> = self
            .convs
            .iter()
            .filter(|(id, c)| !c.idle_asked && can(&self.fleet, &id.prov))
            .map(|(id, _)| id.clone())
            .collect();
        for id in convs {
            self.set_idle(cx, &id, None)?;
        }
        let want_all_provs = self.pending_idle_stop.is_some() || self.views.values().any(|v| v.workbench);
        let provs: BTreeSet<String> = if want_all_provs {
            self.fleet
                .provs
                .keys()
                .filter(|p| !self.idle_defaults.contains_key(*p) && can(&self.fleet, p))
                .cloned()
                .collect()
        } else {
            self.views
                .values()
                .filter(|v| v.mode == Mode::Conv(None))
                .filter_map(|v| self.agent_of(v))
                .map(|a| a.prov)
                .filter(|p| !self.idle_defaults.contains_key(p) && can(&self.fleet, p))
                .collect()
        };
        for prov in provs {
            self.idle_defaults.insert(prov.clone(), None);
            let ep = self.fleet.epoch(&prov);
            let desired = self.pending_idle_stop;
            let args = match desired {
                Some(secs) => json!({ "idle_stop_secs": secs }),
                None => json!({}),
            };
            cx.call_to_then(&prov.clone(), CAP, "set_policy", args, move |m: &mut Chat, cx, r| {
                if m.fleet.epoch(&prov) != ep {
                    return Ok(());
                }
                match r {
                    Ok(v) => {
                        let actual = v["idle_stop_secs"].as_u64();
                        m.idle_defaults.insert(prov, actual);
                        if let Some(secs) = actual
                            && (desired.is_some() || !m.idle_synced_from_provider)
                        {
                            m.idle_synced_from_provider = true;
                            let _ = cx.navigate("idle_policy_synced", json!({ "idle_stop_secs": secs }));
                        }
                    }
                    Err(e) => eprintln!("{prov}：问默认空闲多久停没成：{}", why(&e)),
                }
                m.render_all(cx)
            })?;
        }
        Ok(())
    }

    /// 将壳层「设置 → 常规与回收」选定的空闲回收时长热同步至所有支持 `idle_stop_cfg` 的代理提供方（如 `finyard.acp`）。
    fn apply_global_idle_stop(&mut self, cx: &Ctx<Chat>, secs: u64) -> Result<(), Error> {
        self.pending_idle_stop = Some(secs);
        let provs: Vec<String> = self
            .fleet
            .provs
            .keys()
            .filter(|p| self.fleet.up(p) && self.fleet.caps(p).idle_stop_cfg)
            .cloned()
            .collect();
        for prov in provs {
            let ep = self.fleet.epoch(&prov);
            cx.call_to_then(
                &prov.clone(),
                CAP,
                "set_policy",
                json!({ "idle_stop_secs": secs }),
                move |m: &mut Chat, cx, r| {
                    if m.fleet.epoch(&prov) != ep {
                        return Ok(());
                    }
                    match r {
                        Ok(v) => {
                            let actual = v["idle_stop_secs"].as_u64();
                            m.idle_defaults.insert(prov, actual);
                            if let Some(actual_secs) = actual {
                                m.idle_synced_from_provider = true;
                                let _ = cx.navigate("idle_policy_synced", json!({ "idle_stop_secs": actual_secs }));
                            }
                        }
                        Err(e) => cx.notify(Level::Error, &format!("更新全局空闲回收策略失败：{}", why(&e)))?,
                    }
                    m.render_all(cx)
                },
            )?;
        }
        Ok(())
    }

    /// 改一个对话空闲多久停；`secs` 是 `None` 时只问。显示的是提供方回的实际值，不是要的值。
    fn set_idle(&mut self, cx: &Ctx<Chat>, id: &Id, secs: Option<u64>) -> Result<(), Error> {
        let Some(c) = self.convs.get_mut(id) else { return Ok(()) };
        c.idle_asked = true;
        let (ep, g, id) = (self.fleet.epoch(&id.prov), c.inst, id.clone());
        let args = SetPolicy {
            conv: Some(id.conv.clone()),
            idle_stop_secs: secs,
            unload_secs: None,
        };
        cx.call_to_then(&id.prov.clone(), CAP, "set_policy", args, move |m: &mut Chat, cx, r| {
            if m.fleet.epoch(&id.prov) != ep {
                return Ok(());
            }
            let Some(c) = m.convs.get_mut(&id).filter(|c| c.inst == g) else {
                return Ok(());
            };
            match r {
                Ok(v) => c.idle = v["idle_stop_secs"].as_u64(),
                // 说了支持又回不支持：不再显示这一项
                Err(e) if matches!(code(&e), "unsupported" | "bad_args") => {
                    c.idle_no = true;
                    if secs.is_some() {
                        cx.notify(Level::Warn, "这个代理改不了空闲多久停")?;
                    }
                }
                Err(e) if secs.is_some() => cx.notify(Level::Error, &format!("改空闲多久停没成：{}", why(&e)))?,
                Err(e) => eprintln!("问对话 {} 空闲多久停没成：{}", id.conv, why(&e)),
            }
            m.render_conv(cx, &id)
        })?;
        Ok(())
    }

    /// 新对话用哪个代理：选过的（还能用时），没选是默认的。
    fn agent_of(&self, v: &View) -> Option<Agent> {
        v.agent.clone().or_else(|| self.fleet.default_agent())
    }

    // ---------------- 画 ----------------

    /// 换成这棵树，没变就不发。
    fn put_page(cx: &Ctx<Chat>, v: &mut View, view: u64, page: Value) -> Result<(), Error> {
        if !matches!(v.mode, Mode::Conv(_)) {
            (v.sent_lines, v.sent_rows, v.sent_size) = (vec![], 0, 0);
        }
        if v.sent_page != page {
            cx.ui(view, &page)?;
            v.sent_page = page;
        }
        Ok(())
    }

    fn render_all(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let views: Vec<u64> = self.views.keys().copied().collect();
        for v in views {
            self.render(cx, v)?;
        }
        Ok(())
    }

    fn render_conv(&mut self, cx: &Ctx<Chat>, id: &Id) -> Result<(), Error> {
        let views: Vec<u64> = self.views.iter().filter(|(_, v)| v.conv() == Some(id)).map(|(k, _)| *k).collect();
        for v in views {
            self.render(cx, v)?;
        }
        Ok(())
    }

    /// 全部提供方的会话，最近动过的先。
    fn sorted(&self) -> Vec<&Value> {
        let mut v: Vec<&Value> = self.fleet.sessions().map(|(_, _, sm)| sm).collect();
        order(&mut v);
        v
    }

    /// 这个对话在等的是不是选择题（会话列表写「等你回答」）。
    fn asks_choice(&self, id: &Id) -> bool {
        self.convs
            .get(id)
            .is_some_and(|c| c.items.values().any(|it| s(it, "kind") == "choice" && s(it, "state") == "waiting"))
    }

    /// 会话列表这一屏：按 5 态分组排好，从第 `lo` 个起放，放到 `SESS_ROWS` 行或 800 KiB 为止。
    /// 返回（行，放了几个，一共几个）。
    fn sess_window(&self, lo: usize, now: u64) -> (Vec<Value>, usize, usize) {
        let mut all: Vec<(State5, &str, &Value)> = self.fleet.sessions().map(|(prov, p, sm)| (Fleet::state5(p, sm), prov, sm)).collect();
        let at = |st: State5| GROUPS.iter().position(|g| *g == st).unwrap_or(GROUPS.len());
        all.sort_by_key(|(st, prov, sm)| (at(*st), std::cmp::Reverse((n(sm, "updated_ms"), s(sm, "conv"), *prov))));
        let count = |st: State5| all.iter().filter(|x| x.0 == st).count();
        // 摘要变少了、这一屏的起点已经出了头：从头放
        let lo = if lo >= all.len() { 0 } else { lo };
        let (mut sess, mut rows, mut size, mut last) = (vec![], 0, 2, None);
        let mut end = lo;
        for &(st, prov, sm) in &all[lo..] {
            let mut add = vec![];
            if last != Some(st) {
                add.push(group_row(st, count(st)));
            }
            let id = Id::new(prov, s(sm, "conv"));
            let label = self.fleet.label(prov, sm["backend"].as_str());
            add.push(sess_row(&self.fleet.key(&id), sm, st, &label, now, self.asks_choice(&id)));
            let (r, b) = (add.len(), add.iter().map(|x| bytes(x) + 1).sum::<usize>());
            if rows + r > SESS_ROWS || size + b > MAX_BYTES {
                break;
            }
            rows += r;
            size += b;
            sess.extend(add);
            last = Some(st);
            end += 1;
        }
        (sess, end - lo, all.len())
    }

    /// 对话顶上那一排能点开的小条：新对话的代理、工作区，空闲多久停。只有一个选择、提供方不支持的不放。
    fn bar(&self, v: &View) -> Vec<ui::Chip> {
        let mut out = vec![];
        let mut add = |kind: i64, text: String| {
            let label = match kind {
                CARD_AGENT => "对话:选代理",
                CARD_IDLE => "对话:空闲时间",
                _ => "对话:选工作区",
            };
            let open = v.card == kind;
            out.push(ui::Chip { kind, label, text, open });
        };
        let idle = |secs: Option<u64>| secs.map_or("空闲多久停".to_string(), |x| format!("空闲 {}后停", span(x * 1000)));
        match &v.mode {
            Mode::Conv(None) => {
                let agent = self.agent_of(v);
                let available = self.fleet.agents();
                if let Some(a) = agent.as_ref() {
                    if available.len() > 1 {
                        add(CARD_AGENT, self.fleet.label(&a.prov, a.backend.as_deref()));
                    }
                } else if !available.is_empty() {
                    add(CARD_AGENT, "未设置默认代理 · 点此选择".into());
                }
                if let Some(w) = v.place.as_ref().and_then(Place::current) {
                    add(CARD_PLACE, format!("工作区 {}", wt_name(w)));
                }
                if let Some(a) = agent.filter(|a| self.fleet.caps(&a.prov).idle_stop_cfg) {
                    add(CARD_IDLE, idle(v.idle.or(self.idle_defaults.get(&a.prov).copied().flatten())));
                }
            }
            Mode::Conv(Some(id)) if self.fleet.caps(&id.prov).idle_stop_cfg => {
                if let Some(c) = self.convs.get(id).filter(|c| !c.idle_no) {
                    add(CARD_IDLE, idle(c.idle));
                }
            }
            _ => {}
        }
        out
    }

    /// 展开的那张选择卡片里的东西。
    fn picks(&self, v: &View) -> Vec<ui::Pick> {
        let row = |value: String, name: String, desc: String, cur: bool| ui::Pick { value, name, desc, cur };
        match v.card {
            CARD_AGENT => {
                let cur = self.agent_of(v);
                let one = |a: Agent| {
                    row(
                        a.key(),
                        self.fleet.label(&a.prov, a.backend.as_deref()),
                        String::new(),
                        cur.as_ref() == Some(&a),
                    )
                };
                self.fleet.agents().into_iter().map(one).collect()
            }
            CARD_IDLE => {
                let cur = match v.conv() {
                    Some(id) => self.convs.get(id).and_then(|c| c.idle),
                    None => v.idle.or_else(|| self.idle_defaults.get(&self.agent_of(v)?.prov).copied().flatten()),
                };
                let one = |x: u64| row(x.to_string(), format!("{} 分钟", x / 60), String::new(), cur == Some(x));
                IDLE_STOP_PRESETS.into_iter().map(one).collect()
            }
            CARD_PLACE => {
                let Some(p) = &v.place else { return vec![] };
                let one = |w: &Value| row(s(w, "path").into(), wt_name(w), s(w, "path").into(), s(w, "wt_id") == p.wt_id);
                p.list.iter().take(PLACES).map(one).collect()
            }
            _ => vec![],
        }
    }

    fn render(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        let now = now_ms();
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        // 对话里说这个对话的提供方；新对话说选的那一个；会话列表里说全部
        let prov = match &v.mode {
            Mode::Conv(Some(id)) => Some(id.prov.clone()),
            Mode::Conv(None) => self.agent_of(v).map(|a| a.prov),
            _ => None,
        };
        let mut banner = self.fleet.banner(prov.as_deref());
        if v.mode == Mode::Conv(None) && prov.is_none() && !self.fleet.agents().is_empty() {
            banner = "尚未设置默认代理：请在上方点选已探测的 ACP 代理或内置 freehand，或前往「代理管理」设置默认代理".into();
        }
        let can = prov.as_deref().is_some_and(|p| self.fleet.up(p));
        let caps = prov.as_deref().map(|p| self.fleet.caps(p)).unwrap_or_default();
        let (chips, picks) = (self.bar(v), self.picks(v));
        let mut p = ui::Conv {
            chips,
            picks,
            bars: json!([]),
            bottom_seq: v.bottom_seq,
            unsent: v.unsent.len(),
            offer: v.offers.last().filter(|_| v.offering).cloned(),
            ..ui::Conv::default()
        };
        match v.mode.clone() {
            Mode::Welcome => {
                let ws_title = match (
                    v.wb_repo_root
                        .as_deref()
                        .and_then(|r| Path::new(r).file_name().and_then(|n| n.to_str()))
                        .filter(|s| !s.is_empty()),
                    v.wb_branch.as_deref().filter(|s| !s.is_empty()),
                ) {
                    (Some(r), Some(b)) => Some(format!("{r} · {b}")),
                    (Some(r), None) => Some(r.to_string()),
                    (None, Some(b)) => Some(b.to_string()),
                    (None, None) => None,
                };
                let default_agent = self.fleet.default_agent().map(|a| self.fleet.label(&a.prov, a.backend.as_deref()));
                let has_any_agent = !self.fleet.agents().is_empty();
                let welcome = ui::WorkbenchWelcome {
                    workspace_title: ws_title,
                    cwd: v.wb_cwd.as_deref(),
                    default_agent,
                    has_any_agent,
                };
                let page = ui::workbench_welcome(&banner, &welcome);
                let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
                Self::put_page(cx, v, view, page)
            }
            Mode::List => {
                let (rows, shown, total) = self.sess_window(v.sess_lo, now);
                let list = ui::List {
                    count: format!("{} 个", self.fleet.count()),
                    today: format!("今天花了 {}", usd(self.fleet.today_usd())),
                    top: v.sess_lo > 0,
                    // 往下还有：这一屏没放完手里的，或者提供方那边还有下一页
                    more: v.sess_lo + shown < total || self.fleet.more(),
                    seq: v.sess_seq,
                    rows,
                };
                let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
                v.sess_n = shown;
                Self::put_page(cx, v, view, list.page(&banner))
            }
            Mode::Folder => {
                let page = ui::folders(&banner, &recent_folders(&self.sorted()));
                let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
                Self::put_page(cx, v, view, page)
            }
            Mode::Conv(None) => {
                let label = self
                    .agent_of(v)
                    .map_or_else(|| "未设置默认代理".into(), |a| self.fleet.label(&a.prov, a.backend.as_deref()));
                let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
                p.title = "新对话".into();
                p.hide_back = v.workbench;
                p.meta = format!("{label} · {}", v.cwd);
                p.model = caps.set_model.then(|| "默认".into());
                p.running = v.starting;
                p.can_send = can && !v.starting;
                Self::put_page(cx, v, view, p.page(&banner))?;
                let sc = Screen {
                    conv: "",
                    items: &BTreeMap::new(),
                    lo: 0,
                    hi: None,
                    open_tools: &v.open_tools,
                    choices: &BTreeMap::new(),
                    pending: &v.pend_new,
                    now,
                    usd: caps.budget_usd,
                    skip_waiting_permits: false,
                };
                let lines = sc.lines();
                put_lines(cx, v, view, lines)
            }
            Mode::Conv(Some(id)) => {
                let sm = self.fleet.sum(&id).cloned().unwrap_or(Value::Null);
                let st = self.fleet.get(&id.prov).map_or(State5::Stopped, |p| Fleet::state5(p, &sm));
                let or = |x: &str, none: &str| if x.is_empty() { none.to_string() } else { x.to_string() };
                let model = s(&sm, "model");
                p.title = or(s(&sm, "title"), "新对话");
                p.can_rename = true;
                p.model = caps.set_model.then(|| or(model, "默认"));
                p.bars = json!(sm["bars"].as_array().cloned().unwrap_or_default());
                p.running = st == State5::Working;
                p.can_send = can;
                p.meta = self.meta(&id, &sm, st, now);
                let info = self.fleet.get(&id.prov).map(|p| &p.info["models"]).and_then(Value::as_array);
                p.models = info
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|x| ui::Pick {
                        value: s(x, "value").into(),
                        name: or(s(x, "name"), s(x, "value")),
                        desc: s(x, "description").into(),
                        cur: s(x, "value") == model,
                    })
                    .collect();
                let queued = sm["queued"].as_array().map(Vec::as_slice).unwrap_or_default();
                p.queued = queued.iter().map(|q| (q["qid"].clone(), s(q, "preview").into())).collect();
                let skip_waiting_permits = inline::has_managed_permit(&self.needs_list, &id.prov, &id.conv);
                let mut inline_cards = self
                    .coord_records
                    .get(&id.conv)
                    .map(|recs| inline::inline_coord_cards(recs, &id.conv))
                    .unwrap_or_default();
                inline_cards.extend(inline::inline_need_cards(&self.needs_list, &self.need_acts, &id.prov, &id.conv));
                let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
                p.hide_back = v.workbench;
                p.models_open = v.models_open;
                let empty = Conv::default();
                let c = self.convs.get(&id).unwrap_or(&empty);
                // 跟着最新、还没定从哪起：从手里最新那一段的头起（往前翻拿到的、隔开的不放进来）
                if v.hi.is_none() && v.lo == 0 {
                    v.lo = c.tail_start();
                }
                let lines = fit_lines(v, &self.fleet.key(&id), c, now, caps.budget_usd, skip_waiting_permits, &inline_cards);
                p.older = v.lo > c.floor.max(1);
                p.newer = v.hi.is_some_and(|h| c.top() > h);
                Self::put_page(cx, v, view, p.page(&banner))?;
                put_lines(cx, v, view, lines)
            }
        }
    }

    /// 标题下面那一行：代理、分支、第几轮、花了多少、停没停。
    fn meta(&self, id: &Id, sm: &Value, st: State5, now: u64) -> String {
        let ext = SummaryExt::from_summary(sm);
        let mut meta = vec![self.fleet.label(&id.prov, ext.backend.as_deref())];
        meta.extend(ext.branch.filter(|b| !b.is_empty()));
        meta.push(format!("第 {} 轮", n(sm, "turns")));
        if self.fleet.caps(&id.prov).budget_usd {
            meta.push(format!("已花 {}", usd(sm["total_usd"].as_f64().unwrap_or(0.0))));
        }
        match st {
            State5::WaitingAgent => meta.push(state_word(st).into()),
            // 摘要还没到的（刚新建）不说停了
            State5::Stopped if !sm.is_null() => meta.push(state_word(st).into()),
            State5::Idle => meta.extend(idle_left(sm, now).map(|left| format!("{left}后停"))),
            _ => {}
        }
        meta.join(" · ")
    }

    // ---------------- 界面上的动作 ----------------

    fn touch(&mut self, view: u64) {
        self.used += 1;
        if let Some(v) = self.views.get_mut(&view) {
            v.used = self.used;
        }
    }

    /// 会话列表里点了一行：这个插件已经有别的视图在显示对话，就在最近用过的那一个里打开；没有就这个视图换成这个对话。
    fn open(&mut self, cx: &Ctx<Chat>, view: u64, key: &str) -> Result<(), Error> {
        let Some(id) = self.fleet.resolve(key) else {
            // 列表画出去以后又来了同号的会话：新的行已经分得开了，让人看着再点一次
            cx.notify(Level::Warn, "这个会话刚变过，请在列表里再点一次")?;
            return self.render(cx, view);
        };
        let other = self.recent(|k, v| k != view && matches!(v.mode, Mode::Conv(_)));
        self.show_conv(cx, other.unwrap_or(view), &id)
    }

    /// 最近用过的、满足 `f` 的视图。
    fn recent(&self, f: impl Fn(u64, &View) -> bool) -> Option<u64> {
        self.views.iter().filter(|(k, v)| f(**k, v)).max_by_key(|(_, v)| v.used).map(|(k, _)| *k)
    }

    fn show_conv(&mut self, cx: &Ctx<Chat>, view: u64, id: &Id) -> Result<(), Error> {
        self.touch(view);
        if let Some(v) = self.views.get_mut(&view)
            && v.conv() != Some(id)
        {
            v.show(Mode::Conv(Some(id.clone())));
        }
        self.conv_start(cx, id)?;
        self.refresh_coord_records(cx, id.conv.clone())?;
        self.gc(cx)?;
        self.render_all(cx)
    }

    // ---------------- inline-all：`host.needs` & `host.coord` 与工作台上下文联动 ----------------

    /// 首次连上核心后订阅 `host.needs`（人通道）与 `host.coord`（只读协作记录）；
    /// 在无核心的离线单测环境若返回 `denied` / `unknown_cap` 则静默降级不报错。
    fn start_coord_watch(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        if self.coord_started {
            return Ok(());
        }
        self.coord_started = true;
        let _ = cx.call_then(NEEDS, "watch", json!({}), |m, cx, r| match r {
            Ok(_) => m.refresh_needs(cx),
            Err(_) => Ok(()),
        });
        let _ = cx.call_then(COORD, "watch", json!({}), |m, cx, r| {
            if r.is_ok() {
                m.refresh_open_coord_records(cx)?;
            }
            Ok(())
        });
        Ok(())
    }

    fn refresh_needs(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        if self.needs_listing {
            self.needs_dirty = true;
            return Ok(());
        }
        self.needs_listing = true;
        let sent = cx.call_then(NEEDS, "list", json!({}), |m, cx, r| {
            m.needs_listing = false;
            if let Ok(v) = r {
                m.needs_list = v["list"].as_array().cloned().unwrap_or_default();
                let list = &m.needs_list;
                m.need_acts.retain(|k, a| *a != InlineAct::Sent && list.iter().any(|n| s(n, "req_id") == k));
            }
            if std::mem::take(&mut m.needs_dirty) {
                m.refresh_needs(cx)?;
            }
            m.render_all(cx)
        });
        if sent.is_err() {
            self.needs_listing = false;
        }
        Ok(())
    }

    fn refresh_open_coord_records(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let convs: BTreeSet<String> = self.views.values().filter_map(|v| v.conv().map(|id| id.conv.clone())).collect();
        for conv in convs {
            self.refresh_coord_records(cx, conv)?;
        }
        Ok(())
    }

    fn refresh_coord_records(&mut self, cx: &Ctx<Chat>, conv: String) -> Result<(), Error> {
        if conv.is_empty() || !self.coord_started {
            return Ok(());
        }
        let target = conv.clone();
        let _ = cx.call_then(COORD, "records", json!({"conv": conv, "max": 40}), move |m, cx, r| {
            if let Ok(v) = r {
                let list = v["list"].as_array().cloned().unwrap_or_default();
                m.coord_records.insert(target, list);
                m.render_all(cx)?;
            }
            Ok(())
        });
        Ok(())
    }

    fn on_host_event(&mut self, cx: &Ctx<Chat>, cap: &str, name: &str) -> Result<(), Error> {
        if name != "changed" {
            return Ok(());
        }
        if cap == NEEDS {
            self.refresh_needs(cx)
        } else if cap == COORD {
            self.refresh_open_coord_records(cx)
        } else {
            Ok(())
        }
    }

    fn answer_inline_need(&mut self, cx: &Ctx<Chat>, req_id: String, choice: u64, note: String) -> Result<(), Error> {
        if matches!(self.need_acts.get(&req_id), Some(InlineAct::Sending | InlineAct::Sent)) {
            return Ok(());
        }
        let Some(need) = self.needs_list.iter().find(|n| s(n, "req_id") == req_id).cloned() else {
            return self.render_all(cx);
        };
        let args = inline::answer_args(&need, choice, &note);
        self.need_acts.insert(req_id.clone(), InlineAct::Sending);
        let key = req_id.clone();
        let sent = cx.call_then(NEEDS, "answer", args, move |m, cx, r| {
            match r {
                Ok(_) => {
                    m.need_acts.insert(key, InlineAct::Sent);
                }
                Err(Error::Remote(c)) if matches!(c.code.as_str(), "gone" | "stale") => {
                    m.need_acts.remove(&key);
                    cx.notify(Level::Warn, &format!("这张内联卡已失效：{}", c.text.unwrap_or(c.code)))?;
                }
                Err(e) => {
                    let msg = why(&e);
                    m.need_acts.insert(key, InlineAct::Failed(msg.clone()));
                    cx.notify(Level::Warn, &format!("审批未送达，请重试：{msg}"))?;
                }
            }
            m.refresh_needs(cx)?;
            m.render_all(cx)
        });
        if let Err(e) = sent {
            self.need_acts.insert(req_id, InlineAct::Failed(why(&e)));
        }
        self.render_all(cx)
    }

    fn apply_host_context(&mut self, cx: &Ctx<Chat>, view: u64, ctx: &Value) -> Result<(), Error> {
        let opt = |k: &str| ctx.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(v) = self.views.get_mut(&view) {
            if let Some(mode) = opt("mode") {
                v.workbench = mode == "workbench";
                if v.workbench && v.mode == Mode::List {
                    v.show(Mode::Welcome);
                }
            }
            if ctx.get("repo_root").is_some() {
                v.wb_repo_root = opt("repo_root");
            }
            if ctx.get("wt_id").is_some() {
                v.wb_wt_id = opt("wt_id");
            }
            if ctx.get("cwd").is_some() {
                v.wb_cwd = opt("cwd");
            }
            if ctx.get("branch").is_some() {
                v.wb_branch = opt("branch");
            }
        }
        let action = opt("action").unwrap_or_default();
        match action.as_str() {
            "open_conv" => {
                let id = match (opt("provider"), opt("conv_id")) {
                    (Some(p), Some(c)) => Some(Id::new(&p, &c)),
                    _ => opt("conv").and_then(|raw| raw.split_once('/').map(|(p, c)| Id::new(p, c))),
                };
                if let Some(id) = id {
                    return self.show_conv(cx, view, &id);
                }
            }
            "new_conv" => {
                if let Some(cwd) = opt("cwd") {
                    self.touch(view);
                    self.new_in(cx, view, cwd)?;
                    return self.gc(cx);
                }
            }
            "select_workspace" => {
                if let Some(v) = self.views.get_mut(&view)
                    && v.workbench
                {
                    v.show(Mode::Welcome);
                }
                self.gc(cx)?;
            }
            "workspace_cleared" => {
                if let Some(v) = self.views.get_mut(&view) {
                    v.wb_repo_root = None;
                    v.wb_wt_id = None;
                    v.wb_cwd = None;
                    v.wb_branch = None;
                    if v.workbench {
                        v.show(Mode::Welcome);
                    }
                }
                self.gc(cx)?;
            }
            "set_idle_stop" => {
                if let Some(secs) = ctx.get("idle_stop_secs").and_then(Value::as_u64) {
                    self.apply_global_idle_stop(cx, secs)?;
                }
                return Ok(());
            }
            _ => {}
        }
        self.render(cx, view)
    }

    /// 收件箱（`finyard_chat::jump`）：别的插件请这边打开一个会话、开新对话。
    /// 一个视图都没开时不拿，留着：对方看它还在，会告诉人先开一个对话分区；开了视图马上照做。
    fn inbox(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let to = self.recent(|_, v| matches!(v.mode, Mode::Conv(_))).or_else(|| self.recent(|_, _| true));
        let (Some(dir), Some(view)) = (&self.inbox, to) else { return Ok(()) };
        match jump::take(dir) {
            Some(Jump::Open(id)) => self.show_conv(cx, view, &id),
            Some(Jump::New { cwd }) => {
                self.touch(view);
                self.new_in(cx, view, cwd)?;
                self.gc(cx)
            }
            None => Ok(()),
        }
    }

    /// 这个视图换成在 `cwd` 里开的新对话。文件夹在 git 里的，问核心它是哪个工作区、同一个仓库还有哪些。
    fn new_in(&mut self, cx: &Ctx<Chat>, view: u64, cwd: String) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        v.pend_new.clear();
        v.show(Mode::Conv(None));
        v.place = None;
        v.placing = false;
        v.held = false;
        v.place_op += 1;
        let root = git_root(Path::new(&cwd));
        v.cwd = cwd;
        if let Some(root) = root {
            v.placing = true;
            let op = v.place_op;
            let args = json!({"repo_root": root.to_string_lossy()});
            cx.call_then_timeout(WORKTREE, "list", args, PLACE_WAIT, move |m: &mut Chat, cx, r| {
                let Some(v) = m.views.get_mut(&view).filter(|v| v.place_op == op) else {
                    return Ok(());
                };
                v.placing = false;
                match r {
                    Ok(l) => v.place = Place::of(Path::new(&v.cwd), &l),
                    Err(e) => eprintln!("问不到 {} 在哪个工作区，不绑：{}", v.cwd, why(&e)),
                }
                if std::mem::take(&mut v.held) {
                    m.launch(cx, view)?;
                }
                m.render(cx, view)
            })?;
        }
        self.ask_idles(cx)?;
        self.render(cx, view)
    }

    /// 新对话的第一句发出去（`start`）。v1.1 加的几项只发给报了 `capabilities` 的提供方。
    fn launch(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        let Some(text) = v.pend_new.first().map(|p| p.0.clone()) else { return Ok(()) };
        // 能发的时候（`can-send`）一定有能用的代理；等工作区的这一会儿里停了的，核心会回错
        let Some(a) = self.agent_of(v) else { return Ok(()) };
        let mut args = json!({"cwd": v.cwd, "text": text});
        if self.fleet.get(&a.prov).is_some_and(|p| p.v1_1) {
            let ext = StartExt {
                worktree: v.place.as_ref().map(|p| p.wt_id.clone()),
                backend: a.backend.clone(),
                idle_stop_secs: v.idle.filter(|_| self.fleet.caps(&a.prov).idle_stop_cfg),
                ephemeral: false,
                coord_env: None,
            };
            if let (Some(to), Ok(Value::Object(ext))) = (args.as_object_mut(), serde_json::to_value(ext)) {
                to.extend(ext);
            }
        }
        let (ep, op) = (self.fleet.epoch(&a.prov), v.op);
        cx.call_to_then(&a.prov.clone(), CAP, "start", args, move |m: &mut Chat, cx, r| {
            let same = m.fleet.epoch(&a.prov) == ep;
            let Some(v) = m.views.get_mut(&view) else { return Ok(()) };
            v.starting = false;
            let pend = std::mem::take(&mut v.pend_new);
            // 这一屏还在等这次新建才切过去；人已经走开了（回到列表、开了别的）就不动，新对话在会话列表里
            let waiting = v.op == op && v.mode == Mode::Conv(None);
            match r {
                Ok(ok) if same && waiting => {
                    let id = Id::new(&a.prov, s(&ok, "conv"));
                    v.show(Mode::Conv(Some(id.clone())));
                    // 回包里 `qid` 是空的：第一句是提供方自己处理掉的命令（Q8），不会有你的话的条目，不挂着（q4 第 7 条）
                    if !ok.get("qid").is_some_and(Value::is_null) {
                        m.convs.entry(id.clone()).or_default().pending = pend;
                    }
                    m.conv_start(cx, &id)?;
                }
                Ok(_) => {}
                Err(e) => give_back(cx, v, &text, &e)?,
            }
            m.render(cx, view)
        })?;
        Ok(())
    }

    fn send(&mut self, cx: &Ctx<Chat>, view: u64, text: String) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        let at = now_ms();
        match v.mode.clone() {
            Mode::Conv(None) if !v.starting => {
                v.starting = true;
                v.card = 0;
                v.pend_new.push((text, at));
                v.held = v.placing;
                let held = v.held;
                self.render(cx, view)?;
                if held { Ok(()) } else { self.launch(cx, view) }
            }
            Mode::Conv(Some(id)) => {
                self.convs.entry(id.clone()).or_default().pending.push((text.clone(), at));
                self.render_conv(cx, &id)?;
                let args = json!({"conv": id.conv, "text": text.clone()});
                cx.call_to_then(&id.prov.clone(), CAP, "send", args, move |m: &mut Chat, cx, r| {
                    let Some(c) = m.convs.get_mut(&id) else { return Ok(()) };
                    let drop_pending = |c: &mut Conv| {
                        if let Some(i) = c.pending.iter().position(|p| p.0 == text && p.1 == at) {
                            c.pending.remove(i);
                        }
                    };
                    match r {
                        // 排着的显示在输入框上方，不当成你的话；`qid` 是空的是提供方自己处理掉的命令（Q8），不会有你的话的条目
                        Ok(ok) if ok["queued"] == true || ok["qid"].is_null() => drop_pending(c),
                        Ok(_) => {}
                        Err(e) => {
                            drop_pending(c);
                            if let Some(v) = m.views.get_mut(&view) {
                                give_back(cx, v, &text, &e)?;
                            }
                        }
                    }
                    m.render_conv(cx, &id)
                })?;
                Ok(())
            }
            // 上一句还在路上、已经不在对话里了：主程序把字拿出来了，不能丢
            _ => {
                keep(cx, v, text.clone())?;
                v.offer(text);
                self.render(cx, view)
            }
        }
    }

    /// 选择卡片里点了一项。
    fn picked(&mut self, cx: &Ctx<Chat>, view: u64, value: &str) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        let card = std::mem::take(&mut v.card);
        // 第一句已经发出去了：这时换代理、换工作区都晚了
        if v.mode == Mode::Conv(None) && !v.starting {
            match card {
                CARD_AGENT => v.agent = Some(Agent::from_key(value)),
                CARD_IDLE => v.idle = value.parse().ok(),
                CARD_PLACE => {
                    if let Some(p) = &mut v.place
                        && let Some(w) = p.list.iter().find(|w| s(w, "path") == value)
                    {
                        p.wt_id = s(w, "wt_id").into();
                        v.cwd = value.into();
                    }
                }
                _ => {}
            }
        } else if let (Some(id), CARD_IDLE, Ok(secs)) = (v.conv().cloned(), card, value.parse()) {
            self.set_idle(cx, &id, Some(secs))?;
        }
        self.ask_idles(cx)?;
        self.render(cx, view)
    }

    /// 调一个对话上的方法，不等；没成弹一条通知。
    fn act(&mut self, cx: &Ctx<Chat>, view: u64, method: &'static str, mut args: Value) -> Result<(), Error> {
        let Some(id) = self.views.get(&view).and_then(|v| v.conv()).cloned() else {
            return Ok(());
        };
        args["conv"] = json!(id.conv);
        cx.call_to_then(&id.prov, CAP, method, args, move |m: &mut Chat, cx, r| {
            match r {
                Err(e) if code(&e) == "stale" => cx.notify(Level::Warn, "这张卡已经过期了（代理重起过，或者那一轮过了），回答没有交给它")?,
                Err(e) if code(&e) != "gone" => cx.notify(Level::Error, &format!("{method} 没成：{}", why(&e)))?,
                _ => {}
            }
            m.render_all(cx)
        })?;
        Ok(())
    }

    fn item(&self, view: u64, k: i64) -> Option<(Id, Value)> {
        let id = self.views.get(&view)?.conv()?.clone();
        let it = self.convs.get(&id)?.items.get(&(k.max(0) as u64))?.clone();
        Some((id, it))
    }

    /// 选择题：每道题都答了就交（Q2 的格式，选项按序号）。
    fn answer_choice(&mut self, cx: &Ctx<Chat>, view: u64, k: u64) -> Result<(), Error> {
        let Some((id, it)) = self.item(view, k as i64) else { return Ok(()) };
        let Some(sel) = self.convs.get(&id).and_then(|c| c.choices.get(&k)) else {
            return Ok(());
        };
        let Some(answers) = sel.answers() else { return Ok(()) };
        self.act(cx, view, "answer", answer_args(&it, "answers", json!(answers)))
    }

    /// 复制整条的一步：拿到全文了就凭点那一下的凭条写剪贴板；缺了就向提供方往前拿一页接着找；太大了说一声（不悄悄只复制一半）。
    /// `op` 是点「复制整条」那一下的号：这个视图后来又点过复制的，这一次作废，不盖掉后一次复制的字（q4 第 10 条）。
    #[allow(clippy::too_many_arguments)]
    fn copy_step(&mut self, cx: &Ctx<Chat>, view: u64, id: Id, g: u64, op: u64, mut tc: TurnCopy, r: Fed) -> Result<(), Error> {
        let latest = move |m: &Chat| m.views.get(&view).is_some_and(|v| v.copy_op == op);
        if !latest(self) {
            return Ok(());
        }
        match r {
            Fed::Done(text) => {
                let Some(v) = self.views.get_mut(&view).filter(|v| v.conv() == Some(&id)) else {
                    return Ok(());
                };
                let Some((token, at, k)) = v.copy_by else { return Ok(()) };
                if at.elapsed() < CLIP_FOR {
                    return match cx.clip(view, token, &text) {
                        Ok(()) => Ok(()),
                        Err(e) => cx.notify(Level::Warn, &format!("复制没成：{e}")),
                    };
                }
                v.copy_late = Some((k, text));
                cx.notify(Level::Warn, "这一轮很长，刚拿全，还没复制。再点一次「复制整条」就好")
            }
            Fed::TooBig(b) => cx.notify(
                Level::Warn,
                &format!(
                    "这一条回答超过 {} KiB，太长了，复制不了（最多 {} KiB）。可以在回答里拖着选一段复制",
                    b / 1024,
                    COPY_MAX / 1024
                ),
            ),
            Fed::Need(w) => {
                if !self.fleet.up(&id.prov) {
                    let who = self.fleet.label(&id.prov, None);
                    return cx.notify(Level::Warn, &format!("复制没成：{who} 插件不在，拿不到这一轮前面的字"));
                }
                let ep = self.fleet.epoch(&id.prov);
                let args = json!({"conv": id.conv, "before": w + 1, "max": PAGE});
                cx.call_to_then(&id.prov.clone(), CAP, "history", args, move |m: &mut Chat, cx, r| {
                    if m.fleet.epoch(&id.prov) != ep || !m.convs.get(&id).is_some_and(|c| c.inst == g) || !latest(m) {
                        return Ok(());
                    }
                    match r {
                        Ok(page) => {
                            let got: BTreeMap<u64, Value> = page["items"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|it| (n(&it, "n"), it))
                                .collect();
                            let r = tc.feed(&got, COPY_MAX);
                            if matches!(r, Fed::Need(x) if x == w) {
                                return cx.notify(Level::Warn, "复制没成：拿不到这一轮前面的字");
                            }
                            m.copy_step(cx, view, id, g, op, tc, r)
                        }
                        Err(e) => cx.notify(Level::Warn, &format!("复制没成：{}", why(&e))),
                    }
                })?;
                Ok(())
            }
        }
    }

    fn choice_sel(&mut self, view: u64, k: u64) -> Option<(&mut ChoiceSel, Value)> {
        let (id, it) = self.item(view, k as i64)?;
        let q = it["questions"].as_array().map_or(0, Vec::len);
        let c = self.convs.get_mut(&id)?;
        Some((c.choices.entry(k).or_insert_with(|| ChoiceSel::new(q)), it))
    }
}

/// `answer` 的参数。卡片上带了代理子进程的代次、第几轮的，原样带回（v1.1）：提供方拿它认出过期的卡，不把回答交错。
fn answer_args(it: &Value, what: &str, answer: Value) -> Value {
    let mut a = json!({"req": it["req"], what: answer});
    for k in ["agent_gen", "turn_seq"] {
        if !it[k].is_null() {
            a[k] = it[k].clone();
        }
    }
    a
}

/// 一个条目在缓存里算多大：JSON 字节加上零头。
fn cost(it: &Value) -> usize {
    bytes(it) + 512
}

impl Conv {
    fn put(&mut self, k: u64, it: Value) {
        self.bytes += cost(&it);
        self.thin.remove(&k);
        if let Some(old) = self.items.insert(k, it) {
            self.bytes = self.bytes.saturating_sub(cost(&old));
        }
    }

    /// 手里最新的条目号，没有是 0。
    fn top(&self) -> u64 {
        self.items.keys().next_back().copied().unwrap_or(0)
    }

    /// 手里最新那一段（按 `n` 连着）最前面那条，没有是 0。
    fn tail_start(&self) -> u64 {
        let mut k = self.top();
        while k > 1 && self.items.contains_key(&(k - 1)) {
            k -= 1;
        }
        k
    }

    fn later(&mut self) {
        self.backoff = (self.backoff * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        self.retry = Some(Instant::now() + self.backoff);
    }
}

/// 没发出去的话合起来最多多少（JSON 字节）
const UNSENT_MAX: usize = 900 * 1024;

/// 一句话排进「没发出去的」。
fn keep(cx: &Ctx<Chat>, v: &mut View, text: String) -> Result<(), Error> {
    v.unsent.push(text);
    while v.unsent.len() > 1 && bytes(&json!(v.unsent)) > UNSENT_MAX {
        v.unsent.remove(0);
        cx.notify(Level::Warn, "没发出去的话太多了，最早的那一句放不下，丢掉了")?;
    }
    Ok(())
}

/// 发不出去：字排进「没发出去的」，输入框空着就直接放回去，弹一条通知。画由调用方画。
fn give_back(cx: &Ctx<Chat>, v: &mut View, text: &str, e: &Error) -> Result<(), Error> {
    keep(cx, v, text.to_string())?;
    v.offer(text.to_string());
    let w = match code(e) {
        "too_many" => "已经排了 5 条，等一会儿再发".to_string(),
        "too_long" => "这句话太长了".to_string(),
        _ => why(e),
    };
    cx.notify(Level::Warn, &format!("没发出去：{w}"))
}

/// 这一屏的行，放得下的那些。先把块太多的行压成一个正文块，还超再少放几条（q4 第 6 条），`lo`、`hi` 跟着改。
fn fit_lines(v: &mut View, conv: &str, c: &Conv, now: u64, usd: bool, skip_waiting_permits: bool, inline_cards: &[Value]) -> Vec<Value> {
    let mut squeezed = false;
    loop {
        let sc = Screen {
            conv,
            items: &c.items,
            lo: v.lo,
            hi: v.hi,
            open_tools: &v.open_tools,
            choices: &c.choices,
            pending: &c.pending,
            now,
            usd,
            skip_waiting_permits,
        };
        let mut lines = sc.lines();
        if v.hi.is_none() && !inline_cards.is_empty() {
            lines.extend(inline_cards.iter().cloned());
        }
        if squeezed {
            lines.iter_mut().for_each(squeeze);
        }
        if !too_big(&lines) {
            return lines;
        }
        if !squeezed {
            squeezed = true;
            continue;
        }
        let keys: Vec<u64> = c.items.range(v.lo..=v.hi.unwrap_or(u64::MAX)).map(|(k, _)| *k).collect();
        match (keys.len(), v.hi) {
            // 不许超着发出去（主程序整条不收，这一屏就什么都没有）：优先保住内联审批卡
            (0 | 1, _) => {
                let mut only_inline = inline_cards.to_vec();
                if too_big(&only_inline) {
                    only_inline.clear();
                }
                return only_inline;
            }
            (2, None) => v.lo = keys[1],
            (2, Some(_)) => v.hi = Some(keys[0]),
            // 跟着最新：丢掉最前面三分之一
            (len, None) => v.lo = keys[len / 3],
            // 往前翻：丢掉最后面的，保住正在看的地方
            (len, Some(_)) => v.hi = Some(keys[len * 2 / 3 - 1]),
        }
    }
}

/// 对话的行：和上次发的比，只改变了的行、往后加新的；前面少了、多了就换整张。
/// 主程序每一步都按改完的整张核对行数、字节（C4）：一行一行改的中间哪一步超了就换整张（新表本身是合规的，q4 第 5 条）。
fn put_lines(cx: &Ctx<Chat>, v: &mut View, view: u64, lines: Vec<Value>) -> Result<(), Error> {
    let old = &v.sent_lines;
    let same_start = old.len() <= lines.len();
    let changed: Vec<usize> = if same_start {
        (0..old.len()).filter(|&i| old[i] != lines[i]).collect()
    } else {
        vec![]
    };
    let (mut rows, mut size) = (v.sent_rows, v.sent_size);
    let mut each_fits = true;
    for &i in &changed {
        rows = rows + count_rows(&lines[i..=i]) - count_rows(&old[i..=i]).min(rows);
        size = size + bytes(&lines[i]) - bytes(&old[i]).min(size);
        each_fits &= rows <= LIST_ROWS && size <= MAX_BYTES;
    }
    if same_start && changed.len() <= 8 && each_fits {
        for i in changed {
            cx.list_row(view, ui::LINES, i as u32, &lines[i])?;
        }
        let mut batch = vec![];
        let mut bsize = 0;
        for l in &lines[old.len()..] {
            rows += count_rows(std::slice::from_ref(l));
            let b = bytes(l);
            size += b;
            if !batch.is_empty() && bsize + b > APPEND_BYTES {
                cx.list_append(view, ui::LINES, &batch)?;
                batch.clear();
                bsize = 0;
            }
            batch.push(l.clone());
            bsize += b;
        }
        if !batch.is_empty() {
            cx.list_append(view, ui::LINES, &batch)?;
        }
    } else {
        cx.list_reset(view, ui::LINES, &lines)?;
        rows = count_rows(&lines);
        size = lines.iter().map(bytes).sum();
    }
    (v.sent_rows, v.sent_size) = (rows, size);
    v.sent_lines = lines;
    Ok(())
}

/// 量出字时间用（scripts/chat-latency.sh）：设了 `FINYARD_CHAT_TRACE` 就往那个文件追加「单调钟毫秒 字」。平常不设，什么都不做。
fn trace(what: &str) {
    use std::io::Write;
    static F: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let f = F.get_or_init(|| {
        let p = std::env::var_os("FINYARD_CHAT_TRACE")?;
        std::fs::OpenOptions::new().create(true).append(true).open(p).ok().map(std::sync::Mutex::new)
    });
    if let Some(f) = f {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: ts 是有效的输出位置。
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let ms = ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6;
        let _ = writeln!(f.lock().unwrap(), "{ms:.3} {what}");
    }
}

fn arg_s(a: &[Value], i: usize) -> String {
    a.get(i).and_then(Value::as_str).unwrap_or("").to_string()
}

fn arg_i(a: &[Value], i: usize) -> i64 {
    a.get(i).and_then(Value::as_i64).unwrap_or(-1)
}

fn main() {
    let chat = Chat {
        inbox: std::env::var_os("FINYARD_DATA_DIR").filter(|d| !d.is_empty()).map(PathBuf::from),
        ..Chat::default()
    };
    App::new(chat)
        .on_theme(|m, cx, _| m.start_coord_watch(cx))
        .on_open(|m, cx, view, _, _| {
            m.used += 1;
            m.views.insert(view, View::new(m.used));
            m.start_coord_watch(cx)?;
            fleet::start_all(m, cx)?;
            if let Some(ctx) = cx.view_context(view) {
                m.apply_host_context(cx, view, &ctx)?;
            }
            m.inbox(cx)?;
            m.render(cx, view)
        })
        .on_close(|m, cx, view| {
            m.views.remove(&view);
            m.gc(cx)
        })
        .on_event(|m, cx, cap, name, _| m.on_host_event(cx, cap, name))
        .on(HOST_CONTEXT_CB, |m, cx, view, a| {
            if let Some(ctx) = a.first() {
                m.apply_host_context(cx, view, ctx)?;
            }
            Ok(())
        })
        .on("inline-need-answer", |m, cx, _, a| {
            let req_id = arg_s(a, 0);
            let choice = a.get(1).and_then(Value::as_u64);
            let note = arg_s(a, 2);
            match choice {
                Some(c) if !req_id.is_empty() => m.answer_inline_need(cx, req_id, c, note),
                _ => Ok(()),
            }
        })
        .on("wb-new-conv", |m, cx, view, _| {
            let cwd = m.views.get(&view).and_then(|v| v.wb_cwd.clone());
            if let Some(cwd) = cwd {
                m.touch(view);
                m.new_in(cx, view, cwd)?;
                m.gc(cx)
            } else {
                Ok(())
            }
        })
        .on("wb-open-agents", |_, cx, _, _| cx.navigate("open_agents", json!({})))
        .on_peer(|m, cx, p| m.peer(cx, p))
        .on_sub_event(|m, cx, sub, name, data| m.event(cx, sub, name, data))
        .on_unsub(|m, cx, sub, reason| m.unsub(cx, sub, reason))
        .on("open", |m, cx, view, a| m.open(cx, view, &arg_s(a, 0)))
        .on("new-conv", |m, cx, view, _| {
            m.touch(view);
            if let Some(v) = m.views.get_mut(&view) {
                v.show(Mode::Folder);
            }
            m.gc(cx)?;
            m.render(cx, view)
        })
        .on("folder", |m, cx, view, a| {
            let cwd = arg_s(a, 0);
            m.new_in(cx, view, cwd)
        })
        .on("other-folder", |m, cx, view, _| {
            let start = recent_folders(&m.sorted()).into_iter().next();
            cx.pick_folder(
                view,
                "选一个文件夹，代理在里面干活",
                start.as_deref(),
                move |m: &mut Chat, cx, r| match r {
                    Ok(path) => m.new_in(cx, view, path),
                    Err(why) => {
                        if why != "cancel" {
                            eprintln!("选择框没弹：{why}");
                        }
                        m.render(cx, view)
                    }
                },
            )?;
            Ok(())
        })
        .on("back", |m, cx, view, _| {
            m.touch(view);
            if let Some(v) = m.views.get_mut(&view) {
                v.show(if v.workbench { Mode::Welcome } else { Mode::List });
            }
            m.gc(cx)?;
            m.render(cx, view)
        })
        .on("send", |m, cx, view, a| {
            m.touch(view);
            let text = arg_s(a, 0);
            if text.is_empty() { Ok(()) } else { m.send(cx, view, text) }
        })
        .on("stop", |m, cx, view, _| m.act(cx, view, "interrupt", json!({})))
        // 号是提供方给的（数、字符串都有），原样带回去
        .on("unqueue", |m, cx, view, a| m.act(cx, view, "unqueue", json!({"qid": a.first()})))
        .on("rename", |m, cx, view, a| {
            let t = arg_s(a, 0);
            if t.trim().is_empty() {
                return m.render(cx, view);
            }
            m.act(cx, view, "rename", json!({"title": t.trim()}))
        })
        .on("show-models", |m, cx, view, _| {
            if let Some(v) = m.views.get_mut(&view) {
                v.models_open = !v.models_open;
                v.card = 0;
            }
            m.render(cx, view)
        })
        .on("set-model", |m, cx, view, a| {
            if let Some(v) = m.views.get_mut(&view) {
                v.models_open = false;
            }
            m.act(cx, view, "set_model", json!({"model": arg_s(a, 0)}))?;
            m.render(cx, view)
        })
        .on("pick-open", |m, cx, view, a| {
            let k = arg_i(a, 0);
            if let Some(v) = m.views.get_mut(&view) {
                v.card = if v.card == k { 0 } else { k };
                v.models_open = false;
            }
            m.render(cx, view)
        })
        .on("pick", |m, cx, view, a| m.picked(cx, view, &arg_s(a, 0)))
        .on("tools", |m, cx, view, a| {
            let k = arg_i(a, 0).max(0) as u64;
            if let Some(v) = m.views.get_mut(&view)
                && !v.open_tools.remove(&k)
            {
                v.open_tools.insert(k);
            }
            m.fetch_tools(cx, view)?;
            m.render(cx, view)
        })
        .on("permit", |m, cx, view, a| {
            let Some((_, it)) = m.item(view, arg_i(a, 0)) else { return Ok(()) };
            let allow = a.get(1).and_then(Value::as_bool).unwrap_or(false);
            m.act(cx, view, "answer", answer_args(&it, "allow", json!(allow)))
        })
        .on("pick-opt", |m, cx, view, a| {
            let (k, q, i) = (arg_i(a, 0).max(0) as u64, arg_i(a, 1).max(0) as usize, arg_i(a, 2).max(0) as usize);
            let Some((sel, it)) = m.choice_sel(view, k) else { return Ok(()) };
            let multi = it["questions"][q]["multi"] == true;
            if let Some(p) = sel.picked.get_mut(q) {
                if multi {
                    if !p.remove(&i) {
                        p.insert(i);
                    }
                } else {
                    p.clear();
                    p.insert(i);
                }
                sel.texts[q] = None;
            }
            if needs_done(&it["questions"]) {
                m.render_all(cx)
            } else {
                m.answer_choice(cx, view, k)
            }
        })
        .on("write-opt", |m, cx, view, a| {
            let (k, q) = (arg_i(a, 0).max(0) as u64, arg_i(a, 1));
            if let Some((sel, _)) = m.choice_sel(view, k) {
                sel.writing = q as i32;
            }
            m.render_all(cx)
        })
        .on("write-done", |m, cx, view, a| {
            let (k, q, t) = (arg_i(a, 0).max(0) as u64, arg_i(a, 1).max(0) as usize, arg_s(a, 2));
            let Some((sel, it)) = m.choice_sel(view, k) else { return Ok(()) };
            sel.writing = -1;
            if q < sel.texts.len() && !t.trim().is_empty() {
                sel.texts[q] = Some(t);
                sel.picked[q].clear();
            }
            if needs_done(&it["questions"]) {
                m.render_all(cx)
            } else {
                m.answer_choice(cx, view, k)
            }
        })
        .on("choice-done", |m, cx, view, a| m.answer_choice(cx, view, arg_i(a, 0).max(0) as u64))
        .on("copy", |m, cx, view, a| {
            let k = arg_i(a, 0).max(0) as u64;
            let Some(id) = m.views.get(&view).and_then(|v| v.conv()).cloned() else {
                return Ok(());
            };
            let Some(c) = m.convs.get(&id) else { return Ok(()) };
            // 先在手里找这一轮的开头；缺了的 copy_step 往前拿
            let mut tc = TurnCopy::new(k);
            let r = tc.feed(&c.items, COPY_MAX);
            let g = c.inst;
            let v = m.views.get_mut(&view).expect("刚查过");
            v.copy_op += 1;
            v.copy_by = Some((arg_i(a, 1).max(0) as u64, Instant::now(), k));
            let op = v.copy_op;
            // 上次拿全了没赶上的
            let r = match v.copy_late.take().filter(|l| l.0 == k) {
                Some((_, text)) => Fed::Done(text),
                None => r,
            };
            m.copy_step(cx, view, id, g, op, tc, r)
        })
        .on("load-older", |m, cx, view, _| m.older(cx, view))
        .on("newest", |m, cx, view, _| {
            if let Some(v) = m.views.get_mut(&view) {
                v.hi = None;
                v.lo = 0;
                v.bottom_seq += 1;
            }
            m.render(cx, view)
        })
        .on("load-more", |m, cx, view, _| {
            // 这一屏后面还有手里的：换成后面一屏，刚看到的最后几个留在最前面；放到头了才向提供方拿下一页
            let now = now_ms();
            let Some(v) = m.views.get(&view) else { return Ok(()) };
            let (lo, shown) = (v.sess_lo, v.sess_n);
            let (_, _, total) = m.sess_window(lo, now);
            if lo + shown < total {
                if let Some(v) = m.views.get_mut(&view) {
                    v.sess_lo = lo + shown.saturating_sub(SESS_KEEP).max(1);
                    v.sess_seq += 1;
                }
                return m.render(cx, view);
            }
            fleet::load_more(m, cx)
        })
        // 点了「换回」：主程序已经把输入框里的字拿出来了（不是空的就排回去），请它放进最早的那句
        .on("swap", |m, cx, view, a| {
            let back = arg_s(a, 0);
            let Some(v) = m.views.get_mut(&view) else { return Ok(()) };
            if !back.is_empty() {
                keep(cx, v, back)?;
            }
            if let Some(first) = v.unsent.first().cloned() {
                v.offer(first);
            }
            m.render(cx, view)
        })
        .on("took", |m, cx, view, a| {
            if let Some(v) = m.views.get_mut(&view) {
                v.took(arg_i(a, 0));
            }
            m.render(cx, view)
        })
        .on("to-top", |m, cx, view, _| {
            if let Some(v) = m.views.get_mut(&view) {
                v.sess_lo = 0;
                v.sess_seq += 1;
            }
            m.render(cx, view)
        })
        .every(Duration::from_secs(1), |m, cx| m.tick(cx))
        .every(INBOX_EVERY, |m, cx| m.inbox(cx))
        .run();
}
