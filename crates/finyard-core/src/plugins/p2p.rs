//! 插件给插件（P 节）：查清单、转消息、记账，一边没了告诉另一边。全在插件表线程上做。
//!
//! 读线程把 `sub`、`unsub`、`served`、`emit`、带 `to` 的 `call` 直接交过来（P3「走哪条路」），
//! 收进配额由 [`Held`] 占着，这里处理完丢掉它才减。
use super::{Source, St, Table, err};
use crate::host::{Fwd, Held};
use finyard_plugin::proto::{HostMsg, Outcome, PluginMsg, json_len, p2p, short_ok};
use serde_json::Value;
use std::collections::BTreeMap;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

/// 能力名翻成给人看的（P1）。不在表里的照原样。
pub fn cap_name(cap: &str) -> &str {
    match cap {
        "agent" => "跑 agent",
        crate::host::PROCS_CAP => "收掉自己起的后台进程",
        "host.plugins" => "管理插件",
        "host.worktree" => "新建和删除 git 工作区",
        "host.needs" => "看待处理的事并替人回答",
        "host.coord" => "代理之间的交办和记录",
        c => c,
    }
}

/// 一代用起来时记下的清单（P1）。这一代能用什么、算不算人通道，都只看这一份，不看之后重读的清单。
pub(super) struct GenCaps {
    pub(super) id: String,
    /// 内置来源
    pub(super) builtin: bool,
    /// 清单里有 `[ui]`
    pub(super) ui: bool,
    pub(super) provides: Vec<String>,
    pub(super) uses: Vec<String>,
    /// 握手完了：之后才给它发 `peer`
    pub(super) shaken: bool,
}

/// 一个转出去的 `serve`。号是核心编的（[`State::next`]）。
struct Serve {
    consumer: String,
    cgen: u64,
    /// 使用方自己编的号
    cid: u64,
    provider: String,
    pgen: u64,
    cap: String,
    method: String,
    sub: bool,
    /// 订阅已经接通（提供方回了 `ok`，转给了使用方）
    accepted: bool,
    /// 使用方这一代结束了：普通调用照样等提供方做完，回来的丢掉（P4）
    consumer_gone: bool,
    deadline: Instant,
    t0: Instant,
    /// 要连接的 `call`
    conn: bool,
    /// 使用方那头：提供方回之前核心拿着，回了、到点了、哪边这一代结束了就递出去或者关掉
    fd: Option<OwnedFd>,
}

/// 一对插件之间这一秒转的事件（P7）。
#[derive(Default)]
struct Pair {
    n: u64,
    bytes: u64,
    dropped: BTreeMap<&'static str, u64>,
}

#[derive(Default)]
pub(super) struct State {
    gens: BTreeMap<u64, GenCaps>,
    next: u64,
    serves: BTreeMap<u64, Serve>,
    /// 给哪个使用方（代次）发过哪个提供方的什么状态
    peers: BTreeMap<(u64, String), &'static str>,
    pairs: BTreeMap<(String, String), Pair>,
    /// 迟到丢掉的：`served` 对不上号、`emit` 给已经断了的订阅
    late: u64,
    last_summary: Option<Instant>,
    /// 正在处理的这一条在读线程读到的时刻（`FINYARD_TRACE` 时才有）
    at: Option<f64>,
    /// 同一代同一种 `warn` 每分钟最多回一次
    warned: BTreeMap<(u64, &'static str), Instant>,
}

impl State {
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let d = self.serves.values().filter(|s| !s.accepted).map(|s| s.deadline).min();
        let sum = self.last_summary.map(|t| t + Duration::from_secs(1));
        d.into_iter().chain(sum).min()
    }

    /// 这个使用方（这一代）在等回包的 `call` 和还没接通的 `sub`（P5，和调核心的共用 16 个）。
    pub(super) fn waiting(&self, id: &str, generation: u64) -> usize {
        self.serves
            .values()
            .filter(|s| !s.accepted && s.consumer == id && s.cgen == generation && !s.consumer_gone)
            .count()
    }

    /// 这一代记下的清单（没在跑就是 `None`）。
    pub(super) fn caps_of(&self, generation: u64) -> Option<&GenCaps> {
        self.gens.get(&generation)
    }
}

/// 测试入口：插件表每处理一条插件给插件的消息先停这么久（「分出去的消息算配额」那一项）。
fn test_slow() -> Option<Duration> {
    static D: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *D.get_or_init(|| {
        std::env::var("FINYARD_TEST_TABLE_SLOW_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_millis)
    })
}

/// 核心等提供方回 `serve` 多久（P4 的 60 秒）。测试入口 `FINYARD_TEST_SERVE_MS` 可改短（V3 `b_conn_noreply`）。
fn serve_wait() -> Duration {
    static D: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *D.get_or_init(|| {
        std::env::var("FINYARD_TEST_SERVE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(p2p::SERVE_SECS), Duration::from_millis)
    })
}

/// 测试入口：转交连接的回包一律当递不过去（V3 `p2p_conn_reply_fail`；真塞满使用方的通道要几千条）。
fn test_deliver_fail() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var_os("FINYARD_TEST_DELIVER_FAIL").is_some())
}

fn ce(code: &str, text: impl Into<String>) -> Outcome {
    Outcome::Err(err(code, text))
}

impl Table {
    // ───────────── 代次

    /// 一代起来了：记下这一代的清单（P1）。用户插件的 `uses` 再和同意过的取交集（P6）。
    pub(super) fn p2p_spawned(&mut self, id: &str, generation: u64) {
        let Some(p) = self.procs.get(id) else { return };
        let Some(r) = self.entries.get(&p.key) else { return };
        let Some(m) = &r.man else { return };
        let mut uses = m.uses.clone();
        if r.source == Source::User {
            let ok = self.settings.record_uses(id).unwrap_or_default();
            uses.retain(|u| ok.contains(u));
        }
        self.p2p.gens.insert(
            generation,
            GenCaps {
                id: id.into(),
                builtin: r.source == Source::Builtin,
                ui: m.ui.is_some(),
                provides: m.provides.clone(),
                uses,
                shaken: false,
            },
        );
    }

    pub(super) fn p2p_handshake(&mut self, generation: u64) {
        if let Some(g) = self.p2p.gens.get_mut(&generation) {
            g.shaken = true;
        }
        self.peers_sync();
    }

    /// 一代结束了（P4）：它是提供方，等它回的都告诉使用方；它是使用方，它的订阅告诉提供方。
    pub(super) fn p2p_gen_end(&mut self, id: &str, generation: u64) {
        let ids: Vec<u64> = self
            .p2p
            .serves
            .iter()
            .filter(|(_, s)| (s.provider == id && s.pgen == generation) || (s.consumer == id && s.cgen == generation))
            .map(|(k, _)| *k)
            .collect();
        for k in ids {
            let s = self.p2p.serves.get_mut(&k).expect("刚列出来的");
            if s.provider == id && s.pgen == generation {
                let s = self.p2p.serves.remove(&k).expect("有");
                if s.consumer_gone {
                    continue;
                }
                if s.accepted {
                    self.unsub_consumer(&s, "down");
                } else {
                    self.small_reply(&s.consumer, s.cgen, s.cid, ce("down", format!("{id} 这一代结束了")));
                    self.log_call(&s, "down");
                }
            } else if s.sub {
                let s = self.p2p.serves.remove(&k).expect("有");
                self.unsub_provider(k, &s, "gone");
            } else if s.conn {
                // 要连接的：当场删记录、关使用方那头，两边的名额都放；提供方读到结尾，之后回的当迟到丢掉
                let s = self.p2p.serves.remove(&k).expect("有");
                self.coord.agent_unsent(k);
                self.log_call(&s, "gone");
            } else {
                s.consumer_gone = true;
            }
        }
        self.p2p.gens.remove(&generation);
        self.p2p.peers.retain(|(g, _), _| *g != generation);
        self.p2p.warned.retain(|(g, _), _| *g != generation);
        self.peers_sync();
    }

    // ───────────── peer（P4）

    /// 提供方 `pid` 现在是哪一档。
    fn peer_state(&self, pid: &str) -> &'static str {
        let mut recs: Vec<&super::Rec> = self.entries.values().filter(|r| r.id.as_deref() == Some(pid)).collect();
        recs.sort_by_key(|r| !super::is_actionable(&r.st));
        let Some(r) = recs.first() else { return "gone" };
        match &r.st {
            St::Running | St::Unresponsive => {
                // 这一代已经在结束、列表上还写着在跑（P3 第 0 条）
                match self.procs.get(pid) {
                    Some(p) if self.host.alive(pid, p.generation) => {
                        if r.st == St::Running {
                            "up"
                        } else {
                            "stuck"
                        }
                    }
                    Some(p) if p.stopping => "off",
                    _ => "down",
                }
            }
            St::Starting | St::Error(_) => {
                if self.procs.get(pid).is_some_and(|p| p.stopping) {
                    "off"
                } else {
                    "down"
                }
            }
            St::Gone => "gone",
            St::Stopped | St::Discovered | St::ManifestError(_) | St::Duplicate(_) | St::Enabled => "off",
        }
    }

    /// 提供方 `pid` 的名字和清单里的 `provides`。
    fn provider_info(&self, pid: &str) -> Option<(String, Vec<String>)> {
        self.entries
            .values()
            .filter(|r| r.id.as_deref() == Some(pid))
            .find_map(|r| r.man.as_ref().map(|m| (m.name.clone(), m.provides.clone())))
    }

    /// 把每个握手完的使用方该知道的提供方状态对一遍，变了档才发（P4）。
    pub(super) fn peers_sync(&mut self) {
        // 提供方：provides 不空的。有一代在跑的取这一代记下的，和转发查的是同一份；没有的取清单
        let mut providers: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        for r in self.entries.values() {
            let (Some(id), Some(m)) = (&r.id, &r.man) else { continue };
            let live = self.procs.get(id).and_then(|p| self.p2p.gens.get(&p.generation));
            let provides = live.map_or(&m.provides, |g| &g.provides);
            if !provides.is_empty() {
                providers.entry(id.clone()).or_insert_with(|| (m.name.clone(), provides.clone()));
            }
        }
        let mut sends = vec![];
        for (g, c) in &self.p2p.gens {
            if !c.shaken || c.uses.is_empty() {
                continue;
            }
            for (pid, (name, provides)) in &providers {
                let caps: Vec<String> = provides.iter().filter(|p| c.uses.contains(p)).cloned().collect();
                if caps.is_empty() || pid == &c.id {
                    continue;
                }
                let st = self.peer_state(pid);
                if self.p2p.peers.get(&(*g, pid.clone())) != Some(&st) {
                    sends.push((*g, c.id.clone(), pid.clone(), name.clone(), caps, st));
                }
            }
            // 发过的、现在列表上没了的：gone
            for ((pg, pid), old) in &self.p2p.peers {
                if pg == g && !providers.contains_key(pid) && *old != "gone" {
                    let (name, caps) = self.provider_info(pid).unwrap_or_default();
                    sends.push((*g, c.id.clone(), pid.clone(), name, caps, "gone"));
                }
            }
        }
        for (g, cid, pid, name, caps, st) in sends {
            crate::log::log(&format!("peer：告诉 {cid}（第 {g} 代）{pid} 现在是 {st}"));
            self.host.send_small(
                &cid,
                g,
                &HostMsg::Peer {
                    id: pid.clone(),
                    name,
                    caps,
                    state: st.into(),
                },
            );
            self.p2p.peers.insert((g, pid), st);
        }
    }

    // ───────────── 收到的消息

    /// 读线程交来的一条插件给插件的消息（P2、P3）。`held` 在这里处理完才丢掉，收进配额那时才减。
    pub(super) fn p2p(&mut self, from: String, generation: u64, msg: PluginMsg, held: Held) {
        if let Some(d) = test_slow() {
            std::thread::sleep(d);
        }
        // P3 第 0 条：发来这条的那一代已经结束（GenEnd 先到也认得出来：问管家这一代还在不在）
        if !self.host.alive(&from, generation) {
            drop(held);
            return;
        }
        self.p2p.at = held.at;
        match msg {
            PluginMsg::Call {
                id,
                cap,
                to: Some(to),
                method,
                args,
                conn,
            } => self.ask(&from, generation, id, cap, to, method, args, false, conn),
            PluginMsg::Call {
                id,
                cap,
                to: None,
                method,
                args,
                conn,
            } if cap == crate::host::PROCS_CAP => {
                if conn {
                    self.small_reply(&from, generation, id, ce("bad_args", "调核心的 call 不能带 conn"));
                } else {
                    self.procs_call(&from, generation, id, method, args)
                }
            }
            PluginMsg::Sub {
                id,
                cap,
                to,
                method,
                args,
                conn,
            } => {
                if conn {
                    self.small_reply(&from, generation, id, ce("bad_args", "sub 不能带 conn"));
                } else {
                    self.ask(&from, generation, id, cap, to, method, args, true, false)
                }
            }
            PluginMsg::Unsub { sub, reason } => self.unsub(&from, generation, sub, reason),
            PluginMsg::Served { id, result } => self.served(&from, generation, id, result),
            PluginMsg::Emit { sub, name, data } => self.emit(&from, generation, sub, name, data),
            _ => {}
        }
        drop(held);
    }

    /// `host.procs` 的 `reap`：`uses` 里有（用户插件按同意过的那份）、P5 的 16 个里还有空位，
    /// 交给这一代自己的跟的线程，它办完自己回。表里只碰得到这一代自己起的。
    /// 这一代在等回包的（P5 的 16 个）：调别的插件的、调 host.plugins 的，加上在办的 host.procs reap（X3）。
    pub(super) fn waiting_all(&self, id: &str, generation: u64) -> usize {
        self.p2p.waiting(id, generation)
            + self.pending.iter().filter(|p| p.caller == id && p.generation == generation).count()
            + usize::from(self.host.reaping(id, generation))
    }

    fn procs_call(&mut self, from: &str, cgen: u64, cid: u64, method: String, args: Value) {
        let fail = |t: &mut Table, code: &str, text: String| {
            crate::log::log(&format!("host.procs：{from} {method}：{code}"));
            t.small_reply(from, cgen, cid, ce(code, text));
        };
        if !self.p2p.gens.get(&cgen).is_some_and(|c| c.uses.iter().any(|u| u == crate::host::PROCS_CAP)) {
            return fail(self, "denied", "清单的 uses 里没有 host.procs，或者没同意过".into());
        }
        if method != "reap" {
            return fail(
                self,
                "unknown_method",
                format!("没有方法 {}", if short_ok(&method) { &method } else { "（太长）" }),
            );
        }
        let (Some(pid), Some(uid)) = (
            args.get("pid").and_then(Value::as_i64).filter(|p| *p > 1 && *p <= i32::MAX as i64),
            args.get("uid").and_then(Value::as_u64),
        ) else {
            return fail(self, "bad_args", "要 pid（大于 1 的整数）和 uid（非负整数）".into());
        };
        if self.waiting_all(from, cgen) as u64 >= finyard_plugin::proto::Limits::DEFAULT.calls {
            return fail(self, "busy", "同时在等回包的已经 16 个".into());
        }
        match self.host.procs_reap(from, cgen, cid, pid as i32, uid) {
            Ok(()) => {}
            Err("busy") => fail(self, "busy", "这一代已经有一个 reap 在办".into()),
            Err(_) => fail(self, "not_found", "不是这一代起的进程".into()),
        }
    }

    /// 带 `to` 的 `call`、`sub`：按 P3 的顺序查，有一条不过就回错。
    #[allow(clippy::too_many_arguments)]
    fn ask(&mut self, from: &str, cgen: u64, cid: u64, cap: String, to: String, method: String, mut args: Value, sub: bool, conn: bool) {
        let what = match (sub, conn) {
            (true, _) => "sub",
            (_, true) => "call（转交连接）",
            _ => "call",
        };
        let fail = |t: &mut Table, code: &str, text: String| {
            crate::log::log(&format!("插件给插件：{from} → {to} {cap}/{method} {what}：{code} 0 ms"));
            t.small_reply(from, cgen, cid, ce(code, text));
        };
        let (c_uses, c_provides) = match self.p2p.gens.get(&cgen) {
            Some(c) => (c.uses.contains(&cap), c.provides.is_empty()),
            None => (false, true),
        };
        // 1、2：这一代记下的 uses 里有，并且自己不是提供方
        if !c_uses {
            return fail(self, "denied", format!("清单的 uses 里没有 {cap}，或者没同意过"));
        }
        if !c_provides {
            return fail(self, "denied", "提供能力的插件不能再用别的插件".into());
        }
        // 3：to 在，它现在这一代（没在跑就看清单）的 provides 里有
        let pgen = self.procs.get(&to).map(|p| p.generation).filter(|g| *g > 0);
        let provides = match pgen.and_then(|g| self.p2p.gens.get(&g)) {
            Some(g) => g.provides.contains(&cap),
            None => self.provider_info(&to).is_some_and(|(_, p)| p.contains(&cap)),
        };
        if !provides {
            return fail(self, "no_provider", format!("{to} 不在，或者它不提供 {cap}"));
        }
        // 4：在跑或没响应，并且这一代没在结束
        let st = self
            .entries
            .values()
            .find(|r| r.id.as_deref() == Some(to.as_str()) && super::is_actionable(&r.st))
            .map(|r| r.st.clone());
        let pgen = match (st, pgen) {
            (Some(St::Running | St::Unresponsive), Some(g)) if self.host.alive(&to, g) => g,
            (Some(St::Running | St::Unresponsive), _) => return fail(self, "down", format!("{to} 这一代在结束")),
            (Some(s), _) => return fail(self, "down", format!("{to} 现在是 {}", s.code())),
            (None, _) => return fail(self, "down", format!("{to} 不能用")),
        };
        // 5：短字符串、内容、各个数、提供方的发出队列
        if !short_ok(&method) {
            return fail(self, "bad_args", "method 不合规则".into());
        }
        let bytes = json_len(&args);
        if bytes > p2p::CONTENT_BYTES {
            return fail(self, "too_large", format!("args {bytes} 字节，超过 192 KiB"));
        }
        if self.waiting_all(from, cgen) as u64 >= finyard_plugin::proto::Limits::DEFAULT.calls {
            return fail(self, "busy", "同时在等回包的已经 16 个".into());
        }
        if sub && self.p2p.serves.values().filter(|s| s.sub && s.consumer == from && s.cgen == cgen).count() >= p2p::SUBS {
            return fail(self, "busy", "订阅已经 32 个".into());
        }
        if self.p2p.serves.values().filter(|s| !s.accepted && s.provider == to && s.pgen == pgen).count() >= p2p::SERVES {
            return fail(self, "busy", format!("{to} 还没回的已经 64 个"));
        }
        self.p2p.next += 1;
        let sid = self.p2p.next;
        // `agent` 的每个调用、订阅：使用方写的 coord_env 拿掉；start、send 该给的由核心下发（见 coord::Coord::agent_forward）
        let agent = cap == finyard_plugin::agent::CAP;
        if agent {
            let wants = !sub && self.coord_wants(pgen);
            self.coord.agent_forward(&to, pgen, wants, sid, &method, &mut args);
        }
        let msg = HostMsg::Serve {
            id: sid,
            from: from.into(),
            from_gen: cgen,
            cap: cap.clone(),
            method: method.clone(),
            args,
            sub,
            conn,
        };
        // 要连接的（V3）：建一对，提供方那头随 `serve` 经它的通道递过去，核心只留使用方那头
        let sent = if conn {
            match self.hand_over(&to, pgen, &msg) {
                Ok(fd) => (Fwd::Sent, Some(fd)),
                Err(r) => {
                    if agent {
                        self.coord.agent_unsent(sid);
                    }
                    return fail(self, r.0, r.1);
                }
            }
        } else {
            (self.host.forward(&to, pgen, &msg, None), None)
        };
        match sent.0 {
            Fwd::Sent => {
                let now = Instant::now();
                self.p2p.serves.insert(
                    sid,
                    Serve {
                        consumer: from.into(),
                        cgen,
                        cid,
                        provider: to.clone(),
                        pgen,
                        cap,
                        method,
                        sub,
                        accepted: false,
                        consumer_gone: false,
                        deadline: now + serve_wait(),
                        t0: now,
                        conn,
                        fd: sent.1,
                    },
                );
            }
            Fwd::NoRoom => fail(self, "busy", format!("{to} 的发出队列没空位")),
            Fwd::TooLarge => fail(self, "too_large", "整行超过 256 KiB".into()),
            Fwd::Gone => fail(self, "down", format!("{to} 这一代在结束")),
        }
        if agent && !self.p2p.serves.contains_key(&sid) {
            self.coord.agent_unsent(sid);
        }
    }

    /// `unsub`：提供方发的（核心编的号）或者使用方发的（它自己的号）。
    fn unsub(&mut self, from: &str, generation: u64, sub: u64, reason: Option<String>) {
        if self.p2p.serves.get(&sub).is_some_and(|s| s.provider == from && s.pgen == generation && s.sub) {
            let s = self.p2p.serves.remove(&sub).expect("有");
            let reason = reason.unwrap_or_default();
            if !short_ok(&reason) {
                self.warn(from, generation, "type");
                self.unsub_provider(sub, &s, "bad");
                if s.accepted {
                    self.unsub_consumer(&s, "bad");
                } else {
                    self.small_reply(&s.consumer, s.cgen, s.cid, ce("bad_reply", "提供方的 reason 不合规则"));
                }
                return;
            }
            if s.consumer_gone {
                return;
            }
            if s.accepted {
                self.unsub_consumer(&s, &reason);
            } else {
                // 还没接通就被提供方结束：使用方在等回包，回它一个 err，code 就是提供方写的原因
                self.small_reply(&s.consumer, s.cgen, s.cid, ce(&reason, "提供方没接这个订阅"));
                self.log_call(&s, &reason);
            }
            return;
        }
        let found = self
            .p2p
            .serves
            .iter()
            .find(|(_, s)| s.sub && s.consumer == from && s.cgen == generation && s.cid == sub && !s.consumer_gone)
            .map(|(k, _)| *k);
        let Some(k) = found else { return };
        let s = self.p2p.serves.remove(&k).expect("有");
        self.unsub_provider(k, &s, "consumer");
        if !s.accepted {
            self.small_reply(&s.consumer, s.cgen, s.cid, ce("cancelled", "还没接通就撤了"));
            self.log_call(&s, "cancelled");
        }
    }

    /// 提供方回 `serve`。
    fn served(&mut self, from: &str, generation: u64, id: u64, result: Outcome) {
        let Some(s) = self.p2p.serves.get(&id).filter(|s| s.provider == from && s.pgen == generation && !s.accepted) else {
            return self.late();
        };
        let (sub, gone) = (s.sub, s.consumer_gone);
        let mut s = self.p2p.serves.remove(&id).expect("有");
        // 使用方那头：回 `ok` 才递过去；别的结局随这里返回关掉，提供方读到结尾（V3 第 5、6 条）
        let fd = s.fd.take();
        if !sub && s.cap == finyard_plugin::agent::CAP {
            self.coord.agent_served(id, &result);
        }
        // 短字符串（err.code）不合规则
        if let Outcome::Err(e) = &result
            && !short_ok(&e.code)
        {
            self.warn(from, generation, "type");
            if sub {
                self.unsub_provider(id, &s, "bad");
            }
            if !gone {
                self.small_reply(&s.consumer, s.cgen, s.cid, ce("bad_reply", "提供方的 err.code 不合规则"));
            }
            return self.log_call(&s, "bad_reply");
        }
        let bytes = match &result {
            Outcome::Ok(v) => json_len(v),
            Outcome::Err(e) => serde_json::to_string(e).map_or(usize::MAX, |x| x.len()),
        };
        let ok = matches!(result, Outcome::Ok(_));
        if bytes > p2p::CONTENT_BYTES {
            self.warn(from, generation, "too_large");
            if sub && ok {
                self.unsub_provider(id, &s, "too_large");
            }
            if !gone {
                self.small_reply(&s.consumer, s.cgen, s.cid, ce("too_large", format!("回包 {bytes} 字节，超过 192 KiB")));
            }
            return self.log_call(&s, "too_large");
        }
        if gone {
            return;
        }
        let code = match &result {
            Outcome::Ok(_) => "ok".to_string(),
            Outcome::Err(e) => e.code.clone(),
        };
        if let (Some(fd), true) = (fd, ok) {
            return self.deliver(&s, result, fd);
        }
        let msg = HostMsg::Reply {
            id: s.cid,
            result,
            conn: false,
        };
        match self.host.forward(&s.consumer, s.cgen, &msg, None) {
            Fwd::Sent => {
                self.log_call(&s, &code);
                if sub && ok {
                    let mut s = s;
                    s.accepted = true;
                    self.p2p.serves.insert(id, s);
                }
            }
            // 整行超了按内容超了办（P5）。内容不超 192 KiB 的一定装得下，到不了这里
            Fwd::TooLarge => {
                self.warn(from, generation, "too_large");
                self.small_reply(&s.consumer, s.cgen, s.cid, ce("too_large", "整行超过 256 KiB"));
                if sub && ok {
                    self.unsub_provider(id, &s, "too_large");
                }
                self.log_call(&s, "too_large");
            }
            Fwd::NoRoom => {
                self.small_reply(&s.consumer, s.cgen, s.cid, ce("slow", "回包放不进你的发出队列"));
                if sub && ok {
                    self.unsub_provider(id, &s, "slow");
                }
                self.log_call(&s, "slow");
            }
            Fwd::Gone => {
                if sub && ok {
                    self.unsub_provider(id, &s, "gone");
                }
            }
        }
    }

    /// 提供方给订阅发事件。
    fn emit(&mut self, from: &str, generation: u64, sub: u64, name: String, data: Value) {
        let Some(s) = self.p2p.serves.get(&sub).filter(|s| s.provider == from && s.pgen == generation && s.sub) else {
            return self.late();
        };
        let pair = (s.provider.clone(), s.consumer.clone());
        if !s.accepted {
            self.drop_event(pair, "没接通");
            return self.warn(from, generation, "sub");
        }
        if !short_ok(&name) {
            self.drop_event(pair, "名字不合规则");
            self.warn(from, generation, "type");
            let s = self.p2p.serves.remove(&sub).expect("有");
            self.unsub_provider(sub, &s, "bad");
            return self.unsub_consumer(&s, "bad");
        }
        let bytes = json_len(&data);
        if bytes > p2p::CONTENT_BYTES {
            self.drop_event(pair, "太大");
            return self.warn(from, generation, "too_large");
        }
        let msg = HostMsg::Event {
            cap: String::new(),
            sub: Some(s.cid),
            name,
            data,
        };
        match self.host.forward(&s.consumer, s.cgen, &msg, self.p2p.at) {
            Fwd::Sent => {
                let p = self.p2p.pairs.entry(pair).or_default();
                p.n += 1;
                p.bytes += bytes as u64;
                self.p2p.last_summary.get_or_insert_with(Instant::now);
            }
            Fwd::TooLarge => {
                self.drop_event(pair, "太大");
                self.warn(from, generation, "too_large");
            }
            Fwd::NoRoom => {
                // 使用方读得太慢：结束这个订阅，不结束使用方这一代（P5）
                self.drop_event(pair, "读得慢");
                let s = self.p2p.serves.remove(&sub).expect("有");
                self.unsub_provider(sub, &s, "slow");
                self.unsub_consumer(&s, "slow");
            }
            Fwd::Gone => self.drop_event(pair, "使用方不在了"),
        }
    }

    // ───────────── 定时

    /// 到点的：60 秒没回的 `serve`；每秒一行的事件汇总（P7）。
    pub(super) fn p2p_timers(&mut self, now: Instant) {
        let due: Vec<u64> = self
            .p2p
            .serves
            .iter()
            .filter(|(_, s)| !s.accepted && now >= s.deadline)
            .map(|(k, _)| *k)
            .collect();
        for k in due {
            let s = self.p2p.serves.remove(&k).expect("有");
            if s.sub {
                self.unsub_provider(k, &s, "timeout");
            } else {
                // 之后再回来的算迟到，不会再定这个令牌的去留
                self.coord.agent_unsent(k);
            }
            if !s.consumer_gone {
                self.small_reply(&s.consumer, s.cgen, s.cid, ce("timeout", format!("{} 60 秒没回", s.provider)));
                self.log_call(&s, "timeout");
            }
        }
        if self.p2p.last_summary.is_some_and(|t| now >= t + Duration::from_secs(1)) {
            self.p2p.last_summary = None;
            let late = std::mem::take(&mut self.p2p.late);
            let mut parts = vec![];
            for ((p, c), x) in std::mem::take(&mut self.p2p.pairs) {
                let drops: Vec<String> = x.dropped.iter().map(|(w, n)| format!("{w} {n}")).collect();
                parts.push(format!(
                    "{p} → {c} 转了 {} 条 {} 字节{}",
                    x.n,
                    x.bytes,
                    if drops.is_empty() {
                        String::new()
                    } else {
                        format!("，丢了 {}", drops.join("、"))
                    }
                ));
            }
            if late > 0 {
                parts.push(format!("迟到丢掉 {late} 条"));
            }
            if !parts.is_empty() {
                crate::log::log(&format!("插件给插件这一秒：{}", parts.join("；")));
            }
        }
    }

    // ───────────── 小帮手

    fn drop_event(&mut self, pair: (String, String), why: &'static str) {
        *self.p2p.pairs.entry(pair).or_default().dropped.entry(why).or_default() += 1;
        self.p2p.last_summary.get_or_insert_with(Instant::now);
    }

    /// 迟到的丢掉，算进每秒那一行（P2）。
    fn late(&mut self) {
        self.p2p.late += 1;
        self.p2p.last_summary.get_or_insert_with(Instant::now);
    }

    fn small_reply(&self, to: &str, generation: u64, id: u64, result: Outcome) {
        self.host.send_small(to, generation, &HostMsg::Reply { id, result, conn: false });
    }
    /// 转交连接的前半（V3 第 2、3 条）：建一对，提供方那头随 `serve` 经提供方的通道递过去，马上关掉核心手里的这头。
    /// 回使用方那头；不成回（错误码，原因），两头都已经关了。
    fn hand_over(&self, to: &str, pgen: u64, msg: &HostMsg) -> Result<OwnedFd, (&'static str, String)> {
        let len = serde_json::to_vec(msg).map_or(usize::MAX, |l| l.len());
        if len > finyard_plugin::chan::MAX {
            return Err(("too_large", format!("带连接的 serve 整条 {len} 字节，超过 8 KiB")));
        }
        let (mine, theirs) = finyard_plugin::chan::stream_pair().map_err(|e| ("busy", format!("建连接失败：{e}")))?;
        self.host
            .send_fd(to, pgen, msg, theirs.as_fd())
            .map_err(|e| ("busy", format!("连接递不给 {to}：{e}")))?;
        Ok(mine)
    }
    /// 转交连接的后半（V3 第 5 条）：提供方回了 `ok`，使用方那头随 `reply` 经使用方的通道递过去，然后关掉。
    /// 递不成经标准输出回使用方一个错，不让它等到超时；提供方都是读到结尾。
    fn deliver(&mut self, s: &Serve, result: Outcome, fd: OwnedFd) {
        let msg = HostMsg::Reply { id: s.cid, result, conn: true };
        let len = serde_json::to_vec(&msg).map_or(usize::MAX, |l| l.len());
        let code = if len > finyard_plugin::chan::MAX {
            self.small_reply(&s.consumer, s.cgen, s.cid, ce("too_large", format!("带连接的回包整条 {len} 字节，超过 8 KiB")));
            "too_large".to_string()
        } else {
            let sent = if test_deliver_fail() {
                Err(std::io::Error::other("测试入口 FINYARD_TEST_DELIVER_FAIL"))
            } else {
                self.host.send_fd(&s.consumer, s.cgen, &msg, fd.as_fd())
            };
            match sent {
                Ok(()) => "ok".to_string(),
                Err(e) => {
                    self.small_reply(&s.consumer, s.cgen, s.cid, ce("slow", format!("回包递不过去：{e}")));
                    "slow".to_string()
                }
            }
        };
        drop(fd);
        self.log_call(s, &code);
    }

    fn unsub_consumer(&self, s: &Serve, reason: &str) {
        crate::log::log(&format!("订阅断了：{} 的 {}（{} 提供）→ 告诉使用方 {reason}", s.consumer, s.cid, s.provider));
        self.host.send_small(
            &s.consumer,
            s.cgen,
            &HostMsg::Unsub {
                sub: s.cid,
                reason: reason.into(),
            },
        );
    }

    fn unsub_provider(&self, sid: u64, s: &Serve, reason: &str) {
        crate::log::log(&format!(
            "订阅断了：{} 的 {}（{} 那边是 {sid}）→ 告诉提供方 {reason}",
            s.consumer, s.cid, s.provider
        ));
        self.host.send_small(
            &s.provider,
            s.pgen,
            &HostMsg::Unsub {
                sub: sid,
                reason: reason.into(),
            },
        );
    }

    /// 回提供方 `warn`，同一代同一种每分钟最多一次。
    fn warn(&mut self, id: &str, generation: u64, code: &'static str) {
        let key = (generation, code);
        if self.p2p.warned.get(&key).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        self.p2p.warned.insert(key, Instant::now());
        crate::log::log(&format!("插件给插件：回 {id} warn {code}"));
        self.host.send_small(
            id,
            generation,
            &HostMsg::Warn {
                code: code.into(),
                view: None,
                name: None,
            },
        );
    }

    /// P7：每个带 `to` 的 `call`、`sub` 一行。
    fn log_call(&self, s: &Serve, code: &str) {
        crate::log::log(&format!(
            "{}：{} → {} {}/{} {}：{code} {} ms",
            if s.conn { "转交连接" } else { "插件给插件" },
            s.consumer,
            s.provider,
            s.cap,
            s.method,
            if s.sub { "sub" } else { "call" },
            s.t0.elapsed().as_millis()
        ));
    }
}

/// 给 `list` 用：这个插件给人看的能力名（P6 的确认框）。
pub fn cap_names(caps: &[String]) -> String {
    caps.iter().map(|c| cap_name(c)).collect::<Vec<_>>().join("、")
}

/// 启用确认框最后那两行：会用、会提供的能力，没有就不列（P6）。
///
/// `uses` 一项不漏，核心自己的能力（`host.` 开头的）也列：人点了启用，记成「同意过」的就是整份 `uses`，
/// 少列一项就是没告诉人就同意了。只给内置插件的那几项（`host.needs` 等）列出来也没给它，过不了 [`super::hostcaps::gate`]。
pub(super) fn caps_text(uses: &[String], provides: &[String]) -> String {
    let mut t = String::new();
    if !uses.is_empty() {
        t += &format!("\n会用：{}", cap_names(uses));
    }
    if !provides.is_empty() {
        t += &format!("\n会给别的插件提供：{}", cap_names(provides));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{coord, worktree};

    /// 确认框列出 `uses` 的每一项：核心的能力不能不声不响地同意掉，并且都有给人看的名字。
    #[test]
    fn confirm_lists_every_use() {
        let v = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(caps_text(&[], &[]), "");
        assert_eq!(caps_text(&v(&["host.worktree"]), &[]), "\n会用：新建和删除 git 工作区");
        assert_eq!(
            caps_text(&v(&["agent", "host.worktree"]), &v(&["x.y"])),
            "\n会用：跑 agent、新建和删除 git 工作区\n会给别的插件提供：x.y"
        );
        for cap in [super::super::CAP, crate::host::PROCS_CAP, worktree::CAP, coord::CAP_NEEDS, coord::CAP_COORD] {
            assert_ne!(cap_name(cap), cap, "{cap} 没有给人看的名字");
            assert!(caps_text(&v(&[cap]), &[]).contains(cap_name(cap)), "{cap}");
        }
        // 不认识的 host. 能力（写错的、以后才有的）照原样列出来，也不藏
        assert_eq!(caps_text(&v(&["host.later"]), &[]), "\n会用：host.later");
    }
}
