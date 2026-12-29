//! `finyard-app` GPUI + GPUI Kit 固定桌面工作台离屏交互测试套件（`#[gpui_kit::test]`）。
//!
//! 覆盖：55 项主题令牌与明暗切换、固定工作台首屏零旧调试栏、侧边栏折叠与调宽、
//! 4 主视图与 3 设置子页切换、终端底抽屉/右分屏/收起保活与人机边界提示、旧版 v1 `layout.json` 静默迁移、
//! 红点动态显隐与显式默认代理语义、确认框与 Esc 取消（含折叠终端关闭守护）、
//! 三槽 Toast 通知、12 态克制状态恢复卡、无铬声明式/画布宿主、控制协议与虚拟屏定位。

use std::collections::VecDeque;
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
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{DeclOpenView, ShellCommand};
use finyard_shell::theme::Theme;
use finyard_shell::workbench::{
    self, MainView, SLOT_AGENTS, SLOT_CHAT, SLOT_NEEDS, SLOT_SETTINGS_EXAMPLE, SLOT_SETTINGS_PLUGINS, SLOT_SIDEBAR, SLOT_TERM_BASE, SettingsTab, TerminalDock,
    WorkbenchSaved,
};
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

fn default_saved() -> WorkbenchSaved {
    WorkbenchSaved {
        window: (1440.0, 810.0),
        ..WorkbenchSaved::default()
    }
}

fn mount_app(
    cx: &mut TestAppContext,
    win_size: Size<Pixels>,
    saved: WorkbenchSaved,
    session: Option<MockSession>,
) -> (WindowHandle<Root>, Entity<FinyardApp<MockSession>>) {
    cx.update(gpui_kit::init);
    let mut holder = None;
    let window = cx.open_window(win_size, |window: &mut Window, cx: &mut Context<Root>| {
        let view = cx.new(|cx| {
            FinyardApp::new(
                PathBuf::from("/tmp/finyard-test-wb"),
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

    let (window, app) = mount_app(cx, size(px(1440.0), px(810.0)), default_saved(), None);

    cx.read(|cx| {
        let view = app.read(cx);
        assert!(!view.palette.dark);
        assert_eq!(view.engine.theme.id, "finyard.light");
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Light);
    });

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
fn fixed_workbench_navigation_sidebar_terminal_and_zero_legacy_chrome(cx: &mut TestAppContext) {
    let (session, state) = MockSession::new(theme::builtin_theme(false));
    {
        let mut st = state.lock().unwrap();
        for (id, name, close_check) in [
            ("finyard.workspaces", "工作区", false),
            ("finyard.chat", "对话", false),
            ("finyard.needs", "待处理", false),
            ("finyard.term", "终端", true),
            ("finyard.manager", "插件管理", false),
            ("finyard.example", "示例", false),
        ] {
            st.events.push_back(Event::Changed(plugin_record(id, name, "ui", "running", "")));
            st.events.push_back(Event::Host(host::Event::Handshake {
                id: id.into(),
                generation: 1,
                dir: PathBuf::from("/tmp/nonexistent"),
                close_check,
                ms: 1.0,
            }));
        }
        st.events.push_back(Event::Scan("startup"));
    }

    let (window, app) = mount_app(cx, size(px(1440.0), px(810.0)), default_saved(), Some(session));

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| this.pump_now(window, cx));
        window.render_frame(cx);

        // 1. 首屏默认 WorkspaceChat，绝无旧式分屏与每格调试按钮，且未默认打开 manager / example
        let view = app.read(cx);
        assert_eq!(view.engine.workbench.main_view, MainView::WorkspaceChat);
        assert_eq!(view.engine.workbench.terminal_dock, TerminalDock::Collapsed);
        assert!(view.engine.open.contains_key(&SLOT_SIDEBAR));
        assert!(view.engine.open.contains_key(&SLOT_CHAT));
        assert!(view.engine.open.contains_key(&SLOT_NEEDS));
        assert!(!view.engine.open.contains_key(&SLOT_TERM_BASE));
        assert!(!view.engine.open.contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!view.engine.open.contains_key(&SLOT_SETTINGS_EXAMPLE));
        assert_eq!(view.engine.workbench.default_backend, None, "默认未设代理时绝不猜首项");

        for legacy_id in [
            "top-split-lr",
            "top-split-tb",
            "top-status",
            "pane-0-picker",
            "pane-0-restart",
            "pane-0-disable",
            "pane-0-close",
            "pane-0-split-lr",
            "pane-0-split-tb",
        ] {
            assert!(window.try_find(legacy_id).is_none(), "工作台不得残留旧调试控件 {legacy_id}");
        }

        // 新固定外壳元素均存在，且红点在计数为 0 时隐藏
        assert!(window.try_find("wb-sidebar").is_some());
        assert!(window.try_find("wb-nav-needs").is_some());
        assert!(window.try_find("wb-needs-badge").is_none());
        assert!(window.try_find("wb-nav-agents").is_some());
        assert!(window.try_find("wb-nav-settings").is_some());
        assert!(window.try_find("wb-default-agent").is_some());
        assert!(window.try_find("wb-term-dock").is_none());
    })
    .unwrap();

    // 2. 红点动态出现与归零隐藏
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::UpdateNeedsCount(3), window, cx).unwrap();
        });
        window.render_frame(cx);
        assert!(window.try_find("wb-needs-badge").is_some());

        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::UpdateNeedsCount(0), window, cx).unwrap();
        });
        window.render_frame(cx);
        assert!(window.try_find("wb-needs-badge").is_none());
    })
    .unwrap();

    // 3. 切换全部 4 个主视图与 3 个设置子页（验证插件管理与示例按需打开）
    cx.update_window(window.into(), |_, window, cx| {
        window.click("wb-nav-needs", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::NeedsQueue);

        // 点击顶栏「未设默认代理」跳至代理管理页（按需打开 SLOT_AGENTS 复用 finyard.workspaces 声明式视图）
        assert!(!app.read(cx).engine.open.contains_key(&SLOT_AGENTS));
        window.click("wb-default-agent", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::AgentManager);
        assert!(app.read(cx).engine.open.contains_key(&SLOT_AGENTS));

        // 切入设置 -> 常规与回收 -> 插件管理 -> 示例与调试
        window.click("wb-nav-settings", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::Settings(SettingsTab::General));
        assert!(window.try_find("wb-settings-general").is_some());
        assert!(!app.read(cx).engine.open.contains_key(&SLOT_SETTINGS_PLUGINS));

        // 在设置常规页点击空闲回收预设 30 分钟
        window.click("settings-idle-30m", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.idle_stop_secs, 1800);

        window.click("settings-tab-plugins", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::Settings(SettingsTab::Plugins));
        assert!(app.read(cx).engine.open.contains_key(&SLOT_SETTINGS_PLUGINS));
        assert!(!app.read(cx).engine.open.contains_key(&SLOT_SETTINGS_EXAMPLE));

        window.click("settings-tab-example", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::Settings(SettingsTab::Example));
        assert!(app.read(cx).engine.open.contains_key(&SLOT_SETTINGS_EXAMPLE));

        // 点「← 返回工作区对话」回到主对话
        window.click("wb-nav-chat", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.main_view, MainView::WorkspaceChat);
    })
    .unwrap();

    // 4. 展开底抽屉 -> 切右分屏 -> 收起，验证人机边界提示且收起不杀死 SLOT_TERM_BASE
    cx.update_window(window.into(), |_, window, cx| {
        window.click("wb-term-bottom", cx);
        window.render_frame(cx);
        assert!(matches!(app.read(cx).engine.workbench.terminal_dock, TerminalDock::BottomDrawer { .. }));
        let term_slot = app.read(cx).engine.workbench.active_term_slot().expect("展开终端应分配首个标签槽位");
        assert_eq!(term_slot, SLOT_TERM_BASE);
        assert!(app.read(cx).engine.open.contains_key(&term_slot));
        assert!(window.try_find("wb-term-dock").is_some());
        assert!(window.try_find("wb-term-guard").is_some());
        assert!(window.try_find("wb-term-tab-new").is_some());

        window.click("wb-term-right", cx);
        window.render_frame(cx);
        assert!(matches!(app.read(cx).engine.workbench.terminal_dock, TerminalDock::RightSplit { .. }));

        window.click("wb-term-close", cx);
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.terminal_dock, TerminalDock::Collapsed);
        assert!(window.try_find("wb-term-dock").is_none());
        assert!(app.read(cx).engine.open.contains_key(&term_slot), "收起终端绝不能销毁运行中的终端视图");
    })
    .unwrap();

    // 5. 侧边栏宽度拖拽夹紧与折叠/展开
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::ResizeSidebar(340.0), window, cx).unwrap();
            this.run_shell_command(ShellCommand::DragDone, window, cx).unwrap();
        });
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.workbench.sidebar.width, 340.0);

        window.click("wb-sidebar-toggle", cx);
        window.render_frame(cx);
        assert!(app.read(cx).engine.workbench.sidebar.collapsed);
        assert!(window.try_find("wb-sidebar").is_none());

        window.click("wb-sidebar-toggle", cx);
        window.render_frame(cx);
        assert!(!app.read(cx).engine.workbench.sidebar.collapsed);
        assert!(window.try_find("wb-sidebar").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn v1_layout_migration_is_silent_without_error_notice(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("fy-app-v1-mig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let v1 = json!({
        "version": 1,
        "id": "old99887",
        "next_pane": 2,
        "window": { "w": 1320.0, "h": 760.0 },
        "tree": { "pane": 0 },
        "panes": { "0": { "plugin": "finyard.manager" } },
        "focused": 0
    });
    std::fs::write(dir.join("layout.json"), serde_json::to_vec(&v1).unwrap()).unwrap();

    let loaded = workbench::load_workbench_with_status(&dir);
    assert!(loaded.migrated_from_v1);
    assert!(loaded.notice.is_none(), "旧版 v1 layout.json 迁移不得弹损坏通知");
    assert_eq!(loaded.saved.window, (1320.0, 760.0));

    let (_window, app) = mount_app(cx, size(px(1320.0), px(760.0)), loaded.saved, None);
    cx.read(|cx| {
        let view = app.read(cx);
        assert_eq!(view.engine.workbench.main_view, MainView::WorkspaceChat);
        assert!(view.notices.is_empty());
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn confirm_dialog_and_escape_cancel(cx: &mut TestAppContext) {
    let (session, state) = MockSession::new(theme::builtin_theme(false));
    let (window, app) = mount_app(cx, size(px(1200.0), px(760.0)), default_saved(), Some(session));

    // 模拟带 close_check=true 的终端插件握手，展开后折叠，验证退出仍触发 CloseCheck 保护
    {
        let mut st = state.lock().unwrap();
        st.events.push_back(Event::Changed(plugin_record("finyard.term", "终端", "ui", "running", "")));
        st.events.push_back(Event::Scan("startup"));
        st.events.push_back(Event::Host(host::Event::Handshake {
            id: "finyard.term".into(),
            generation: 1,
            dir: PathBuf::from("/tmp/term"),
            close_check: true,
            ms: 5.0,
        }));
    }

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.pump_now(window, cx);
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::BottomDrawer { ratio: 0.35 }), window, cx)
                .unwrap();
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::Collapsed), window, cx)
                .unwrap();
            this.run_shell_command(ShellCommand::RequestClose(Target::Quit), window, cx).unwrap();
        });
    })
    .unwrap();

    let (view_id, req_id) = {
        let st = state.lock().unwrap();
        st.sent
            .iter()
            .rev()
            .find_map(|(_, _, msg)| match msg {
                HostMsg::CloseCheck { view, req } => Some((*view, *req)),
                _ => None,
            })
            .expect("即使终端已折叠，退出时也应发出 HostMsg::CloseCheck")
    };

    state.lock().unwrap().msgs.push_back((
        "finyard.term".into(),
        1,
        PluginMsg::CloseGuard {
            view: view_id,
            req: req_id,
            text: Some("终端里还有前台命令在跑".into()),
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

    // 按 Esc 取消退出
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            assert!(this.handle_key_name("escape", window, cx));
        });
        window.render_frame(cx);
        assert!(app.read(cx).quit_confirm.is_none());
        assert!(window.try_find("quit-confirm-btn-0").is_none());
    })
    .unwrap();
    assert!(!state.lock().unwrap().shutdown_called);

    // 再次请求退出并点确认按钮，完成重核后优雅停机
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
        "finyard.term".into(),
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
        let confirm_btn = app.read(cx).quit_confirm.as_ref().and_then(|c| c.danger).expect("退出确认框应标记危险按钮");
        window.click(format!("quit-confirm-btn-{confirm_btn}"), cx);
        window.render_frame(cx);
    })
    .unwrap();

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
        "finyard.term".into(),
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

    assert!(state.lock().unwrap().shutdown_called, "点击确认并重核后应执行核心优雅停机");
}

#[gpui_kit::test]
fn three_slot_notice_queue_and_dismiss(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1200.0), px(760.0)), default_saved(), None);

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

    cx.update_window(window.into(), |_, window, cx| {
        assert_eq!(app.read(cx).notices.len(), 3);
        assert!(window.try_find(format!("notice-close-{}", keys.0)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.1)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.2)).is_some());
        assert!(window.try_find(format!("notice-close-{}", keys.3)).is_none());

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
    let (window, app) = mount_app(cx, size(px(1200.0), px(760.0)), default_saved(), Some(session));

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
                    .insert("chat".into(), plugin_record("finyard.chat", "对话", kind, st_name, reason));
                this.engine.open.clear();
                cx.notify();
            });
            window.render_frame(cx);

            let stage = app.read(cx).engine.arrange_workbench().stage_rect;
            let visual = app.read(cx).engine.pane_visual(SLOT_CHAT, &stage).unwrap();
            assert_eq!(visual.ui_code, expected_code, "状态 {st_name}/{kind} 应映射到 ui_code={expected_code}");
            assert_eq!(
                window.try_find(format!("slot-{SLOT_CHAT}-primary-action")).is_some(),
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
                .insert("chat".into(), plugin_record("finyard.chat", "对话", "ui", "error", "崩溃"));
            cx.notify();
        });
        window.render_frame(cx);
        window.click(format!("slot-{SLOT_CHAT}-primary-action"), cx);
        window.click(format!("slot-{SLOT_CHAT}-disable-action"), cx);
    })
    .unwrap();

    let actions = state.lock().unwrap().actions.clone();
    assert!(actions.contains(&(Action::Restart, "finyard.chat".into())));
    assert!(actions.contains(&(Action::Disable, "finyard.chat".into())));

    // 验证 unresponsive (ui_code=5) 与 narrow (ui_code=3)
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .reg
                .recs
                .insert("chat".into(), plugin_record("finyard.chat", "对话", "ui", "unresponsive", ""));
            this.engine.open.insert(
                SLOT_CHAT,
                DeclOpenView {
                    view: 1,
                    id: "finyard.chat".into(),
                    generation: 1,
                    size: (900, 700),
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
        let stage = app.read(cx).engine.arrange_workbench().stage_rect;
        assert_eq!(app.read(cx).engine.pane_visual(SLOT_CHAT, &stage).unwrap().ui_code, 5);
        assert!(window.try_find(format!("slot-{SLOT_CHAT}-primary-action")).is_some());

        app.update(cx, |this, cx| {
            this.engine.ui_mins.insert("finyard.chat".into(), (2400.0, 1600.0));
            cx.notify();
        });
        window.render_frame(cx);
        let stage = app.read(cx).engine.arrange_workbench().stage_rect;
        assert_eq!(app.read(cx).engine.pane_visual(SLOT_CHAT, &stage).unwrap().ui_code, 3);
    })
    .unwrap();
}

#[gpui_kit::test]
fn declarative_and_canvas_skeleton_views(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1440.0), px(810.0)), default_saved(), None);

    // 1. 无铬主舞台声明式对话流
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
            assert!(decl.apply_tree(&tree).unwrap().problems.is_empty());
            assert!(
                decl.apply_feed(
                    "lines",
                    &ListOp::Reset {
                        reset: vec![
                            json!({ "type": "user", "key": "u1", "text": "你好" }),
                            json!({ "type": "reply", "key": "r1", "text": "已收到" }),
                        ],
                    },
                )
                .unwrap()
                .problems
                .is_empty()
            );
            this.engine.open.insert(
                SLOT_CHAT,
                DeclOpenView {
                    view: 1,
                    id: "finyard.chat".into(),
                    generation: 1,
                    size: (1100, 760),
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
        assert!(window.try_find("pane-2-restart").is_none(), "运行态不得出现旧调试栏");
        assert_eq!(app.read(cx).engine.open[&SLOT_CHAT].decl.feed.as_ref().unwrap().rows.len(), 2);
    })
    .unwrap();

    // 2. 展开终端停靠区承载画布型视图
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::BottomDrawer { ratio: 0.35 }), window, cx)
                .unwrap();
            let mut decl = finyard_shell::decl_state::DeclViewState::new();
            let tree = json!({
                "type": "page",
                "key": "root",
                "children": [
                    { "type": "canvas", "key": "screen" }
                ]
            });
            assert!(decl.apply_tree(&tree).unwrap().problems.is_empty());
            let term_slot = this.engine.workbench.active_term_slot().unwrap_or(SLOT_TERM_BASE);
            this.engine.open.insert(
                term_slot,
                DeclOpenView {
                    view: 2,
                    id: "finyard.term".into(),
                    generation: 1,
                    size: (1100, 260),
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
        assert!(window.try_find("wb-term-dock").is_some());
        assert_eq!(app.read(cx).canvas_meta[&(2, "screen".into())].width, 1920);
    })
    .unwrap();
}

#[gpui_kit::test]
fn control_protocol_dispatch_end_to_end(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx, size(px(1440.0), px(810.0)), default_saved(), None);

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .reg
                .recs
                .insert("chat".into(), plugin_record("finyard.chat", "对话", "ui", "running", ""));

            let st = control::dispatch(this, parse_command("status").unwrap(), window, cx).unwrap();
            assert!(st.contains("finyard.chat"));

            // 固定工作台 wb_state / wb_view / wb_term / wb_sidebar 全链路
            let wb0 = control::dispatch(this, parse_command("wb_state").unwrap(), window, cx).unwrap();
            let v0: Value = serde_json::from_str(wb0.strip_prefix("WB_STATE ").unwrap()).unwrap();
            assert_eq!(v0["main_view"], "workspace_chat");
            assert_eq!(v0["terminal_dock"], "collapsed");
            assert_eq!(v0["legacy_pane_chrome"], false);

            control::dispatch(this, parse_command("wb_view settings:plugins").unwrap(), window, cx).unwrap();
            control::dispatch(this, parse_command("wb_term bottom 0.36").unwrap(), window, cx).unwrap();
            control::dispatch(this, parse_command("wb_sidebar 300").unwrap(), window, cx).unwrap();

            let wb1 = control::dispatch(this, parse_command("wb_state").unwrap(), window, cx).unwrap();
            let v1: Value = serde_json::from_str(wb1.strip_prefix("WB_STATE ").unwrap()).unwrap();
            assert_eq!(v1["main_view"], "settings:plugins");
            assert_eq!(v1["terminal_dock"], "bottom");
            assert_eq!(v1["sidebar_width"], 300.0);

            // 旧式自由分屏命令在固定工作台下明确拒绝
            assert!(control::dispatch(this, parse_command("split 0 lr").unwrap(), window, cx).is_err());

            let panes = control::dispatch(this, parse_command("panes").unwrap(), window, cx).unwrap();
            assert!(panes.contains("PANES "));
            assert!(panes.contains("DIVIDERS "));

            let th = control::dispatch(this, parse_command("theme dark").unwrap(), window, cx).unwrap();
            assert_eq!(th, "THEME finyard.dark");
            assert!(this.palette.dark);

            let mem = control::dispatch(this, parse_command("mem").unwrap(), window, cx).unwrap();
            assert!(mem.starts_with("MEM "));

            let cf = control::dispatch(this, parse_command("quitcf").unwrap(), window, cx).unwrap();
            assert_eq!(cf, "QUITCF closed");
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

    let fallback = virtual_display::pick_virtual_display("virtual", &displays, &[]).unwrap();
    assert_eq!(fallback.0, DisplayId::new(17));

    assert_eq!(virtual_display::parse_size_env(Some("1280x800"), (900.0, 600.0)), (1280.0, 800.0));
    assert_eq!(virtual_display::parse_size_env(Some("bad"), (900.0, 600.0)), (900.0, 600.0));
}
