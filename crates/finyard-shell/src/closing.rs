//! 关之前问一声（W3）：一次关闭即一个「关的事务」，点分区的 ×、换插件、退出 finyard 共用。
//!
//! 流程：
//! 1. 开始：记下涉及的（分区、视图、插件、代次），对声明了 `close_check` 的视图发 `close_check`，500 毫秒截止；
//! 2. 结论：全部无需拦截则直接提交；有需要确认的则弹确认框；
//! 3. 重核：用户确认后先比对涉及分区快照是否变化，再对存活视图重问一次，全为 `null` 或 `state` 记号与弹窗时一致才提交，否则重来。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use finyard_core::log::log;

use crate::confirm::ConfirmSpec;
use crate::notice;

/// 等插件回答多久。
pub const WAIT: Duration = Duration::from_millis(500);
/// 退出确认框最多列几块。
const LIST_MAX: usize = 5;
/// 插件给的那一句最多几个字。
const TEXT_MAX: usize = 200;
const SILENT: &str = "插件没回话，关掉可能会结束里面在跑的程序。";
const UNKNOWN: &str = "查不出里面有没有程序在跑，关掉可能会结束它。";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// 点了分区的 ×
    Pane(u64),
    /// 把分区换成别的插件
    Swap(u64, String),
    /// 退出 finyard（窗口关闭按钮、⌘Q）
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Reply {
    Null,
    Text(String, Option<String>),
    Unknown,
}

/// 一个要问的视图。
#[derive(Clone, Debug)]
struct Ask {
    pane: u64,
    view: u64,
    id: String,
    generation: u64,
    req: u64,
    reply: Option<Reply>,
    /// 框上那次的回答（重核时比记号）
    shown: Option<Reply>,
}

/// 一个发给插件的 `close_check` 指令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseCheckReq {
    pub id: String,
    pub generation: u64,
    pub view: u64,
    pub req: u64,
}

#[derive(Clone, Debug)]
enum Phase {
    /// 在等回答。`recheck`：答了「关掉」以后的那一次
    Asking { until: Instant, recheck: bool },
    /// 确认框开着
    Dialog { key: i32 },
}

/// 一块分区上开着的：（视图、插件、代次）。
pub type Opened = Option<(u64, String, u64)>;

/// 一个进行中的关闭事务。
pub struct Closing {
    target: Target,
    snap: Vec<(u64, Opened)>,
    asks: Vec<Ask>,
    phase: Phase,
    /// 框上那份（关一块的画在分区里 `Some(pane)`，退出的画在窗口中间 `None`）
    pub cf: Option<(Option<u64>, ConfirmSpec)>,
}

/// 关闭事务状态机对外产出的动作，由壳层执行（发消息、设/停定时器、重绘框或执行关闭）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClosingAction {
    /// 无需动作。
    None,
    /// 直接执行关闭目标（事务已结束并清框）。
    Commit(Target),
    /// 发送一批 `close_check` 请求，并在 `wait` 后触发 `on_due`。
    SendChecks {
        checks: Vec<CloseCheckReq>,
        wait: Duration,
        clear_dialog: bool,
        trace_begin: Option<(Target, usize)>,
    },
    /// 定时早到，按剩余时长重新设置定时器。
    Rearm(Duration),
    /// 展示确认框（已停止定时器）。
    ShowDialog { pane: Option<u64>, spec: ConfirmSpec },
    /// 取消或结束事务，停止定时器并撤掉确认框。
    Ended { cancelled: bool },
    /// 快照或状态已变，撤销当前事务并按同一目标重新发起。
    Restart(Target),
}

/// 关闭事务容器（含自增 `req` 计数）。
#[derive(Default)]
pub struct ClosingManager {
    closing: Option<Closing>,
    next_close: u64,
}

impl ClosingManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.closing.is_some()
    }

    /// 关一块的事务在这块分区上开着的确认框。
    pub fn pane_cf(&self, pane: u64) -> Option<&ConfirmSpec> {
        self.closing
            .as_ref()
            .and_then(|cl| cl.cf.as_ref())
            .filter(|(at, _)| *at == Some(pane))
            .map(|(_, d)| d)
    }

    /// 当前关一块的确认框及其所在分区编号。
    pub fn pane_cf_entry(&self) -> Option<(u64, &ConfirmSpec)> {
        self.closing.as_ref().and_then(|cl| cl.cf.as_ref()).and_then(|(at, d)| (*at).map(|p| (p, d)))
    }

    /// 退出事务在窗口中间开着的确认框。
    pub fn quit_cf(&self) -> Option<&ConfirmSpec> {
        self.closing
            .as_ref()
            .and_then(|cl| cl.cf.as_ref())
            .filter(|(at, _)| at.is_none())
            .map(|(_, d)| d)
    }

    /// 强制清空当前事务。
    pub fn clear(&mut self) {
        self.closing = None;
    }

    /// 发起一次关闭事务。
    ///
    /// - `snap`: 涉及分区的 `(pane, Option<(view, plugin_id, generation)>)` 快照；
    /// - `should_ask`: 判断该 `(plugin_id, generation)` 是否活着且声明了 `close_check`。
    pub fn begin<F>(&mut self, target: Target, snap: Vec<(u64, Opened)>, now: Instant, mut should_ask: F) -> ClosingAction
    where
        F: FnMut(&str, u64) -> bool,
    {
        if let Some(cur) = self.closing.as_ref() {
            if target == Target::Quit && cur.target != Target::Quit {
                log("关的事务开着时要退出：并成一个退出的");
                self.closing = None;
            } else {
                log(&format!("关的事务开着，{target:?} 并进去"));
                return ClosingAction::None;
            }
        }
        let mut asks = Vec::new();
        let mut checks = Vec::new();
        for (pane, opened) in &snap {
            let Some((view, id, generation)) = opened else { continue };
            if !should_ask(id, *generation) {
                continue;
            }
            self.next_close += 1;
            let req = self.next_close;
            asks.push(Ask {
                pane: *pane,
                view: *view,
                id: id.clone(),
                generation: *generation,
                req,
                reply: None,
                shown: None,
            });
            checks.push(CloseCheckReq {
                id: id.clone(),
                generation: *generation,
                view: *view,
                req,
            });
        }
        if asks.is_empty() {
            return ClosingAction::Commit(target);
        }
        let count = asks.len();
        self.closing = Some(Closing {
            target: target.clone(),
            snap,
            asks,
            phase: Phase::Asking {
                until: now + WAIT,
                recheck: false,
            },
            cf: None,
        });
        ClosingAction::SendChecks {
            checks,
            wait: WAIT,
            clear_dialog: true,
            trace_begin: Some((target, count)),
        }
    }

    /// 收到插件回复的 `close_guard`。若所有请求已收齐则立刻进入结算。
    #[allow(clippy::too_many_arguments)]
    pub fn on_guard<F1, F2, F3>(
        &mut self,
        id: &str,
        generation: u64,
        view: u64,
        req: u64,
        text: Option<String>,
        state: Option<String>,
        unknown: bool,
        gens: &HashMap<String, u64>,
        names: &HashMap<String, String>,
        snap_now: F1,
        alloc_confirm_key: F2,
        on_trace_ask: F3,
    ) -> ClosingAction
    where
        F1: FnOnce(&[u64]) -> Vec<(u64, Opened)>,
        F2: FnOnce() -> i32,
        F3: FnOnce(i32, bool, usize),
    {
        let Some(cl) = self.closing.as_mut() else {
            return ClosingAction::None;
        };
        if !matches!(cl.phase, Phase::Asking { .. }) {
            return ClosingAction::None;
        }
        let Some(a) = cl
            .asks
            .iter_mut()
            .find(|a| a.view == view && a.id == id && a.generation == generation && a.req == req)
        else {
            log(&format!("{id} 视图 {view}：close_guard req={req} 对不上，丢掉"));
            return ClosingAction::None;
        };
        let state = state.filter(|s| s.len() <= 64);
        a.reply = Some(match (unknown, text) {
            (true, _) => Reply::Unknown,
            (false, None) => Reply::Null,
            (false, Some(t)) => Reply::Text(notice::clip(&t, TEXT_MAX), state),
        });
        if cl.asks.iter().all(|a| a.reply.is_some()) {
            self.conclude(gens, names, snap_now, alloc_confirm_key, on_trace_ask)
        } else {
            ClosingAction::None
        }
    }

    /// 500 毫秒超时定时器触发。
    pub fn on_due<F1, F2, F3>(
        &mut self,
        now: Instant,
        gens: &HashMap<String, u64>,
        names: &HashMap<String, String>,
        snap_now: F1,
        alloc_confirm_key: F2,
        on_trace_ask: F3,
    ) -> ClosingAction
    where
        F1: FnOnce(&[u64]) -> Vec<(u64, Opened)>,
        F2: FnOnce() -> i32,
        F3: FnOnce(i32, bool, usize),
    {
        let Some(cl) = self.closing.as_ref() else {
            return ClosingAction::None;
        };
        match cl.phase {
            Phase::Asking { until, .. } if now + Duration::from_millis(2) >= until => self.conclude(gens, names, snap_now, alloc_confirm_key, on_trace_ask),
            // 早到了一点：只等剩下的（再等整整 500 毫秒的话，晚到的回答会抢在截止前面）
            Phase::Asking { until, .. } => ClosingAction::Rearm(until.saturating_duration_since(now) + Duration::from_millis(1)),
            Phase::Dialog { .. } => ClosingAction::None,
        }
    }

    /// 用户回答确认框。若不是当前关闭事务的框则返回 `None`。
    pub fn on_answer<F>(&mut self, key: i32, button: i32, now: Instant, gens: &HashMap<String, u64>, snap_now: F) -> Option<ClosingAction>
    where
        F: FnOnce(&[u64]) -> Vec<(u64, Opened)>,
    {
        let cl = self.closing.as_mut()?;
        if !matches!(cl.phase, Phase::Dialog { key: k } if k == key) {
            return None;
        }
        cl.cf = None;
        if button != 0 {
            log("关的事务：答了取消");
            self.closing = None;
            return Some(ClosingAction::Ended { cancelled: true });
        }
        // 提交前重核：涉及的变了，整个重来
        let panes: Vec<u64> = cl.snap.iter().map(|s| s.0).collect();
        if snap_now(&panes) != cl.snap {
            let t = cl.target.clone();
            log("关的事务：答了以后涉及的分区变了，重来一遍");
            self.closing = None;
            return Some(ClosingAction::Restart(t));
        }
        // 人看过框的：对还活着的再问一次
        cl.asks.retain(|a| gens.get(&a.id) == Some(&a.generation));
        if cl.asks.is_empty() {
            let t = cl.target.clone();
            self.closing = None;
            return Some(ClosingAction::Commit(t));
        }
        let mut checks = Vec::with_capacity(cl.asks.len());
        for a in cl.asks.iter_mut() {
            self.next_close += 1;
            a.req = self.next_close;
            a.reply = None;
            checks.push(CloseCheckReq {
                id: a.id.clone(),
                generation: a.generation,
                view: a.view,
                req: a.req,
            });
        }
        cl.phase = Phase::Asking {
            until: now + WAIT,
            recheck: true,
        };
        Some(ClosingAction::SendChecks {
            checks,
            wait: WAIT,
            clear_dialog: true,
            trace_begin: None,
        })
    }

    fn conclude<F1, F2, F3>(
        &mut self,
        gens: &HashMap<String, u64>,
        names: &HashMap<String, String>,
        snap_now: F1,
        alloc_confirm_key: F2,
        on_trace_ask: F3,
    ) -> ClosingAction
    where
        F1: FnOnce(&[u64]) -> Vec<(u64, Opened)>,
        F2: FnOnce() -> i32,
        F3: FnOnce(i32, bool, usize),
    {
        let Some(cl) = self.closing.as_mut() else {
            return ClosingAction::None;
        };
        let Phase::Asking { recheck, .. } = cl.phase else {
            return ClosingAction::None;
        };
        let mut lines = Vec::new();
        let mut redo = false;
        for a in &cl.asks {
            if gens.get(&a.id) != Some(&a.generation) {
                continue;
            }
            match (&a.reply, recheck) {
                (Some(Reply::Null), _) => {}
                (Some(Reply::Text(t, st)), false) => lines.push((a.pane, a.id.clone(), t.clone(), st.clone())),
                (Some(Reply::Text(_, st)), true) => {
                    // 和框上那次一样才做：同一个视图里换了会话、换了前台，记号就变
                    if !matches!(&a.shown, Some(Reply::Text(_, s0)) if s0 == st && st.is_some()) {
                        redo = true;
                    }
                }
                (Some(Reply::Unknown), false) => lines.push((a.pane, a.id.clone(), UNKNOWN.into(), None)),
                (None, false) => lines.push((a.pane, a.id.clone(), SILENT.into(), None)),
                (Some(Reply::Unknown) | None, true) => redo = true,
            }
        }
        if recheck {
            let t = cl.target.clone();
            self.closing = None;
            if redo {
                log("关的事务：重核时里面变了，重来一遍");
                return ClosingAction::Restart(t);
            }
            return ClosingAction::Commit(t);
        }
        if lines.is_empty() {
            let t = cl.target.clone();
            let panes: Vec<u64> = cl.snap.iter().map(|s| s.0).collect();
            let changed = snap_now(&panes) != cl.snap;
            self.closing = None;
            if changed {
                return ClosingAction::Restart(t);
            }
            return ClosingAction::Commit(t);
        }
        for a in cl.asks.iter_mut() {
            a.shown = a.reply.take();
        }
        let key = alloc_confirm_key();
        let quit = cl.target == Target::Quit;
        let buttons = [if quit { "退出" } else { "关掉" }.to_string(), "取消".to_string()];
        let spec = if quit {
            let items: Vec<String> = lines
                .iter()
                .take(LIST_MAX)
                .map(|(_, id, t, _)| {
                    let name = names.get(id).cloned().unwrap_or_else(|| id.clone());
                    format!("{name}：{t}")
                })
                .collect();
            let mut text = items.join("\n");
            if lines.len() > LIST_MAX {
                text.push_str(&format!("\n还有 {} 块", lines.len() - LIST_MAX));
            }
            ConfirmSpec::build(key, "finyard", "退出 finyard？", &text, &buttons, Some(0), Some(1))
        } else {
            ConfirmSpec::build(key, "finyard", "关掉这一块？", &lines[0].2, &buttons, Some(0), Some(1))
        };
        let at = (!quit).then_some(lines[0].0);
        on_trace_ask(key, quit, lines.len());
        cl.cf = Some((at, spec.clone()));
        cl.phase = Phase::Dialog { key };
        ClosingAction::ShowDialog { pane: at, spec }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gens(items: &[(&str, u64)]) -> HashMap<String, u64> {
        items.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
    }

    fn names(items: &[(&str, &str)]) -> HashMap<String, String> {
        items.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    #[test]
    fn no_guard_commits_immediately() {
        let mut mgr = ClosingManager::new();
        let snap = vec![(0, Some((1, "p.a".into(), 1)))];
        let act = mgr.begin(Target::Pane(0), snap, Instant::now(), |_, _| false);
        assert_eq!(act, ClosingAction::Commit(Target::Pane(0)));
        assert!(!mgr.is_open());
    }

    #[test]
    fn guard_dialog_recheck_same_state_commits_and_changed_state_restarts() {
        let mut mgr = ClosingManager::new();
        let t0 = Instant::now();
        let snap = vec![(0, Some((10, "term".into(), 1)))];
        let act = mgr.begin(Target::Pane(0), snap.clone(), t0, |_, _| true);
        let req1 = match act {
            ClosingAction::SendChecks { checks, .. } => {
                assert_eq!(checks.len(), 1);
                checks[0].req
            }
            other => panic!("unexpected: {other:?}"),
        };

        let g = gens(&[("term", 1)]);
        let n = names(&[("term", "终端")]);
        let mut next_key = 100;
        let show = mgr.on_guard(
            "term",
            1,
            10,
            req1,
            Some("正在跑 vim".into()),
            Some("pid:42".into()),
            false,
            &g,
            &n,
            |_| snap.clone(),
            || {
                next_key += 1;
                next_key
            },
            |_, _, _| {},
        );
        let key = match show {
            ClosingAction::ShowDialog { pane, spec } => {
                assert_eq!(pane, Some(0));
                assert_eq!(spec.text, "正在跑 vim");
                spec.key
            }
            other => panic!("unexpected: {other:?}"),
        };
        assert!(mgr.pane_cf(0).is_some());

        // 点「关掉」进入 recheck
        let recheck = mgr.on_answer(key, 0, t0, &g, |_| snap.clone()).unwrap();
        let req2 = match recheck {
            ClosingAction::SendChecks { checks, .. } => checks[0].req,
            other => panic!("unexpected: {other:?}"),
        };

        // 相同 state 记号 → 提交
        let done = mgr.on_guard(
            "term",
            1,
            10,
            req2,
            Some("正在跑 vim".into()),
            Some("pid:42".into()),
            false,
            &g,
            &n,
            |_| snap.clone(),
            || 0,
            |_, _, _| {},
        );
        assert_eq!(done, ClosingAction::Commit(Target::Pane(0)));
        assert!(!mgr.is_open());

        // 再来一次：重核时 state 变了 → Restart
        let act2 = mgr.begin(Target::Pane(0), snap.clone(), t0, |_, _| true);
        let ClosingAction::SendChecks { checks, .. } = act2 else { panic!() };
        let show2 = mgr.on_guard(
            "term",
            1,
            10,
            checks[0].req,
            Some("在跑 A".into()),
            Some("s1".into()),
            false,
            &g,
            &n,
            |_| snap.clone(),
            || 200,
            |_, _, _| {},
        );
        let ClosingAction::ShowDialog { spec, .. } = show2 else { panic!() };
        let ClosingAction::SendChecks { checks: c2, .. } = mgr.on_answer(spec.key, 0, t0, &g, |_| snap.clone()).unwrap() else {
            panic!()
        };
        let restart = mgr.on_guard(
            "term",
            1,
            10,
            c2[0].req,
            Some("在跑 B".into()),
            Some("s2".into()),
            false,
            &g,
            &n,
            |_| snap.clone(),
            || 0,
            |_, _, _| {},
        );
        assert_eq!(restart, ClosingAction::Restart(Target::Pane(0)));
    }

    #[test]
    fn timeout_shows_silent_and_quit_overrides_pane_close() {
        let mut mgr = ClosingManager::new();
        let t0 = Instant::now();
        let snap0 = vec![(0, Some((1, "term".into(), 1)))];
        let _ = mgr.begin(Target::Pane(0), snap0.clone(), t0, |_, _| true);
        // 未到点返回 Rearm
        let early = mgr.on_due(
            t0 + Duration::from_millis(200),
            &gens(&[("term", 1)]),
            &names(&[]),
            |_| snap0.clone(),
            || 1,
            |_, _, _| {},
        );
        assert!(matches!(early, ClosingAction::Rearm(_)));
        // 到点弹 SILENT
        let due = mgr.on_due(t0 + WAIT, &gens(&[("term", 1)]), &names(&[]), |_| snap0.clone(), || 1, |_, _, _| {});
        match due {
            ClosingAction::ShowDialog { pane, spec } => {
                assert_eq!(pane, Some(0));
                assert_eq!(spec.text, SILENT);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 退出盖过关一块
        let snap_q = vec![(0, Some((1, "term".into(), 1))), (1, Some((2, "ssh".into(), 1)))];
        let merged = mgr.begin(Target::Quit, snap_q, t0, |_, _| true);
        match merged {
            ClosingAction::SendChecks { checks, .. } => assert_eq!(checks.len(), 2),
            other => panic!("unexpected: {other:?}"),
        }
    }
}
