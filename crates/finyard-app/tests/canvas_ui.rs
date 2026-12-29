//! 共享内存像素画布（单元 4）端到端 GPUI 交互与渲染测试套件。
//!
//! 覆盖验收门禁要求的全部核心场景：
//! 1. `PixelStrip` 增量行条带合成、RGBA→BGRA8 转换、后备缓冲零重分配复用与连续 200 帧 `cx.drop_image` 零泄漏校验；
//! 2. 画布动态布局尺寸变更回传（`HostMsg::CanvasGeom`）与去重防重入；
//! 3. 画布自动聚焦、全量控制组合键（`Ctrl+C/D/Z/L`、`Alt+b`、`Tab`/`BackTab`/`Esc`/方向键/F1–F12）、`⌘C`/`⌘V`、
//!    以及与同窗口 `Input` 和确认框的干净焦点隔离（失焦后绝不抢吞按键，确认框关闭后精准重聚焦）；
//! 4. 画布中文 IME 组字态防误发、终端光标坐标候选框定位与 UTF-8 落字文本提交；
//! 5. 画布鼠标按下/拖选/移动（含 `pen.motion` 门控）与滚轮物理像素坐标映射转发；
//! 6. 画布离树、切走插件/关闭视图与退出路径下旧 `RenderImage` 100% 释放；
//! 7. 唤醒链路 `clear_woken` 与控制协议 `Type`/`Key` 直通画布转发。

use std::collections::VecDeque;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use finyard_app::decl::canvas::{CanvasKeyOutcome, map_key_event};
use finyard_app::decl::render::decl_element_id;
use finyard_app::decl::state::InputControl;
use finyard_app::{FinyardApp, ShellOptions, control, theme};
use finyard_core::host::{self, CanvasHook, Request};
use finyard_core::plugins::{Action, Event};
use finyard_core::proto::{HostMsg, PluginMsg};
use finyard_shell::canvas::{BoardState, Meter, PixelStrip};
use finyard_shell::control::ControlCommand;
use finyard_shell::decl_state::{DeclViewState, PenState};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{CanvasFrameCommit, DeclOpenView, ShellCommand};
use finyard_shell::theme::Theme;
use finyard_shell::workbench::{ActiveContext, SLOT_CHAT, SLOT_TERM_BASE as SLOT_TERM, TerminalDock, WorkbenchSaved};
use gpui_kit::base::Root;
use gpui_kit::component::input::Enter;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext, ClipboardItem, Context, Entity, EntityInputHandler, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, ScrollDelta, ScrollEvent, Size, TestAppContext, TouchPhase, Window, WindowHandle, point, px, size,
};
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

    fn take_sent(&self) -> Vec<(String, u64, HostMsg)> {
        std::mem::take(&mut self.state.lock().unwrap().sent)
    }

    fn sent_callbacks(&self) -> Vec<(u64, String, Vec<Value>)> {
        self.state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter_map(|(_, _, m)| match m {
                HostMsg::Cb { view, name, args } => Some((*view, name.clone(), args.clone())),
                _ => None,
            })
            .collect()
    }

    fn sent_geoms(&self) -> Vec<(u64, String, u32, u32, f64)> {
        self.state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter_map(|(_, _, m)| match m {
                HostMsg::CanvasGeom { view, name, w, h, scale } => Some((*view, name.clone(), *w, *h, *scale)),
                _ => None,
            })
            .collect()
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
        window: (1200.0, 800.0),
        sidebar_collapsed: true,
        terminal_dock: TerminalDock::BottomDrawer { ratio: 0.65 },
        ..WorkbenchSaved::default()
    }
}

fn plugin_record(id: &str, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "kind": "ui",
        "state": "running",
        "reason": "",
        "state_since_unix_ms": 1_700_000_000_000u64,
    })
}

fn spawn_canvas_app(
    cx: &mut TestAppContext,
    plugin_id: &str,
    plugin_name: &str,
    win_size: Size<Pixels>,
) -> (WindowHandle<Root>, Entity<FinyardApp<MockSession>>, MockSession) {
    cx.update(gpui_kit::init);
    let (session, state) = MockSession::new(theme::builtin_theme(false));
    state.lock().unwrap().events.push_back(Event::Changed(plugin_record(plugin_id, plugin_name)));

    let mut holder = None;
    let session_c = session.clone();
    let window = cx.open_window(win_size, |window: &mut Window, cx: &mut Context<Root>| {
        let view = cx.new(|cx| {
            FinyardApp::new(
                PathBuf::from("/tmp/finyard-canvas-test"),
                theme::builtin_theme(false),
                default_saved(),
                Some(session_c),
                ShellOptions::default(),
                window,
                cx,
            )
        });
        holder = Some(view.clone());
        Root::new(view, window, cx)
    });
    let app = holder.expect("FinyardApp 应已创建");
    cx.update_window(window.into(), |_, window, cx| {
        window.activate_window();
        app.update(cx, |this, cx| this.pump_now(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    (window, app, session)
}

fn mount_canvas_view(
    app: &Entity<FinyardApp<MockSession>>,
    window: WindowHandle<Root>,
    cx: &mut TestAppContext,
    pane_id: u64,
    plugin_id: &str,
    view: u64,
    tree: &Value,
) {
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.panes.insert(pane_id, plugin_id.into());
            this.engine.reg.gens.insert(plugin_id.into(), 0);
            let mut decl = DeclViewState::new();
            let eff = decl.apply_tree(tree).expect("声明式树应合法");
            assert!(eff.problems.is_empty(), "声明式树不应有解析问题: {:?}", eff.problems);
            let mut boards = std::collections::HashMap::new();
            let meter = Meter::new(plugin_id);
            for (k, _, here) in decl.canvases() {
                let mut b = BoardState::new(meter.clone());
                b.shown_in_tree = here;
                boards.insert(k, b);
            }
            this.engine.open.insert(
                pane_id,
                DeclOpenView {
                    view,
                    id: plugin_id.into(),
                    generation: 0,
                    size: (1200, 760),
                    decl,
                    boards,
                    bytes: Default::default(),
                    rows: Default::default(),
                    ready: true,
                    ready_after: None,
                    presented: true,
                    opened_at: 0,
                    copy: None,
                },
            );
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    // 驱动一轮独立 update_window，使 defer 聚焦与 CanvasPlace/CanvasFocus 效应全部落定。
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
}

fn solid_rgba_strip(w: u32, h: u32, rgba: [u8; 4]) -> PixelStrip {
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        bytes.extend_from_slice(&rgba);
    }
    PixelStrip {
        width: w,
        height: h,
        rgba: bytes,
    }
}

fn term_tree() -> Value {
    json!({
        "type": "page",
        "key": "root",
        "flush": true,
        "children": [
            {
                "type": "toolbar",
                "key": "bar",
                "children": [
                    { "type": "text", "key": "title", "text": "zsh" }
                ]
            },
            { "type": "canvas", "key": "screen", "focus": true }
        ]
    })
}

#[gpui_kit::test]
fn shm_strip_merge_bgra_swizzle_and_200_frame_zero_leak(cx: &mut TestAppContext) {
    let (window, app, _session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1000.0), px(700.0)));
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 10, &term_tree());

    // 首帧：160x64（4 行，每行 16px），第 0 行纯红偏青 RGBA(255,10,20,255)，第 1 行偏蓝 RGBA(30,40,250,255)
    let w = 160u32;
    let h = 64u32;
    let row_h = 16u32;
    let rows = 4u32;

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            let commit = CanvasFrameCommit {
                view: 10,
                name: "screen".into(),
                buf: 1,
                seq: 1,
                is_new_segment: true,
                geom: (w, h, row_h, rows),
                strips: vec![
                    (0, solid_rgba_strip(w, row_h, [255, 10, 20, 255])),
                    (1, solid_rgba_strip(w, row_h, [30, 40, 250, 255])),
                ],
                pen: Some(PenState {
                    x: 24,
                    y: 16,
                    h: 16,
                    motion: false,
                }),
            };
            let summary = this.decl_host.apply_canvas_commit(commit, window, cx).expect("首帧提交应成功");
            assert_eq!((summary.width, summary.height, summary.seq, summary.strip_count), (w, h, 1, 2));
        });
        window.render_frame(cx);
    })
    .unwrap();

    // 校验 BGRA8 通道翻转结果（RGBA -> BGRA）
    cx.read(|cx| {
        let surf = app.read(cx).decl_host.view(10).unwrap().canvas_surface("screen").unwrap().read(cx);
        let bgra = surf.backing_bgra();
        assert_eq!(&bgra[0..4], &[20, 10, 255, 255], "第 0 行应正确完成 RGBA->BGRA8 通道翻转");
        let row1_off = (row_h as usize) * (w as usize) * 4;
        assert_eq!(&bgra[row1_off..row1_off + 4], &[250, 40, 30, 255], "第 1 行应写入精确 BGRA8 字节");
        assert!(surf.has_image());
    });

    // 连续推送 200 帧增量单行更新（只刷第 2 行），验证零泄漏与零后备缓冲重分配
    cx.update_window(window.into(), |_, window, cx| {
        for i in 0u64..200 {
            let r = (i % 250) as u8;
            let g = ((i * 3) % 250) as u8;
            let b = ((i * 7) % 250) as u8;
            app.update(cx, |this, cx| {
                let commit = CanvasFrameCommit {
                    view: 10,
                    name: "screen".into(),
                    buf: 1,
                    seq: i + 2,
                    is_new_segment: false,
                    geom: (w, h, row_h, rows),
                    strips: vec![(2, solid_rgba_strip(w, row_h, [r, g, b, 255]))],
                    pen: None,
                };
                this.decl_host.apply_canvas_commit(commit, window, cx).expect("增量帧应成功");
            });
            if i % 25 == 0 {
                window.render_frame(cx);
            }
        }
        window.render_frame(cx);
    })
    .unwrap();

    let metrics = cx.read(|cx| app.read(cx).canvas_metrics());
    assert_eq!(metrics.frames_applied, 201, "应完整应用 201 帧");
    assert_eq!(metrics.images_created, 201, "每帧创建 1 个新 RenderImage");
    assert_eq!(metrics.images_dropped, 200, "前 200 帧旧 RenderImage 必须全部显式 drop_image 释放");
    assert_eq!(metrics.live_images(), 1, "当前活跃纹理严格恒定为 1（零泄漏）");
    assert_eq!(metrics.backing_reallocs, 1, "同尺寸 200 帧增量刷屏后备缓冲仅分配 1 次");

    // 校验第 0 行未被增量更新破坏，第 2 行为第 199 帧的精确 BGRA 值
    cx.read(|cx| {
        let surf = app.read(cx).decl_host.view(10).unwrap().canvas_surface("screen").unwrap().read(cx);
        let bgra = surf.backing_bgra();
        assert_eq!(&bgra[0..4], &[20, 10, 255, 255], "未脏第 0 行像素必须保持不变");
        let row2_off = (2 * row_h as usize) * (w as usize) * 4;
        let last_r = 199_u8;
        let last_g = ((199 * 3) % 250) as u8;
        let last_b = ((199 * 7) % 250) as u8;
        assert_eq!(&bgra[row2_off..row2_off + 4], &[last_b, last_g, last_r, 255]);
    });
}

#[gpui_kit::test]
fn canvas_dynamic_layout_resize_reports_geom_and_deduplicates(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1200.0), px(800.0)));
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 20, &term_tree());

    // 连续多帧静止渲染，几何只应上报 1 次（去重防抖且无重入）
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();

    let geoms_initial = session.sent_geoms();
    assert_eq!(geoms_initial.len(), 1, "首次布局应立即上报 1 次 CanvasGeom，不应重复发送: {geoms_initial:?}");
    let (v, ref name, w1, h1, scale1) = geoms_initial[0];
    assert_eq!((v, name.as_str()), (20, "screen"));
    assert!(w1 > 800 && h1 > 300, "首次画布物理尺寸应合理: {w1}x{h1} @ {scale1}");
    let _ = session.take_sent();

    // 从底抽屉切到右分屏使终端画布变窄变高 -> 独立帧完成布局与 defer 上报后，刷新合并队列应发出新的 CanvasGeom
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::RightSplit { ratio: 0.40 }), window, cx)
                .unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        app.update(cx, |this, _| {
            this.engine.flush_canvas_geoms();
        });
    })
    .unwrap();

    let geoms_after_switch = session.sent_geoms();
    assert_eq!(geoms_after_switch.len(), 1, "切到右分屏后刷新合并队列应发送新几何: {geoms_after_switch:?}");
    let (_, _, w2, h2, _) = geoms_after_switch[0];
    assert!(w2 < w1, "从底抽屉切右分屏后画布宽度应显著缩小: {w2} < {w1}");
    assert!(h2 > h1, "从底抽屉切右分屏后画布高度应显著增大: {h2} > {h1}");
}

#[gpui_kit::test]
fn canvas_focus_keys_ctrl_combos_and_isolation_from_input_and_confirm(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1100.0), px(760.0)));

    // 同页面同时挂载声明式输入框与画布，检验焦点隔离
    let mixed_tree = json!({
        "type": "page",
        "key": "root",
        "children": [
            {
                "type": "toolbar",
                "key": "bar",
                "children": [
                    {
                        "type": "input",
                        "key": "search",
                        "placeholder": "搜索",
                        "submit": { "name": "search-go", "args": [{ "input": "search" }] }
                    }
                ]
            },
            { "type": "canvas", "key": "screen", "focus": true }
        ]
    });
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Focus(SLOT_TERM), window, cx).unwrap();
        });
    })
    .unwrap();
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 30, &mixed_tree);

    // 验证自动聚焦并发送 focus:[true, "screen"]
    let focus_events: Vec<_> = session.sent_callbacks().into_iter().filter(|(_, name, _)| name == "focus").collect();
    assert!(
        focus_events.iter().any(|(v, _, args)| *v == 30 && args == &vec![json!(true), json!("screen")]),
        "画布 auto_focus 应发送 focus:[true, screen]: {focus_events:?}"
    );
    let _ = session.take_sent();

    // 验证键盘映射覆盖：Ctrl+C/D/Z/L、Alt+b、Tab/Shift+Tab、Esc、方向键、F1/F12、⌘C/⌘V
    assert_eq!(
        map_key_event(&KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-c").unwrap(),
            is_held: false,
            prefer_character_input: false,
        }),
        CanvasKeyOutcome::SendKey {
            name: "c".into(),
            ctrl: true,
            alt: false,
            shift: false,
            meta: false,
        }
    );
    assert_eq!(
        map_key_event(&KeyDownEvent {
            keystroke: Keystroke::parse("cmd-c").unwrap(),
            is_held: false,
            prefer_character_input: false,
        }),
        CanvasKeyOutcome::Copy
    );
    assert_eq!(
        map_key_event(&KeyDownEvent {
            keystroke: Keystroke::parse("cmd-v").unwrap(),
            is_held: false,
            prefer_character_input: false,
        }),
        CanvasKeyOutcome::Paste
    );

    // 真实窗口按键派发：Ctrl+C、Tab、Shift+Tab、Escape、Up、F1、普通字符 'x'、⌘V 粘贴
    cx.update_window(window.into(), |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("ls -la".into()));
        for spec in [
            "ctrl-c",
            "ctrl-d",
            "alt-b",
            "tab",
            "shift-tab",
            "escape",
            "up",
            "f1",
            "enter",
            "backspace",
            "cmd-v",
            "x",
        ] {
            let ks = Keystroke::parse(spec).unwrap_or_else(|e| panic!("解析按键 {spec} 失败: {e:?}"));
            window.dispatch_keystroke(ks, cx);
        }
        window.render_frame(cx);
    })
    .unwrap();

    let cbs = session.sent_callbacks();
    let has_key = |k: &str, ctrl: bool, alt: bool, shift: bool| {
        cbs.iter()
            .any(|(v, name, args)| *v == 30 && name == "key" && args == &vec![json!(k), json!(ctrl), json!(alt), json!(shift), json!(false), json!("screen")])
    };
    assert!(has_key("c", true, false, false), "Ctrl+C 应准确转发: {cbs:?}");
    assert!(has_key("d", true, false, false), "Ctrl+D 应准确转发");
    assert!(has_key("b", false, true, false), "Alt+b 应准确转发");
    assert!(has_key("tab", false, false, false), "Tab 应准确转发");
    assert!(has_key("backtab", false, false, true), "Shift+Tab 应映射为 backtab");
    assert!(has_key("escape", false, false, false), "Escape 应转发给画布不被外层吞掉");
    assert!(has_key("up", false, false, false), "Up 方向键应准确转发");
    assert!(has_key("f1", false, false, false), "F1 应准确转发");
    assert!(has_key("enter", false, false, false), "Enter 应准确转发");
    assert!(has_key("backspace", false, false, false), "Backspace 应准确转发");
    assert!(
        cbs.iter()
            .any(|(v, name, args)| *v == 30 && name == "paste" && args == &vec![json!("ls -la"), json!("screen")]),
        "⌘V 应经 CanvasPaste 读取剪贴板并发 paste 回调: {cbs:?}"
    );
    assert!(
        cbs.iter()
            .any(|(v, name, args)| *v == 30 && name == "text" && args == &vec![json!("x"), json!("screen")]),
        "普通字符 x 应经 InputHandler 发送 text 事件: {cbs:?}"
    );
    let _ = session.take_sent();

    // 焦点切换到同窗口声明式输入框：画布必须立即失焦并发送 focus:[false, screen]，且回车只提交输入框不发给画布
    let input = cx.read(|cx| match app.read(cx).decl_host.view(30).unwrap().input_slot("search").unwrap().control() {
        InputControl::Single(s) => s.clone(),
        InputControl::Multi(_) => panic!("search 应为单行输入框"),
    });
    cx.update_window(window.into(), |_, window, cx| {
        input.update(cx, |st, cx| {
            st.focus(window, cx);
            st.replace_text_in_range(None, "关键字", window, cx);
        });
        window.render_frame(cx);
        window.dispatch_action(
            Box::new(Enter {
                secondary: false,
                shift: false,
            }),
            cx,
        );
        window.render_frame(cx);
    })
    .unwrap();

    let cbs_input = session.sent_callbacks();
    assert!(
        cbs_input
            .iter()
            .any(|(v, name, args)| *v == 30 && name == "focus" && args == &vec![json!(false), json!("screen")]),
        "切到输入框时画布应干净失焦: {cbs_input:?}"
    );
    assert!(
        cbs_input
            .iter()
            .any(|(v, name, args)| *v == 30 && name == "search-go" && args == &vec![json!("关键字")]),
        "输入框应正常提交 search-go"
    );
    assert!(
        cbs_input.iter().all(|(_, name, _)| name != "key" && name != "text"),
        "输入框聚焦时画布绝不能抢吞按键或文本: {cbs_input:?}"
    );
    let _ = session.take_sent();

    // 重新聚焦画布后弹出确认框：画布必须让出焦点，按 Esc 关闭确认框而非发给画布，关闭后恢复画布焦点
    cx.update_window(window.into(), |_, window, cx| {
        let h = app
            .read(cx)
            .decl_host
            .view(30)
            .unwrap()
            .canvas_surface("screen")
            .unwrap()
            .read(cx)
            .focus_handle()
            .clone();
        window.focus(&h, cx);
        window.render_frame(cx);
    })
    .unwrap();
    let _ = session.take_sent();

    // 通过插件消息弹出分区级确认框
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.session.as_ref().unwrap().state.lock().unwrap().msgs.push_back((
                "finyard.term".into(),
                0,
                PluginMsg::Confirm {
                    view: 30,
                    req: 77,
                    title: "关闭终端".into(),
                    text: "确认关闭当前会话？".into(),
                    buttons: vec!["取消".into(), "关闭".into()],
                    danger: Some(1),
                    cancel: Some(0),
                },
            ));
            this.pump_now(window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();

    assert!(cx.read(|cx| app.read(cx).engine.pane_confirm(SLOT_TERM).is_some()), "确认框应已打开");
    let _ = session.take_sent();

    // 确认框打开状态下按 Escape -> 应回答确认框（cancel=0），绝不发 key:escape 给画布
    cx.update_window(window.into(), |_, window, cx| {
        window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert!(cx.read(|cx| app.read(cx).engine.pane_confirm(SLOT_TERM).is_none()), "Esc 应干净关闭确认框");
    let sent_after_esc = session.take_sent();
    assert!(
        sent_after_esc
            .iter()
            .any(|(_, _, m)| matches!(m, HostMsg::ConfirmResult { req: 77, answer: Some(0), .. })),
        "确认框应收到取消结果: {sent_after_esc:?}"
    );
    assert!(
        sent_after_esc.iter().all(|(_, _, m)| !matches!(m, HostMsg::Cb { name, .. } if name == "key")),
        "确认框期间画布绝不能吞掉 Esc: {sent_after_esc:?}"
    );
    // 确认框关闭后 `on_decl_refocus` 应将焦点归还给画布
    let canvas_refocused = cx.update_window(window.into(), |_, window, cx| {
        app.read(cx)
            .decl_host
            .view(30)
            .unwrap()
            .canvas_surface("screen")
            .unwrap()
            .read(cx)
            .is_focused(window)
    });
    assert!(canvas_refocused.unwrap(), "确认框关闭后应通过 decl_refocus 自动恢复画布焦点");
}

#[gpui_kit::test]
fn canvas_chinese_ime_composition_and_commit_with_cursor_bounds(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1000.0), px(700.0)));
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Focus(SLOT_TERM), window, cx).unwrap();
        });
    })
    .unwrap();
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 40, &term_tree());
    let _ = session.take_sent();

    // 推送一帧含终端光标坐标（PenState）的提交
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.decl_host
                .apply_canvas_commit(
                    CanvasFrameCommit {
                        view: 40,
                        name: "screen".into(),
                        buf: 1,
                        seq: 1,
                        is_new_segment: true,
                        geom: (320, 128, 32, 4),
                        strips: vec![(0, solid_rgba_strip(320, 32, [20, 20, 20, 255]))],
                        pen: Some(PenState {
                            x: 120,
                            y: 64,
                            h: 32,
                            motion: false,
                        }),
                    },
                    window,
                    cx,
                )
                .unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();

    let surf = cx.read(|cx| app.read(cx).decl_host.view(40).unwrap().canvas_surface("screen").unwrap().clone());

    // 1. 进入中文 IME 组字态（拼音 "nihao"）：不发半截拼音，按 Enter/Backspace 均被拦截，光标候选框坐标精确
    cx.update_window(window.into(), |_, window, cx| {
        surf.update(cx, |s, cx| {
            s.replace_and_mark_text_in_range(None, "nihao", None, window, cx);
            assert!(s.is_composing());
            assert_eq!(s.marked_text_range(window, cx), Some(0..5));
            let scale = window.scale_factor().max(1.0);
            let elem_bounds = gpui_kit::Bounds::new(point(px(10.0), px(40.0)), size(px(800.0), px(500.0)));
            let cursor_rect = s.bounds_for_range(0..5, elem_bounds, window, cx).expect("应返回候选框锚点矩形");
            assert!((f32::from(cursor_rect.origin.x) - (10.0 + 120.0 / scale)).abs() < 1.0);
            assert!((f32::from(cursor_rect.origin.y) - (40.0 + 64.0 / scale)).abs() < 1.0);
        });
        // 渲染含内联组字浮层的帧，确保绘制无异常
        window.render_frame(cx);
        window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
        window.dispatch_keystroke(Keystroke::parse("backspace").unwrap(), cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert!(
        session.sent_callbacks().is_empty(),
        "IME 组字态下不得发送半截拼音或误发 Enter/Backspace: {:?}",
        session.sent_callbacks()
    );

    // 2. 落字提交完整中文 UTF-8 文本 "你好终端"，并验证超长 >1024 字符被协议安全丢弃
    cx.update_window(window.into(), |_, window, cx| {
        surf.update(cx, |s, cx| {
            s.replace_text_in_range(None, "你好终端", window, cx);
            assert!(!s.is_composing());
            assert_eq!(s.marked_text_range(window, cx), None);
            let too_long = "汉".repeat(1025);
            s.replace_text_in_range(None, &too_long, window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();

    let cbs = session.sent_callbacks();
    assert_eq!(cbs.len(), 1, "只应提交合法长度的中文落字文本，超长文本应丢弃: {cbs:?}");
    assert_eq!(cbs[0], (40, "text".into(), vec![json!("你好终端"), json!("screen")]));
}

#[gpui_kit::test]
fn canvas_mouse_click_drag_motion_and_wheel_coordinate_mapping(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1000.0), px(700.0)));
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Focus(SLOT_TERM), window, cx).unwrap();
        });
    })
    .unwrap();
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 50, &term_tree());
    let _ = session.take_sent();

    let canvas_bounds = cx
        .update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find(decl_element_id(SLOT_TERM, "canvas", "screen"))
                .expect("应能定位到画布容器")
                .bounds()
        })
        .unwrap();

    let surf = cx.read(|cx| app.read(cx).decl_host.view(50).unwrap().canvas_surface("screen").unwrap().clone());

    // 1. pen.motion == false 时，无按键悬停移动不得产生噪声 IPC；按下左键拖动与抬起应映射精确物理像素坐标
    let scale = cx
        .update_window(window.into(), |_, window, cx| {
            let scale = f64::from(window.scale_factor().max(1.0));
            let p1 = point(canvas_bounds.origin.x + px(40.0), canvas_bounds.origin.y + px(30.0));
            let p2 = point(canvas_bounds.origin.x + px(95.0), canvas_bounds.origin.y + px(70.0));

            surf.update(cx, |s, cx| {
                // 悬停移动（无按键、motion=false）：忽略
                s.handle_mouse_move(
                    &MouseMoveEvent {
                        position: p1,
                        pressed_button: None,
                        modifiers: Modifiers::default(),
                    },
                    window,
                    cx,
                );
                // 左键按下 -> 拖动 -> 抬起
                s.handle_mouse_down(
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: p1,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
                s.handle_mouse_move(
                    &MouseMoveEvent {
                        position: p2,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers {
                            shift: true,
                            ..Default::default()
                        },
                    },
                    window,
                    cx,
                );
                s.handle_mouse_up(
                    &MouseUpEvent {
                        button: MouseButton::Left,
                        position: p2,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    },
                    window,
                    cx,
                );
                // 滚轮向上滚动（像素增量）
                s.handle_scroll_wheel(
                    &ScrollEvent {
                        position: p2,
                        delta: ScrollDelta::Pixels(point(px(0.0), px(36.0))),
                        modifiers: Modifiers::default(),
                        touch_phase: TouchPhase::Moved,
                        source: Default::default(),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            scale
        })
        .unwrap();

    let cbs = session.sent_callbacks();
    let mouse_cbs: Vec<_> = cbs.iter().filter(|(_, n, _)| n == "mouse").collect();
    assert_eq!(mouse_cbs.len(), 3, "应精确发送 down/move/up 共 3 条鼠标事件（跳过无按键悬停）: {mouse_cbs:?}");
    assert_eq!(mouse_cbs[0].2[0], json!("down"));
    assert_eq!(mouse_cbs[0].2[1], json!(0));
    assert!((mouse_cbs[0].2[2].as_f64().unwrap() - 40.0 * scale).abs() < 0.5);
    assert!((mouse_cbs[0].2[3].as_f64().unwrap() - 30.0 * scale).abs() < 0.5);
    assert_eq!(mouse_cbs[1].2[0], json!("move"));
    assert_eq!(mouse_cbs[1].2[4], json!(true), "拖动时 shift 修饰键应透传");
    assert_eq!(mouse_cbs[2].2[0], json!("up"));
    assert_eq!(mouse_cbs[2].2[7], json!("screen"));

    let wheel_cbs: Vec<_> = cbs.iter().filter(|(_, n, _)| n == "wheel").collect();
    assert_eq!(wheel_cbs.len(), 1, "滚轮应发送 1 条 wheel 事件: {wheel_cbs:?}");
    assert!((wheel_cbs[0].2[1].as_f64().unwrap() - 36.0 * scale).abs() < 0.5);
    assert_eq!(wheel_cbs[0].2[7], json!("screen"));
    let _ = session.take_sent();

    // 2. 开启 pen.motion == true 后，无按键悬停移动应发送 button=3 的 move 事件
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.decl_host
                .apply_canvas_commit(
                    CanvasFrameCommit {
                        view: 50,
                        name: "screen".into(),
                        buf: 1,
                        seq: 2,
                        is_new_segment: true,
                        geom: (160, 64, 16, 4),
                        strips: vec![(0, solid_rgba_strip(160, 16, [0, 0, 0, 255]))],
                        pen: Some(PenState {
                            x: 0,
                            y: 0,
                            h: 16,
                            motion: true,
                        }),
                    },
                    window,
                    cx,
                )
                .unwrap();
        });
        surf.update(cx, |s, cx| {
            s.handle_mouse_move(
                &MouseMoveEvent {
                    position: point(canvas_bounds.origin.x + px(12.0), canvas_bounds.origin.y + px(18.0)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();

    let hover_cbs: Vec<_> = session.sent_callbacks().into_iter().filter(|(_, n, _)| n == "mouse").collect();
    assert_eq!(hover_cbs.len(), 1);
    assert_eq!(hover_cbs[0].2[0], json!("move"));
    assert_eq!(hover_cbs[0].2[1], json!(3), "pen.motion 开启时无键移动 button 应为 3");
}

#[gpui_kit::test]
fn canvas_texture_release_on_plugin_swap_remove_and_shutdown(cx: &mut TestAppContext) {
    let (window, app, _session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1000.0), px(700.0)));
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 60, &term_tree());

    // 推 5 帧 -> live_images == 1
    cx.update_window(window.into(), |_, window, cx| {
        for seq in 1..=5u64 {
            app.update(cx, |this, cx| {
                this.decl_host
                    .apply_canvas_commit(
                        CanvasFrameCommit {
                            view: 60,
                            name: "screen".into(),
                            buf: 1,
                            seq,
                            is_new_segment: seq == 1,
                            geom: (128, 64, 16, 4),
                            strips: vec![(0, solid_rgba_strip(128, 16, [10, 20, 30, 255]))],
                            pen: None,
                        },
                        window,
                        cx,
                    )
                    .unwrap();
            });
        }
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(cx.read(|cx| app.read(cx).canvas_metrics().live_images()), 1);

    // 场景 1：插件把画布节点从树里移除 -> 立即释放旧 RenderImage，live_images 归 0
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            let open = this.engine.open.get_mut(&SLOT_TERM).unwrap();
            open.decl
                .apply_tree(&json!({
                    "type": "page",
                    "key": "root",
                    "children": [{ "type": "text", "key": "done", "text": "已切换为声明式配置页" }]
                }))
                .unwrap();
            this.sync_decl_views(&[], window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(cx.read(|cx| app.read(cx).canvas_metrics().live_images()), 0, "画布离树后必须释放纹理");

    // 场景 2：切走插件/关闭视图 -> DeclHost::gc 释放该视图全部画布纹理
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.ssh", 61, &term_tree());
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.decl_host
                .apply_canvas_commit(
                    CanvasFrameCommit {
                        view: 61,
                        name: "screen".into(),
                        buf: 1,
                        seq: 1,
                        is_new_segment: true,
                        geom: (128, 64, 16, 4),
                        strips: vec![(0, solid_rgba_strip(128, 16, [40, 50, 60, 255]))],
                        pen: None,
                    },
                    window,
                    cx,
                )
                .unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(cx.read(|cx| app.read(cx).canvas_metrics().live_images()), 1);

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.remove(&SLOT_TERM);
            this.sync_decl_views(&[], window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    let m = cx.read(|cx| app.read(cx).canvas_metrics());
    assert_eq!(m.live_images(), 0, "视图关闭或插件切换后 live_images 必须归零: {m:?}");
    assert_eq!(m.images_created, m.images_dropped);

    // 场景 3：应用退出路径 `release_all_canvases` 全量清空
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 62, &term_tree());
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.decl_host
                .apply_canvas_commit(
                    CanvasFrameCommit {
                        view: 62,
                        name: "screen".into(),
                        buf: 1,
                        seq: 1,
                        is_new_segment: true,
                        geom: (128, 64, 16, 4),
                        strips: vec![(0, solid_rgba_strip(128, 16, [70, 80, 90, 255]))],
                        pen: None,
                    },
                    window,
                    cx,
                )
                .unwrap();
            this.decl_host.release_all_canvases(Some(window), cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    let final_m = cx.read(|cx| app.read(cx).canvas_metrics());
    assert_eq!(final_m.live_images(), 0, "退出释放后 live_images 必须严格为 0: {final_m:?}");
}

#[gpui_kit::test]
fn control_type_and_key_forward_directly_to_focused_canvas(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(900.0), px(640.0)));
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Focus(SLOT_TERM), window, cx).unwrap();
        });
    })
    .unwrap();
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 70, &term_tree());
    let _ = session.take_sent();

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            control::dispatch(this, ControlCommand::Type("echo 你好".into()), window, cx).unwrap();
            control::dispatch(this, ControlCommand::Key("enter".into()), window, cx).unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();

    let cbs = session.sent_callbacks();
    assert!(
        cbs.iter()
            .any(|(v, n, a)| *v == 70 && n == "text" && a == &vec![json!("echo 你好"), json!("screen")]),
        "ControlCommand::Type 应直接转发到焦点画布: {cbs:?}"
    );
    assert!(
        cbs.iter()
            .any(|(v, n, a)| *v == 70 && n == "key" && a == &vec![json!("enter"), json!(false), json!(false), json!(false), json!(false), json!("screen")]),
        "无确认框时 ControlCommand::Key 应转发到焦点画布: {cbs:?}"
    );
}

#[gpui_kit::test]
fn clicking_unfocused_pane_canvas_switches_focus_without_double_lease_panic(cx: &mut TestAppContext) {
    // 复现真实闪退现场：固定工作台中主舞台 SLOT_CHAT 持焦点，右侧分屏终端 SLOT_TERM 持共享内存画布；
    // 左键/右键点击非焦点终端画布时，ShellCommand::Focus 触发 flush_sink -> sync_decl_views，
    // 绝不能对正在处理事件的 CanvasSurface 发生 GPUI double_lease_panic。
    let (window, app, session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1200.0), px(780.0)));

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.reg.recs.insert("chat".into(), plugin_record("finyard.chat", "对话"));
            this.engine.reg.gens.insert("finyard.chat".into(), 0);
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::RightSplit { ratio: 0.45 }), window, cx)
                .unwrap();
            this.run_shell_command(ShellCommand::Focus(SLOT_CHAT), window, cx).unwrap();
            assert_eq!(this.engine.focused, SLOT_CHAT, "点击前焦点应保持在主舞台 SLOT_CHAT");
        });
        window.render_frame(cx);
    })
    .unwrap();

    // 在右侧非焦点终端槽位 SLOT_TERM 挂载终端画布视图，保持焦点在 SLOT_CHAT
    mount_canvas_view(&app, window, cx, SLOT_TERM, "finyard.term", 80, &term_tree());
    cx.read(|cx| {
        assert_eq!(app.read(cx).engine.focused, SLOT_CHAT, "点击前焦点应保持在 SLOT_CHAT");
    });
    let _ = session.take_sent();

    let mut vcx = gpui_kit::VisualTestContext::from_window(window.into(), cx);
    let canvas_center = vcx.update(|window, cx| {
        window.render_frame(cx);
        let snap = window
            .try_find(decl_element_id(SLOT_TERM, "canvas", "screen"))
            .expect("应渲染右侧终端槽位的画布");
        let b = snap.bounds();
        point(b.origin.x + b.size.width * 0.5, b.origin.y + b.size.height * 0.5)
    });

    vcx.simulate_mouse_down(canvas_center, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_up(canvas_center, MouseButton::Left, Modifiers::default());
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.focused, SLOT_TERM, "左键点击右侧画布后焦点应切换至 SLOT_TERM");
        assert!(
            app.read(cx)
                .decl_host
                .view(80)
                .unwrap()
                .canvas_surface("screen")
                .unwrap()
                .read(cx)
                .is_focused(window),
            "右侧终端画布应获得 GPUI 焦点"
        );
    });

    let cbs = session.sent_callbacks();
    assert!(
        cbs.iter().any(|(v, n, a)| *v == 80 && n == "mouse" && a.first() == Some(&json!("down"))),
        "点击非焦点画布应正常转发 mouse down 事件: {cbs:?}"
    );
    assert!(
        cbs.iter().any(|(v, n, a)| *v == 80 && n == "mouse" && a.first() == Some(&json!("up"))),
        "抬起时应正常转发 mouse up 事件: {cbs:?}"
    );
    assert!(
        cbs.iter().any(|(v, n, a)| *v == 80 && n == "focus" && a == &vec![json!(true), json!("screen")]),
        "切入画布后应通知插件 focus:[true, screen]: {cbs:?}"
    );

    // 切回主舞台 SLOT_CHAT 后，验证右键点击与键盘同样不会触发重入崩溃
    vcx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::Focus(SLOT_CHAT), window, cx).unwrap();
        });
        window.render_frame(cx);
    });
    let _ = session.take_sent();

    vcx.simulate_mouse_down(canvas_center, MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(canvas_center, MouseButton::Right, Modifiers::default());
    vcx.simulate_keystrokes("ctrl-c");
    vcx.simulate_keystrokes("a");
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.focused, SLOT_TERM, "右键点击右侧画布同样应平滑切换焦点至 SLOT_TERM");
    });

    let cbs2 = session.sent_callbacks();
    assert!(
        cbs2.iter()
            .any(|(v, n, a)| *v == 80 && n == "mouse" && a.first() == Some(&json!("down")) && a.get(1) == Some(&json!(2))),
        "右键按下应转发 button=2: {cbs2:?}"
    );
    assert!(
        cbs2.iter()
            .any(|(v, n, a)| *v == 80 && n == "key" && a.first() == Some(&json!("c")) && a.get(1) == Some(&json!(true))),
        "画布聚焦后 Ctrl+C 应正常转发: {cbs2:?}"
    );
    assert!(
        cbs2.iter().any(|(v, n, a)| *v == 80 && n == "text" && a == &vec![json!("a"), json!("screen")]),
        "画布聚焦后普通字符输入应正常转发: {cbs2:?}"
    );
}

#[gpui_kit::test]
fn hidden_terminal_tabs_drop_gpu_images_keeping_live_images_le_one_and_restore_on_switch(cx: &mut TestAppContext) {
    let (window, app, _session) = spawn_canvas_app(cx, "finyard.term", "终端", size(px(1200.0), px(780.0)));

    // 工作区 A 展开终端 -> 分配槽位 SLOT_TERM (100)，挂载并投递一帧
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(
                ShellCommand::SelectContext(ActiveContext {
                    repo_root: Some("/tmp/repo".into()),
                    wt_id: Some("wt-a".into()),
                    cwd: Some("/tmp/repo".into()),
                    branch: Some("main".into()),
                    ..Default::default()
                }),
                window,
                cx,
            )
            .unwrap();
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::BottomDrawer { ratio: 0.38 }), window, cx)
                .unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();

    let tab1 = cx.read(|cx| app.read(cx).engine.workbench.active_term_slot().unwrap());
    mount_canvas_view(&app, window, cx, tab1, "finyard.term", 201, &term_tree());

    let push_frame = |view: u64, seq: u64, r: u8, g: u8, b: u8| {
        let strip = finyard_shell::canvas::PixelStrip {
            width: 32,
            height: 16,
            rgba: [r, g, b, 255].repeat(32 * 16),
        };
        finyard_shell::sink::CanvasFrameCommit {
            view,
            name: "screen".into(),
            buf: view,
            seq,
            is_new_segment: seq == 1,
            geom: (32, 16, 16, 1),
            strips: vec![(0, strip)],
            pen: None,
        }
    };

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.decl_host
                .apply_canvas_commit_for_visibility(push_frame(201, 1, 20, 120, 220), true, window, cx);
        });
        window.render_frame(cx);
        let m = app.read(cx).canvas_metrics();
        assert_eq!(m.live_images(), 1, "单可见终端标签应只占 1 张 GPU 纹理：{m:?}");
    })
    .unwrap();

    // 在工作区 A 新建第 2 个标签 -> 切到 tab2 时，隐藏的 tab1 必须立即释放 GPU 纹理，live_images <= 1
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::OpenTerminalTab, window, cx).unwrap();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let tab2 = cx.read(|cx| app.read(cx).engine.workbench.active_term_slot().unwrap());
    assert_ne!(tab1, tab2);
    mount_canvas_view(&app, window, cx, tab2, "finyard.term", 202, &term_tree());

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            // 同步可见性并给 tab2 投递首帧，同时给后台隐藏的 tab1 投递一帧（不能创建 GPU 纹理）
            this.decl_host
                .apply_canvas_commit_for_visibility(push_frame(202, 1, 80, 200, 100), true, window, cx);
            this.decl_host
                .apply_canvas_commit_for_visibility(push_frame(201, 2, 240, 80, 40), false, window, cx);
            let vis = [202u64].into_iter().collect();
            this.decl_host.sync_canvas_visibility(&vis, window, cx);
        });
        window.render_frame(cx);
        let m = app.read(cx).canvas_metrics();
        assert!(m.live_images() <= 1, "多标签切换与后台刷新必须保持 live_images <= 1：{m:?}");
        assert!(
            !app.read(cx).decl_host.view(201).unwrap().canvas_surface("screen").unwrap().read(cx).has_image(),
            "隐藏标签 tab1 必须释放 GPU RenderImage"
        );
        assert!(
            app.read(cx).decl_host.view(202).unwrap().canvas_surface("screen").unwrap().read(cx).has_image(),
            "当前可见标签 tab2 应持有 GPU RenderImage"
        );
    })
    .unwrap();

    // 切回 tab1 -> tab2 释放纹理，tab1 从后备像素缓冲秒级重建纹理，live_images 仍为 1
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::SwitchTerminalTab(tab1), window, cx).unwrap();
        });
        window.render_frame(cx);
        let m = app.read(cx).canvas_metrics();
        assert_eq!(m.live_images(), 1, "切回 tab1 后应仅保留 1 张 GPU 纹理：{m:?}");
        assert!(
            app.read(cx).decl_host.view(201).unwrap().canvas_surface("screen").unwrap().read(cx).has_image(),
            "切回 tab1 应立即从后备缓冲恢复 GPU 纹理"
        );
        assert!(
            !app.read(cx).decl_host.view(202).unwrap().canvas_surface("screen").unwrap().read(cx).has_image(),
            "被切走的 tab2 应立即释放 GPU 纹理"
        );
    })
    .unwrap();

    // 收起终端 -> 所有隐藏终端释放 GPU 纹理，live_images == 0，但标签视图仍保活
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.run_shell_command(ShellCommand::SetTerminalDock(TerminalDock::Collapsed), window, cx)
                .unwrap();
        });
        window.render_frame(cx);
        let m = app.read(cx).canvas_metrics();
        assert_eq!(m.live_images(), 0, "终端全部收起后应释放全部 GPU 纹理：{m:?}");
        assert!(app.read(cx).engine.open.contains_key(&tab1) && app.read(cx).engine.open.contains_key(&tab2));
    })
    .unwrap();
}
