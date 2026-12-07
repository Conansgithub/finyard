//! 对话插件（`finyard.chat`，第 2 步工序 5）。经核心用 Claude Code 插件（`finyard.claude`）的 `agent` 能力（Q2、Q3）。
//!
//! - 一个视图是会话列表、选文件夹、或者一个对话。新开的视图先是会话列表。
//! - 会话列表：先 `list` 拿第一页，再订 `sessions`；往下滚再 `list` 下一页（R3）。
//! - 一个对话只订阅一次，几个视图各发一份、各自守自己的这一屏（R3）：`history` 拿最后那些，再订 `conv`。
//! - 调 Claude 插件一律用不等的 `call_to_then`、`sub_then`，界面回调里不等。
//! - Claude 插件换了一代（`peer` 经过 `down`、`off`、`gone` 再 `up`）：手里的条目和 `rev` 作废，从头拿（Q3 第 4 步）。
//! - 每个视图记着上次发出去的值，没变的不再发；对话的行只发变了的（改一行、往后加），别的换整张。
use finyard_chat::*;
use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error, Peer};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

const TO: &str = "finyard.claude";
const CAP: &str = "agent";
/// `history`、`list` 一页拿多少
const PAGE: u64 = 200;
/// 一条 `list` 往后加的消息最多带多少字节，免得一行超过上限
const APPEND_BYTES: usize = 600 * 1024;
/// 全部对话记着的条目合起来最多多少（按 JSON 字节，每条另算 512 字节的零头）。超了放掉没有视图在放的旧条目，翻回去时再拿（R3、插件 20 MB）
const CACHE_BYTES: usize = 4 * 1024 * 1024;
/// 「复制整条」最多多少字节：放进一个属性（C4 一个属性 1000 KiB），留一点给引号和转义
const COPY_MAX: usize = 1000 * 1024 - 4096;
/// 订阅接通以后稳定了这么久才把退避清零；不到就被 `slow` 断，等的时间接着翻倍（Q3 第 4 步）
const STABLE: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq)]
enum Mode {
    List,
    Folder,
    /// `None` 是选好了文件夹、还没发第一句的新对话
    Conv(Option<String>),
}

struct View {
    mode: Mode,
    /// 新对话的文件夹
    cwd: String,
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
    /// 会话列表这一屏从排好的第几个起、放了几个（守 2000 行、800 KiB）
    sess_lo: usize,
    sess_n: usize,
    sent_lines: Vec<Value>,
    /// `sent_lines` 按主程序的数法有几行、多少字节（一步一步改行时算中间超没超）
    sent_rows: u64,
    sent_size: usize,
    sent_sess: Vec<Value>,
    props: HashMap<&'static str, Value>,
    copy_seq: i64,
    /// 点一次「复制整条」加一：补页回来时不是最后一次点的就不复制（q4 第 10 条）
    copy_op: u64,
    /// 没发出去的话，按先后（界面上「换回」一句一句拿走）。不用一个槽：连着两句发不出去时前一句会被盖掉（q4 第 4 条）
    unsent: Vec<String>,
    /// `unsent` 每改一次加一。界面「换回」只回这个号和第几句，不回那句全文：
    /// 两段全文一起回会超过一条消息的上限，被主程序丢掉，输入框里原来的字就没了（第 3 轮 v3 新增的那条）
    unsent_seq: i64,
    draft_seq: i64,
    bottom_seq: i64,
}

impl View {
    fn new(used: u64) -> View {
        View {
            mode: Mode::List,
            cwd: String::new(),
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
            sent_lines: vec![],
            sent_rows: 0,
            sent_size: 0,
            sent_sess: vec![],
            props: HashMap::new(),
            copy_seq: 0,
            copy_op: 0,
            unsent: vec![],
            unsent_seq: 0,
            draft_seq: 0,
            bottom_seq: 0,
        }
    }

    fn show(&mut self, mode: Mode) {
        self.mode = mode;
        self.lo = 0;
        self.hi = None;
        self.open_tools.clear();
        self.models_open = false;
        self.bottom_seq += 1;
        self.op += 1;
    }

    fn conv(&self) -> Option<&str> {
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
    /// 放掉了全文、只留摘要的工具（插件自己的记号；条目里的 `cut` 是 Claude 插件说的「输出截短过」，两个意思不混）。
    /// `put` 换上新的条目时去掉
    thin: BTreeSet<u64>,
    choices: BTreeMap<u64, ChoiceSel>,
    /// 按了回车、还没成为条目的你的话
    pending: Vec<(String, u64)>,
    /// `slow` 断了以后什么时候再订、下次等多久（Q3 第 4 步）
    retry: Option<Instant>,
    backoff: Duration,
}

#[derive(Default)]
struct Chat {
    /// Claude 插件现在怎么样（P4）。`None` 是一条 `peer` 都没收到
    peer: Option<String>,
    /// Claude 插件换一代加一：之前发出去的调用回来时对不上就丢掉
    epoch: u64,
    sums: HashMap<String, Value>,
    sess_sub: Option<u64>,
    sess_busy: bool,
    sess_more: bool,
    sess_before: Option<Value>,
    sess_retry: Option<Instant>,
    sess_backoff: Duration,
    /// 会话列表收到过的最大 `rev`：`slow` 断了从它接着订（Q3 第 4 步）。`None` 是要从第一页重拿
    sess_rev: Option<u64>,
    sess_sub_at: Option<Instant>,
    /// 给每一份 `Conv` 编号
    next_gen: u64,
    info: Value,
    convs: HashMap<String, Conv>,
    views: BTreeMap<u64, View>,
    used: u64,
}

fn up(m: &Chat) -> bool {
    matches!(m.peer.as_deref(), Some("up" | "stuck"))
}

fn code(e: &Error) -> &str {
    match e {
        Error::Remote(c) => &c.code,
        _ => "",
    }
}

fn why(e: &Error) -> String {
    match e {
        Error::Remote(c) => c.text.clone().unwrap_or_else(|| c.code.clone()),
        e => e.to_string(),
    }
}

impl Chat {
    // ---------------- 会话列表（R3） ----------------

    fn sessions_start(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        if !up(self) || self.sess_busy || self.sess_sub.is_some() {
            return Ok(());
        }
        // 这一次重新来：之前设的重试作废（不然它到点又订一次，盖掉这次接好的）
        self.sess_retry = None;
        if let Some(rev) = self.sess_rev {
            return self.sess_sub(cx, rev);
        }
        self.sess_busy = true;
        let ep = self.epoch;
        cx.call_to_then(TO, CAP, "list", json!({"max": PAGE}), move |m, cx, r| {
            if m.epoch != ep {
                return Ok(());
            }
            m.sess_busy = false;
            match r {
                Ok(v) => {
                    m.take_page(&v);
                    // 第一页的 rev 才是订阅的游标；往下翻的页不改它
                    let rev = n(&v, "rev");
                    m.sess_rev = Some(rev);
                    m.sess_sub(cx, rev)?;
                }
                Err(e) => {
                    eprintln!("拿会话列表没成：{}", why(&e));
                    m.sess_later();
                }
            }
            m.render_all(cx)
        })?;
        Ok(())
    }

    fn sess_sub(&mut self, cx: &Ctx<Chat>, since: u64) -> Result<(), Error> {
        self.sess_busy = true;
        let ep = self.epoch;
        cx.sub_then(TO, CAP, "sessions", json!({"since": since}), move |m, cx, r| {
            if m.epoch != ep {
                if let Ok(id) = r {
                    cx.unsub(id)?;
                }
                return Ok(());
            }
            m.sess_busy = false;
            match r {
                Ok(id) => {
                    m.sess_sub = Some(id);
                    m.sess_sub_at = Some(Instant::now());
                }
                // 拿和订之间变得太多：从第一页重来，手里的摘要作废
                Err(e) if code(&e) == "too_far" => {
                    m.sess_fresh();
                    m.sess_retry = Some(Instant::now());
                }
                Err(e) => {
                    eprintln!("订会话列表没成：{}", why(&e));
                    m.sess_later();
                }
            }
            m.render_all(cx)
        })?;
        Ok(())
    }

    /// 会话列表从头拿：摘要、游标、各视图的这一屏都作废。
    fn sess_fresh(&mut self) {
        self.sess_rev = None;
        self.sums.clear();
        self.sess_more = false;
        self.sess_before = None;
        for v in self.views.values_mut() {
            v.sess_lo = 0;
        }
    }

    fn sess_later(&mut self) {
        self.sess_backoff = (self.sess_backoff * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        self.sess_retry = Some(Instant::now() + self.sess_backoff);
    }

    /// `list` 的一页收进来。
    fn take_page(&mut self, v: &Value) {
        let list = v["list"].as_array().cloned().unwrap_or_default();
        self.sess_more = v["more"] == true;
        if let Some(last) = list.last() {
            self.sess_before = Some(json!([n(last, "updated_ms"), s(last, "conv")]));
        }
        for sm in list {
            self.put_sum(sm);
        }
    }

    fn put_sum(&mut self, sm: Value) {
        let c = s(&sm, "conv").to_string();

        if self.sums.get(&c).is_none_or(|old| n(old, "rev") <= n(&sm, "rev")) {
            self.sums.insert(c, sm);
        }
    }

    fn load_more(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        if !up(self) || !self.sess_more || self.sess_busy {
            return Ok(());
        }
        let Some(before) = self.sess_before.clone() else { return Ok(()) };
        self.sess_busy = true;
        let ep = self.epoch;
        cx.call_to_then(TO, CAP, "list", json!({"before": before, "max": PAGE}), move |m, cx, r| {
            if m.epoch != ep {
                return Ok(());
            }
            m.sess_busy = false;
            match r {
                Ok(v) => m.take_page(&v),
                Err(e) => eprintln!("拿下一页会话没成：{}", why(&e)),
            }
            m.render_all(cx)
        })?;
        Ok(())
    }

    // ---------------- 一个对话（Q3「对话插件打开一个对话」） ----------------

    fn conv_start(&mut self, cx: &Ctx<Chat>, conv: &str) -> Result<(), Error> {
        let ok = up(self);
        self.next_gen += 1;
        let fresh = self.next_gen;
        let c = self.convs.entry(conv.to_string()).or_default();
        if c.inst == 0 {
            c.inst = fresh;
        }
        if !ok || c.busy || c.sub.is_some() {
            return Ok(());
        }
        c.busy = true;
        c.retry = None;
        let (ep, g) = (self.epoch, c.inst);
        let id = conv.to_string();
        cx.call_to_then(TO, CAP, "history", json!({"conv": conv, "max": PAGE}), move |m, cx, r| {
            if m.epoch != ep {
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
                    for v in m.views.values_mut().filter(|v| v.conv() == Some(id.as_str())) {
                        v.lo = 0;
                        v.hi = None;
                        v.bottom_seq += 1;
                    }
                    m.conv_sub(cx, &id, rev)?;
                }
                Err(e) => {
                    c.busy = false;
                    eprintln!("拿对话 {id} 的条目没成：{}", why(&e));
                    if code(&e) != "no_conv" {
                        c.later();
                    }
                }
            }
            m.render_conv(cx, &id)
        })?;
        Ok(())
    }

    /// 订 `conv`，从 `since` 往后补。
    fn conv_sub(&mut self, cx: &Ctx<Chat>, conv: &str, since: u64) -> Result<(), Error> {
        let ep = self.epoch;
        let id = conv.to_string();
        let Some(c) = self.convs.get_mut(conv) else { return Ok(()) };
        c.busy = true;
        let g = c.inst;
        cx.sub_then(TO, CAP, "conv", json!({"conv": conv, "since": since}), move |m, cx, r| {
            let alive = m.epoch == ep && m.convs.get(&id).is_some_and(|c| c.inst == g);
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
                    eprintln!("订对话 {id} 没成：{}", why(&e));
                    c.later();
                }
            }
            m.render_conv(cx, &id)
        })?;
        Ok(())
    }

    /// 往前翻：这一屏前面紧挨着的已经在手里就往前放，没有就 `history` 再拿一页。
    /// 游标是这一屏最上面那条的 `n`，不是手里最小的 `n`：订阅送来的旧条目、放掉以后隔开的几段都不算接得上。
    fn older(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        let Some(conv) = self.views.get(&view).and_then(|v| v.conv()).map(String::from) else {
            return Ok(());
        };
        let Some(c) = self.convs.get(&conv) else { return Ok(()) };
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
        if top <= c.floor.max(1) || c.paging || !up(self) {
            return Ok(());
        }
        let (ep, g) = (self.epoch, c.inst);
        if let Some(c) = self.convs.get_mut(&conv) {
            c.paging = true;
        }
        cx.call_to_then(TO, CAP, "history", json!({"conv": conv, "before": top, "max": PAGE}), move |m, cx, r| {
            if m.epoch != ep {
                return Ok(());
            }
            let Some(c) = m.convs.get_mut(&conv).filter(|c| c.inst == g) else {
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
                .filter(|v| v.conv() == Some(id.as_str()))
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
                .filter(|v| v.conv() == Some(id.as_str()))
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
                eprintln!("条目超了 {CACHE_BYTES} 字节：对话 {id} 放掉 {gone} 条旧的，翻回去时再拿");
            }
            if over == 0 {
                break;
            }
        }
    }

    /// 这一屏点开的工具行里要整段放、手里只留了摘要的：向 Claude 插件拿，从前往后一次一页（`history` 一页最多 160 KiB，几条工具就满）。
    fn fetch_tools(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        const N: u64 = 6;
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        let Some(conv) = v.conv().map(String::from) else { return Ok(()) };
        let ok = up(self);
        let Some(c) = self.convs.get_mut(&conv) else { return Ok(()) };
        let want = shown_tools(&c.items, v.lo, v.hi, &v.open_tools).into_iter().find(|k| c.thin.contains(k));
        let Some(k) = want.filter(|_| ok && !c.tools_busy) else { return Ok(()) };
        c.tools_busy = true;
        let (ep, g) = (self.epoch, c.inst);
        cx.call_to_then(TO, CAP, "history", json!({"conv": conv, "before": k + N, "max": N}), move |m, cx, r| {
            let Some(c) = m.convs.get_mut(&conv).filter(|c| c.inst == g && m.epoch == ep) else {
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
            if got && m.views.get(&view).is_some_and(|v| v.conv() == Some(conv.as_str())) {
                m.fetch_tools(cx, view)?;
            }
            m.render_conv(cx, &conv)
        })?;
        Ok(())
    }

    /// 没有视图在看的对话：不订了，条目放掉。
    fn gc(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let shown: BTreeSet<String> = self.views.values().filter_map(|v| v.conv().map(String::from)).collect();
        let gone: Vec<String> = self.convs.keys().filter(|k| !shown.contains(*k)).cloned().collect();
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
        if Some(sub) == self.sess_sub {
            match name {
                "info" => self.info = data.clone(),
                "summaries" => {
                    for sm in data["list"].as_array().cloned().unwrap_or_default() {
                        // 会话列表订阅送来的：游标跟着走（往下翻的页、对话订阅里的摘要不改它）
                        self.sess_rev = Some(self.sess_rev.unwrap_or(0).max(n(&sm, "rev")));
                        self.put_sum(sm);
                    }
                }
                _ => {}
            }
            return self.render_all(cx);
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
                for sm in data["list"].as_array().cloned().unwrap_or_default() {
                    self.put_sum(sm);
                }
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
        let slow = reason == "slow" && up(self);
        if Some(sub) == self.sess_sub {
            self.sess_sub = None;
            if slow {
                // 稳定过一阵子才从 1 秒重新算；刚接上就又断，等的时间接着翻倍
                if self.sess_sub_at.is_some_and(|t| t.elapsed() >= STABLE) {
                    self.sess_backoff = Duration::ZERO;
                }
                self.sess_later();
            }
            return self.render_all(cx);
        }
        let Some(c) = self.convs.values_mut().find(|c| c.sub == Some(sub)) else {
            return Ok(());
        };
        c.sub = None;
        if slow {
            // 读得慢断的：手里的 rev 还算数，等一会儿从收到过的最大 rev 接着订
            if c.sub_at.is_some_and(|t| t.elapsed() >= STABLE) {
                c.backoff = Duration::ZERO;
            }
            c.later();
        } else {
            // down 或者别的：rev 作废，等 Claude 插件 up 了从第 1 步重来
            c.loaded = false;
            c.retry = None;
        }
        self.render_all(cx)
    }

    fn peer(&mut self, cx: &Ctx<Chat>, p: &Peer) -> Result<(), Error> {
        if p.id != TO {
            return Ok(());
        }
        let was = self.peer.replace(p.state.clone());
        let was_up = matches!(was.as_deref(), Some("up" | "stuck"));
        if p.state == "up" && !was_up {
            // 换了一代：手里的全作废，从头拿（Q3「修订号」最后一条）
            self.epoch += 1;
            self.sess_fresh();
            self.sess_sub = None;
            self.sess_busy = false;
            self.sess_retry = None;
            self.sess_backoff = Duration::ZERO;
            for c in self.convs.values_mut() {
                *c = Conv::default();
            }
            self.sessions_start(cx)?;
            let ids: Vec<String> = self.convs.keys().cloned().collect();
            for id in ids {
                self.conv_start(cx, &id)?;
            }
        } else if !matches!(p.state.as_str(), "up" | "stuck") {
            // 订阅已经断了（核心另发 unsub down）
            self.sess_sub = None;
            for c in self.convs.values_mut() {
                c.sub = None;
                c.loaded = false;
                c.busy = false;
            }
        }
        self.render_all(cx)
    }

    /// 每秒：到点重订的；「等了 N 秒」「N 秒前」跟着走。
    fn tick(&mut self, cx: &Ctx<Chat>) -> Result<(), Error> {
        let now = Instant::now();
        // 正在拿下一页（占着 sess_busy）：重试留着，等页回来以后的下一秒再订（不然这次重试被吃掉，以后再也不订，q4 第 3 条）
        if self.sess_retry.is_some_and(|t| t <= now) && !self.sess_busy {
            // 已经接着的，sessions_start 自己不动
            self.sess_retry = None;
            self.sessions_start(cx)?;
        }
        let due: Vec<String> = self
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
        // 有等你的、在跑的才每秒重画（「等了 40 秒」「3 秒前」）
        let live = self.sums.values().any(|sm| matches!(s(sm, "state"), "waiting" | "running" | "starting"));
        if live { self.render_all(cx) } else { Ok(()) }
    }

    // ---------------- 画 ----------------

    fn put(cx: &Ctx<Chat>, v: &mut View, view: u64, name: &'static str, value: Value) -> Result<(), Error> {
        if v.props.get(name) != Some(&value) {
            cx.set(view, name, &value)?;
            v.props.insert(name, value);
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

    fn render_conv(&mut self, cx: &Ctx<Chat>, conv: &str) -> Result<(), Error> {
        let views: Vec<u64> = self.views.iter().filter(|(_, v)| v.conv() == Some(conv)).map(|(k, _)| *k).collect();
        for v in views {
            self.render(cx, v)?;
        }
        Ok(())
    }

    fn sorted(&self) -> Vec<&Value> {
        let mut v: Vec<&Value> = self.sums.values().collect();
        order(&mut v);
        v
    }

    /// 这个对话在等的是不是选择题（会话列表写「等你回答」）。
    fn asks_choice(&self, conv: &str) -> bool {
        self.convs
            .get(conv)
            .is_some_and(|c| c.items.values().any(|it| s(it, "kind") == "choice" && s(it, "state") == "waiting"))
    }

    /// 会话列表这一屏：按分组排好，从第 `lo` 个起放，放到 2000 行（嵌套的也算）或 800 KiB 为止。
    /// 返回（行，放了几个，一共几个）。
    fn sess_window(&self, lo: usize, now: u64) -> (Vec<Value>, usize, usize) {
        let sorted = self.sorted();
        let mut order: Vec<(usize, &Value)> = vec![];
        for g in 0..3 {
            order.extend(sorted.iter().filter(|sm| group_of(s(sm, "state")) == g).map(|sm| (g, *sm)));
        }
        let counts: Vec<usize> = (0..3).map(|g| order.iter().filter(|o| o.0 == g).count()).collect();
        // 摘要变少了、这一屏的起点已经出了头：从头放
        let lo = if lo >= order.len() { 0 } else { lo };
        let (mut sess, mut rows, mut size, mut last) = (vec![], 0, 2, None);
        let mut end = lo;
        for &(g, sm) in &order[lo..] {
            let mut add = vec![];
            if last != Some(g) {
                add.push(group_row(g, counts[g]));
            }
            add.push(sess_row(sm, now, self.asks_choice(s(sm, "conv"))));
            let (r, b) = (count_rows(&add), add.iter().map(|x| bytes(x) + 1).sum::<usize>());
            if rows + r > LIST_ROWS || size + b > MAX_BYTES {
                break;
            }
            rows += r;
            size += b;
            sess.extend(add);
            last = Some(g);
            end += 1;
        }
        (sess, end - lo, order.len())
    }

    fn render(&mut self, cx: &Ctx<Chat>, view: u64) -> Result<(), Error> {
        let now = now_ms();
        let banner = banner(self.peer.as_deref()).to_string();
        let sorted = self.sorted();
        let (sess, shown, total, sess_lo) = match self.views.get(&view) {
            Some(v) if v.mode == Mode::List => {
                let (rows, shown, total) = self.sess_window(v.sess_lo, now);
                (rows, shown, total, v.sess_lo)
            }
            _ => (vec![], 0, 0, 0),
        };
        let folders = recent_folders(&sorted);
        let count = format!("{} 个", self.sums.len());
        let today = format!("今天花了 {}", usd(self.info["today_usd"].as_f64().unwrap_or(0.0)));
        let can = up(self);
        let models_info = self.info["models"].as_array().cloned().unwrap_or_default();
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        let mode = match v.mode {
            Mode::List => 0,
            Mode::Folder => 1,
            Mode::Conv(_) => 2,
        };
        Self::put(cx, v, view, "banner", json!(banner))?;
        Self::put(cx, v, view, "mode", json!(mode))?;
        match v.mode.clone() {
            Mode::List => {
                v.sess_n = shown;
                Self::put(cx, v, view, "count", json!(count))?;
                Self::put(cx, v, view, "today", json!(today))?;
                // 往下还有：这一屏没放完手里的，或者 Claude 插件那边还有下一页
                Self::put(cx, v, view, "more", json!(sess_lo + shown < total || self.sess_more))?;
                Self::put(cx, v, view, "sess-top", json!(sess_lo > 0))?;
                if v.sent_sess != sess {
                    cx.list_reset(view, "sessions", &sess)?;
                    v.sent_sess = sess;
                }
                Ok(())
            }
            Mode::Folder => Self::put(cx, v, view, "folders", json!(folders)),
            Mode::Conv(None) => {
                Self::put(cx, v, view, "title", json!("新对话"))?;
                Self::put(cx, v, view, "meta", json!(format!("Claude · {}", v.cwd)))?;
                Self::put(cx, v, view, "model", json!("默认"))?;
                Self::put(cx, v, view, "bars", json!([]))?;
                Self::put(cx, v, view, "queued", json!([]))?;
                Self::put(cx, v, view, "running", json!(v.starting))?;
                Self::put(cx, v, view, "models-open", json!(false))?;
                Self::put(cx, v, view, "older", json!(false))?;
                Self::put(cx, v, view, "newer", json!(false))?;
                Self::put(cx, v, view, "can-send", json!(can && !v.starting))?;
                let empty = BTreeMap::new();
                let sc = Screen {
                    items: &empty,
                    lo: 0,
                    hi: None,
                    open_tools: &v.open_tools,
                    choices: &BTreeMap::new(),
                    pending: &v.pend_new,
                    now,
                };
                let lines = sc.lines();
                put_lines(cx, v, view, lines)
            }
            Mode::Conv(Some(conv)) => {
                let sm = self.sums.get(&conv).cloned().unwrap_or(Value::Null);
                let title = if s(&sm, "title").is_empty() {
                    "新对话".to_string()
                } else {
                    s(&sm, "title").to_string()
                };
                let model = s(&sm, "model").to_string();
                Self::put(cx, v, view, "title", json!(title))?;
                Self::put(
                    cx,
                    v,
                    view,
                    "meta",
                    json!(format!(
                        "Claude · 第 {} 轮 · 已花 {}",
                        n(&sm, "turns"),
                        usd(sm["total_usd"].as_f64().unwrap_or(0.0))
                    )),
                )?;
                Self::put(cx, v, view, "model", json!(if model.is_empty() { "默认".to_string() } else { model.clone() }))?;
                Self::put(cx, v, view, "bars", sm["bars"].clone().as_array().map_or(json!([]), |b| json!(b)))?;
                let queued: Vec<Value> = sm["queued"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|q| json!({"qid": q["qid"].to_string().trim_matches('"'), "preview": s(q, "preview")}))
                    .collect();
                Self::put(cx, v, view, "queued", json!(queued))?;
                Self::put(cx, v, view, "running", json!(matches!(s(&sm, "state"), "running" | "starting")))?;
                let models: Vec<Value> = models_info
                    .iter()
                    .map(|x| {
                        let name = if s(x, "name").is_empty() { s(x, "value") } else { s(x, "name") };
                        json!({"value": s(x, "value"), "name": name, "desc": s(x, "description"), "cur": s(x, "value") == model})
                    })
                    .collect();
                Self::put(cx, v, view, "models", json!(models))?;
                Self::put(cx, v, view, "models-open", json!(v.models_open))?;
                Self::put(cx, v, view, "can-send", json!(can))?;
                let empty = Conv::default();
                let c = self.convs.get(&conv).unwrap_or(&empty);
                // 跟着最新、还没定从哪起：从手里最新那一段的头起（往前翻拿到的、隔开的不放进来）
                if v.hi.is_none() && v.lo == 0 {
                    v.lo = c.tail_start();
                }
                let mut lines;
                // 先把块太多的行压成一个正文块，还超再少放几条（q4 第 6 条）
                let mut squeezed = false;
                loop {
                    let sc = Screen {
                        items: &c.items,
                        lo: v.lo,
                        hi: v.hi,
                        open_tools: &v.open_tools,
                        choices: &c.choices,
                        pending: &c.pending,
                        now,
                    };
                    lines = sc.lines();
                    if squeezed {
                        lines.iter_mut().for_each(|l| {
                            squeeze(l);
                        });
                    }
                    if !too_big(&lines) {
                        break;
                    }
                    if !squeezed {
                        squeezed = true;
                        continue;
                    }
                    let keys: Vec<u64> = c.items.range(v.lo..=v.hi.unwrap_or(u64::MAX)).map(|(k, _)| *k).collect();
                    if keys.len() < 3 {
                        // 不许超着发出去（小库会拒发，这一屏就什么都没有）：只放一条；一条也放不下就不放
                        match (keys.len(), v.hi) {
                            (2, None) => v.lo = keys[1],
                            (2, Some(_)) => v.hi = Some(keys[0]),
                            _ => {
                                lines.clear();
                                break;
                            }
                        }
                        continue;
                    }
                    match v.hi {
                        // 跟着最新：丢掉最前面三分之一
                        None => v.lo = keys[keys.len() / 3],
                        // 往前翻：丢掉最后面的，保住正在看的地方
                        Some(_) => v.hi = Some(keys[keys.len() * 2 / 3 - 1]),
                    }
                }
                let older = v.lo > c.floor.max(1);
                let newer = v.hi.is_some_and(|h| c.top() > h);
                Self::put(cx, v, view, "older", json!(older))?;
                Self::put(cx, v, view, "newer", json!(newer))?;
                Self::put(cx, v, view, "bottom-seq", json!(v.bottom_seq))?;
                put_lines(cx, v, view, lines)
            }
        }
    }

    // ---------------- 界面上的动作 ----------------

    fn touch(&mut self, view: u64) {
        self.used += 1;
        if let Some(v) = self.views.get_mut(&view) {
            v.used = self.used;
        }
    }

    /// 会话列表里点了一行：这个插件已经有别的视图在显示对话，就在最近用过的那一个里打开；没有就这个视图换成这个对话。
    fn open(&mut self, cx: &Ctx<Chat>, view: u64, conv: &str) -> Result<(), Error> {
        let other = self
            .views
            .iter()
            .filter(|(k, v)| **k != view && matches!(v.mode, Mode::Conv(_)))
            .max_by_key(|(_, v)| v.used)
            .map(|(k, _)| *k);
        let target = other.unwrap_or(view);
        self.touch(target);
        if let Some(v) = self.views.get_mut(&target)
            && v.conv() != Some(conv)
        {
            v.show(Mode::Conv(Some(conv.to_string())));
        }
        self.conv_start(cx, conv)?;
        self.gc(cx)?;
        self.render_all(cx)
    }

    fn send(&mut self, cx: &Ctx<Chat>, view: u64, text: String) -> Result<(), Error> {
        let Some(v) = self.views.get_mut(&view) else { return Ok(()) };
        let at = now_ms();
        match v.mode.clone() {
            Mode::Conv(None) if !v.starting => {
                v.starting = true;
                v.pend_new.push((text.clone(), at));
                let cwd = v.cwd.clone();
                let (ep, op) = (self.epoch, v.op);
                self.render(cx, view)?;
                cx.call_to_then(TO, CAP, "start", json!({"cwd": cwd, "text": text.clone()}), move |m, cx, r| {
                    let Some(v) = m.views.get_mut(&view) else { return Ok(()) };
                    v.starting = false;
                    let pend = std::mem::take(&mut v.pend_new);
                    // 这一屏还在等这次新建才切过去；人已经走开了（回到列表、开了别的）就不动，新对话在会话列表里
                    let waiting = v.op == op && v.mode == Mode::Conv(None);
                    match r {
                        Ok(ok) if m.epoch == ep && waiting => {
                            let conv = s(&ok, "conv").to_string();
                            v.show(Mode::Conv(Some(conv.clone())));
                            // 回包里 `qid` 是空的：第一句是 Claude 插件自己处理掉的命令（Q8），不会有你的话的条目，不挂着（q4 第 7 条）
                            if !ok.get("qid").is_some_and(Value::is_null) {
                                m.convs.entry(conv.clone()).or_default().pending = pend;
                            }
                            m.conv_start(cx, &conv)?;
                        }
                        Ok(_) => {}
                        Err(e) => give_back(cx, v, view, &text, &e)?,
                    }
                    m.render(cx, view)
                })?;
                Ok(())
            }
            Mode::Conv(Some(conv)) => {
                self.convs.entry(conv.clone()).or_default().pending.push((text.clone(), at));
                self.render_conv(cx, &conv)?;
                let id = conv.clone();
                cx.call_to_then(TO, CAP, "send", json!({"conv": conv, "text": text.clone()}), move |m, cx, r| {
                    let Some(c) = m.convs.get_mut(&id) else { return Ok(()) };
                    let drop_pending = |c: &mut Conv| {
                        if let Some(i) = c.pending.iter().position(|p| p.0 == text && p.1 == at) {
                            c.pending.remove(i);
                        }
                    };
                    match r {
                        // 排着的显示在输入框上方，不当成你的话；`qid` 是空的是 Claude 插件自己处理掉的命令（Q8），不会有你的话的条目
                        Ok(ok) if ok["queued"] == true || ok["qid"].is_null() => drop_pending(c),
                        Ok(_) => {}
                        Err(e) => {
                            drop_pending(c);
                            if let Some(v) = m.views.get_mut(&view) {
                                give_back(cx, v, view, &text, &e)?;
                            }
                        }
                    }
                    m.render_conv(cx, &id)
                })?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// 调一个对话上的方法，不等；没成弹一条通知。
    fn act(&mut self, cx: &Ctx<Chat>, view: u64, method: &'static str, mut args: Value) -> Result<(), Error> {
        let Some(conv) = self.views.get(&view).and_then(|v| v.conv()).map(String::from) else {
            return Ok(());
        };
        args["conv"] = json!(conv);
        cx.call_to_then(TO, CAP, method, args, move |m, cx, r| {
            if let Err(e) = r
                && code(&e) != "gone"
            {
                cx.notify(Level::Error, &format!("{method} 没成：{}", why(&e)))?;
            }
            m.render_all(cx)
        })?;
        Ok(())
    }

    fn item(&self, view: u64, k: i64) -> Option<(String, Value)> {
        let conv = self.views.get(&view)?.conv()?.to_string();
        let it = self.convs.get(&conv)?.items.get(&(k.max(0) as u64))?.clone();
        Some((conv, it))
    }

    /// 选择题：每道题都答了就交（Q2 的格式，选项按序号）。
    fn answer_choice(&mut self, cx: &Ctx<Chat>, view: u64, k: u64) -> Result<(), Error> {
        let Some((conv, it)) = self.item(view, k as i64) else { return Ok(()) };
        let Some(sel) = self.convs.get(&conv).and_then(|c| c.choices.get(&k)) else {
            return Ok(());
        };
        let Some(answers) = sel.answers() else { return Ok(()) };
        self.act(cx, view, "answer", json!({"req": it["req"], "answers": answers}))
    }

    /// 复制整条的一步：拿到全文了就放进属性；缺了就向 Claude 插件往前拿一页接着找；太大了说一声（不悄悄只复制一半）。
    /// `op` 是点「复制整条」那一下的号：这个视图后来又点过复制的，这一次作废，不盖掉后一次复制的字（q4 第 10 条）。
    #[allow(clippy::too_many_arguments)]
    fn copy_step(&mut self, cx: &Ctx<Chat>, view: u64, conv: String, g: u64, op: u64, mut tc: TurnCopy, r: Fed) -> Result<(), Error> {
        let latest = move |m: &Chat| m.views.get(&view).is_some_and(|v| v.copy_op == op);
        if !latest(self) {
            return Ok(());
        }
        match r {
            Fed::Done(text) => {
                let Some(v) = self.views.get_mut(&view).filter(|v| v.conv() == Some(conv.as_str())) else {
                    return Ok(());
                };
                // 全文只在点了以后放进一个属性，不塞进每一行
                v.copy_seq += 1;
                cx.set(view, "copy-text", text)?;
                cx.set(view, "copy-seq", v.copy_seq)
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
                if !up(self) {
                    return cx.notify(Level::Warn, "复制没成：Claude Code 插件不在，拿不到这一轮前面的字");
                }
                let ep = self.epoch;
                cx.call_to_then(TO, CAP, "history", json!({"conv": conv, "before": w + 1, "max": PAGE}), move |m, cx, r| {
                    if m.epoch != ep || !m.convs.get(&conv).is_some_and(|c| c.inst == g) || !latest(m) {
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
                            m.copy_step(cx, view, conv, g, op, tc, r)
                        }
                        Err(e) => cx.notify(Level::Warn, &format!("复制没成：{}", why(&e))),
                    }
                })?;
                Ok(())
            }
        }
    }

    fn choice_sel(&mut self, view: u64, k: u64) -> Option<(&mut ChoiceSel, Value)> {
        let (conv, it) = self.item(view, k as i64)?;
        let q = it["questions"].as_array().map_or(0, Vec::len);
        let c = self.convs.get_mut(&conv)?;
        Some((c.choices.entry(k).or_insert_with(|| ChoiceSel::new(q)), it))
    }
}

/// 一个条目在缓存里算多大：JSON 字节加上零头。
fn cost(it: &Value) -> usize {
    bytes(it) + 512
}

/// 一组行按主程序的数法有多少行：每一行算一行，里面的数组（回答的块、工具、选项、动静条）每一项也算一行（C4、`proto::rows`）。
fn count_rows(rows: &[Value]) -> u64 {
    rows.iter().map(|r| 1 + finyard_plugin::proto::rows(r)).sum()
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

/// 没发出去的话合起来最多多少（JSON 字节），放进一个属性（C4 一个属性 1000 KiB）
const UNSENT_MAX: usize = 900 * 1024;

/// 发不出去：字排进「没发出去的」（界面上输入框空着就直接放回去），弹一条通知。
fn give_back(cx: &Ctx<Chat>, v: &mut View, view: u64, text: &str, e: &Error) -> Result<(), Error> {
    v.unsent.push(text.to_string());
    while v.unsent.len() > 1 && bytes(&json!(v.unsent)) > UNSENT_MAX {
        v.unsent.remove(0);
        cx.notify(Level::Warn, "没发出去的话太多了，最早的那一句放不下，丢掉了")?;
    }
    v.draft_seq += 1;
    set_unsent(cx, v, view)?;
    cx.set(view, "draft-seq", v.draft_seq)?;
    let w = match code(e) {
        "too_many" => "已经排了 5 条，等一会儿再发".to_string(),
        "too_long" => "这句话太长了".to_string(),
        _ => why(e),
    };
    cx.notify(Level::Warn, &format!("没发出去：{w}"))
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
            cx.list_row(view, "lines", i as u32, &lines[i])?;
        }
        let mut batch = vec![];
        let mut bsize = 0;
        for l in &lines[old.len()..] {
            rows += count_rows(std::slice::from_ref(l));
            let b = bytes(l);
            size += b;
            if !batch.is_empty() && bsize + b > APPEND_BYTES {
                cx.list_append(view, "lines", &batch)?;
                batch.clear();
                bsize = 0;
            }
            batch.push(l.clone());
            bsize += b;
        }
        if !batch.is_empty() {
            cx.list_append(view, "lines", &batch)?;
        }
    } else {
        cx.list_reset(view, "lines", &lines)?;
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

/// 设 `unsent`，再把版本号加一设过去。先设字后设号：界面拿到新号时字一定是新的
fn set_unsent(cx: &Ctx<Chat>, v: &mut View, view: u64) -> Result<(), Error> {
    v.unsent_seq += 1;
    cx.set(view, "unsent", &v.unsent)?;
    cx.set(view, "unsent-seq", v.unsent_seq)
}

fn arg_s(a: &[Value], i: usize) -> String {
    a.get(i).and_then(Value::as_str).unwrap_or("").to_string()
}

fn arg_i(a: &[Value], i: usize) -> i64 {
    a.get(i).and_then(Value::as_i64).unwrap_or(-1)
}

fn main() {
    App::new(Chat::default())
        .on_open(|m, cx, view, _, _| {
            m.used += 1;
            m.views.insert(view, View::new(m.used));
            m.sessions_start(cx)?;
            m.render(cx, view)
        })
        .on_close(|m, cx, view| {
            m.views.remove(&view);
            m.gc(cx)
        })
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
            if let Some(v) = m.views.get_mut(&view) {
                v.cwd = arg_s(a, 0);
                v.pend_new.clear();
                v.show(Mode::Conv(None));
            }
            m.render(cx, view)
        })
        .on("other-folder", |m, cx, view, _| {
            let start = recent_folders(&m.sorted()).into_iter().next();
            cx.pick_folder(view, "选一个文件夹，Claude 在里面干活", start.as_deref(), move |m, cx, r| {
                match r {
                    Ok(path) => {
                        if let Some(v) = m.views.get_mut(&view) {
                            v.cwd = path;
                            v.pend_new.clear();
                            v.show(Mode::Conv(None));
                        }
                    }
                    Err(why) if why != "cancel" => eprintln!("选择框没弹：{why}"),
                    Err(_) => {}
                }
                m.render(cx, view)
            })?;
            Ok(())
        })
        .on("back", |m, cx, view, _| {
            m.touch(view);
            if let Some(v) = m.views.get_mut(&view) {
                v.show(Mode::List);
            }
            m.gc(cx)?;
            m.render(cx, view)
        })
        .on("send", |m, cx, view, a| {
            m.touch(view);
            m.send(cx, view, arg_s(a, 0))
        })
        .on("stop", |m, cx, view, _| m.act(cx, view, "interrupt", json!({})))
        .on("unqueue", |m, cx, view, a| {
            let q = arg_s(a, 0);
            let qid = q.parse::<u64>().map_or(json!(q), |x| json!(x));
            m.act(cx, view, "unqueue", json!({"qid": qid}))
        })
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
            m.act(cx, view, "answer", json!({"req": it["req"], "allow": allow}))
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
            let Some(conv) = m.views.get(&view).and_then(|v| v.conv()).map(String::from) else {
                return Ok(());
            };
            let Some(c) = m.convs.get(&conv) else { return Ok(()) };
            // 先在手里找这一轮的开头；缺了的 copy_step 往前拿
            let mut tc = TurnCopy::new(k);
            let r = tc.feed(&c.items, COPY_MAX);
            let g = c.inst;
            let v = m.views.get_mut(&view).expect("刚查过");
            v.copy_op += 1;
            let op = v.copy_op;
            m.copy_step(cx, view, conv, g, op, tc, r)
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
            // 这一屏后面还有手里的：这一屏往后挪（留三分之一接着看）；放到头了才向 Claude 插件拿下一页
            let now = now_ms();
            let Some(v) = m.views.get(&view) else { return Ok(()) };
            let (lo, shown) = (v.sess_lo, v.sess_n);
            let (_, _, total) = m.sess_window(lo, now);
            if lo + shown < total {
                if let Some(v) = m.views.get_mut(&view) {
                    v.sess_lo = lo + (shown * 2 / 3).max(1);
                }
                return m.render(cx, view);
            }
            m.load_more(cx)
        })
        // 界面拿走了一句没发出去的（放进输入框）：界面看到的是第几版 `unsent`、拿的第几句；输入框里原来的字（不是空的）排回去。
        // 版本对不上（界面看到的是旧的）就不知道拿的是哪句，一句都不去掉：多留一句，不丢
        .on("took-unsent", |m, cx, view, a| {
            let (seq, i, back) = (arg_i(a, 0), arg_i(a, 1), arg_s(a, 2));
            let Some(v) = m.views.get_mut(&view) else { return Ok(()) };
            if seq == v.unsent_seq && (0..v.unsent.len() as i64).contains(&i) {
                v.unsent.remove(i as usize);
            }
            if !back.is_empty() {
                v.unsent.push(back);
            }
            set_unsent(cx, v, view)
        })
        .on("to-top", |m, cx, view, _| {
            if let Some(v) = m.views.get_mut(&view) {
                v.sess_lo = 0;
            }
            m.render(cx, view)
        })
        .every(Duration::from_secs(1), |m, cx| m.tick(cx))
        .run();
}
