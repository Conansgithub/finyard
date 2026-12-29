//! 插件调核心能力（不带 `to` 的 `call`）里 `host.plugins` 以外的几项：
//! `host.worktree`（git 工作区）、`host.needs`（待处理，人通道）、`host.coord`（协调，插件通道）。
//!
//! 这里只管两件事：按管道认调用方、过不过门（[`gate`]）；过了就转给 [`crate::worktree`] 或 [`crate::coord::Coord`]。
//! 各能力有哪些方法、每个方法做什么，都在那两处，不在这里。
use super::p2p::GenCaps;
use super::{R, Table, err};
use crate::coord::{self, Caller, Effect, Reply};
use crate::worktree;
use finyard_plugin::proto::{CallError, HostMsg, json_len, p2p};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 同时在跑的 `host.worktree` 调用最多几个（各插件加起来）。再来的回 `busy`。
const WORKTREE_JOBS: usize = 4;

#[derive(Default)]
pub(super) struct State {
    wt_jobs: Arc<AtomicUsize>,
}

/// 调用方的几样事实，全取自这一代起来时记下的那一份（[`GenCaps`]，用户插件的 `uses` 已经和人同意过的取了交集）：
/// 同一代里改清单（加上 `[ui]`、多写 `uses`）不算数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Facts {
    pub builtin: bool,
    pub ui: bool,
    pub provides: bool,
    pub uses_worktree: bool,
    pub uses_needs: bool,
    pub uses_coord: bool,
}

impl Facts {
    fn of(g: &GenCaps) -> Facts {
        let has = |cap: &str| g.uses.iter().any(|u| u == cap);
        Facts {
            builtin: g.builtin,
            ui: g.ui,
            provides: !g.provides.is_empty(),
            uses_worktree: has(worktree::CAP),
            uses_needs: has(coord::CAP_NEEDS),
            uses_coord: has(coord::CAP_COORD),
        }
    }

    /// 人通道的门：内置、有界面、不提供能力、清单写了 `uses = ["host.needs"]`。
    /// 提供方（跑外部代理的插件）不管清单怎么写都过不了。
    pub fn human(&self) -> bool {
        self.builtin && self.ui && !self.provides && self.uses_needs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    Worktree,
    Needs,
    Coord,
}

/// 这个调用方能不能用这项能力。不认识的能力回 `unknown_cap`，没权限回 `denied`。
pub(super) fn gate(cap: &str, f: Option<&Facts>) -> Result<Gate, CallError> {
    let (g, ok, who) = match cap {
        worktree::CAP => (
            Gate::Worktree,
            f.is_some_and(|f| f.uses_worktree),
            "清单里写了 uses = [\"host.worktree\"]、人同意过的插件",
        ),
        coord::CAP_NEEDS => (
            Gate::Needs,
            f.is_some_and(Facts::human),
            "内置、有界面、不提供能力并且声明了 uses = [\"host.needs\"] 的插件",
        ),
        coord::CAP_COORD => (
            Gate::Coord,
            f.is_some_and(|f| f.builtin && f.uses_coord),
            "内置并且声明了 uses = [\"host.coord\"] 的插件",
        ),
        _ => return Err(err("unknown_cap", format!("没有能力 {cap}"))),
    };
    if ok { Ok(g) } else { Err(err("denied", format!("只给{who}"))) }
}

impl Table {
    /// 提供方这一代要不要协调通道：内置，并且清单写了 `uses = ["host.coord"]`。
    pub(super) fn coord_wants(&self, generation: u64) -> bool {
        self.p2p.caps_of(generation).map(Facts::of).is_some_and(|f| f.builtin && f.uses_coord)
    }

    /// 不带 `to`、能力不是 `host.plugins` 的 `call`。
    pub(super) fn host_cap_call(&mut self, caller: String, generation: u64, id: u64, cap: &str, method: &str, args: &Value) {
        let facts = self.p2p.caps_of(generation).map(Facts::of);
        let g = match gate(cap, facts.as_ref()) {
            Ok(g) => g,
            Err(e) => return self.reply(&caller, generation, id, Err(e)),
        };
        let facts = facts.unwrap_or_default();
        let who = Caller {
            id: &caller,
            generation,
            human: facts.human(),
            provider: facts.provides,
        };
        let r = match g {
            Gate::Worktree => return self.worktree_call(caller, generation, id, method, args),
            Gate::Needs => self.coord.needs_call(&who, id, method, args),
            Gate::Coord => self.coord.coord_call(&who, id, method, args),
        };
        if let Reply::Now(r) = r {
            self.reply(&caller, generation, id, r);
        }
        self.coord_flush();
    }

    /// `host.worktree`：要等 `git`，另开线程做，做完经 [`R::Reply`] 回到插件表线程再回给插件。
    fn worktree_call(&mut self, caller: String, generation: u64, id: u64, method: &str, args: &Value) {
        if !worktree::METHODS.contains(&method) {
            return self.reply(&caller, generation, id, Err(err("unknown_method", format!("没有方法 {method}"))));
        }
        let jobs = self.caps.wt_jobs.clone();
        if jobs.fetch_add(1, Ordering::SeqCst) >= WORKTREE_JOBS {
            jobs.fetch_sub(1, Ordering::SeqCst);
            return self.reply(
                &caller,
                generation,
                id,
                Err(err("busy", format!("同时在跑的 host.worktree 已经 {WORKTREE_JOBS} 个"))),
            );
        }
        let (tx, method, args, c2, j2) = (self.tx.clone(), method.to_string(), args.clone(), caller.clone(), jobs.clone());
        let spawned = std::thread::Builder::new().name("finyard-worktree".into()).spawn(move || {
            let t0 = std::time::Instant::now();
            let result = worktree::call(&method, &args).map_err(|e| err(e.code, e.text)).and_then(|v| {
                // 回包和插件给插件的一样，最多 192 KiB
                if json_len(&v) > p2p::CONTENT_BYTES {
                    Err(err("too_large", "回包超过 192 KiB"))
                } else {
                    Ok(v)
                }
            });
            let code = result.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok");
            crate::log::log(&format!("host.worktree：{c2} {method}：{code} {} ms", t0.elapsed().as_millis()));
            j2.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(R::Reply {
                caller: c2,
                generation,
                id,
                result,
            });
        });
        if let Err(e) = spawned {
            jobs.fetch_sub(1, Ordering::SeqCst);
            self.reply(&caller, generation, id, Err(err("failed", format!("起不了线程：{e}"))));
        }
    }

    /// [`coord::Coord`] 要插件表替它做的事：晚回的回包、给插件的事件。每调完它的一个入口做一次。
    pub(super) fn coord_flush(&mut self) {
        for e in self.coord.take_effects() {
            match e {
                Effect::Reply { to, generation, id, result } => self.reply(&to, generation, id, result),
                Effect::Event {
                    to,
                    generation,
                    cap,
                    name,
                    data,
                } => self.host.send(
                    &to,
                    generation,
                    &HostMsg::Event {
                        cap: cap.into(),
                        sub: None,
                        name,
                        data,
                    },
                ),
            }
        }
        let now = self.coord.needs_count();
        if now != self.last_needs_count {
            self.last_needs_count = now;
            let _ = self.out.send(super::Event::NeedsCount(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UI: Facts = Facts {
        builtin: true,
        ui: true,
        provides: false,
        uses_worktree: false,
        uses_needs: true,
        uses_coord: true,
    };

    /// 几样事实全取自这一代起来时记下的那一份，有没有界面也是：不看之后重读的清单。
    #[test]
    fn facts_come_from_the_generation_snapshot() {
        let v = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let facts = |builtin: bool, ui: bool, provides: &[&str], uses: &[&str]| {
            Facts::of(&GenCaps {
                id: "a.b".into(),
                builtin,
                ui,
                provides: v(provides),
                uses: v(uses),
                shaken: true,
            })
        };
        assert_eq!(facts(true, true, &[], &[coord::CAP_NEEDS, coord::CAP_COORD]), UI);
        assert!(!facts(true, false, &[], &[coord::CAP_NEEDS]).human(), "没界面");
        assert!(!facts(false, true, &[], &[coord::CAP_NEEDS]).human(), "用户放进来的");
        let provider = facts(true, true, &["agent"], &[worktree::CAP, coord::CAP_NEEDS]);
        assert!(provider.provides && provider.uses_worktree && !provider.uses_coord && !provider.human());
    }

    fn code(cap: &str, f: Option<&Facts>) -> String {
        gate(cap, f).map_or_else(|e| e.code, |_| "ok".into())
    }

    /// 人通道（`host.needs`）：四个条件缺一个都不行。提供方清单里写了也没用。
    #[test]
    fn needs_gate_is_human_ui_only() {
        assert_eq!(gate(coord::CAP_NEEDS, Some(&UI)), Ok(Gate::Needs));
        for (what, f) in [
            ("用户放进来的", Facts { builtin: false, ..UI }),
            ("没有界面的", Facts { ui: false, ..UI }),
            ("提供方", Facts { provides: true, ..UI }),
            ("没写 uses 的", Facts { uses_needs: false, ..UI }),
            (
                "跑代理的提供方，清单硬写了 host.needs",
                Facts {
                    builtin: true,
                    ui: false,
                    provides: true,
                    uses_worktree: true,
                    uses_needs: true,
                    uses_coord: true,
                },
            ),
        ] {
            assert_eq!(code(coord::CAP_NEEDS, Some(&f)), "denied", "{what}");
            assert!(!f.human(), "{what}");
        }
        assert_eq!(code(coord::CAP_NEEDS, None), "denied");
    }

    #[test]
    fn coord_and_worktree_gates() {
        let provider = Facts {
            builtin: true,
            provides: true,
            uses_coord: true,
            uses_worktree: true,
            ..Facts::default()
        };
        assert_eq!(gate(coord::CAP_COORD, Some(&provider)), Ok(Gate::Coord));
        assert_eq!(gate(coord::CAP_COORD, Some(&UI)), Ok(Gate::Coord));
        assert_eq!(code(coord::CAP_COORD, Some(&Facts { builtin: false, ..provider })), "denied");
        assert_eq!(code(coord::CAP_COORD, Some(&Facts { uses_coord: false, ..provider })), "denied");
        // host.worktree：写了 uses（用户插件是人同意过的）就行
        assert_eq!(gate(worktree::CAP, Some(&provider)), Ok(Gate::Worktree));
        assert_eq!(gate(worktree::CAP, Some(&Facts { builtin: false, ..provider })), Ok(Gate::Worktree));
        assert_eq!(code(worktree::CAP, Some(&UI)), "denied");
        assert_eq!(code(worktree::CAP, None), "denied");
        for cap in ["host.nothing", "agent", "host.plugins.x", ""] {
            assert_eq!(code(cap, Some(&UI)), "unknown_cap", "{cap}");
        }
    }
}
