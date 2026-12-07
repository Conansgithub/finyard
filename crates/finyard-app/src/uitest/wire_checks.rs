//! 任务 12 的离屏检查：任务 7 的离屏测试窗口加上真的核心、真的插件进程（testkit）。
//! 都标了 `ignore`：要先编好 `finyard-watcher` 和 `testkit`，由 `scripts/wiring.sh` 一项一项跑。
//! 每一条都写成「承诺不成立时会失败」。每项收尾按标记查全系统进程列表，有残留算不过。
//!
//! 界面线程由测试自己转：每一轮把离屏时钟拨到真实时间、跑到点的定时器（取核心的消息就在定时器里）、
//! 窗口要画就画一帧。「两轮之间最长的间隔」量的就是这个循环；测试自己去找元件、读值的那几步不算在里面。
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value as J, json};
use slint::platform::software_renderer::Rgb565Pixel;

use super::plugui_checks::made;
use super::*;
use crate::layout::{Node, Saved};
use crate::{plugui, wire};
use finyard_core::plugins::{self, Action, Plugins};

pub(super) fn bin(name: &str) -> PathBuf {
    // 和检查程序同一种构建：检查程序在 target/<debug|release>/deps/ 里
    let dir = std::env::current_exe().unwrap().parent().and_then(|d| d.parent()).unwrap().to_path_buf();
    let p = dir.join(name);
    assert!(p.exists(), "没有 {}：先跑 scripts/wiring.sh（它会先编）", p.display());
    p
}

pub(super) fn testui(name: &str) -> PathBuf {
    repo().join("crates/finyard-plugins/testui").join(name)
}

pub(super) fn note(s: &str) {
    println!("NOTE {:.1} {s}", finyard_core::procinfo::mono_ms());
}

/// 全系统进程列表里带标记的：(进程号, 命令行)。查不了算失败。
pub(super) fn ps_tagged(tag: &str) -> Vec<(i32, String)> {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,command="]).output().expect("ps 起不来");
    assert!(out.status.success(), "ps 退出 {:?}，没法验证有没有残留", out.status.code());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(tag) && !l.contains("/bin/ps"))
        .filter_map(|l| {
            let l = l.trim();
            let (pid, cmd) = l.split_once(' ')?;
            Some((pid.parse().ok()?, cmd.to_string()))
        })
        .collect()
}

/// 应用了的一条：时刻、插件、视图、名字、值。
pub(super) type Applied = (Instant, String, u64, String, J);

/// 这个线程用过的 CPU 时间（macOS 的 `CLOCK_THREAD_CPUTIME_ID` 是 16）。只给量界面线程用。
fn thread_cpu() -> Duration {
    #[repr(C)]
    struct Ts {
        sec: i64,
        nsec: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clk: u32, tp: *mut Ts) -> i32;
    }
    let mut ts = Ts { sec: 0, nsec: 0 };
    // SAFETY: ts 是有效的输出位置，布局同 timespec。
    unsafe { clock_gettime(16, &mut ts) };
    Duration::new(ts.sec as u64, ts.nsec as u32)
}

/// 一次检查：临时的 FINYARD_HOME、离屏窗口、核心。
pub(super) struct Rig {
    pub(super) ui: Option<Ui>,
    pub(super) tag: String,
    pub(super) home: PathBuf,
    pub(super) t0: Instant,
    pub(super) last: Instant,
    /// 界面线程两轮之间最长的间隔
    pub(super) gap: Duration,
    /// 同上，但不算这一轮里编了界面文件的（调试构建编一次 50–120 毫秒）
    pub(super) gap_nc: Duration,
    pub(super) compiled_prev: bool,
    /// 一轮自己转的时间（定时器、应用插件消息、编界面文件、画）最长多久：界面线程真在干活的那一段
    pub(super) work: Duration,
    /// 两轮之间睡 4 毫秒，实际睡了最长多久：多出来的是这个线程没排上（机器忙）
    pub(super) slept: Duration,
    /// 最长的那一轮里这个线程真用了多少 CPU（线程 CPU 时间）：和 `work` 差不多是真在干活，差得多是干到一半被挤下去了
    pub(super) work_cpu: Duration,
    /// 最长的那个间隔：从上一轮开始到这一轮开始（量的就是这一段），和上一轮里线程用的 CPU（q5 第 3 条）
    pub(super) gap_win: (Instant, Instant),
    pub(super) gap_cpu: Duration,
    /// 上一轮里线程用的 CPU
    prev_cpu: Duration,
    /// 每一个超过 50 毫秒的间隔：从哪到哪、说明（作废只看跟这些重叠的底噪，q5 第 2 条）
    over: Vec<(Instant, Instant, String)>,
    /// 底噪，从这一套起来就开着（界面线程两轮之间的检查都带它判，`check_gap`）
    pub(super) noise: super::chat_checks::Noise,
    /// 测试钩子：下一轮里界面线程先睡这么久（造一段「我们自己慢」）
    pub(super) stall_next: Duration,
    pub(super) buf: Vec<Rgb565Pixel>,
    /// 应用了的设属性、换整张：(时刻, 插件, 视图, 名字, 值)
    pub(super) applied: Rc<std::cell::RefCell<Vec<Applied>>>,
    pub(super) builtin: bool,
    /// 内置插件里带不带对话插件和 Claude Code 插件（第 2 步工序 5 的检查）
    pub(super) with_chat: bool,
    /// 核心记不记 call 的次数（测试入口记，正式启动不记；任务 18 的 `w_call_counts_formal` 给 false）
    pub(super) count_calls: bool,
    /// 没有 layout.json 时照主程序的默认排法（E2：一块分区放插件管理）；不设就是一块空分区
    pub(super) real_default: bool,
    /// 缩放。检查用 1 倍；存图用 2 倍
    pub(super) scale: f32,
    /// 窗口的逻辑大小，默认 RW×RH
    pub(super) win: (f32, f32),
    /// 画了几帧
    pub(super) frames: u64,
    /// 上一次算进 frame_done 时 `FRAME_ASKS` 的值
    pub(super) asks: u64,
}

/// 离屏时钟的起点，整个测试进程一个。
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

pub(super) const RW: f32 = 1180.0;
pub(super) const RH: f32 = 712.0;

impl Rig {
    pub(super) fn new(name: &str) -> Rig {
        // scripts/wiring.sh 每次运行给一个独有的标记，查残留时只查这次的，不把同时在跑的另一次算进来（任务 21）
        let tag = match std::env::var("FINYARD_WIRING_RUN") {
            Ok(run) if !run.is_empty() => format!("fyw-{run}-{name}-{}", std::process::id()),
            _ => format!("fyw-{name}-{}", std::process::id()),
        };
        let home = std::env::temp_dir().canonicalize().unwrap().join(&tag);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("plugins")).unwrap();
        let applied: Rc<std::cell::RefCell<Vec<_>>> = Rc::default();
        let a2 = applied.clone();
        wire::ON_APPLY.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |id: &str, view: u64, name: &str, v: &J| {
                a2.borrow_mut().push((Instant::now(), id.to_string(), view, name.to_string(), v.clone()));
            }))
        });
        note(&format!("标记 {tag}"));
        Rig {
            ui: None,
            tag,
            home,
            // 离屏时钟只往前拨（`Ui::set_now`）：每一套的钟都从这个测试进程的同一个起点算，接着上一套往下走。
            // 从自己起来的那一刻算的话，后一套要等钟追上前一套走过的时间，定时器才动
            t0: *EPOCH.get_or_init(Instant::now),
            last: Instant::now(),
            gap: Duration::ZERO,
            gap_nc: Duration::ZERO,
            compiled_prev: false,
            work: Duration::ZERO,
            slept: Duration::ZERO,
            work_cpu: Duration::ZERO,
            gap_win: (Instant::now(), Instant::now()),
            gap_cpu: Duration::ZERO,
            prev_cpu: Duration::ZERO,
            over: vec![],
            noise: super::chat_checks::Noise::start(),
            stall_next: Duration::ZERO,
            buf: vec![],
            applied,
            builtin: false,
            with_chat: false,
            count_calls: true,
            real_default: false,
            scale: 1.0,
            win: (RW, RH),
            frames: 0,
            asks: crate::FRAME_ASKS.get(),
        }
    }

    /// 装一个插件：`plugins/<dir>/`，清单、testkit（硬链接）、界面文件。
    pub(super) fn install(&self, dir: &str, id: &str, args: &[&str], ui: &str) {
        self.install_min(dir, id, args, ui, (200, 120));
    }

    pub(super) fn install_min(&self, dir: &str, id: &str, args: &[&str], ui: &str, min: (u32, u32)) {
        let d = self.home.join("plugins").join(dir);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::create_dir_all(d.join("ui")).unwrap();
        let exe = d.join("bin/testkit");
        if std::fs::hard_link(bin("testkit"), &exe).is_err() {
            std::fs::copy(bin("testkit"), &exe).unwrap();
        }
        std::fs::copy(testui(ui), d.join("ui/main.slint")).unwrap();
        let mut a: Vec<String> = args.iter().map(|s| format!("{s:?}")).collect();
        a.push(format!("{:?}", self.tag));
        std::fs::write(
            d.join("plugin.toml"),
            format!(
                "id = \"{id}\"\nname = \"{dir}\"\nversion = \"0.1.0\"\nprotocol = 1\n\n[process]\nexec = \"bin/testkit\"\nargs = [{}]\n\n[ui]\nfile = \"ui/main.slint\"\nmin_width = {}\nmin_height = {}\n",
                a.join(", "),
                min.0,
                min.1
            ),
        )
        .unwrap();
    }

    /// 内置插件照 `scripts/stage.sh` 的摆法摆到 `<FINYARD_HOME>/builtin/`：仓库 `plugins/` 下的，可执行文件放进各自的 `bin/`。
    /// 平常只摆插件管理、示例插件（第 1 步的检查按这两个写的）；`with_chat` 时再摆对话插件和 Claude Code 插件。
    /// 路径里带着标记，查残留时找得到它们的进程。
    pub(super) fn builtin_dir(&self) -> PathBuf {
        let to = self.home.join("builtin");
        if !to.join("manager/bin/manager").exists() {
            // 主题（dark、light）没有可执行文件，照抄
            for dir in ["dark", "light"] {
                copy_tree(&repo().join("plugins").join(dir), &to.join(dir));
            }
            let mut list = vec![("manager", "manager"), ("example", "example")];
            if self.with_chat {
                list.extend([("chat", "finyard-chat"), ("claude", "finyard-claude")]);
            }
            for (dir, name) in list {
                copy_tree(&repo().join("plugins").join(dir), &to.join(dir));
                let exe = to.join(dir).join("bin").join(name);
                std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
                if std::fs::hard_link(bin(name), &exe).is_err() {
                    std::fs::copy(bin(name), &exe).unwrap();
                }
            }
        }
        to
    }

    /// 起界面和核心。排法从 `layout.json` 读（和主程序一样）；没有就一块空分区（`real_default` 时照主程序的默认排法）。
    pub(super) fn open(&mut self) {
        finyard_core::log::init(&self.home);
        // 和主程序一样：界面线程记日志只排队
        finyard_core::log::nowait_on_this_thread();
        let builtin = self.builtin.then(|| self.builtin_dir());
        let default = if self.real_default {
            crate::default_layout(builtin.as_deref())
        } else {
            Saved {
                window: (RW, RH),
                tree: Node::Leaf(0),
                focused: 0,
                panes: Default::default(),
            }
        };
        let mut saved = if self.home.join("layout.json").exists() || self.real_default {
            crate::load_layout(&self.home, default)
        } else {
            Saved {
                window: (RW, RH),
                tree: Node::Leaf(0),
                focused: 0,
                panes: Default::default(),
            }
        };
        saved.window = self.win;
        let (plugs, events) = Plugins::start(plugins::Config {
            root: self.home.clone(),
            watcher: bin("finyard-watcher"),
            builtin,
            ui_gate: true,
            count_calls: self.count_calls,
        })
        .expect("起核心");
        let t = plugs.theme().clone();
        let ui = Ui::open_at(self.home.clone(), t, saved, self.scale);
        crate::with_app(|a| a.attach_core(plugs, events));
        self.buf = vec![Rgb565Pixel(0); (self.win.0 * self.scale * self.win.1 * self.scale) as usize];
        self.ui = Some(ui);
        self.last = Instant::now();
    }

    pub(super) fn ui(&self) -> &Ui {
        self.ui.as_ref().unwrap()
    }

    pub(super) fn app<R>(&self, f: impl FnOnce(&mut crate::App) -> R) -> R {
        crate::with_app(f).expect("App 正借着")
    }

    /// 转一轮界面线程。
    pub(super) fn round(&mut self) {
        let now = Instant::now();
        let prev = self.last;
        let cpu = self.prev_cpu;
        self.take_gap(prev, now, cpu);
        if !self.compiled_prev {
            self.gap_nc = self.gap_nc.max(now - prev);
        }
        self.last = now;
        let cpu0 = thread_cpu();
        if !self.stall_next.is_zero() {
            std::thread::sleep(std::mem::take(&mut self.stall_next));
        }
        wire::COMPILED_IN_ROUND.set(false);
        let ui = self.ui.as_ref().unwrap();
        ui.set_now(self.t0.elapsed());
        slint::platform::update_timers_and_animations();
        let t_timers = now.elapsed();
        let frame = wire::frame_started();
        let buf = &mut self.buf;
        let stride = (self.win.0 * self.scale) as usize;
        // 藏起来的窗口系统不来要帧（真窗口上 winit 不交 RedrawRequested）：这里也不画
        let drawn = ui.ui.window().is_visible()
            && ui.window.draw_if_needed(|r| {
                r.render(buf, stride);
            });
        if drawn {
            self.frames += 1;
            // 真窗口上（macOS）只有经 `request_frame` 向 winit 要过的帧才走到 frame_done，Slint 自己的重画不经过它。
            // 这里照样：没要过的帧画了也不算，要等帧的地方忘了用 `request_frame` 就会在离屏检查里等不到 PRESENTED
            let asks = crate::FRAME_ASKS.get();
            if asks != self.asks {
                self.asks = asks;
                crate::with_app(|a| a.frame_done(frame));
            }
        }
        self.compiled_prev = wire::COMPILED_IN_ROUND.get();
        let all = now.elapsed();
        let cpu = thread_cpu().saturating_sub(cpu0);
        if all > self.work {
            self.work = all;
            self.work_cpu = cpu;
        }
        self.prev_cpu = cpu;
        if all > Duration::from_millis(30) {
            note(&format!(
                "SLOW_ROUND 定时器 {:.1} ms，画 {:.1} ms，这个线程用了 CPU {:.1} ms",
                t_timers.as_secs_f64() * 1e3,
                (all - t_timers).as_secs_f64() * 1e3,
                cpu.as_secs_f64() * 1e3
            ));
        }
    }

    /// 记一个间隔（`from..to`，界面线程这段时间没转回来；`cpu` 是这段时间里那一轮用的线程 CPU）。
    pub(super) fn take_gap(&mut self, from: Instant, to: Instant, cpu: Duration) {
        let g = to - from;
        if g > self.gap {
            self.gap = g;
            self.gap_win = (from, to);
            self.gap_cpu = cpu;
        }
        if g > Duration::from_millis(50) {
            let what = format!("两轮之间 {:.1} ms（那一轮线程 CPU {:.1} ms）", g.as_secs_f64() * 1e3, cpu.as_secs_f64() * 1e3);
            self.over.push((from, to, what));
        }
    }

    /// 超过 50 毫秒的间隔。
    pub(super) fn overs(&self) -> Vec<(Instant, Instant, String)> {
        self.over.clone()
    }

    /// 从这里重新量两轮之间最长多久（前面的不算）。
    pub(super) fn reset_gap(&mut self) {
        self.gap = Duration::ZERO;
        self.over.clear();
    }

    /// 转到 `cond` 成立，最多 `ms` 毫秒；到点失败。返回用了多久。
    pub(super) fn until(&mut self, what: &str, ms: u64, cond: impl FnMut(&mut Rig) -> bool) -> Duration {
        self.until_doing(what, ms, |_| {}, cond)
    }

    /// 同 [`until`](Self::until)，但每轮先在界面线程上做 `work`（比如调界面回调）。`work` 是真程序里也有的界面工作，
    /// 它的时间算进两轮之间的间隔（任务 23，C6）；只扣掉 `cond` 里测试自己找元件、读文件的时间。
    pub(super) fn until_doing(&mut self, what: &str, ms: u64, mut work: impl FnMut(&mut Rig), mut cond: impl FnMut(&mut Rig) -> bool) -> Duration {
        let start = Instant::now();
        self.resume();
        loop {
            self.round();
            work(self);
            // 看条件是测试自己在找元件、读文件，真程序里没有这一步：只把这段时间从两轮之间的间隔里扣掉，
            // 这一轮自己转的时间照算
            let c0 = Instant::now();
            if cond(self) {
                return start.elapsed();
            }
            self.last += c0.elapsed();
            assert!(
                start.elapsed() < Duration::from_millis(ms),
                "[{}] {ms} ms 内没等到：{what}\n{}",
                self.tag,
                self.status()
            );
            self.nap();
        }
    }

    /// 只转，不看条件。
    pub(super) fn spin(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        self.resume();
        while Instant::now() < end {
            self.round();
            self.nap();
        }
    }

    /// 测试自己去找元件、读值的步骤做完了：从这里重新计两轮之间的间隔。`until`、`spin` 一进来就调它，
    /// 所以两轮之间的间隔只量界面线程自己转的时候，不量测试在两次等待之间做的事。
    pub(super) fn resume(&mut self) {
        self.last = Instant::now();
    }

    pub(super) fn status(&self) -> String {
        crate::with_app(|a| {
            let mut s = String::new();
            if let Some(c) = &a.core {
                for r in c.recs.values() {
                    s += &format!("  {} {} gen={} pid={} {}\n", r["id"], r["state"], r["generation"], r["pid"], r["reason"]);
                }
            }
            for (p, id) in &a.panes {
                s += &format!("  分区 {p}：{id} ui={}\n", a.pane_ui(*p));
            }
            s
        })
        .unwrap_or_default()
    }

    pub(super) fn state(&self, id: &str) -> String {
        self.app(|a| a.core.as_ref().map(|c| c.state(id).to_string()).unwrap_or_default())
    }

    pub(super) fn rec(&self, id: &str) -> J {
        self.app(|a| a.core.as_ref().and_then(|c| c.rec(id).cloned()).unwrap_or(J::Null))
    }

    pub(super) fn generation(&self, id: &str) -> u64 {
        self.rec(id)["generation"].as_u64().unwrap_or(0)
    }

    /// 插件的进程号：核对过它在全系统进程列表里带着这次的标记，才拿去发信号。
    pub(super) fn pid(&self, id: &str) -> i32 {
        let pid = self.rec(id)["pid"].as_i64().unwrap_or_else(|| panic!("{id} 没有进程号")) as i32;
        let ps = ps_tagged(&self.tag);
        assert!(ps.iter().any(|(p, _)| *p == pid), "进程 {pid} 不带标记 {}，不碰它", self.tag);
        pid
    }

    pub(super) fn signal(&self, id: &str, sig: &str) -> i32 {
        let pid = self.pid(id);
        let st = Command::new("/bin/kill").args([sig, &pid.to_string()]).status().unwrap();
        assert!(st.success(), "kill {sig} {pid} 失败");
        note(&format!("给 {id}（{pid}）发 {sig}"));
        pid
    }

    pub(super) fn act(&mut self, a: Action, id: &str) {
        self.app(|app| app.core_act(a, id));
    }

    pub(super) fn pick(&mut self, pane: u64, id: &str) {
        self.app(|a| a.pick(pane, id)).unwrap();
    }

    /// 分区里的视图：打过 `VIEW_READY` 没有、`PRESENTED` 了没有。
    pub(super) fn ready_presented(&self, pane: u64) -> (bool, bool) {
        self.app(|a| {
            a.core
                .as_ref()
                .and_then(|c| c.open.get(&pane))
                .map_or((false, false), |o| (o.view_ready(), o.presented))
        })
    }

    /// 存一张图（不算检查，不进金样：图里有钟点）。
    pub(super) fn dump(&mut self, dir: &std::path::Path, name: &str) {
        self.spin(150);
        let p = dir.join(format!("{name}.png"));
        self.ui().shot().save(&p);
        note(&format!("DUMP {}", p.display()));
    }

    pub(super) fn view(&self, pane: u64) -> Option<(u64, String, u64)> {
        self.app(|a| a.core.as_ref().and_then(|c| c.open.get(&pane)).map(|o| (o.view, o.id.clone(), o.generation)))
    }

    pub(super) fn get(&self, pane: u64, name: &str) -> J {
        self.app(|a| a.get_prop(pane, name)).unwrap_or(J::Null)
    }

    /// 启用并放进分区，等它在跑、插件设的第一个值显示出来。
    pub(super) fn bring_up(&mut self, pane: u64, id: &str, first: &str) -> Duration {
        self.act(Action::Enable, id);
        self.pick(pane, id);
        self.until(&format!("{id} 在分区 {pane} 里显示出 {first}"), 5000, |r| {
            !r.get(pane, first).is_null() && r.get(pane, first) != json!("")
        })
    }

    pub(super) fn split(&mut self, pane: u64, lr: bool) -> u64 {
        let next = self.app(|a| a.next_pane);
        assert!(self.app(|a| a.split(pane, lr)));
        next
    }

    /// ticker 在某个视图上应用过的序号依次是不是连续的（不跳号、不倒退）。返回看了几个。
    pub(super) fn ticker_continuous(&self) -> usize {
        let a = self.applied.borrow();
        let mut by_view: BTreeMap<u64, Vec<i64>> = BTreeMap::new();
        for (_, id, view, name, v) in a.iter() {
            if id == "test.ticker" && name == "seq" {
                by_view.entry(*view).or_default().push(v.as_i64().unwrap_or(-1));
            }
        }
        let mut n = 0;
        for (view, seq) in by_view {
            for w in seq.windows(2) {
                assert!(
                    w[1] == w[0] + 1 || (w[0] == 0 && w[1] == 1) || w[1] == 0,
                    "ticker 视图 {view} 跳号：{} 之后是 {}",
                    w[0],
                    w[1]
                );
            }
            n += seq.len();
        }
        n
    }

    /// 两轮之间睡 4 毫秒（照真程序的 Rig 做法），记下实际睡了多久。
    pub(super) fn nap(&mut self) {
        let t = Instant::now();
        std::thread::sleep(Duration::from_millis(4));
        self.slept = self.slept.max(t.elapsed());
    }

    /// 界面线程两轮之间不超过 50 毫秒（C10）。带底噪判（`chat_checks::verdict`）：每一个超过 50 毫秒的间隔都跟底噪慢的时段重叠，
    /// 才作废（打 VOID，scripts/wiring.sh 重跑）；有一个那段时间底噪正常，就是不过，别的时段的底噪再慢也不算。50 毫秒不放宽。
    pub(super) fn check_gap(&self) {
        let nz = self.noise.report();
        let load = std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        note(&format!(
            "RESULT 界面线程两轮之间最长 {:.1} ms（上一轮线程 CPU {:.1} ms）；不算编界面文件的那几轮 {:.1} ms；一轮自己转最长 {:.1} ms（其中线程 CPU {:.1} ms），睡 4 ms 实际最长 {:.1} ms；\
             那段时间固定计算慢了 {:.1} 倍（基准 {:.2} ms）；底噪最长 {:.1} ms；负载 {load}",
            self.gap.as_secs_f64() * 1e3,
            self.gap_cpu.as_secs_f64() * 1e3,
            self.gap_nc.as_secs_f64() * 1e3,
            self.work.as_secs_f64() * 1e3,
            self.work_cpu.as_secs_f64() * 1e3,
            self.slept.as_secs_f64() * 1e3,
            nz.slowdown(self.gap_win.0, self.gap_win.1),
            nz.base(),
            nz.gap
        ));
        match super::chat_checks::verdict(&self.over, &nz) {
            super::chat_checks::Verdict::Pass => {}
            super::chat_checks::Verdict::Void(why) => note(&format!("RESULT VOID {why}，这一次作废")),
            super::chat_checks::Verdict::Fail(why) => panic!("界面线程两轮之间最长 {:?}，超过 50 ms：{why}", self.gap),
        }
    }

    pub(super) fn plugin_log(&self, id: &str) -> String {
        std::fs::read_to_string(self.home.join("logs/plugins").join(format!("{id}.log"))).unwrap_or_default()
    }

    pub(super) fn host_log(&self) -> String {
        finyard_core::log::flush(Duration::from_secs(5));
        std::fs::read_to_string(self.home.join("logs/host.log")).unwrap_or_default()
    }

    /// 正常退出：存排法，核心收掉全部插件（D5）。
    pub(super) fn quit(&mut self) {
        if self.ui.is_none() {
            return;
        }
        self.app(|a| a.save_now());
        assert!(self.app(|a| a.saver.flush(Duration::from_secs(5))), "5 秒内排法没存完");
        let core = self.app(|a| a.core.take());
        if let Some(mut c) = core {
            assert!(c.shutdown_blocking(Duration::from_secs(8)), "8 秒内核心没说插件都收完了");
        }
        self.ui = None;
        // 看门进程读到结尾就退：等它
        let t = Instant::now();
        while !ps_tagged(&self.tag).is_empty() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 收尾：退出、按标记查全系统有没有残留。
    pub(super) fn finish(mut self) {
        self.quit();
        let left = ps_tagged(&self.tag);
        assert!(left.is_empty(), "还有带标记的进程：{left:?}");
        note("RESULT 收尾：带标记的进程 0 个");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        wire::ON_APPLY.with(|f| f.borrow_mut().take());
        // 没走 finish（检查失败了）：照样让核心收掉插件，免得留下进程
        if let Some(Some(mut c)) = crate::with_app(|a| a.core.take()) {
            c.shutdown_blocking(Duration::from_secs(8));
        }
        self.ui = None;
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// 照抄一个目录（跳过各插件的 `bin/`：可执行文件不进仓库，另外摆）。
pub(super) fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let name = e.file_name();
        if p.is_dir() {
            if name != "bin" {
                copy_tree(&p, &to.join(&name));
            }
        } else {
            std::fs::copy(&p, to.join(&name)).unwrap();
        }
    }
}

/// 一个窗口里找输入框、按钮、列表行的那几步（任务 8 的工具）。
pub(super) fn ui_of(r: &Rig) -> &Ui {
    r.ui()
}

// ---------------- 检查 ----------------

/// 启用到界面出现：另一个分区放 ticker；启用 form 并放进分区，到实例建好、插件设的第一个属性显示出来 ≤ 1 秒；这期间 ticker 序号连续。
#[test]
#[ignore]
fn w_enable_to_ui() {
    let mut r = Rig::new("enable");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    r.until("ticker 跑到 5", 3000, |r| r.get(0, "seq").as_i64().unwrap_or(0) >= 5);
    let p1 = r.split(0, true);
    r.resume();
    let made0 = made();
    let t0 = Instant::now();
    r.act(Action::Enable, "test.form");
    r.pick(p1, "test.form");
    r.until("form 的界面实例建好、title 显示出来", 3000, |r| {
        let v = r.view(p1);
        v.is_some_and(|(view, _, _)| r.get(p1, "title") == json!(format!("v{view}")))
    });
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    note(&format!("RESULT 启用到界面出现 {ms:.1} ms（限 1000），实例 {} → {}", made0, made()));
    assert!(ms <= 1000.0, "启用到界面出现 {ms:.1} ms");
    r.spin(500);
    let n = r.ticker_continuous();
    note(&format!("RESULT ticker 应用了 {n} 个序号，连续"));
    r.check_gap();
    r.finish();
}

/// 属性、列表、回调走通；应用时才核对（换整张紧跟改第 0 行）。
#[test]
#[ignore]
fn w_types_lists_cb() {
    let mut r = Rig::new("types");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    let (view, _, _) = r.view(0).unwrap();
    // 插件设各种类型
    let inst = plugui::instance_of(0).unwrap();
    inst.invoke_global("Bridge", "types", &[]).unwrap();
    r.until("types 设的值都显示出来", 3000, |r| r.get(0, "title") == json!("类型"));
    let want = [
        ("count", json!(42)),
        ("ratio", json!(1.5)),
        ("flag", json!(true)),
        ("tint", json!("#0d6e66")),
        ("pair", json!({"a": 7, "b": "字"})),
        ("nums", json!([1, 2, 3])),
    ];
    for (k, v) in &want {
        assert_eq!(&r.get(0, k), v, "属性 {k} 读回来不对");
    }
    note("RESULT int、float、bool、string、color、结构、数组读回来都对");
    // 换整张（空）、换整张（3 行）、改第 0 行、改第 2 行：插件发出时列表是空的
    inst.invoke_global("Bridge", "lists", &[]).unwrap();
    r.until("lists 应用完", 3000, |r| {
        r.get(0, "rows").as_array().is_some_and(|a| a.len() == 3 && a[2]["i"] == 200)
    });
    assert_eq!(
        r.get(0, "rows"),
        json!([{"i": 100, "t": "z"}, {"i": 1, "t": "b"}, {"i": 200, "t": "y"}]),
        "换整张后改一行，模型不对"
    );
    assert!(!r.plugin_log("test.form").contains("code=range"), "改第 0 行被当成越界了：核对不是在应用时做的");
    note("RESULT 换整张紧跟改第 0 行、第 2 行：都生效，模型是 [100, 1, 200]，没有 range 的 warn");
    // R1：往后加两行、再加 2000 行（超了整条丢掉、回 warn range）、再加一行
    inst.invoke_global("Bridge", "append", &[]).unwrap();
    r.until("append 应用完", 3000, |r| r.get(0, "rows").as_array().is_some_and(|a| a.len() == 6));
    let rows = r.get(0, "rows");
    let is: Vec<i64> = rows.as_array().unwrap().iter().map(|x| x["i"].as_i64().unwrap()).collect();
    assert_eq!(is, [100, 1, 200, 300, 301, 302], "往后加以后的模型不对");
    r.until("超了的那条回 warn range", 3000, |r| r.plugin_log("test.form").contains("code=range"));
    note("RESULT 列表往后加：加两行、超 2000 行的整条丢掉并回 warn range、再加一行，模型是 [100, 1, 200, 300, 301, 302]");
    // 点按钮：插件收到 cb 恰好一次，带对的视图编号
    let b = ui_of(&r).in_inst(0, "点我");
    let rc = Ui::rect(&b);
    r.resume();
    ui_of(&r).click(rc.cx(), rc.cy());
    r.until("插件收到点击", 3000, |r| r.get(0, "got") != json!(""));
    r.spin(500);
    assert_eq!(
        r.get(0, "got"),
        json!(format!("view={view} n=1")),
        "点一下插件收到的不是恰好一次、或视图编号不对"
    );
    note(&format!("RESULT 点按钮：插件收到 cb 1 次，视图 {view}"));
    r.check_gap();
    r.finish();
}

/// 同一个插件两个分区不串（F3 第一行）。
#[test]
#[ignore]
fn w_two_views() {
    let mut r = Rig::new("two");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    let p1 = r.split(0, true);
    r.pick(p1, "test.form");
    r.until("第二块显示出来", 3000, |r| {
        r.view(p1).is_some_and(|(v, _, _)| r.get(p1, "title") == json!(format!("v{v}")))
    });
    let (v0, v1) = (r.view(0).unwrap().0, r.view(p1).unwrap().0);
    assert_ne!(v0, v1);
    r.spin(200);
    let u = ui_of(&r);
    u.type_into(0, "左边");
    u.scroll_to(0, 500);
    u.type_into(p1, "right");
    u.scroll_to(p1, 200);
    r.resume();
    r.until("两块的 echo 都回来", 3000, |r| {
        r.get(0, "echo") == json!(format!("{v0}:左边")) && r.get(p1, "echo") == json!(format!("{v1}:right"))
    });
    let u = ui_of(&r);
    assert_eq!(u.field(0), "左边");
    assert_eq!(u.field(p1), "right");
    let (r0, r1) = (u.rows(0), u.rows(p1));
    assert!(r0.contains(&500) && !r0.contains(&200), "第一块造出的行：{r0:?}");
    assert!(r1.contains(&200) && !r1.contains(&500), "第二块造出的行：{r1:?}");
    note(&format!(
        "RESULT 第一块 视图 {v0} 字「左边」行 {:?}…；第二块 视图 {v1} 字「right」行 {:?}…",
        &r0[..3.min(r0.len())],
        &r1[..3.min(r1.len())]
    ));
    let before = made();
    assert!(r.app(|a| a.close(0)));
    r.spin(300);
    let u = ui_of(&r);
    u.type_into(p1, "!");
    r.resume();
    r.until("关第一块后第二块还能用", 3000, |r| {
        r.get(p1, "echo") == json!(format!("{v1}:right!"))
    });
    assert_eq!(made(), before, "关第一块后第二块的实例重造了");
    assert_eq!(ui_of(&r).field(p1), "right!");
    note(&format!("RESULT 关第一块后：INSTANCE_NEW {before} → {}，第二块继续能用", made()));
    r.check_gap();
    r.finish();
}

/// 这个测试进程自己的 footprint（F1：`ri_phys_footprint`）。查不到算检查失败。
fn self_footprint() -> u64 {
    finyard_core::procinfo::footprint(std::process::id() as i32).expect("量不到自己的 footprint")
}

/// 任务 18（审查 2-2）：正式启动（核心不记 call 的次数）下，插件连发 1 万个方法名各不相同、约 8 KiB 的 `call`：
/// 都回了，主程序内存涨不超过 1 MB；计数表是空的。
/// 任务 23（C2）：用户来源的 `methods` 没有权限，它的 call 走不到计数那一步。所以另带内置插件：
/// 有权限的插件管理（内置来源）调认识的方法（`list`、`watch` 等，它的列表列出来就是调过了），正式启动下计数表照样要是空的。
#[test]
#[ignore]
fn w_call_counts_formal() {
    let mut r = Rig::new("wcalls");
    r.count_calls = false;
    r.builtin = true;
    r.real_default = true;
    r.install("meth", "test.meth", &["methods"], "form.slint");
    r.open();
    r.until("插件管理在跑、列表列出来了", 8000, |r| {
        r.state(super::manager_checks::MGR) == "running" && super::manager_checks::row(r, 0, "插件管理").is_some()
    });
    r.act(Action::Enable, "test.meth");
    r.until("methods 在跑", 5000, |r| r.state("test.meth") == "running");
    r.spin(2000);
    let before = self_footprint();
    r.until("1 万个 call 都发完", 60_000, |r| r.plugin_log("test.meth").contains("METHODS_DONE"));
    r.spin(2000);
    let after = self_footprint();
    let log = r.plugin_log("test.meth");
    let done = log.lines().find(|l| l.contains("METHODS_DONE")).unwrap_or("").to_string();
    let counts = r.app(|a| a.core.as_ref().unwrap().plugs.call_counts());
    let grew = after as i64 - before as i64;
    note(&format!(
        "RESULT 正式启动下 1 万个不同方法名的 call：{done}；footprint {before} → {after} 字节，涨了 {grew} 字节（{:.2} MB，限 1 MB）；计数表 {} 项；状态 {}",
        grew as f64 / 1048576.0,
        counts.len(),
        r.state("test.meth")
    ));
    assert!(done.ends_with(" 10000"), "不是每个 call 都回了：{done}");
    assert_eq!(r.state("test.meth"), "running", "这一代被结束了");
    assert!(counts.is_empty(), "正式启动下记了 call：{counts:?}");
    assert!(grew <= 1 << 20, "主程序内存涨了 {grew} 字节");
    r.check_gap();
    r.finish();
}

/// 任务 18（审查 4-4）：插件连发 1 万个不同的错名字：限频的表不超过 256 项；日志里那一行的名字不超过 64 字节；
/// 表满以后合成一条「还有很多」；停用再启用以后表是空的。
#[test]
#[ignore]
fn w_warn_table() {
    let mut r = Rig::new("wwarn");
    r.install("bn", "test.bn", &["badnames"], "form.slint");
    r.open();
    r.act(Action::Enable, "test.bn");
    r.pick(0, "test.bn");
    r.until("视图开着", 5000, |r| r.state("test.bn") == "running" && r.app(|a| a.pane_ui(0)) == 1);
    r.until("1 万条都发完", 60_000, |r| r.plugin_log("test.bn").contains("BADNAMES_DONE"));
    r.spin(1000);
    let table = |r: &Rig| r.app(|a| a.core.as_ref().unwrap().warned.get("test.bn").map_or(0, |w| w.names.len()));
    let n = table(&r);
    let log = r.host_log();
    let names: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("test.bn") && l.contains("丢掉一条 "))
        .filter_map(|l| l.split_once("丢掉一条 ").map(|x| x.1))
        .filter_map(|x| x.split_once('：').map(|y| y.0))
        .collect();
    let longest = names.iter().map(|n| n.len()).max().unwrap_or(0);
    let many = log.lines().filter(|l| l.contains("test.bn") && l.contains("还有很多")).count();
    note(&format!(
        "RESULT 1 万个不同的错名字：限频的表 {n} 项（限 {}）；日志里丢掉的 {} 行，名字最长 {longest} 字节（限 {}）；「还有很多」{many} 行；状态 {}",
        wire::WARN_NAMES,
        names.len(),
        wire::WARN_NAME_BYTES,
        r.state("test.bn")
    ));
    assert!(n <= wire::WARN_NAMES, "表有 {n} 项");
    assert!(names.len() >= 1000, "日志里只找到 {} 行", names.len());
    assert!(longest <= wire::WARN_NAME_BYTES, "日志里的名字有 {longest} 字节");
    assert!(many >= 1, "表满以后没合成「还有很多」");
    assert_eq!(r.state("test.bn"), "running", "这一代被结束了");
    r.act(Action::Disable, "test.bn");
    r.until("已停", 5000, |r| r.state("test.bn") == "stopped");
    let after_stop = table(&r);
    r.act(Action::Enable, "test.bn");
    r.until("又在跑、视图开着", 5000, |r| {
        r.state("test.bn") == "running" && r.app(|a| a.pane_ui(0)) == 1
    });
    r.spin(1000);
    let after = table(&r);
    note(&format!("RESULT 停用以后表 {after_stop} 项；再启用以后 {after} 项"));
    assert_eq!((after_stop, after), (0, 0), "停用再启用以后表不是空的");
    r.check_gap();
    r.finish();
}

/// 坏消息（F3 第二行里界面这一半）：每种都有日志和 warn，坏消息不改任何东西，这一代没结束，正确的照常应用。
#[test]
#[ignore]
fn w_badmsg() {
    let mut r = Rig::new("badmsg");
    r.install("bad", "test.bad", &["badmsg", "ui"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    let p1 = r.split(0, true);
    r.act(Action::Enable, "test.bad");
    r.pick(p1, "test.bad");
    r.until("正确的那条应用了", 5000, |r| r.get(p1, "ok") == json!("好"));
    let g = r.generation("test.bad");
    r.spin(1500);
    assert_eq!(r.state("test.bad"), "running");
    assert_eq!(r.generation("test.bad"), g, "这一代被结束了");
    assert_eq!(r.get(p1, "count"), json!(0), "类型不对的 count 改了值");
    assert_eq!(r.get(p1, "pair"), json!({"a": 0, "b": ""}), "少字段的结构改了值");
    assert_eq!(r.get(p1, "rows"), json!([]), "越界的行改了列表");
    assert_eq!(r.get(p1, "nums"), json!([]), "2001 行的列表被应用了");
    assert_eq!(r.get(p1, "flood"), json!(""), "让视图超 4 MiB 的那条被应用了");
    let big_ok = r.get(p1, "stale").as_str().map_or(0, str::len);
    assert_eq!(big_ok, 900 * 1024, "合法的大属性没应用");
    let plog = r.plugin_log("test.bad");
    let hlog = r.host_log();
    for (name, code) in [
        ("count", "type"),
        ("pair", "type"),
        ("nope", "type"),
        ("rows", "range"),
        ("nums", "range"),
        ("flood", "range"),
    ] {
        assert!(
            plog.contains(&format!("code={code} view=Some(")) && plog.contains(&format!("name=Some(\"{name}\")")),
            "插件没收到 {name} 的 warn {code}"
        );
        assert!(hlog.contains(&format!("丢掉一条 {name}：")), "host.log 里没有丢掉 {name} 的记录");
    }
    note("RESULT 类型不对 3 种、越界的行、2001 行、视图超 4 MiB：都有日志和 warn，都没改值；这一代没结束；正确的那条应用了");
    assert!(r.ticker_continuous() > 0);
    r.check_gap();
    r.finish();
}

/// 界面文件写错（F3 第三行）：只有它那块显示错误，进程没起；别的分区的字还在；修好后点「重新加载」能用。
#[test]
#[ignore]
fn w_badui() {
    let mut r = Rig::new("badui");
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("badui", "test.badui", &["form"], "badui.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    r.spin(200);
    ui_of(&r).type_into(0, "还在");
    let before = made();
    let p1 = r.split(0, true);
    r.resume();
    r.act(Action::Enable, "test.badui");
    r.pick(p1, "test.badui");
    r.until("badui 显示界面文件有错", 3000, |r| r.app(|a| a.pane_ui(p1)) == 2);
    r.spin(1000);
    assert_eq!(r.state("test.badui"), "error");
    assert!(r.rec("test.badui")["pid"].is_null(), "badui 有进程号");
    assert!(ps_tagged(&r.tag).iter().all(|(_, c)| !c.contains("plugins/badui/")), "badui 的进程起来了");
    let note_text = ui_of(&r).chrome(p1).note.to_string();
    assert!(note_text.contains("ui/main.slint:"), "错误说明里没有文件和行列：{note_text}");
    assert_eq!(ui_of(&r).chrome(0).ui, 1, "别的分区受了影响");
    assert_eq!(ui_of(&r).field(0), "还在");
    assert_eq!(made(), before);
    note(&format!(
        "RESULT 只有 badui 那块显示错误（{} 条），没有它的进程；form 的字还在，实例没重造",
        note_text.lines().count()
    ));
    // 修好，点「重新加载」
    std::fs::copy(testui("form.slint"), r.home.join("plugins/badui/ui/main.slint")).unwrap();
    let u = ui_of(&r);
    let btn = u.all("重新加载").into_iter().find(|e| u.in_pane(p1, e, false)).expect("没有重新加载按钮");
    let b = Ui::rect(&btn);
    r.resume();
    ui_of(&r).click(b.cx(), b.cy());
    r.until("修好后 badui 在跑、界面出来", 5000, |r| {
        r.view(p1).is_some_and(|(v, _, _)| r.get(p1, "title") == json!(format!("v{v}")))
    });
    assert_eq!(ui_of(&r).field(0), "还在");
    note(&format!("RESULT 修好后点重新加载：badui 在跑、界面出来；INSTANCE_NEW {before} → {}", made()));
    assert_eq!(made(), before + 1, "重新加载以后别的分区也重造了");
    r.check_gap();
    r.finish();
}

/// 杀掉插件，界面回来：kill -9 一个开着两个视图的插件，3 秒内新一代握手完、两个视图都收到新编号的 view_open、实例重建、值又显示出来；旧视图编号的消息一条都没被应用。
#[test]
#[ignore]
fn w_kill() {
    let mut r = Rig::new("kill");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    let p1 = r.split(0, true);
    r.pick(p1, "test.form");
    r.until("两块都显示出来", 3000, |r| {
        r.view(p1).is_some_and(|(v, _, _)| r.get(p1, "title") == json!(format!("v{v}")))
    });
    let old: Vec<u64> = vec![r.view(0).unwrap().0, r.view(p1).unwrap().0];
    let g = r.generation("test.form");
    let before = made();
    r.resume();
    r.signal("test.form", "-9");
    let mut gone: Option<Instant> = None;
    let ms = r.until("新一代两个视图都到位", 3000, |r| {
        if gone.is_none() && r.app(|a| a.core.as_ref().is_some_and(|c| c.gens.get("test.form") != Some(&g))) {
            gone = Some(Instant::now());
        }
        let ok = |p| {
            r.view(p)
                .is_some_and(|(v, _, ng)| ng > g && !old.contains(&v) && r.get(p, "title") == json!(format!("v{v}")))
                && r.app(|a| a.core.as_ref().is_some_and(|c| c.open[&p].presented))
        };
        ok(0) && ok(p1)
    });
    note(&format!(
        "RESULT kill -9 到两个视图新编号 {:?} 都显示出值并画出来 {:.1} ms（限 3000），INSTANCE_NEW {before} → {}",
        [r.view(0).unwrap().0, r.view(p1).unwrap().0],
        ms.as_secs_f64() * 1e3,
        made()
    ));
    assert_eq!(made(), before + 2, "界面实例没整个重建");
    // 到位以后核心没有因为「3 秒内没恢复」把它标出错
    r.spin(3500);
    assert_eq!(r.state("test.form"), "running", "{}", r.status());
    // 界面这边看到旧一代没了以后，旧视图编号的消息一条都不许再应用
    let gone = gone.expect("没看到旧一代结束");
    let stale = r.applied.borrow().iter().filter(|(t, _, v, _, _)| *t >= gone && old.contains(v)).count();
    assert_eq!(stale, 0, "旧视图编号的消息被应用了 {stale} 条");
    note("RESULT 旧视图编号的消息应用了 0 条；到位 3.5 秒后还是在跑");
    r.check_gap();
    r.finish();
}

/// 插件卡住：SIGSTOP 5 秒内盖上「没响应」，另一个分区的 ticker 连续，「重启」点得动；SIGCONT 遮罩撤掉、字还在。
#[test]
#[ignore]
fn w_hang() {
    let mut r = Rig::new("hang");
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    r.spin(200);
    ui_of(&r).type_into(p1, "等一下");
    let (before, g) = (made(), r.generation("test.form"));
    r.resume();
    r.signal("test.form", "-STOP");
    let ms = r.until("盖上没响应", 5000, |r| r.app(|a| a.pane_ui(p1)) == 5);
    note(&format!("RESULT SIGSTOP 到盖上没响应 {:.1} ms（限 5000）", ms.as_secs_f64() * 1e3));
    // 遮罩上的「重启」在、能点（真点放到后面，先看 SIGCONT）
    let u = ui_of(&r);
    let btn = u.all("重启").into_iter().find(|e| u.in_pane(p1, e, false)).expect("遮罩上没有重启按钮");
    let _ = btn;
    // 没响应期间界面文件自己触发的回调：丢掉，每秒汇总一条进这个插件的日志（C7）
    let dropped0 = plugui::CB_DROPPED.get();
    let inst = plugui::instance_of(p1).unwrap();
    for _ in 0..3 {
        inst.invoke_global("Bridge", "clicked", &[]).unwrap();
    }
    assert_eq!(plugui::CB_DROPPED.get() - dropped0, 3, "没响应期间的回调没被丢掉");
    r.until("丢掉的回调汇总进插件日志", 2500, |r| {
        r.plugin_log("test.form").contains("没响应时的回调 3")
    });
    let line = r
        .plugin_log("test.form")
        .lines()
        .find(|l| l.contains("没响应时的回调"))
        .unwrap_or("")
        .to_string();
    note(&format!(
        "RESULT 没响应期间触发 3 次回调：丢掉 3 次，插件日志里「{}」",
        line.split("] ").last().unwrap_or("")
    ));
    r.resume();
    r.signal("test.form", "-CONT");
    let ms = r.until("遮罩撤掉", 3000, |r| r.app(|a| a.pane_ui(p1)) == 1);
    assert_eq!(ui_of(&r).field(p1), "等一下");
    r.spin(300);
    assert_eq!(r.get(p1, "got"), json!(""), "没响应期间丢掉的回调还是到了插件");
    assert_eq!(made(), before, "SIGCONT 后实例重建了");
    assert_eq!(r.generation("test.form"), g);
    note(&format!(
        "RESULT SIGCONT 到遮罩撤掉 {:.1} ms；字还在，同一代 {g}，实例没重建",
        ms.as_secs_f64() * 1e3
    ));
    // 再停住，点「重启」
    r.resume();
    r.signal("test.form", "-STOP");
    r.until("又盖上没响应", 5000, |r| r.app(|a| a.pane_ui(p1)) == 5);
    let u = ui_of(&r);
    let b = Ui::rect(&u.all("重启").into_iter().find(|e| u.in_pane(p1, e, false)).unwrap());
    u.click(b.cx(), b.cy());
    r.resume();
    let ms = r.until("点重启后新一代在跑", 8000, |r| {
        r.generation("test.form") > g && r.state("test.form") == "running"
    });
    note(&format!("RESULT 没响应时点重启：{:.1} ms 后新一代在跑", ms.as_secs_f64() * 1e3));
    assert!(r.ticker_continuous() > 0);
    r.check_gap();
    r.finish();
}

/// 旧一代的东西进不了新一代：stale 发一批设属性后自杀，新一代的界面上没有这批值。
#[test]
#[ignore]
fn w_stale() {
    let mut r = Rig::new("stale");
    r.install("stale", "test.stale", &["stale", "ui"], "form.slint");
    r.open();
    r.act(Action::Enable, "test.stale");
    r.pick(0, "test.stale");
    r.until("新一代设了自己的值", 8000, |r| {
        r.get(0, "stale").as_str().is_some_and(|s| s.starts_with("new "))
    });
    let (view, _, g) = r.view(0).unwrap();
    let applied = r.applied.borrow();
    let old_on_new = applied
        .iter()
        .filter(|(_, _, v, n, val)| *v == view && n == "stale" && val.as_str().is_some_and(|s| s.starts_with("old")))
        .count();
    let old_total = applied
        .iter()
        .filter(|(_, _, _, n, val)| n == "stale" && val.as_str().is_some_and(|s| s.starts_with("old")))
        .count();
    drop(applied);
    note(&format!(
        "RESULT 第一代 200 条里应用到它自己的视图上 {old_total} 条；新一代（第 {g} 代，视图 {view}）上 {old_on_new} 条"
    ));
    assert_eq!(old_on_new, 0);
    r.check_gap();
    r.finish();
}

/// 插件发得太多：flood 这一代被结束，分区显示原因；带输入框的插件和 ticker 照常；每轮处理插件消息不超过 4 毫秒加一条的余量。
#[test]
#[ignore]
fn w_flood() {
    let mut r = Rig::new("flood");
    r.install("flood", "test.flood", &["flood"], "form.slint");
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    r.spin(200);
    ui_of(&r).type_into(p1, "照常");
    let p2 = r.split(p1, false);
    r.resume();
    wire::SLICES.with(|s| s.borrow_mut().clear());
    r.act(Action::Enable, "test.flood");
    r.pick(p2, "test.flood");
    let ms = r.until("flood 出错", 20000, |r| r.state("test.flood") == "error");
    let reason = r.rec("test.flood")["reason"].as_str().unwrap_or("").to_string();
    let shown = ui_of(&r).chrome(p2).note.to_string();
    note(&format!(
        "RESULT flood 启用后 {:.1} ms 到出错，原因「{reason}」，分区显示「{shown}」",
        ms.as_secs_f64() * 1e3
    ));
    assert!(reason.contains("发得太多") && shown.contains("发得太多"));
    r.spin(1000);
    assert_eq!(r.state("test.form"), "running");
    assert_eq!(r.state("test.ticker"), "running");
    assert_eq!(ui_of(&r).field(p1), "照常");
    // 再让 form 一口气发 1000 条合法的：界面线程分几轮做完，每轮到 4 毫秒就停
    wire::SLICES.with(|s| s.borrow_mut().clear());
    plugui::instance_of(p1).unwrap().invoke_global("Bridge", "burst", &[]).unwrap();
    r.until("1000 条都应用了", 10000, |r| r.get(p1, "count") == json!(1000));
    assert_eq!(r.state("test.form"), "running");
    let n = r.ticker_continuous();
    let slices = wire::SLICES.with(|s| s.borrow().clone());
    let worst = slices.iter().map(|s| s.0 - s.1).fold(0.0, f64::max);
    let max = slices.iter().map(|s| s.0).fold(0.0, f64::max);
    let biggest_one = slices.iter().map(|s| s.1).fold(0.0, f64::max);
    note(&format!(
        "RESULT {} 轮处理了消息；一轮最长 {max:.3} ms，减去最后一条后最长 {worst:.3} ms，单条最长 {biggest_one:.3} ms；ticker 应用 {n} 个序号，连续",
        slices.len()
    ));
    assert!(worst <= wire::BUDGET.as_secs_f64() * 1e3 + 0.5, "一轮里到 4 毫秒还没停");
    r.check_gap();
    r.finish();
}

/// 插件不读输入，走界面回调那条路（任务 20，审查 6-6）：stall 开了视图、回了 `view_ready` 以后不再读；
/// 测试每一轮从它的界面实例触发 5 次带 1 KB 字符串的回调（`edited`），经插件界面的回调转发进发出队列。
/// 要做到：队列在「没响应」之前满、这一代结束原因是「不读输入」（连着 3 代以后「出错」），分区显示这个原因；
/// 另一个分区的 ticker 这期间照常走、序号连续；界面线程两轮之间不超过 50 毫秒。
/// F1 写的是界面文件里放一个每 1 毫秒的 Timer，但插件界面文件不许用 Timer（uicheck），所以由测试来触发。
#[test]
#[ignore]
fn w_stall() {
    let mut r = Rig::new("stall");
    r.install("stall", "test.stall", &["stall", "ui"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    r.until("ticker 跑到 3", 3000, |r| r.get(0, "seq").as_i64().unwrap_or(0) >= 3);
    let p1 = r.split(0, true);
    r.act(Action::Enable, "test.stall");
    r.pick(p1, "test.stall");
    r.until("stall 的视图开好", 5000, |r| r.ready_presented(p1).0 && r.state("test.stall") == "running");
    let seq0 = r.get(0, "seq").as_i64().unwrap_or(0);
    let sent0 = plugui::CB_SENT.get();
    let dropped0 = plugui::CB_DROPPED.get();
    let pad = slint_interpreter::Value::String("y".repeat(1024).into());
    let mut states = std::collections::BTreeSet::new();
    // 界面回调是真的界面工作（参数转换、交给核心）：放在 work 里，时间算进 50 毫秒（任务 23，C6）
    let work = |_: &mut Rig| {
        if let Some(inst) = plugui::instance_of(p1) {
            for _ in 0..5 {
                let _ = inst.invoke_global("Bridge", "edited", std::slice::from_ref(&pad));
            }
        }
    };
    let ms = r.until_doing("stall 出错", 20000, work, |r| {
        states.insert(r.state("test.stall"));
        r.state("test.stall") == "error"
    });
    let reason = r.rec("test.stall")["reason"].as_str().unwrap_or("").to_string();
    let shown = ui_of(&r).chrome(p1).note.to_string();
    let log = r.plugin_log("test.stall");
    let ends = log.lines().filter(|l| l.contains("转入结束：不读输入（意外）")).count();
    let seq1 = r.get(0, "seq").as_i64().unwrap_or(0);
    note(&format!(
        "RESULT 界面回调 {} 次（没响应时丢掉 {}），{:.1} ms 到出错；原因「{reason}」，分区显示「{shown}」；\
         「不读输入」结束 {ends} 代；见过的状态 {states:?}；这期间 ticker {seq0} → {seq1}",
        plugui::CB_SENT.get() - sent0,
        plugui::CB_DROPPED.get() - dropped0,
        ms.as_secs_f64() * 1e3
    ));
    assert!(reason.contains("不读输入") && shown.contains("不读输入"), "{reason} / {shown}");
    assert_eq!(ends, 3, "{log}");
    assert!(!states.contains("unresponsive") && !log.contains("没响应"), "先到了没响应：{states:?}");
    assert_eq!(plugui::CB_DROPPED.get(), dropped0);
    assert_eq!(r.state("test.ticker"), "running");
    assert!(seq1 > seq0 + 5, "这期间 ticker 没走：{seq0} → {seq1}");
    assert!(r.ticker_continuous() > 0);
    r.check_gap();
    r.finish();
}

/// 排法恢复：两个分区各放一个插件，退出再开，各回原处；其中一个停用后再开，那一块显示原因和「换插件」。
#[test]
#[ignore]
fn w_layout_restore() {
    let mut r = Rig::new("layout");
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    r.quit();
    let saved = std::fs::read_to_string(r.home.join("layout.json")).unwrap();
    note(&format!("layout.json：{}", saved.replace(['\n', ' '], "")));
    r.open();
    r.until("各自回到原来的分区", 5000, |r| {
        !r.get(0, "seq").is_null() && r.get(p1, "title").as_str().is_some_and(|s| s.starts_with('v'))
    });
    assert_eq!(r.view(0).unwrap().1, "test.ticker");
    assert_eq!(r.view(p1).unwrap().1, "test.form");
    note("RESULT 退出再开：ticker、form 各自回到分区 0、1");
    r.act(Action::Disable, "test.form");
    r.until("form 已停", 5000, |r| r.state("test.form") == "stopped");
    r.quit();
    r.open();
    r.until("那一块显示已停", 5000, |r| r.app(|a| a.pane_ui(p1)) == 6);
    let c = ui_of(&r).chrome(p1);
    let u = ui_of(&r);
    assert!(u.all("换插件").iter().filter(|e| u.in_pane(p1, e, false)).count() >= 1, "那一块没有换插件按钮");
    note(&format!("RESULT 停用后再开：分区 {p1} 显示「{}」「{}」，有「换插件」", c.head, c.note));
    r.check_gap();
    r.finish();
}

/// 换主题：核心换了主题，主窗口和每个插件界面实例都变了，每个在跑的插件收到 theme。
#[test]
#[ignore]
fn w_theme() {
    let mut r = Rig::new("theme");
    r.builtin = true;
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.open();
    r.bring_up(0, "test.ticker", "seq");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    let dark = theme_of("finyard.dark");
    let want = dark.color("sheet").unwrap();
    r.app(|a| a.core.as_ref().unwrap().plugs.set_theme("finyard.dark"));
    r.until("主窗口、两个实例都是深色，两个插件都收到了", 5000, |r| {
        let main = r.ui().ui.global::<crate::Theme>().get_sheet();
        let to = |c: slint::Color| ((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32;
        let insts = plugui::instances();
        to(main) == want
            && insts.len() >= 2
            && insts.iter().all(|i| match i.2.get_global_property("Theme", "sheet") {
                Ok(slint_interpreter::Value::Brush(b)) => to(b.color()) == want,
                _ => false,
            })
            && r.get(0, "dark") == json!(true)
            && r.get(p1, "dark") == json!(true)
    });
    note("RESULT 换成深色：主窗口、两个插件界面实例的 Theme.sheet 都是深色，ticker、form 都收到了 theme（dark=true）");
    r.check_gap();
    r.finish();
}

/// 窗口看不见时的「到位」（D4）：藏起来的窗口没有帧可画，kill -9 以后新一代照样 3 秒内到位、状态是在跑；
/// 再显示出来，界面是对的。
#[test]
#[ignore]
fn w_hidden_kill() {
    let mut r = Rig::new("hidden");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    let p1 = r.split(0, true);
    r.pick(p1, "test.form");
    r.until("两块都显示出来", 3000, |r| {
        r.view(p1).is_some_and(|(v, _, _)| r.get(p1, "title") == json!(format!("v{v}")))
    });
    let old: Vec<u64> = vec![r.view(0).unwrap().0, r.view(p1).unwrap().0];
    let g = r.generation("test.form");
    r.ui().ui.hide().unwrap();
    assert!(!r.app(|a| a.window_shown()), "窗口藏起来了还算看得见");
    r.spin(100);
    let frames0 = r.frames;
    let asks0 = crate::FRAME_ASKS.get();
    r.resume();
    r.signal("test.form", "-9");
    let ms = r.until("窗口藏着：新一代到位", 3000, |r| {
        let ng = r.app(|a| a.core.as_ref().and_then(|c| c.gens.get("test.form").copied()));
        let ok = |p| r.view(p).is_some_and(|(v, _, vg)| Some(vg) == ng && !old.contains(&v)) && r.ready_presented(p).0;
        ng.is_some_and(|ng| ng > g) && ok(0) && ok(p1) && !r.app(|a| a.arriving("test.form")) && r.state("test.form") == "running"
    });
    let g2 = r.generation("test.form");
    note(&format!(
        "RESULT 窗口藏着 kill -9：{:.1} ms 后新一代（第 {g2} 代）两个视图 {:?} 都 VIEW_READY、报了到位（限 3000），这期间画了 {} 帧",
        ms.as_secs_f64() * 1e3,
        [r.view(0).unwrap().0, r.view(p1).unwrap().0],
        r.frames - frames0
    ));
    // 过了 3 秒的期限：核心没有判「3 秒内没恢复」，还是这一代在跑；一帧都没画，所以也没有 PRESENTED
    r.spin(3500);
    assert_eq!(r.state("test.form"), "running", "{}", r.status());
    assert_eq!(r.generation("test.form"), g2, "到位以后又换了一代");
    assert_eq!(r.frames, frames0, "窗口藏着却画了帧：这条检查没在量「看不见」");
    // R1-5：看不见时不向 winit 要帧（新一代开视图、VIEW_READY 都会调 request_frame）
    let asks = crate::FRAME_ASKS.get() - asks0;
    note(&format!("RESULT 窗口藏着期间向 winit 要帧 {asks} 次"));
    assert_eq!(asks, 0, "窗口看不见还在要帧");
    assert_eq!((r.ready_presented(0).1, r.ready_presented(p1).1), (false, false), "没画帧却有 PRESENTED");
    note("RESULT 再过 3.5 秒：还是在跑、同一代；藏着期间 0 帧、没有 PRESENTED");
    // 再显示出来：界面是对的
    r.ui().ui.show().unwrap();
    // 真窗口上露出来时主程序向 winit 要一帧（WinitHook 收到 Occluded(false)）：这里照样
    crate::request_frame(r.ui().ui.window());
    let ms = r.until("显示出来以后两块都画出来", 3000, |r| {
        let ok = |p| r.ready_presented(p).1 && r.view(p).is_some_and(|(v, _, _)| r.get(p, "title") == json!(format!("v{v}")));
        ok(0) && ok(p1)
    });
    let (v0, v1) = (r.view(0).unwrap().0, r.view(p1).unwrap().0);
    assert_eq!((ui_of(&r).chrome(0).ui, ui_of(&r).chrome(p1).ui), (1, 1), "显示出来以后分区不是在显示插件界面");
    let u = ui_of(&r);
    assert!(!u.rows(0).is_empty() && !u.rows(p1).is_empty(), "显示出来以后列表没有行");
    u.type_into(0, "回来了");
    r.resume();
    r.until("显示出来以后能打字、插件收得到", 3000, |r| {
        r.get(0, "echo") == json!(format!("{v0}:回来了"))
    });
    assert_eq!(ui_of(&r).field(p1), "", "另一块串了");
    note(&format!(
        "RESULT 再显示出来 {:.1} ms 后两个视图 {v0}、{v1} 都 PRESENTED，值、列表都在，能打字、插件收得到",
        ms.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.finish();
}

/// 拖分隔线按清单的最小尺寸停（E1）：放着插件的分区是清单里的和 160×100 取大的；空分区还是 160×100。
#[test]
#[ignore]
fn w_drag_min() {
    let mut r = Rig::new("dragmin");
    r.install_min("form", "test.form", &["form"], "form.slint", (420, 260));
    r.install_min("ticker", "test.ticker", &["ticker"], "ticker.slint", (120, 60));
    r.open();
    let p1 = r.split(0, true);
    let p2 = r.split(p1, false);
    r.bring_up(p1, "test.form", "title");
    r.bring_up(p2, "test.ticker", "seq");
    let before = made();
    let rect = |r: &Rig, p: u64| r.app(|a| a.arrange().0.iter().find(|x| x.0 == p).unwrap().1);
    // 真的按住分隔线拖：0 是竖的那条（左边空分区 | 右边两块），1 是右边横的那条（form 上、ticker 下）
    let drag = |r: &mut Rig, index: usize, to: (f32, f32)| {
        let d = r.app(|a| a.arrange().1[index].rect);
        let (x, y) = (d.x + d.w / 2.0, d.y + d.h / 2.0);
        let u = ui_of(r);
        u.press(x, y);
        // 分几步走过去，和手拖一样
        for i in 1..=8 {
            let k = i as f32 / 8.0;
            u.move_to(x + (to.0 - x) * k, y + (to.1 - y) * k);
        }
        u.release(to.0, to.1);
        r.spin(50);
    };
    drag(&mut r, 0, (RW + 400.0, 300.0));
    let (w_form, w_ticker) = (rect(&r, p1).w, rect(&r, p2).w);
    assert_eq!(w_form, 420.0, "往右拖到头：form 那块该停在清单的最小宽度 420");
    assert_eq!(r.app(|a| a.pane_ui(p1)), 1, "停住的地方 form 却显示太窄");
    drag(&mut r, 0, (-400.0, 300.0));
    let w_empty = rect(&r, 0).w;
    assert_eq!(w_empty, crate::layout::MIN_W, "往左拖到头：空分区该停在 160");
    drag(&mut r, 1, (900.0, -400.0));
    let h_form = rect(&r, p1).h;
    assert_eq!(h_form, 260.0, "往上拖到头：form 那块该停在清单的最小高度 260");
    assert_eq!(r.app(|a| a.pane_ui(p1)), 1, "停住的地方 form 却显示太窄");
    drag(&mut r, 1, (900.0, RH + 400.0));
    let h_ticker = rect(&r, p2).h;
    assert_eq!(h_ticker, crate::layout::MIN_H, "往下拖到头：ticker 清单写 60，该停在 100");
    assert_eq!(made(), before, "拖分隔线时插件界面重造了");
    note(&format!(
        "RESULT 拖到头：form（清单 420×260）停在宽 {w_form}、高 {h_form}，一直没有显示太窄；ticker（清单 120×60）那一列宽 {w_ticker}、停在高 {h_ticker}；空分区停在宽 {w_empty}"
    ));
    r.check_gap();
    r.finish();
}

/// 存图：各种分区状态长什么样。不算检查、不进金样（图里有钟点）。由 `FINYARD_DUMP=<目录> scripts/wiring.sh` 跑。
#[test]
#[ignore]
fn w_dump() {
    let Some(dir) = std::env::var_os("FINYARD_DUMP").map(PathBuf::from) else {
        note("没给 FINYARD_DUMP，不存图");
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let mut r = Rig::new("dump");
    r.builtin = true;
    r.scale = 2.0;
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("ticker", "test.ticker", &["ticker"], "ticker.slint");
    r.install("flood", "test.flood", &["flood"], "form.slint");
    r.install("badui", "test.badui", &["form"], "badui.slint");
    r.install("mute", "test.mute", &["mute"], "ticker.slint");
    r.install_min("wide", "test.wide", &["ticker"], "ticker.slint", (700, 120));
    r.open();
    // a 两块都在跑：左 form、右 ticker
    r.bring_up(0, "test.form", "title");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.ticker", "seq");
    let inst = plugui::instance_of(0).unwrap();
    inst.invoke_global("Bridge", "types", &[]).unwrap();
    r.until("form 设了各种值", 3000, |r| r.get(0, "title") == json!("类型"));
    ui_of(&r).type_into(0, "打的字");
    r.dump(&dir, "a-running-light");
    // b 没响应
    r.signal("test.form", "-STOP");
    r.until("盖上没响应", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    r.dump(&dir, "b-unresponsive-light");
    // 深色的前两张
    let theme = |r: &mut Rig, id: &str| {
        let want = theme_of(id).color("sheet").unwrap();
        r.app(|a| a.core.as_ref().unwrap().plugs.set_theme(id));
        r.until("换主题", 5000, |r| {
            let c = r.ui().ui.global::<crate::Theme>().get_sheet();
            (((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32) == want
        });
    };
    theme(&mut r, "finyard.dark");
    r.dump(&dir, "b-unresponsive-dark");
    r.signal("test.form", "-CONT");
    r.until("遮罩撤掉", 5000, |r| r.app(|a| a.pane_ui(0)) == 1);
    r.dump(&dir, "a-running-dark");
    theme(&mut r, "finyard.light");
    // f 空分区列出可选的插件
    let p2 = r.split(0, false);
    r.dump(&dir, "f-empty-choices-light");
    // g 点了「换插件」以后（右边 ticker 那块）
    let u = ui_of(&r);
    let b = Ui::rect(&u.all("换插件").into_iter().find(|e| u.in_pane(p1, e, false)).expect("标题栏没有换插件"));
    u.click(b.cx(), b.cy());
    r.until("在选插件", 2000, |r| ui_of(r).chrome(p1).picking);
    r.dump(&dir, "g-picking-light");
    r.app(|a| a.act(p1, "unpick"));
    // e 已停
    r.act(Action::Disable, "test.form");
    r.until("form 已停", 5000, |r| r.app(|a| a.pane_ui(0)) == 6);
    r.dump(&dir, "e-stopped-light");
    // c 出错：发得太多
    r.act(Action::Enable, "test.flood");
    r.pick(p2, "test.flood");
    r.until("flood 出错", 20000, |r| r.app(|a| a.pane_ui(p2)) == 7);
    r.dump(&dir, "c-error-light");
    // d 界面文件有错
    r.act(Action::Enable, "test.badui");
    r.pick(0, "test.badui");
    r.until("界面文件有错", 5000, |r| r.app(|a| a.pane_ui(0)) == 2);
    r.dump(&dir, "d-ui-error-light");
    // i 太窄：清单要 700 宽，这块只有 500 多
    r.act(Action::Enable, "test.wide");
    r.pick(p2, "test.wide");
    r.until("太窄", 5000, |r| r.app(|a| a.pane_ui(p2)) == 3);
    r.dump(&dir, "i-too-narrow-light");
    // h 启动中：这个插件不握手，1.5 秒里一直是启动中。最后做，存图那 150 毫秒要落在这 1.5 秒里
    r.act(Action::Enable, "test.mute");
    r.pick(p1, "test.mute");
    r.until("启动中", 3000, |r| r.state("test.mute") == "starting" && r.app(|a| a.pane_ui(p1)) == 4);
    r.dump(&dir, "h-starting-light");
    assert_eq!(r.app(|a| a.pane_ui(p1)), 4, "存图时已经不是启动中了");
    note("RESULT 存图 11 张");
    r.finish();
}

/// 设置只由核心读：界面这边的代码里不再读写 settings.json。
#[test]
fn wire_ui_does_not_touch_settings() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut bad = vec![];
    let mut stack = vec![src];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| {
                    !matches!(
                        n.to_str(),
                        Some("wire_checks.rs" | "card_checks.rs" | "manager_checks.rs" | "example_checks.rs")
                    )
                })
            {
                for (i, l) in std::fs::read_to_string(&p).unwrap().lines().enumerate() {
                    let code = l.split("//").next().unwrap_or("");
                    if ["settings::", "Settings::", "Settings {", "\"settings.json\""].iter().any(|k| code.contains(k)) {
                        bad.push(format!("{}:{} {l}", p.display(), i + 1));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "界面这边还在碰设置：\n{}", bad.join("\n"));
}

/// 第 2 步工序 6 第 2 轮（q5 第 5 条）：存排法的落盘慢 500 毫秒（测试钩子），切分区以后界面线程照样两轮之间 ≤ 50 毫秒；
/// 连着切几次，最后的排法存上。改之前落盘在界面线程的定时器里，这一项会量到 500 毫秒以上的间隔。
#[test]
#[ignore]
fn w_layout_slow_disk() {
    let mut r = Rig::new("slowdisk");
    r.open();
    r.spin(300);
    crate::SAVE_SLOW_MS.store(500, std::sync::atomic::Ordering::Relaxed);
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            crate::SAVE_SLOW_MS.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let _back = Back;
    r.reset_gap();
    // 切一次，等存（1 秒后开始写、写 500 毫秒）；写的时候再切一次，最后一份要在它后面写进去
    let p1 = r.split(0, true);
    r.spin(1300);
    let p2 = r.split(p1, false);
    r.spin(2500);
    note(&format!(
        "RESULT 落盘慢 500 ms：切了两次分区，界面线程两轮之间最长 {:.1} ms",
        r.gap.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.quit();
    let saved = std::fs::read_to_string(r.home.join("layout.json")).unwrap();
    let flat = saved.replace(['\n', ' '], "");
    note(&format!("layout.json：{flat}"));
    for p in [0, p1, p2] {
        assert!(flat.contains(&format!("\"{p}\":")), "最后的排法没存上（缺分区 {p}）：{flat}");
    }
    r.finish();
}

/// 第 2 步工序 6 第 2 轮（q5 第 2、3 条）：作废规则只认跟超限那一段重叠的底噪。
/// 一段「我们自己慢」（界面线程睡 80 毫秒），另一个时段底噪也慢（底噪线程多睡 80 毫秒）：判不过，不是作废。
/// 两段重叠时才作废。
#[test]
#[ignore]
fn w_void_rule() {
    use super::chat_checks::{Verdict, verdict};
    let mut r = Rig::new("voidrule");
    r.open();
    r.spin(300);
    // 机器真的忙、真的底噪正好落在自己慢的那 80 毫秒里时，照规则就该作废：这一段重来，最多 3 次（3 次都碰上就打 VOID，脚本重跑）
    let mut v1 = Verdict::Pass;
    for _ in 0..3 {
        r.reset_gap();
        let mark = Instant::now();
        r.stall_next = Duration::from_millis(80);
        r.spin(300);
        // 底噪在另一个时段慢：自己慢的那一段过去 200 毫秒以后
        r.noise.stall(80);
        r.spin(400);
        let nz = r.noise.report();
        v1 = verdict(&r.overs(), &nz);
        note(&format!("RESULT 自己慢、底噪在别的时段慢：{v1:?}"));
        let ours: Vec<_> = r.overs().into_iter().filter(|o| o.0 >= mark).collect();
        assert!(!ours.is_empty(), "钩子没让界面线程慢下来");
        if matches!(v1, Verdict::Fail(_)) {
            break;
        }
        r.spin(500);
    }
    if let Verdict::Void(why) = &v1 {
        note(&format!("RESULT VOID 3 次自己慢的那一段都碰上了真的底噪（{why}），这一次作废"));
        r.reset_gap();
        r.finish();
        return;
    }
    assert!(matches!(v1, Verdict::Fail(_)), "别的时段的底噪把自己慢作废了：{v1:?}");
    // 两段重叠：底噪先睡 150 毫秒，同时界面线程睡 80 毫秒
    r.spin(200);
    r.reset_gap();
    r.noise.stall(150);
    std::thread::sleep(Duration::from_millis(10));
    r.stall_next = Duration::from_millis(80);
    r.spin(400);
    let v2 = verdict(&r.overs(), &r.noise.report());
    note(&format!("RESULT 自己慢、同一段时间底噪也慢：{v2:?}"));
    assert!(matches!(v2, Verdict::Void(_)), "跟底噪重叠的没作废：{v2:?}");
    r.reset_gap();
    r.finish();
}
