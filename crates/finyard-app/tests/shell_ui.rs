//! `finyard-app` GPUI + GPUI Kit 离屏交互测试套件（`#[gpui_kit::test]`）。
//!
//! 覆盖：55 项主题令牌与明暗切换、二元切分增删与分隔线比例调整、确认框与 Esc 取消、
//! 三槽 Toast 通知与手动关闭、12 态插件状态卡片与动作按钮、声明式/画布骨架视图切换、
//! 外部控制探针协议命令与虚拟屏定位逻辑。

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use finyard_app::theme::{self, ThemePalette};
use finyard_app::{CanvasSummary, FinyardApp, ShellOptions, control, virtual_display};
use finyard_core::host::{self, CanvasHook, Request};
use finyard_core::plugins::{Action, Event};
use finyard_core::proto::{HostMsg, Level, ListOp, PluginMsg};
use finyard_shell::closing::Target;
use finyard_shell::control::parse_command;
use finyard_shell::layout::{Node, Saved};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{DeclOpenView, ShellCommand};
use finyard_shell::theme::Theme;
use gpui_kit::base::Root;
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext, Bounds, Context, DisplayId, Entity, Pixels, Size, TestAppContext, Window, WindowHandle, point, px, size};
use serde_json::{Value, json};

#[derive(Default)]
struct MockState {
    events: VecDeque<Event>,
    msgs: VecDeque<(String, u64, PluginMsg)>,
    sent: Vec<(String, u64, HostMsg)>,
    actions: Vec<(Action, String)>,
    themes: Vec<String>,
    shutdown_called: bool,
}

#[derive(Clone)]
struct MockSession {
    theme: Theme,
    state: Arc<Mutex<MockState>>,
}

impl MockSession {
    fn new(theme: Theme) -> (Self, Arc<Mutex<MockState>>) {
        let state = Arc::new(Mutex::new(MockState::default()));
        (Self { theme, state: state.clone() }, state)
    }
}

impl CoreSession for MockSession {
    fn theme(&self) -> &Theme {
        &self.theme
    }

    fn try_recv_event(&mut self) -> Option<Event> {
        self.state.lock().unwrap().events.pop_front()
    }

    fn recv_event_timeout(&mut self, _timeout: Duration) -> Option<Event> {
        self.state.lock().unwrap().events.pop_front()
    }

    fn pop_msg(&self) -> Option<(String, u64, PluginMsg)> {
        self.state.lock().unwrap().msgs.pop_front()
    }

    fn tick(&self) {}

    fn request(&self, _req: Request) {}

    fn send(&self, id: &str, generation: u64, msg: &HostMsg) {
        self.state.lock().unwrap().sent.push((id.to_string(), generation, msg.clone()));
    }

    fn send_fd(&self, _id: &str, _generation: u64, _msg: &HostMsg, _fd: BorrowedFd<'_>) -> std::io::Result<()> {
        Ok(())
    }

    fn cb_dropped(&self, _id: &str, _generation: u64) {}

    fn set_canvas_hook(&self, _hook: CanvasHook) {}

    fn act(&self, action: Action, id: &str) {
        self.state.lock().unwrap().actions.push((action, id.to_string()));
    }

    fn enable_copy(&self, _id: &str, _copy: &str) {}

    fn set_theme(&self, id: &str) {
        self.state.lock().unwrap().themes.push(id.to_string());
    }

    fn ui_result(&self, _id: &str, _ask: u64, _result: Result<(), String>) {}

    fn ui_failed(&self, _id: &str, _generation: u64, _why: &str) {}

    fn slint_allowed(&self, _dir: &Path) -> bool {
        false
    }

    fn shutdown(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.shutdown_called = true;
        st.events.push_back(Event::Host(host::Event::ShutdownDone));
    }
}

fn default_saved() -> Saved {
    Saved {
        window: (1000.0, 680.0),
        tree: Node::Leaf(0),
        focused: 0,
        panes: BTreeMap::new(),
        id: "test-layout".into(),
        next_pane: 1,
    }
}

fn mount_app(
    cx: &mut TestAppContext,
    win_size: Size<Pixels>,
    saved: Saved,
    session: Option<MockSession>,
) -> (WindowHandle<Root>, Entity<FinyardApp<MockSession>>) {
    cx.update(gpui_kit::init);
    let mut holder = None;
    let window = cx.open_window(win_size, |window: &mut Window, cx: &mut Context<Root>| {
        let view = cx.new(|cx| {
            FinyardApp::new(
                PathBuf::from("/tmp/finyard-test"),
                theme::builtin_theme(false),
                saved,
                session,
                ShellOptions::default(),
                window,
                cx,
            )
        });
        holder = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = holder.expect("mounted FinyardApp");
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    (window, view)
}

fn render_now(window: WindowHandle<Root>, cx: &mut TestAppContext) {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
}

fn plugin_record(id: &str, name: &str, kind: &str, state: &str, reason: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "kind": kind,
        "state": state,
        "reason": reason,
        "state_since_unix_ms": 1_700_000_000_000u64,
    })
}

#[gpui_kit::test]
fn theme_55_tokens_and_live_toggle(cx: &mut TestAppContext) {
    assert_eq!(ThemePalette::token_count(), 55);

    let (window, app) = mount_app(cx, size(px(1024.0), px(720.0)), default_saved(), None);

    // 初始为浅色主题
    cx.read(|cx| {
        let view = app.read(cx);
        assert!(!view.palette.dark);
        assert_eq!(view.engine.theme.id, "finyard.light");
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Light);
    });

    // 点击顶部 #theme-toggle 切换深色
    cx.update_window(window.into(), |_, window, cx| {
        window.click("theme-toggle", cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.read(|cx| {
        let view = app.read(cx);
        assert!(view.palette.dark);
        assert_eq!(view.engine.theme.id, "finyard.dark");
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Dark);
        assert_eq!(KitTheme::global(cx).colors.primary, view.palette.call);
    });

    // 再点一次切回浅色
    cx.update_window(window.into(), |_, window, cx| {
        window.click("theme-toggle", cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.read(|cx| {
        let view = app.read(cx);
        assert!(!view.palette.dark);
        assert_eq!(view.engine.theme.id, "finyard.light");
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Light);
    });
}

#[gpui_kit::test]
fn split_close_focus_and_divider_drag(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1000.0), px(700.0)), default_saved(), None);

    // 顶栏按钮左右分屏、再上下分屏
    cx.update_window(window.into(), |_, window, cx| {
        window.click("top-split-lr", cx);
        window.click("top-split-tb", cx);
        window.render_frame(cx);
        assert!(window.try_find("pane-0-picker").is_some());
        assert!(window.try_find("pane-1-picker").is_some());
        assert!(window.try_find("pane-2-picker").is_some());
        assert!(window.try_find("pane-2-close").is_some());
    })
    .unwrap();

    let before_w = cx.read(|cx| {
        let (panes, _) = app.read(cx).engine.arrange();
        assert_eq!(panes.len(), 3);
        panes.iter().find(|(id, _)| *id == 1).unwrap().1.w
    });

    // 拖动第 0 条分隔线调整比例
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Drag { index: 0, pos: 680.0 }, window, cx).unwrap();
            this.run_shell_command(ShellCommand::DragDone, window, cx).unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();

    let after_w = cx.read(|cx| {
        let (panes, _) = app.read(cx).engine.arrange();
        panes.iter().find(|(id, _)| *id == 1).unwrap().1.w
    });
    assert!(
        (after_w - before_w).abs() > 40.0,
        "拖动分隔线后右侧分区宽度应明显变化：before={before_w}, after={after_w}"
    );

    // 点击分区关闭按钮移除分区 2
    cx.update_window(window.into(), |_, window, cx| {
        window.click("pane-2-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("pane-2-picker").is_none());
        assert!(window.try_find("pane-0-picker").is_some());
        assert!(window.try_find("pane-1-picker").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn confirm_dialog_and_escape_cancel(cx: &mut TestAppContext) {
    let (session, state) = MockSession::new(theme::builtin_theme(false));
    let mut saved = default_saved();
    saved.panes.insert(0, "finyard.chat".into());

    let (window, app) = mount_app(cx, size(px(1000.0), px(700.0)), saved, Some(session));

    // 模拟带 close_check=true 的插件握手并打开视图
    {
        let mut st = state.lock().unwrap();
        st.events.push_back(Event::Changed(plugin_record("finyard.chat", "对话", "ui", "running", "")));
        st.events.push_back(Event::Scan("startup"));
        st.events.push_back(Event::Host(host::Event::Handshake {
            id: "finyard.chat".into(),
            generation: 1,
            dir: PathBuf::from("/tmp/chat"),
            close_check: true,
            ms: 5.0,
        }));
    }

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.pump_now(window, cx);
            // 发起退出请求 -> ShellEngine 发送 CloseCheck 给插件
            this.run_shell_command(ShellCommand::RequestClose(Target::Quit), window, cx).unwrap();
        });
    })
    .unwrap();

    // 拿到 CloseCheck 的 req，模拟插件返回 CloseGuard（拦住退出并弹确认框）
    let (view_id, req_id) = {
        let st = state.lock().unwrap();
        st.sent
            .iter()
            .rev()
            .find_map(|(_, _, msg)| match msg {
                HostMsg::CloseCheck { view, req } => Some((*view, *req)),
                _ => None,
            })
            .expect("应发出 HostMsg::CloseCheck")
    };

    state.lock().unwrap().msgs.push_back((
        "finyard.chat".into(),
        1,
        PluginMsg::CloseGuard {
            view: view_id,
            req: req_id,
            text: Some("还有未保存的草稿".into()),
            state: None,
            unknown: false,
        },
    ));

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.pump_now(window, cx);
        });
        window.render_frame(cx);
        assert!(app.read(cx).quit_confirm.is_some(), "应弹出窗口级退出确认框");
        assert!(window.try_find("quit-confirm-btn-0").is_some());
        assert!(window.try_find("quit-confirm-btn-1").is_some());
    })
    .unwrap();

    // 按 Esc 取消退出：确认框关闭、未触发关机
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            assert!(this.handle_key_name("escape", window, cx));
        });
        window.render_frame(cx);
        assert!(app.read(cx).quit_confirm.is_none(), "按 Esc 后确认框应关闭");
        assert!(window.try_find("quit-confirm-btn-0").is_none());
    })
    .unwrap();
    assert!(!state.lock().unwrap().shutdown_called);

    // 再次请求退出并点击危险确认按钮「强制退出」，验证优雅停机
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::RequestClose(Target::Quit), window, cx).unwrap();
        });
    })
    .unwrap();
    let req2 = state
        .lock()
        .unwrap()
        .sent
        .iter()
        .rev()
        .find_map(|(_, _, msg)| match msg {
            HostMsg::CloseCheck { req, .. } => Some(*req),
            _ => None,
        })
        .unwrap();
    state.lock().unwrap().msgs.push_back((
        "finyard.chat".into(),
        1,
        PluginMsg::CloseGuard {
            view: view_id,
            req: req2,
            text: Some("仍有运行任务".into()),
            state: Some("task-1".into()),
            unknown: false,
        },
    ));

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.pump_now(window, cx);
        });
        window.render_frame(cx);
        let confirm_btn = app.read(cx).quit_confirm.as_ref().and_then(|c| c.danger).expect("退出确认框应标记危险确认按钮");
        window.click(format!("quit-confirm-btn-{confirm_btn}"), cx);
        window.render_frame(cx);
    })
    .unwrap();

    // ClosingManager 提交前会向存活插件发起一次重核 CloseCheck，插件回同态后才最终提交退出
    let recheck_req = state
        .lock()
        .unwrap()
        .sent
        .iter()
        .rev()
        .find_map(|(_, _, msg)| match msg {
            HostMsg::CloseCheck { req, .. } if *req != req2 => Some(*req),
            _ => None,
        })
        .expect("确认退出后应发送重核 CloseCheck");
    state.lock().unwrap().msgs.push_back((
        "finyard.chat".into(),
        1,
        PluginMsg::CloseGuard {
            view: view_id,
            req: recheck_req,
            text: Some("仍有运行任务".into()),
            state: Some("task-1".into()),
            unknown: false,
        },
    ));
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.pump_now(window, cx);
        });
    })
    .unwrap();

    assert!(state.lock().unwrap().shutdown_called, "点击确认按钮并完成重核后应执行核心优雅停机");
}

#[gpui_kit::test]
fn three_slot_notice_queue_and_dismiss(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1000.0), px(700.0)), default_saved(), None);

    let keys = cx
        .update_window(window.into(), |_, window, cx| {
            app.update(cx, |this, cx| {
                let k1 = this.push_notice("finyard", Level::Info, "通知 1", window, cx);
                let k2 = this.push_notice("finyard", Level::Warn, "通知 2", window, cx);
                let k3 = this.push_notice("finyard", Level::Error, "通知 3", window, cx);
                let k4 = this.push_notice("finyard", Level::Info, "通知 4（排队）", window, cx);
                (k1, k2, k3, k4)
            })
        })
        .unwrap();

    render_now(window, cx);

    // 仅展示前 3 条（SHOWN == 3），第 4 条在队列等待
    cx.update_window(window.into(), |_, window, cx| {
        assert_eq!(app.read(cx).notices.len(), 3);
        assert!(window.try_find(format!("notice-close-{}", keys.0)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.1)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.2)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.3)).is_none());

        // 点关闭第 1 条 -> 第 4 条自动补位上屏
        window.click(format!("notice-close-{}", keys.0), cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).notices.len(), 3);
        assert!(window.try_find(format!("notice-close-{}", keys.0)).is_none());
        assert!(window.try_find(format!("notice-close-{}", keys.3)).is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn twelve_state_plugin_cards_and_actions(cx: &mut TestAppContext) {
    let (session, state) = MockSession::new(theme::builtin_theme(false));
    let mut saved = default_saved();
    saved.panes.insert(0, "demo.plug".into());

    let (window, app) = mount_app(cx, size(px(1000.0), px(700.0)), saved, Some(session));

    // 依次覆盖 12 态：discovered、stopped、starting、error、gone、manifest_error、duplicate、
    // process(无界面)、enabled(数据插件)、unresponsive(已开视图)、narrow(分区过窄)、running(正常骨架)
    let cases = [
        ("discovered", "ui", "", 9, true),
        ("stopped", "ui", "", 6, true),
        ("starting", "ui", "", 4, false),
        ("error", "ui", "进程退出码 1", 7, true),
        ("gone", "ui", "", 8, false),
        ("manifest_error", "ui", "缺少 id 字段", 9, false),
        ("duplicate", "ui", "与另一目录重名", 9, false),
        ("running", "process", "", 8, false),
        ("enabled", "theme", "", 8, false),
    ];

    for (st_name, kind, reason, expected_code, has_primary) in cases {
        cx.update_window(window.into(), |_, window, cx| {
            app.update(cx, |this, cx| {
                this.engine.reg.scanned = true;
                this.engine.reg.recs.clear();
                this.engine
                    .reg
                    .recs
                    .insert("demo".into(), plugin_record("demo.plug", "示例插件", kind, st_name, reason));
                this.engine.open.clear();
                cx.notify();
            });
            window.render_frame(cx);

            let (panes, _) = app.read(cx).engine.arrange();
            let visual = app.read(cx).engine.pane_visual(0, &panes[0].1).unwrap();
            assert_eq!(visual.ui_code, expected_code, "状态 {st_name}/{kind} 应映射到 ui_code={expected_code}");
            assert!(window.try_find("pane-0-restart").is_none(), "状态 {st_name}/{kind} 不应误渲染运行骨架");
            assert_eq!(
                window.try_find("pane-0-primary-action").is_some(),
                has_primary,
                "状态 {st_name}/{kind} 主按钮存在性不符"
            );
        })
        .unwrap();
    }

    // 验证 error 态点击「重启」和「停用」按钮向核心派发正确 Action
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .reg
                .recs
                .insert("demo".into(), plugin_record("demo.plug", "示例插件", "ui", "error", "崩溃"));
            cx.notify();
        });
        window.render_frame(cx);
        window.click("pane-0-primary-action", cx);
        window.click("pane-0-disable-action", cx);
    })
    .unwrap();

    let actions = state.lock().unwrap().actions.clone();
    assert!(actions.contains(&(Action::Restart, "demo.plug".into())));
    assert!(actions.contains(&(Action::Disable, "demo.plug".into())));

    // 验证已开视图下的 unresponsive (ui_code=5) 与 narrow (ui_code=3)
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .reg
                .recs
                .insert("demo".into(), plugin_record("demo.plug", "示例插件", "ui", "unresponsive", ""));
            this.engine.open.insert(
                0,
                DeclOpenView {
                    view: 1,
                    id: "demo.plug".into(),
                    generation: 1,
                    size: (800, 600),
                    decl: Default::default(),
                    boards: Default::default(),
                    bytes: Default::default(),
                    rows: Default::default(),
                    ready: true,
                    ready_after: None,
                    presented: true,
                    opened_at: 0,
                    copy: None,
                },
            );
            cx.notify();
        });
        window.render_frame(cx);
        let (panes, _) = app.read(cx).engine.arrange();
        assert_eq!(app.read(cx).engine.pane_visual(0, &panes[0].1).unwrap().ui_code, 5);
        assert!(window.try_find("pane-0-primary-action").is_some());
        assert!(window.try_find("pane-0-disable-action").is_some());

        // 设为高于当前分区尺寸的 ui_mins -> ui_code=3 (太窄)
        app.update(cx, |this, cx| {
            this.engine.ui_mins.insert("demo.plug".into(), (2400.0, 1600.0));
            cx.notify();
        });
        window.render_frame(cx);
        let (panes, _) = app.read(cx).engine.arrange();
        assert_eq!(app.read(cx).engine.pane_visual(0, &panes[0].1).unwrap().ui_code, 3);
        assert!(window.try_find("pane-0-restart").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn declarative_and_canvas_skeleton_views(cx: &mut TestAppContext) {
    let mut saved = default_saved();
    saved.panes.insert(0, "finyard.chat".into());

    let (window, app) = mount_app(cx, size(px(1000.0), px(700.0)), saved, None);

    // 1. 声明式插件骨架：挂载包含 feed 的树 + 2 条消息流
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.reg.scanned = true;
            this.engine
                .reg
                .recs
                .insert("chat".into(), plugin_record("finyard.chat", "对话", "ui", "running", ""));
            this.engine
                .reg
                .recs
                .insert("term".into(), plugin_record("finyard.term", "终端", "ui", "running", ""));
            let mut decl = finyard_shell::decl_state::DeclViewState::new();
            let tree = json!({
                "type": "page",
                "key": "root",
                "children": [
                    { "type": "header", "key": "hdr", "text": "对话" },
                    { "type": "feed", "key": "lines" }
                ]
            });
            let eff = decl.apply_tree(&tree).unwrap();
            assert!(eff.problems.is_empty());
            let feed_eff = decl
                .apply_feed(
                    "lines",
                    &ListOp::Reset {
                        reset: vec![
                            json!({ "type": "user", "key": "u1", "text": "你好" }),
                            json!({ "type": "reply", "key": "r1", "text": "已收到" }),
                        ],
                    },
                )
                .unwrap();
            assert!(feed_eff.problems.is_empty());
            this.engine.open.insert(
                0,
                DeclOpenView {
                    view: 1,
                    id: "finyard.chat".into(),
                    generation: 1,
                    size: (960, 620),
                    decl,
                    boards: Default::default(),
                    bytes: Default::default(),
                    rows: Default::default(),
                    ready: true,
                    ready_after: None,
                    presented: true,
                    opened_at: 0,
                    copy: None,
                },
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("pane-0-restart").is_some());
        assert!(window.try_find("pane-0-disable").is_some());
        assert_eq!(app.read(cx).engine.open[&0].decl.feed.as_ref().unwrap().rows.len(), 2);
    })
    .unwrap();

    // 2. 切换为画布型插件骨架（含 canvas 节点与 CanvasSummary）
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.panes.insert(0, "finyard.term".into());
            let mut decl = finyard_shell::decl_state::DeclViewState::new();
            let tree = json!({
                "type": "page",
                "key": "root",
                "children": [
                    { "type": "canvas", "key": "screen" }
                ]
            });
            let eff = decl.apply_tree(&tree).unwrap();
            assert!(eff.problems.is_empty());
            this.engine.open.insert(
                0,
                DeclOpenView {
                    view: 2,
                    id: "finyard.term".into(),
                    generation: 1,
                    size: (960, 620),
                    decl,
                    boards: Default::default(),
                    bytes: Default::default(),
                    rows: Default::default(),
                    ready: true,
                    ready_after: None,
                    presented: true,
                    opened_at: 0,
                    copy: None,
                },
            );
            this.canvas_meta.insert(
                (2, "screen".into()),
                CanvasSummary {
                    width: 1920,
                    height: 1080,
                    seq: 42,
                    buf: 7,
                    strip_count: 3,
                },
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("pane-0-restart").is_some());
        assert_eq!(app.read(cx).canvas_meta[&(2, "screen".into())].width, 1920);
    })
    .unwrap();
}

#[gpui_kit::test]
fn control_protocol_dispatch_end_to_end(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1024.0), px(720.0)), default_saved(), None);

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .reg
                .recs
                .insert("chat".into(), plugin_record("finyard.chat", "对话", "ui", "running", ""));

            let st = control::dispatch(this, parse_command("status").unwrap(), window, cx).unwrap();
            assert!(st.contains("finyard.chat"));

            control::dispatch(this, parse_command("split 0 lr").unwrap(), window, cx).unwrap();
            let panes = control::dispatch(this, parse_command("panes").unwrap(), window, cx).unwrap();
            assert!(panes.contains("PANES "));
            assert!(panes.contains("DIVIDERS 0:"));

            let th = control::dispatch(this, parse_command("theme dark").unwrap(), window, cx).unwrap();
            assert_eq!(th, "THEME finyard.dark");
            assert!(this.palette.dark);

            let focused = control::dispatch(this, parse_command("focused").unwrap(), window, cx).unwrap();
            assert_eq!(focused, "FOCUSED 0");

            let mem = control::dispatch(this, parse_command("mem").unwrap(), window, cx).unwrap();
            assert!(mem.starts_with("MEM "));

            let cf = control::dispatch(this, parse_command("quitcf").unwrap(), window, cx).unwrap();
            assert_eq!(cf, "QUITCF closed");

            control::dispatch(this, parse_command("close 1").unwrap(), window, cx).unwrap();
            assert_eq!(this.engine.tree.leaves().len(), 1);
        });
    })
    .unwrap();
}

#[test]
fn virtual_display_selection_and_size_parsing() {
    let displays = vec![
        (DisplayId::new(1), Bounds::new(point(px(0.0), px(0.0)), size(px(1512.0), px(982.0)))),
        (DisplayId::new(17), Bounds::new(point(px(1512.0), px(0.0)), size(px(2560.0), px(1440.0)))),
    ];
    let named = vec![(1u32, "Built-in Retina Display".to_string()), (17u32, "虚拟 16:9".to_string())];

    let hit = virtual_display::pick_virtual_display("virtual", &displays, &named).unwrap();
    assert_eq!(hit.0, DisplayId::new(17));
    assert_eq!(hit.2, "虚拟 16:9");

    let by_name = virtual_display::pick_virtual_display("16:9", &displays, &named).unwrap();
    assert_eq!(by_name.0, DisplayId::new(17));

    // 无命名匹配时 `virtual` 回退到首个非主屏
    let fallback = virtual_display::pick_virtual_display("virtual", &displays, &[]).unwrap();
    assert_eq!(fallback.0, DisplayId::new(17));

    assert_eq!(virtual_display::parse_size_env(Some("1280x800"), (900.0, 600.0)), (1280.0, 800.0));
    assert_eq!(virtual_display::parse_size_env(Some("bad"), (900.0, 600.0)), (900.0, 600.0));
}
