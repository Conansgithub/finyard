//! 全部 `agent` 提供方和它们的会话摘要：按 `peer` 发现，各自拿第一页、各自订 `sessions`，合成一张会话列表。
//!
//! 对话插件和工作区总览插件都用它。每个提供方的游标（`rev`）、代次、退避各记各的：一个断了、换了一代，不动别的。
//! 提供方是 v1 还是 v1.1 看 `info` 里有没有 `capabilities`（`docs/protocol.md` 的「`agent` 能力」）。
use crate::{n, s};
use finyard_plugin::agent::{self, Capabilities, InfoExt, State5, SummaryExt};
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{Ctx, Error, Peer};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// `history`、`list` 一页拿多少
pub const PAGE: u64 = 200;
/// 订阅接通以后稳定了这么久才把退避清零；不到就被 `slow` 断，等的时间接着翻倍（Q3 第 4 步）
pub const STABLE: Duration = Duration::from_secs(30);

/// 一个会话：哪个提供方的、那边编的号。两个提供方的号可能撞上，所以一直成对用。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id {
    pub prov: String,
    pub conv: String,
}

impl Id {
    pub fn new(prov: &str, conv: &str) -> Id {
        Id {
            prov: prov.into(),
            conv: conv.into(),
        }
    }
}

/// 新对话能选的一项：哪个提供方，提供方报了 `backends` 时还有哪个外部代理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub prov: String,
    pub backend: Option<String>,
}

impl Agent {
    /// 界面上这一项的号。插件 id 和后端名里都没有 `/`。
    pub fn key(&self) -> String {
        match &self.backend {
            Some(b) => format!("{}/{b}", self.prov),
            None => self.prov.clone(),
        }
    }

    pub fn from_key(key: &str) -> Agent {
        match key.split_once('/') {
            Some((p, b)) => Agent {
                prov: p.into(),
                backend: Some(b.into()),
            },
            None => Agent {
                prov: key.into(),
                backend: None,
            },
        }
    }
}

/// 一个提供方。
#[derive(Default)]
pub struct Prov {
    pub name: String,
    /// `peer` 的档：`up`、`stuck`、`down`、`off`、`gone`（P4）
    pub state: String,
    /// 换一代加一：之前发出去的调用回来时对不上就丢掉
    pub epoch: u64,
    /// `info` 事件的原样
    pub info: Value,
    pub ext: InfoExt,
    /// `info` 里写了 `capabilities`。没写的是 v1：新字段一个都不发给它
    pub v1_1: bool,
    /// 会话号 → 摘要
    pub sums: HashMap<String, Value>,
    /// 摘要是上一代的，这一代的第一页还没到。先留着给人看，状态一律当已停
    stale: bool,
    sub: Option<u64>,
    sub_at: Option<Instant>,
    /// 正在拿一页或者在订
    busy: bool,
    more: bool,
    before: Option<Value>,
    /// 这一代拿了几页
    pages: usize,
    retry: Option<Instant>,
    backoff: Duration,
    /// 收到过的最大 `rev`：`slow` 断了从它接着订（Q3 第 4 步）。`None` 是要从第一页重拿
    rev: Option<u64>,
}

impl Prov {
    pub fn up(&self) -> bool {
        matches!(self.state.as_str(), "up" | "stuck")
    }

    /// 在跑，而且手里的摘要是这一代的。不是的话名下会话的状态都不作数（[`Fleet::state5`] 一律当已停）。
    pub fn live(&self) -> bool {
        self.up() && !self.stale
    }

    pub fn caps(&self) -> Capabilities {
        if self.v1_1 { self.ext.capabilities } else { Capabilities::V1 }
    }

    fn later(&mut self) {
        self.backoff = (self.backoff * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        self.retry = Some(Instant::now() + self.backoff);
    }

    /// `list` 的一页收进来。
    fn take_page(&mut self, v: &Value) {
        let list = v["list"].as_array().cloned().unwrap_or_default();
        self.more = v["more"] == true;
        self.pages += 1;
        if let Some(last) = list.last() {
            self.before = Some(json!([n(last, "updated_ms"), s(last, "conv")]));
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
}

/// `peer` 说的变化，给用的插件看要不要重来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    /// 换了一代：这个提供方的订阅、条目、`rev` 全作废，从头拿
    Fresh,
    /// 不在跑了：订阅已经断了（核心另发 `unsub down`）
    Lost,
    /// 还在跑（例如 `up` 和 `stuck` 之间换）
    Same,
}

/// 用这一套的插件的状态。
pub trait Owner: Sized + 'static {
    fn fleet(&mut self) -> &mut Fleet;
    /// 会话列表、`info`、提供方的样子变了，该重画了。
    fn fleet_changed(&mut self, cx: &Ctx<Self>) -> Result<(), Error>;
}

#[derive(Default)]
pub struct Fleet {
    pub provs: BTreeMap<String, Prov>,
    /// 每个提供方自己往下拿几页（总览要全部会话）。0 是只拿第一页，后面的等人往下滚
    pub eager: usize,
}

impl Fleet {
    pub fn get(&self, prov: &str) -> Option<&Prov> {
        self.provs.get(prov)
    }

    pub fn up(&self, prov: &str) -> bool {
        self.get(prov).is_some_and(Prov::up)
    }

    pub fn epoch(&self, prov: &str) -> u64 {
        self.get(prov).map_or(0, |p| p.epoch)
    }

    pub fn caps(&self, prov: &str) -> Capabilities {
        self.get(prov).map_or(Capabilities::V1, Prov::caps)
    }

    pub fn sum(&self, id: &Id) -> Option<&Value> {
        self.get(&id.prov)?.sums.get(&id.conv)
    }

    /// 全部会话：（提供方的 id、提供方、摘要）。不在了（`gone`）的提供方的不算。
    pub fn sessions(&self) -> impl Iterator<Item = (&str, &Prov, &Value)> {
        self.provs
            .iter()
            .filter(|(_, p)| p.state != "gone")
            .flat_map(|(k, p)| p.sums.values().map(move |sm| (k.as_str(), p, sm)))
    }

    pub fn count(&self) -> usize {
        self.sessions().count()
    }

    /// 还有没拿的页
    pub fn more(&self) -> bool {
        self.provs.values().any(|p| p.up() && p.more)
    }

    /// 今天一共花了多少美元。不按美元记的提供方不算。
    pub fn today_usd(&self) -> f64 {
        self.provs
            .values()
            .filter(|p| p.caps().budget_usd)
            .filter_map(|p| p.info["today_usd"].as_f64())
            .sum()
    }

    /// 会话现在是 5 态里的哪一个。提供方不在跑（或者刚换了一代、还没拿到新的）时它名下的外部代理都已经没了，一律是已停。
    pub fn state5(p: &Prov, sm: &Value) -> State5 {
        if !p.live() {
            return State5::Stopped;
        }
        SummaryExt::from_summary(sm).state_5.unwrap_or(State5::Stopped)
    }

    /// 给人看的代理名：「Claude Code」；提供方名下有几个外部代理的写成「agy（ACP）」。
    pub fn label(&self, prov: &str, backend: Option<&str>) -> String {
        let name = self.get(prov).map(|p| p.name.as_str()).filter(|x| !x.is_empty()).unwrap_or(prov);
        match backend.filter(|b| !b.is_empty()) {
            Some(b) => format!("{b}（{name}）"),
            None => name.to_string(),
        }
    }

    /// 列表里一行的号：平常就是会话号，两个提供方的会话号撞了才写成「提供方/会话号」。
    pub fn key(&self, id: &Id) -> String {
        let owners = self.provs.values().filter(|p| p.sums.contains_key(&id.conv)).count();
        if owners > 1 { format!("{}/{}", id.prov, id.conv) } else { id.conv.clone() }
    }

    /// [`Fleet::key`] 反过来。号画出去以后又撞上了、说不清是哪一个的，返回 `None`：宁可让人再点一次，不开错。
    pub fn resolve(&self, key: &str) -> Option<Id> {
        if let Some((p, c)) = key.split_once('/')
            && self.get(p).is_some_and(|x| x.sums.contains_key(c))
        {
            return Some(Id::new(p, c));
        }
        let mut owners = self.provs.iter().filter(|(_, p)| p.sums.contains_key(key)).map(|(k, _)| k);
        match (owners.next(), owners.next()) {
            (Some(p), None) => Some(Id::new(p, key)),
            (None, _) if self.provs.len() == 1 => self.provs.keys().next().map(|p| Id::new(p, key)),
            _ => None,
        }
    }

    /// 新对话能选的代理：在跑的提供方，报了 `backends` 的每个后端一项。
    pub fn agents(&self) -> Vec<Agent> {
        self.provs
            .iter()
            .filter(|(_, p)| p.up())
            .flat_map(|(k, p)| {
                let one = |b: Option<&String>| Agent {
                    prov: k.clone(),
                    backend: b.cloned(),
                };
                if p.v1_1 && !p.ext.backends.is_empty() {
                    p.ext.backends.iter().map(|b| one(Some(b))).collect()
                } else {
                    vec![one(None)]
                }
            })
            .collect()
    }

    /// 指定提供方显式声明的默认代理：多后端提供方（v1.1/v1.2）严格只认 `InfoExt.default_backend`，
    /// 未设置时返回 `None`（绝不盲猜 `backends.first()`）；单后端 / v1 提供方返回其本身。
    pub fn provider_default(&self, prov: &str) -> Option<Agent> {
        let p = self.get(prov).filter(|p| p.up())?;
        if p.v1_1 && !p.ext.backends.is_empty() {
            let def = p.ext.default_backend.as_ref()?;
            if p.ext.backends.iter().any(|b| b == def) {
                Some(Agent {
                    prov: prov.into(),
                    backend: Some(def.clone()),
                })
            } else {
                None
            }
        } else {
            Some(Agent {
                prov: prov.into(),
                backend: None,
            })
        }
    }

    /// 新对话默认用哪个：优先沿用最近动过会话的可用代理；否则仅读提供方显式声明的 `default_backend`（绝不盲猜首项）。
    pub fn default_agent(&self) -> Option<Agent> {
        let can = self.agents();
        let last = self
            .sessions()
            .filter(|(_, p, _)| p.up())
            .max_by_key(|(_, _, sm)| n(sm, "updated_ms"))
            .map(|(k, _, sm)| Agent {
                prov: k.into(),
                backend: SummaryExt::from_summary(sm).backend,
            });
        if let Some(a) = last {
            if can.contains(&a) {
                return Some(a);
            }
            if let Some(def) = self.provider_default(&a.prov) {
                return Some(def);
            }
        }
        self.provs.keys().find_map(|k| self.provider_default(k))
    }

    /// 顶上那一行（P4 的五档）。`prov` 给了就说那一个（对话里），不给说全部（会话列表里）。空的是没事。
    pub fn banner(&self, prov: Option<&str>) -> String {
        let one = |name: &str, state: &str| match state {
            "up" => String::new(),
            "stuck" => format!("{name} 插件没响应"),
            "down" => format!("{name} 插件在重启"),
            "off" => format!("{name} 插件停着，去插件管理启用"),
            _ => format!("{name} 插件不在了"),
        };
        if let Some(id) = prov {
            return self.get(id).map_or_else(|| one(id, "gone"), |p| one(&p.name, &p.state));
        }
        // 列表里：出问题的先说；有一个能用时，人自己停掉的、拿走的不提
        let mut here = self.provs.values().filter(|p| p.state != "gone").collect::<Vec<_>>();
        if here.is_empty() {
            return "没有在运行的代理提供方插件，请前往插件管理检查 finyard.acp".into();
        }
        here.sort_by_key(|p| match p.state.as_str() {
            "down" => 0,
            "stuck" => 1,
            "off" => 2,
            _ => 3,
        });
        let any_up = here.iter().any(|p| p.up());
        let p = here[0];
        if p.state == "off" && any_up { String::new() } else { one(&p.name, &p.state) }
    }

    // ---------------- 收消息 ----------------

    /// 提供方的状态变了。返回 `None` 是它不提供 `agent`。
    pub fn peer(&mut self, m: &Peer) -> Option<Moved> {
        if !m.caps.iter().any(|c| c == agent::CAP) {
            return None;
        }
        let p = self.provs.entry(m.id.clone()).or_default();
        let was_up = p.up();
        p.name = if m.name.is_empty() { m.id.clone() } else { m.name.clone() };
        p.state = m.state.clone();
        if p.state == "up" && !was_up {
            p.epoch += 1;
            p.rev = None;
            p.stale = true;
            p.sub = None;
            p.busy = false;
            p.retry = None;
            p.backoff = Duration::ZERO;
            // 新的一代可能是另一个版本：能力等它自己再报
            p.info = Value::Null;
            p.ext = InfoExt::default();
            p.v1_1 = false;
            Some(Moved::Fresh)
        } else if !p.up() {
            p.sub = None;
            if p.state == "gone" {
                p.sums.clear();
            }
            Some(Moved::Lost)
        } else {
            Some(Moved::Same)
        }
    }

    /// 会话列表订阅的事件。返回 `None` 是这个号不归这里（是某个对话的订阅）。
    pub fn event(&mut self, sub: u64, name: &str, data: &Value) -> Option<()> {
        let p = self.provs.values_mut().find(|p| p.sub == Some(sub))?;
        match name {
            "info" => {
                p.info = data.clone();
                p.ext = InfoExt::from_info(data);
                p.v1_1 = data.get("capabilities").is_some_and(Value::is_object);
            }
            "summaries" => {
                for sm in data["list"].as_array().cloned().unwrap_or_default() {
                    // 会话列表订阅送来的：游标跟着走（往下翻的页、对话订阅里的摘要不改它）
                    p.rev = Some(p.rev.unwrap_or(0).max(n(&sm, "rev")));
                    p.put_sum(sm);
                }
            }
            _ => {}
        }
        Some(())
    }

    /// 对话订阅里带来的摘要。
    pub fn put_sums(&mut self, prov: &str, data: &Value) {
        if let Some(p) = self.provs.get_mut(prov) {
            for sm in data["list"].as_array().cloned().unwrap_or_default() {
                p.put_sum(sm);
            }
        }
    }

    /// 供跨 crate 单元测试标记某提供方已完成首轮同步（`stale = false`），无需真实管道。
    #[doc(hidden)]
    pub fn mark_live_for_test(&mut self, prov: &str) {
        if let Some(p) = self.provs.get_mut(prov) {
            p.stale = false;
        }
    }

    /// 会话列表的订阅断了。返回 `None` 是这个号不归这里。
    pub fn unsub(&mut self, sub: u64, reason: &str) -> Option<()> {
        let p = self.provs.values_mut().find(|p| p.sub == Some(sub))?;
        p.sub = None;
        if reason == "slow" && p.up() {
            // 稳定过一阵子才从 1 秒重新算；刚接上就又断，等的时间接着翻倍
            if p.sub_at.is_some_and(|t| t.elapsed() >= STABLE) {
                p.backoff = Duration::ZERO;
            }
            p.later();
        }
        Some(())
    }
}

// ---------------- 拿和订 ----------------

/// 每个在跑、还没订上的提供方：先 `list` 拿第一页，再订 `sessions`（Q3）。
pub fn start_all<O: Owner>(o: &mut O, cx: &Ctx<O>) -> Result<(), Error> {
    let ids: Vec<String> = o.fleet().provs.keys().cloned().collect();
    ids.iter().try_for_each(|id| start(o, cx, id))
}

pub fn start<O: Owner>(o: &mut O, cx: &Ctx<O>, prov: &str) -> Result<(), Error> {
    let Some(p) = o.fleet().provs.get_mut(prov) else { return Ok(()) };
    if !p.up() || p.busy || p.sub.is_some() {
        return Ok(());
    }
    // 这一次重新来：之前设的重试作废（不然它到点又订一次，盖掉这次接好的）
    p.retry = None;
    if let Some(rev) = p.rev {
        return subscribe(o, cx, prov, rev);
    }
    p.busy = true;
    let (ep, id) = (p.epoch, prov.to_string());
    cx.call_to_then(prov, agent::CAP, "list", json!({"max": PAGE}), move |o: &mut O, cx, r| {
        let Some(p) = o.fleet().provs.get_mut(&id).filter(|p| p.epoch == ep) else {
            return Ok(());
        };
        p.busy = false;
        match r {
            Ok(v) => {
                // 从第一页重来：手里的摘要（上一代的、差得太远的）到这时才换掉，中间不空一下
                p.sums.clear();
                p.stale = false;
                p.pages = 0;
                p.before = None;
                p.take_page(&v);
                // 第一页的 rev 才是订阅的游标；往下翻的页不改它
                let rev = n(&v, "rev");
                p.rev = Some(rev);
                subscribe(o, cx, &id, rev)?;
            }
            Err(e) => {
                eprintln!("{id}：拿会话列表没成：{}", crate::why(&e));
                p.later();
            }
        }
        o.fleet_changed(cx)
    })?;
    Ok(())
}

fn subscribe<O: Owner>(o: &mut O, cx: &Ctx<O>, prov: &str, since: u64) -> Result<(), Error> {
    let Some(p) = o.fleet().provs.get_mut(prov) else { return Ok(()) };
    p.busy = true;
    let (ep, id) = (p.epoch, prov.to_string());
    cx.sub_then(prov, agent::CAP, "sessions", json!({"since": since}), move |o: &mut O, cx, r| {
        let Some(p) = o.fleet().provs.get_mut(&id).filter(|p| p.epoch == ep) else {
            return r.map_or(Ok(()), |sub| cx.unsub(sub));
        };
        p.busy = false;
        match r {
            Ok(sub) => {
                p.sub = Some(sub);
                p.sub_at = Some(Instant::now());
            }
            // 拿和订之间变得太多：从第一页重来
            Err(e) if crate::code(&e) == "too_far" => {
                p.rev = None;
                p.retry = Some(Instant::now());
            }
            Err(e) => {
                eprintln!("{id}：订会话列表没成：{}", crate::why(&e));
                p.later();
            }
        }
        eager(o, cx, &id)?;
        o.fleet_changed(cx)
    })?;
    Ok(())
}

/// 接着拿下一页：人往下滚到底了，每个还有的提供方各拿一页。
pub fn load_more<O: Owner>(o: &mut O, cx: &Ctx<O>) -> Result<(), Error> {
    let ids: Vec<String> = o.fleet().provs.keys().cloned().collect();
    ids.iter().try_for_each(|id| next_page(o, cx, id))
}

fn eager<O: Owner>(o: &mut O, cx: &Ctx<O>, prov: &str) -> Result<(), Error> {
    let f = o.fleet();
    let max = f.eager;
    if f.get(prov).is_some_and(|p| p.pages < max) {
        next_page(o, cx, prov)
    } else {
        Ok(())
    }
}

fn next_page<O: Owner>(o: &mut O, cx: &Ctx<O>, prov: &str) -> Result<(), Error> {
    let Some(p) = o.fleet().provs.get_mut(prov) else { return Ok(()) };
    if !p.up() || !p.more || p.busy || p.stale {
        return Ok(());
    }
    let Some(before) = p.before.clone() else { return Ok(()) };
    p.busy = true;
    let (ep, id) = (p.epoch, prov.to_string());
    cx.call_to_then(prov, agent::CAP, "list", json!({"before": before, "max": PAGE}), move |o: &mut O, cx, r| {
        let Some(p) = o.fleet().provs.get_mut(&id).filter(|p| p.epoch == ep) else {
            return Ok(());
        };
        p.busy = false;
        match r {
            Ok(v) => {
                p.take_page(&v);
                eager(o, cx, &id)?;
            }
            Err(e) => {
                // 没成的也算一页：自己往下拿的（eager）不会没完没了地试
                p.pages += 1;
                eprintln!("{id}：拿下一页会话没成：{}", crate::why(&e));
            }
        }
        o.fleet_changed(cx)
    })?;
    Ok(())
}

/// 每秒：到点重订的；自己往下拿的那几页有没成的接着拿。
pub fn tick<O: Owner>(o: &mut O, cx: &Ctx<O>) -> Result<(), Error> {
    let now = Instant::now();
    // 正在拿下一页（占着 busy）：重试留着，等页回来以后的下一秒再订（不然这次重试被吃掉，以后再也不订）
    let due: Vec<String> = o
        .fleet()
        .provs
        .iter()
        .filter(|(_, p)| !p.busy && p.retry.is_some_and(|t| t <= now))
        .map(|(k, _)| k.clone())
        .collect();
    for id in due {
        if let Some(p) = o.fleet().provs.get_mut(&id) {
            p.retry = None;
        }
        start(o, cx, &id)?;
    }
    if o.fleet().eager > 0 {
        let ids: Vec<String> = o.fleet().provs.iter().filter(|(_, p)| p.sub.is_some()).map(|(k, _)| k.clone()).collect();
        for id in ids {
            eager(o, cx, &id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str, state: &str) -> Peer {
        Peer {
            id: id.into(),
            name: name.into(),
            caps: vec!["agent".into()],
            state: state.into(),
        }
    }

    /// 两个提供方：`a.v1` 没报能力，`b.acp` 报了两个后端。
    fn two() -> Fleet {
        let mut f = Fleet::default();
        assert_eq!(f.peer(&peer("a.v1", "Claude Code", "up")), Some(Moved::Fresh));
        assert_eq!(f.peer(&peer("b.acp", "ACP", "up")), Some(Moved::Fresh));
        for (id, sub) in [("a.v1", 1), ("b.acp", 2)] {
            let p = f.provs.get_mut(id).unwrap();
            p.sub = Some(sub);
            p.stale = false;
        }
        f.event(1, "info", &json!({"today_usd": 0.5, "version": "2", "models": []})).unwrap();
        f.event(
            2,
            "info",
            &json!({"provider": "acp", "backends": ["agy", "freehand"], "today_usd": 9.0,
                "capabilities": {"resume": true, "idle_stop_cfg": true}}),
        )
        .unwrap();
        f
    }

    #[test]
    fn discovers_providers_and_backends() {
        let mut f = two();
        let keys: Vec<String> = f.agents().iter().map(Agent::key).collect();
        assert_eq!(keys, ["a.v1", "b.acp/agy", "b.acp/freehand"]);
        for a in f.agents() {
            assert_eq!(Agent::from_key(&a.key()), a);
        }
        assert_eq!(f.caps("a.v1"), Capabilities::V1);
        assert!(f.caps("b.acp").idle_stop_cfg && !f.caps("b.acp").set_model);
        assert_eq!(
            (f.label("a.v1", None), f.label("b.acp", Some("agy"))),
            ("Claude Code".into(), "agy（ACP）".into())
        );
        // 不按美元记的不加进「今天花了」
        assert_eq!(f.today_usd(), 0.5);
        // 不提供 agent 的不算
        let mut other = peer("c.x", "别的", "up");
        other.caps = vec!["ssh.tunnel".into()];
        assert_eq!(f.peer(&other), None);
        assert_eq!(f.provs.len(), 2);
        // 停了的选不了
        f.peer(&peer("b.acp", "ACP", "off"));
        assert_eq!(f.agents().len(), 1);
    }

    /// 两个提供方的会话号撞了：各是各的，行的号带上提供方；没撞的还是原来的号。
    #[test]
    fn same_conv_id_in_two_providers() {
        let mut f = two();
        f.event(
            1,
            "summaries",
            &json!({"list": [{"conv": "x", "rev": 1, "state": "idle"}, {"conv": "only", "rev": 2, "state": "idle"}]}),
        );
        assert_eq!(f.resolve("x"), Some(Id::new("a.v1", "x")));
        f.event(2, "summaries", &json!({"list": [{"conv": "x", "rev": 7, "state": "running"}]}));
        assert_eq!(f.count(), 3);
        let (a, b) = (Id::new("a.v1", "x"), Id::new("b.acp", "x"));
        assert_eq!((f.key(&a), f.key(&b)), ("a.v1/x".into(), "b.acp/x".into()));
        assert_eq!((f.resolve("a.v1/x"), f.resolve("b.acp/x")), (Some(a), Some(b)));
        assert_eq!(f.resolve("x"), None, "说不清是哪一个，不能随便开一个");
        assert_eq!(f.key(&Id::new("a.v1", "only")), "only");
        assert_eq!(f.resolve("only"), Some(Id::new("a.v1", "only")));
    }

    /// 5 态：v1 照 `state` 换算、v1.1 照 `state_5`；提供方不在跑、刚换一代时全是已停。
    #[test]
    fn five_states_follow_provider() {
        let mut f = two();
        let st = |f: &Fleet, prov: &str, sm: &Value| Fleet::state5(f.get(prov).unwrap(), sm);
        let v1 = json!({"conv": "c", "state": "waiting"});
        let v11 = json!({"conv": "c", "state": "idle", "state_5": "waiting_agent"});
        assert_eq!(st(&f, "a.v1", &v1), State5::WaitingHuman);
        assert_eq!(st(&f, "b.acp", &v11), State5::WaitingAgent);
        f.event(2, "summaries", &json!({"list": [{"conv": "c", "rev": 1, "state_5": "working"}]}));
        for state in ["down", "off", "gone"] {
            f.peer(&peer("a.v1", "Claude Code", state));
            assert_eq!(st(&f, "a.v1", &v1), State5::Stopped, "{state}");
        }
        assert_eq!(st(&f, "b.acp", &v11), State5::WaitingAgent, "一个停了不动另一个");
        // 没响应的进程还在，状态照旧
        f.peer(&peer("b.acp", "ACP", "stuck"));
        assert_eq!(st(&f, "b.acp", &v11), State5::WaitingAgent);
        // 换了一代：旧摘要还留着，但都当已停，能力也等它再报
        f.peer(&peer("b.acp", "ACP", "down"));
        assert_eq!(f.peer(&peer("b.acp", "ACP", "up")), Some(Moved::Fresh));
        assert_eq!((f.count(), st(&f, "b.acp", &v11)), (1, State5::Stopped));
        assert!(!f.get("b.acp").unwrap().v1_1);
    }

    #[test]
    fn default_agent_respects_explicit_default_and_never_guesses_first() {
        // 仅有 ACP 且未设 default_backend：返回 None，绝不盲取首项或 freehand
        let mut acp_only = Fleet::default();
        assert_eq!(acp_only.peer(&peer("b.acp", "ACP", "up")), Some(Moved::Fresh));
        acp_only.provs.get_mut("b.acp").unwrap().sub = Some(2);
        acp_only
            .event(
                2,
                "info",
                &json!({"provider": "acp", "backends": ["pi-acp", "freehand"], "capabilities": {"resume": true}}),
            )
            .unwrap();
        assert_eq!(acp_only.default_agent(), None, "未设 default_backend 时绝不盲猜首项");
        // 显式设置 default_backend 后立即识别
        acp_only
            .event(
                2,
                "info",
                &json!({"provider": "acp", "backends": ["pi-acp", "freehand"], "default_backend": "pi-acp", "capabilities": {"resume": true}}),
            )
            .unwrap();
        assert_eq!(acp_only.default_agent().unwrap().key(), "b.acp/pi-acp");

        // 多提供方场景：沿用最近会话；后端消失后只看显式 default_backend
        let mut f = two();
        assert_eq!(f.default_agent().unwrap().key(), "a.v1");
        f.event(1, "summaries", &json!({"list": [{"conv": "o", "rev": 1, "updated_ms": 5}]}));
        f.event(
            2,
            "summaries",
            &json!({"list": [{"conv": "n", "rev": 1, "updated_ms": 9, "backend": "freehand"}]}),
        );
        assert_eq!(f.default_agent().unwrap().key(), "b.acp/freehand");
        // 那个后端没了，b.acp 显式 default_backend 为 "pi-acp" 时落到它
        f.event(2, "info", &json!({"backends": ["pi-acp"], "default_backend": "pi-acp", "capabilities": {}}));
        assert_eq!(f.default_agent().unwrap().key(), "b.acp/pi-acp");
        // 若 b.acp 没有显式 default_backend，则不盲取其首项，而由其他有默认值的提供方承接
        f.event(2, "info", &json!({"backends": ["pi-acp"], "capabilities": {}}));
        assert_eq!(f.default_agent().unwrap().key(), "a.v1");
        // 提供方停了：能选的显式默认
        f.peer(&peer("b.acp", "ACP", "off"));
        assert_eq!(f.default_agent().unwrap().key(), "a.v1");
    }

    #[test]
    fn banner_says_which_provider() {
        let mut f = Fleet::default();
        assert!(f.banner(None).contains("没有在运行的代理提供方插件"));
        f.peer(&peer("a.v1", "Claude Code", "down"));
        assert_eq!(
            (f.banner(None), f.banner(Some("a.v1"))),
            ("Claude Code 插件在重启".into(), "Claude Code 插件在重启".into())
        );
        f.peer(&peer("a.v1", "Claude Code", "up"));
        assert_eq!((f.banner(None), f.banner(Some("a.v1"))), (String::new(), String::new()));
        // 有一个能用时，人停掉的不提；在重启的要说。对话里只说自己的那一个
        f.peer(&peer("b.acp", "ACP", "off"));
        assert_eq!(f.banner(None), "");
        assert_eq!(f.banner(Some("b.acp")), "ACP 插件停着，去插件管理启用");
        f.peer(&peer("b.acp", "ACP", "down"));
        assert_eq!((f.banner(None), f.banner(Some("a.v1"))), ("ACP 插件在重启".into(), String::new()));
    }
}
