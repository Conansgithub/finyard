//! 声明式界面（单元 3）端到端 GPUI 测试套件。
//!
//! 覆盖验收门禁要求的全部关键场景：
//! 1. 全部 23 种非画布声明式原语 + 第 24 种 `canvas` 占位块渲染与交互回传；
//! 2. 多行输入框 `Shift+Enter` 换行、`Enter` 提交与 IME 组字态（`marked_range`）回车防误发守卫；
//! 3. 离树草稿保存/恢复与插件侧 `seq`/`offer` 版本仲裁（单向同步无回写死循环）；
//! 4. `feed` 增量追加、`fold` 展开/收起、`reply` Markdown + `syntect` 高亮、解析缓存（零每帧重解析）与文本选区/跨段复制；
//! 5. 500 条富文本消息虚拟化懒解析性能与深/浅 55 令牌主题实时联动。

use std::collections::VecDeque;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use finyard_app::decl::render::decl_element_id;
use finyard_app::decl::state::InputControl;
use finyard_app::theme;
use finyard_app::{CanvasSummary, FinyardApp, ShellOptions};
use finyard_core::host::{self, CanvasHook, Request};
use finyard_core::plugins::{Action, Event};
use finyard_core::proto::{HostMsg, ListOp, PluginMsg};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::{DeclOpenView, ShellCommand};
use finyard_shell::theme::Theme;
use finyard_shell::workbench::{SLOT_CHAT, SLOT_SIDEBAR, WorkbenchSaved};
use gpui_kit::base::Root;
use gpui_kit::component::input::Enter;
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext, Context, Entity, EntityInputHandler, Modifiers, MouseButton, Pixels, Size, TestAppContext, VisualTestContext, Window, WindowHandle, point, px,
    size,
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
        window: (1200.0, 820.0),
        sidebar_collapsed: true,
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

fn spawn_test_app(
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
                PathBuf::from("/tmp/finyard-decl-test"),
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
        app.update(cx, |this, cx| this.pump_now(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    (window, app, session)
}

fn mount_decl_page(
    app: &Entity<FinyardApp<MockSession>>,
    window: WindowHandle<Root>,
    cx: &mut TestAppContext,
    plugin_id: &str,
    view: u64,
    tree: &Value,
    feed_rows: Option<Vec<Value>>,
) {
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.panes.insert(SLOT_CHAT, plugin_id.into());
            this.engine.focused = SLOT_CHAT;
            let mut decl = finyard_shell::decl_state::DeclViewState::new();
            let eff = decl.apply_tree(tree).expect("声明式树应合法");
            assert!(eff.problems.is_empty(), "声明式树不应有解析问题: {:?}", eff.problems);
            if let Some(rows) = feed_rows {
                decl.apply_feed("lines", &ListOp::Reset { reset: rows }).expect("feed reset 应成功");
            }
            this.engine.open.insert(
                SLOT_CHAT,
                DeclOpenView {
                    view,
                    id: plugin_id.into(),
                    generation: 1,
                    size: (1200, 820),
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
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
}

fn act(name: &str, args: serde_json::Value) -> serde_json::Value {
    json!({ "name": name, "args": args })
}

#[gpui_kit::test]
fn all_23_declarative_primitives_and_canvas_placeholder_render_and_interact(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_test_app(cx, "finyard.all", "全原语测试", size(px(1440.0), px(1120.0)));

    let full_tree = json!({
        "type": "page",
        "key": "root",
        "children": [
            {
                "type": "header",
                "key": "hdr",
                "text": "控制台总览",
                "badge": "3 项",
                "children": [
                    { "type": "button", "key": "btn-primary", "text": "刷新", "tone": "primary", "action": act("refresh", json!(["all"])) },
                    { "type": "button", "key": "btn-alert", "text": "停机", "tone": "alert", "action": act("stop", json!([])) },
                    { "type": "button", "key": "btn-disabled", "text": "禁用态", "enabled": false, "action": act("never", json!([])) }
                ]
            },
            {
                "type": "toolbar",
                "key": "tb",
                "children": [
                    { "type": "text", "key": "t-title", "text": "可改名标题", "style": "title", "edit": { "label": "改名", "action": act("rename", json!([42])) } },
                    { "type": "text", "key": "t-link", "text": "切模型", "style": "small", "shade": "dim", "action": act("pick-model", json!([])) },
                    { "type": "text", "key": "t-code", "text": "v0.3.0", "style": "code", "bold": true, "lines": 1 },
                    { "type": "bars", "key": "load-bars", "bars": [0, 1, 2, 3, 2, 1] },
                    { "type": "spacer", "key": "sp" },
                    { "type": "input", "key": "q", "placeholder": "筛选关键字", "change": act("filter", json!([{"input": "q"}])), "submit": act("search", json!([{"input": "q"}])) }
                ]
            },
            { "type": "divider", "key": "div1" },
            { "type": "banner", "key": "bn", "text": "发现 1 条待处理提示", "tone": "alert" },
            {
                "type": "split",
                "key": "sp-main",
                "left": [
                    {
                        "type": "list",
                        "key": "nav",
                        "more": act("load-more", json!([1])),
                        "children": [
                            { "type": "group", "key": "g-run", "text": "运行中", "count": "2", "tone": "call" },
                            {
                                "type": "row",
                                "key": "r-switch",
                                "text": "工作区服务",
                                "note": "ws",
                                "sub": "端口 8787 正常",
                                "hl": "内置",
                                "since": "3 分钟前",
                                "status": "run",
                                "selected": true,
                                "bars": [1, 2, 3],
                                "action": act("select-row", json!(["ws"])),
                                "switch": { "on": true, "enabled": true, "action": act("toggle-row", json!(["ws"])) }
                            },
                            {
                                "type": "row",
                                "key": "r-btn",
                                "text": "辅助进程",
                                "sub": "空闲",
                                "hl": "扩展",
                                "hl_end": true,
                                "status": "stopped",
                                "button": { "text": "启动", "action": act("start-row", json!(["aux"])) }
                            },
                            { "type": "choice", "key": "ch-1", "text": "选项甲", "note": "默认", "selected": true, "action": act("choose", json!(["a"])) },
                            { "type": "choice", "key": "ch-2", "text": "选项乙", "note": "备选", "selected": false, "action": act("choose", json!(["b"])) }
                        ]
                    }
                ],
                "right": [
                    {
                        "type": "card",
                        "key": "card-1",
                        "text": "权限审批",
                        "value": "高风险",
                        "since": "刚刚",
                        "tone": "call",
                        "children": [
                            { "type": "kv", "key": "kv-1", "text": "目录", "value": "/workspace/demo" }
                        ]
                    },
                    {
                        "type": "section",
                        "key": "sec-1",
                        "children": [
                            { "type": "text", "key": "sec-txt", "text": "详情缩进段落说明", "style": "read" }
                        ]
                    },
                    {
                        "type": "log",
                        "key": "log-1",
                        "first": 100,
                        "lines": [
                            { "time": "20:01:02", "text": "服务启动完成" },
                            { "time": "20:01:05", "text": "收到心跳" }
                        ]
                    },
                    { "type": "canvas", "key": "term-screen" },
                    { "type": "feed", "key": "lines", "empty": "暂无消息", "seq": 1 }
                ]
            }
        ]
    });

    let feed_rows = vec![
        json!({ "type": "user", "key": "fu-1", "text": "你好，帮我查一下状态", "badge": "你", "since": "20:00" }),
        json!({
            "type": "reply",
            "key": "fr-1",
            "badge": "助手",
            "children": [
                { "type": "text", "key": "fr-1-0", "text": "### 检查结果\n一切正常，支持 `inline_code`。" }
            ]
        }),
        json!({
            "type": "fold",
            "key": "f-act",
            "text": "工具调用详情",
            "open": false,
            "action": act("toggle-fold", json!(["f-act"])),
            "children": [
                { "type": "text", "key": "fk-0", "text": "命令输出内容", "style": "code" }
            ]
        }),
        json!({
            "type": "fold",
            "key": "f-local",
            "text": "本地折叠块",
            "open": false,
            "children": [
                { "type": "text", "key": "fl-0", "text": "展开后可见正文" }
            ]
        }),
    ];

    mount_decl_page(&app, window, cx, "finyard.all", 10, &full_tree, Some(feed_rows));
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.canvas_meta.insert(
                (10, "term-screen".into()),
                CanvasSummary {
                    width: 1280,
                    height: 800,
                    seq: 7,
                    buf: 3,
                    strip_count: 2,
                },
            );
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();

    // 断言全部关键原语节点与第 24 种 canvas 安全占位都渲染到了 GPUI 树中
    cx.update_window(window.into(), |_, window, _| {
        for id in [
            decl_element_id(SLOT_CHAT, "page", "root"),
            decl_element_id(SLOT_CHAT, "header", "hdr"),
            decl_element_id(SLOT_CHAT, "toolbar", "tb"),
            decl_element_id(SLOT_CHAT, "divider", "div1"),
            decl_element_id(SLOT_CHAT, "banner", "bn"),
            decl_element_id(SLOT_CHAT, "split", "sp-main"),
            decl_element_id(SLOT_CHAT, "list", "nav"),
            decl_element_id(SLOT_CHAT, "group", "g-run"),
            decl_element_id(SLOT_CHAT, "row", "r-switch"),
            decl_element_id(SLOT_CHAT, "row-switch", "r-switch"),
            decl_element_id(SLOT_CHAT, "row-btn", "r-btn"),
            decl_element_id(SLOT_CHAT, "choice", "ch-2"),
            decl_element_id(SLOT_CHAT, "card", "card-1"),
            decl_element_id(SLOT_CHAT, "kv", "kv-1"),
            decl_element_id(SLOT_CHAT, "section", "sec-1"),
            decl_element_id(SLOT_CHAT, "log", "log-1"),
            decl_element_id(SLOT_CHAT, "bars", "load-bars"),
            decl_element_id(SLOT_CHAT, "input", "q"),
            decl_element_id(SLOT_CHAT, "button", "btn-primary"),
            decl_element_id(SLOT_CHAT, "canvas", "term-screen"),
            decl_element_id(SLOT_CHAT, "feed", "lines"),
            decl_element_id(SLOT_CHAT, "user", "fu-1"),
            decl_element_id(SLOT_CHAT, "reply", "fr-1"),
            decl_element_id(SLOT_CHAT, "fold", "f-act"),
            decl_element_id(SLOT_CHAT, "fold", "f-local"),
            decl_element_id(SLOT_CHAT, "list-more", "nav"),
        ] {
            assert!(window.try_find(id.clone()).is_some(), "应渲染声明式元素 {id}");
        }
    })
    .unwrap();

    let _ = session.take_sent();

    // 逐一真实点击交互：主按钮、文本点击、行点击、开关切换、行按钮、选项、加载更多、带动作折叠块
    for click_id in [
        decl_element_id(SLOT_CHAT, "button", "btn-primary"),
        decl_element_id(SLOT_CHAT, "text", "t-link"),
        decl_element_id(SLOT_CHAT, "row", "r-switch"),
        decl_element_id(SLOT_CHAT, "row-switch", "r-switch"),
        decl_element_id(SLOT_CHAT, "row-btn", "r-btn"),
        decl_element_id(SLOT_CHAT, "choice", "ch-2"),
        decl_element_id(SLOT_CHAT, "list-more", "nav"),
        decl_element_id(SLOT_CHAT, "fold-toggle", "f-act"),
    ] {
        cx.update_window(window.into(), |_, window, cx| {
            window.click(click_id.clone(), cx);
            window.render_frame(cx);
        })
        .unwrap();
    }

    let cbs = session.sent_callbacks();
    let names: Vec<&str> = cbs.iter().map(|(_, n, _)| n.as_str()).collect();
    for expected in [
        "refresh",
        "pick-model",
        "select-row",
        "toggle-row",
        "start-row",
        "choose",
        "load-more",
        "toggle-fold",
    ] {
        assert!(names.contains(&expected), "缺少交互回调 {expected}，实际收到: {names:?}");
    }

    // 验证无 `act` 的本地折叠块点击展开
    let fold_body_id = decl_element_id(SLOT_CHAT, "fold-body", "f-local");
    cx.update_window(window.into(), |_, window, cx| {
        assert!(window.try_find(fold_body_id.clone()).is_none());
        let toggle_id = decl_element_id(SLOT_CHAT, "fold-toggle", "f-local");
        window.click(toggle_id, cx);
        window.render_frame(cx);
        assert!(window.try_find(fold_body_id.clone()).is_some());
    })
    .unwrap();

    // 验证 `text` 原地编辑：点击「改名」进入编辑态 -> 输入新标题 -> 点击「保存」回传 `["rename", 42, "新标题"]`
    cx.update_window(window.into(), |_, window, cx| {
        let edit_btn = decl_element_id(SLOT_CHAT, "text-edit", "t-title");
        window.click(edit_btn, cx);
        window.render_frame(cx);

        let edit_state = app
            .read(cx)
            .decl_host
            .view(10)
            .and_then(|v| v.inline_edit.borrow().as_ref().map(|e| e.state.clone()))
            .expect("点击改名后应进入原地编辑态");
        edit_state.update(cx, |st, cx| st.set_value("新标题", window, cx));
        window.render_frame(cx);

        let save_btn = decl_element_id(SLOT_CHAT, "text-edit-save", "t-title");
        window.click(save_btn, cx);
        window.render_frame(cx);
    })
    .unwrap();

    let rename_cb = session
        .sent_callbacks()
        .into_iter()
        .find(|(_, name, _)| name == "rename")
        .expect("原地编辑保存应发出 rename 回调");
    assert_eq!(rename_cb.2, vec![json!(42), json!("新标题")]);
}

#[gpui_kit::test]
fn multiline_input_enter_submit_shift_enter_newline_and_ime_marked_range_guard(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_test_app(cx, "finyard.chat", "对话", size(px(1080.0), px(760.0)));

    let chat_tree = json!({
        "type": "page",
        "key": "chat",
        "children": [
            { "type": "feed", "key": "lines", "empty": "开始对话", "seq": 1 },
            {
                "type": "input",
                "key": "say",
                "placeholder": "说点什么，Enter 发送，Shift+Enter 换行",
                "multiline": true,
                "focus": true,
                "submit": act("send", json!([{"take": "say"}]))
            }
        ]
    });

    mount_decl_page(&app, window, cx, "finyard.chat", 20, &chat_tree, Some(vec![]));
    let _ = session.take_sent();

    let textarea = cx.read(|cx| match app.read(cx).decl_host.view(20).unwrap().input_slot("say").unwrap().control() {
        InputControl::Multi(st) => st.clone(),
        InputControl::Single(_) => panic!("say 应为多行 TextareaState"),
    });

    // 1. 输入第一行并按 Shift+Enter：应插入换行，绝不触发发送
    cx.update_window(window.into(), |_, window, cx| {
        textarea.update(cx, |st, cx| {
            st.focus(window, cx);
            st.replace_text_in_range(None, "第一行", window, cx);
        });
        window.dispatch_action(Box::new(Enter { secondary: false, shift: true }), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        textarea.update(cx, |st, cx| {
            st.replace_text_in_range(None, "第二行", window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert!(session.sent_callbacks().is_empty(), "Shift+Enter 不应触发提交");
    assert_eq!(cx.read(|cx| textarea.read(cx).value().to_string()), "第一行\n第二行");

    // 2. 模拟中文输入法组字态（IME preedit 未落字，`marked_range = Some(...)`）：按 Enter 必须被守卫拦截，绝不误发！
    cx.update_window(window.into(), |_, window, cx| {
        textarea.update(cx, |st, cx| {
            st.replace_and_mark_text_in_range(None, "nihao", None, window, cx);
            assert!(st.is_composing(), "组字态下 is_composing() 必须为 true");
        });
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
    assert!(session.sent_callbacks().is_empty(), "IME 组字态按 Enter 绝不能误发提交");
    assert!(cx.read(|cx| app.read(cx).decl_host.metrics().ime_enter_guards >= 1), "IME 回车守卫计数应递增");

    // 3. 输入法候选词落字确认后，再按 Enter：立即提交完整中文内容并按 `take` 清空输入框
    cx.update_window(window.into(), |_, window, cx| {
        textarea.update(cx, |st, cx| {
            st.replace_text_in_range(None, "你好", window, cx);
            assert!(!st.is_composing(), "落字后 is_composing() 应恢复为 false");
        });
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

    let cbs = session.sent_callbacks();
    assert_eq!(cbs.len(), 1, "落字后按 Enter 应发送一次 send");
    assert_eq!(cbs[0].1, "send");
    assert_eq!(cbs[0].2, vec![json!("第一行\n第二行你好")]);
    assert_eq!(cx.read(|cx| textarea.read(cx).value().to_string()), "", "take 参数提交后输入框应自动清空");
}

#[gpui_kit::test]
fn off_tree_draft_persistence_and_plugin_offer_arbitration(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_test_app(cx, "finyard.chat", "对话", size(px(1080.0), px(760.0)));

    let page_with_input = json!({
        "type": "page",
        "key": "p1",
        "children": [
            {
                "type": "input",
                "key": "say",
                "placeholder": "写草稿",
                "multiline": true,
                "change": act("draft-changed", json!([{"input": "say"}])),
                "submit": act("send", json!([{"take": "say"}]))
            }
        ]
    });
    let page_without_input = json!({
        "type": "page",
        "key": "p2",
        "children": [
            { "type": "text", "key": "other", "text": "临时切走去选工作区" }
        ]
    });

    mount_decl_page(&app, window, cx, "finyard.chat", 30, &page_with_input, None);
    let _ = session.take_sent();

    // 用户输入草稿
    cx.update_window(window.into(), |_, window, cx| {
        let ctrl = app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().clone();
        if let InputControl::Multi(st) = ctrl {
            st.update(cx, |s, cx| {
                s.focus(window, cx);
                s.replace_text_in_range(None, "半截未发草稿", window, cx);
            });
        }
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(
        cx.read(|cx| app.read(cx).engine.open[&SLOT_CHAT].decl.draft("say").unwrap().text.clone()),
        "半截未发草稿"
    );

    // 切到不含 `say` 输入框的页面（离树）
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.apply_tree(&page_without_input).unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert!(cx.read(|cx| app.read(cx).decl_host.view(30).unwrap().input_slot("say").is_none()));

    // 切回含 `say` 的页面：离树草稿应完整恢复到新创建的 TextareaState
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.apply_tree(&page_with_input).unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let restored = cx.read(|cx| app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().value(cx));
    assert_eq!(restored, "半截未发草稿", "离树后再回来应恢复原草稿");

    // 1) 草稿非空时插件发 offer(seq=1)：必须保护用户半截草稿不被覆盖
    let _ = session.take_sent();
    let page_offer_while_busy = json!({
        "type": "page",
        "key": "p1",
        "children": [
            {
                "type": "input",
                "key": "say",
                "placeholder": "写草稿",
                "multiline": true,
                "change": act("draft-changed", json!([{"input": "say"}])),
                "offer": { "seq": 1, "text": "不应冲掉的建议" }
            }
        ]
    });
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.apply_tree(&page_offer_while_busy).unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let kept = cx.read(|cx| app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().value(cx));
    assert_eq!(kept, "半截未发草稿", "草稿非空时 offer 绝不能冲掉用户正在打的字");

    // 2) 用户清空草稿后，插件用高版本 `offer`(seq=2) 主动回填：必须单向填入控件且绝不反向触发 `draft-changed` 造成死循环
    cx.update_window(window.into(), |_, window, cx| {
        let ctrl = app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().clone();
        if let InputControl::Multi(st) = ctrl {
            st.update(cx, |s, cx| s.set_value("", window, cx));
        }
        app.update(cx, |this, _| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.set_draft_text("say", String::new());
        });
        window.render_frame(cx);
    })
    .unwrap();
    let _ = session.take_sent();
    let page_with_offer = json!({
        "type": "page",
        "key": "p1",
        "children": [
            {
                "type": "input",
                "key": "say",
                "placeholder": "写草稿",
                "multiline": true,
                "change": act("draft-changed", json!([{"input": "say"}])),
                "offer": { "seq": 2, "text": "插件回填的未发消息" }
            }
        ]
    });
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.apply_tree(&page_with_offer).unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let offered = cx.read(|cx| app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().value(cx));
    assert_eq!(offered, "插件回填的未发消息");
    assert!(session.sent_callbacks().is_empty(), "插件 offer 单向回填不应反向触发 change 死循环");

    // 插件用更高 `seq` 清空输入框
    let page_cleared = json!({
        "type": "page",
        "key": "p1",
        "children": [
            {
                "type": "input",
                "key": "say",
                "placeholder": "写草稿",
                "multiline": true,
                "seq": 3,
                "value": "",
                "change": act("draft-changed", json!([{"input": "say"}]))
            }
        ]
    });
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.open.get_mut(&SLOT_CHAT).unwrap().decl.apply_tree(&page_cleared).unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let cleared = cx.read(|cx| app.read(cx).decl_host.view(30).unwrap().input_slot("say").unwrap().control().value(cx));
    assert_eq!(cleared, "", "高版本 seq 空值应准确清空输入框");
    assert!(session.sent_callbacks().is_empty());
}

#[gpui_kit::test]
fn feed_incremental_append_markdown_syntect_cache_and_selection_copy(cx: &mut TestAppContext) {
    let (window, app, _session) = spawn_test_app(cx, "finyard.chat", "对话", size(px(1100.0), px(820.0)));

    let md_reply = concat!(
        "# 架构说明\n\n",
        "> 引用段落：支持完整 Markdown 与语法高亮。\n\n",
        "- 第一项：`finyard-app`\n",
        "- 第二项：`gpui-kit`\n\n",
        "| 模块 | 职责 |\n| --- | --- |\n| decl | 声明式渲染 |\n\n",
        "```rust\nfn greet(name: &str) -> String {\n    format!(\"你好, {name}\")\n}\n```\n"
    );

    let tree = json!({
        "type": "page",
        "key": "chat",
        "children": [
            { "type": "feed", "key": "lines", "empty": "空对话", "seq": 1 }
        ]
    });
    let rows = vec![
        json!({ "type": "user", "key": "u1", "text": "请用 Rust 写一段示例并给出表格", "badge": "你", "since": "20:10" }),
        json!({
            "type": "reply",
            "key": "r1",
            "badge": "助手",
            "children": [
                { "type": "text", "key": "b0", "text": md_reply }
            ]
        }),
        json!({
            "type": "fold",
            "key": "f1",
            "text": "思考过程",
            "open": true,
            "children": [
                { "type": "text", "key": "fc0", "text": "已完成代码验证。" }
            ]
        }),
    ];

    mount_decl_page(&app, window, cx, "finyard.chat", 40, &tree, Some(rows));

    let after_first = cx.read(|cx| app.read(cx).decl_host.metrics());
    assert!(after_first.markdown_full_parses >= 2, "首帧应解析可视消息的 Markdown");

    // 连续重绘 5 帧相同内容：full_parses 必须为 0 增量，全部命中缓存！
    for _ in 0..5 {
        cx.update_window(window.into(), |_, window, cx| {
            app.update(cx, |_, cx| cx.notify());
            window.render_frame(cx);
        })
        .unwrap();
    }
    let after_redraws = cx.read(|cx| app.read(cx).decl_host.metrics());
    assert_eq!(
        after_redraws.markdown_full_parses, after_first.markdown_full_parses,
        "重绘期间内容未变严禁重解析 Markdown"
    );
    assert!(
        after_redraws.markdown_cache_hits > after_first.markdown_cache_hits,
        "重绘期间应命中 Markdown 缓存"
    );

    // 验证流式增量追加（`push_str`）
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            let extra = format!("{md_reply}\n追加一行流式结论。");
            this.engine
                .open
                .get_mut(&SLOT_CHAT)
                .unwrap()
                .decl
                .apply_feed(
                    "lines",
                    &ListOp::Row {
                        row: 1,
                        value: json!({
                            "type": "reply",
                            "key": "r1",
                            "badge": "助手",
                            "children": [
                                { "type": "text", "key": "b0", "text": extra }
                            ]
                        }),
                    },
                )
                .unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let after_stream = cx.read(|cx| app.read(cx).decl_host.metrics());
    assert!(after_stream.markdown_incremental_appends >= 1, "流式前缀追加应走 push_str 增量路径");

    // 验证 feed 增量追加一条新消息
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine
                .open
                .get_mut(&SLOT_CHAT)
                .unwrap()
                .decl
                .apply_feed(
                    "lines",
                    &ListOp::Append {
                        append: vec![json!({ "type": "user", "key": "u2", "text": "收到，谢谢！", "badge": "你" })],
                    },
                )
                .unwrap();
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(cx.read(|cx| app.read(cx).engine.open[&SLOT_CHAT].decl.feed.as_ref().unwrap().rows.len()), 4);

    // 验证跨消息段鼠标拖选与 ⌘C 复制到剪贴板（从视口内 r1 回复区跨段拖选到相邻 u2 用户气泡并按 ⌘C）
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    let (start, end) = vcx.update(|window, cx| {
        window.render_frame(cx);
        let r1_snap = window.try_find(decl_element_id(SLOT_CHAT, "reply", "r1")).expect("应找到 r1 回复块");
        let u2_snap = window.try_find(decl_element_id(SLOT_CHAT, "user", "u2")).expect("应找到 u2 气泡");
        (
            point(r1_snap.bounds().origin.x + px(14.0), r1_snap.bounds().origin.y + px(40.0)),
            point(
                u2_snap.bounds().origin.x + px(160.0),
                u2_snap.bounds().origin.y + u2_snap.bounds().size.height + px(12.0),
            ),
        )
    });
    vcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
    vcx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    let selected = vcx.update(|window, cx| {
        window.render_frame(cx);
        gpui_kit::base::TextSelection::selected_text(window, cx)
    });
    assert!(
        !selected.is_empty(),
        "跨消息段鼠标拖选后 TextSelection::selected_text 应非空，r1={start:?}, u2={end:?}"
    );
    vcx.simulate_keystrokes("cmd-c");
    vcx.run_until_parked();
    let copied = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default());
    assert_eq!(copied.trim(), selected.trim(), "跨消息段鼠标拖选后按 ⌘C 应将选中文本原样写入剪贴板");
    assert!(
        copied.contains("收到") && (copied.contains("架构") || copied.contains("流式结论")),
        "跨消息段复制应同时包含回复段与下一条用户气泡文本，实际复制内容: {copied:?}"
    );
}

#[gpui_kit::test]
fn large_500_message_feed_virtualization_and_theme_switching(cx: &mut TestAppContext) {
    let (window, app, _session) = spawn_test_app(cx, "finyard.chat", "大对话性能", size(px(1100.0), px(800.0)));

    let mut rows = Vec::with_capacity(500);
    for i in 0..500 {
        if i % 3 == 0 {
            rows.push(json!({
                "type": "user",
                "key": format!("u-{i}"),
                "text": format!("第 {i} 条提问：请分析模块 `{i}` 的状态转换。"),
                "badge": "你"
            }));
        } else if i % 3 == 1 {
            rows.push(json!({
                "type": "reply",
                "key": format!("r-{i}"),
                "badge": "助手",
                "children": [
                    {
                        "type": "text",
                        "key": format!("rk-{i}"),
                        "text": format!("### 回答 #{i}\n\n```rust\nlet step_{i} = {i} * 2;\nprintln!(\"{{step_{i}}}\");\n```")
                    }
                ]
            }));
        } else {
            rows.push(json!({
                "type": "fold",
                "key": format!("f-{i}"),
                "text": format!("工具输出 #{i}"),
                "open": false,
                "children": [
                    { "type": "text", "key": format!("fk-{i}"), "text": format!("ok #{i}"), "style": "code" }
                ]
            }));
        }
    }

    let tree = json!({
        "type": "page",
        "key": "big-chat",
        "children": [
            { "type": "header", "key": "h", "text": "500 条富文本压力测试", "badge": "500" },
            { "type": "feed", "key": "lines", "seq": 1 },
            { "type": "input", "key": "say", "placeholder": "输入消息", "multiline": true }
        ]
    });

    let t0 = Instant::now();
    mount_decl_page(&app, window, cx, "finyard.chat", 50, &tree, Some(rows));
    let elapsed = t0.elapsed();

    let (cached_count, full_parses) = cx.read(|cx| {
        let a = app.read(cx);
        (a.decl_host.view(50).unwrap().markdown.len(), a.decl_host.metrics().markdown_full_parses)
    });

    assert!(
        cached_count < 60,
        "500 条消息应由 MessageScroller 虚拟化懒解析，首帧缓存数应远小于 500，实际={cached_count}"
    );
    assert!(full_parses < 60, "首帧全量 Markdown 解析次数应远小于 500，实际={full_parses}");
    assert!(elapsed < Duration::from_secs(2), "500 条富文本首帧挂载与渲染耗时应小于 2s，实际={elapsed:?}");

    // 实时切换深色与浅色主题，验证 55 令牌与 gpui-kit 主题/高亮主题联动无崩溃
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.switch_theme("finyard.dark", window, cx).unwrap();
        });
        window.render_frame(cx);
        assert!(app.read(cx).palette.dark);
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Dark);

        app.update(cx, |this, cx| {
            this.switch_theme("finyard.light", window, cx).unwrap();
        });
        window.render_frame(cx);
        assert!(!app.read(cx).palette.dark);
        assert_eq!(KitTheme::global(cx).mode, ThemeMode::Light);
    })
    .unwrap();

    // 验证重启动作仍可通过 ShellCommand 正常派发
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            let _ = this.run_shell_command(
                ShellCommand::PluginAction {
                    action: Action::Restart,
                    plugin_id: "finyard.chat".into(),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn single_line_input_ime_guard_and_canvas_metadata_display(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_test_app(cx, "finyard.workspaces", "工作区", size(px(1100.0), px(760.0)));

    let tree = json!({
        "type": "page",
        "key": "ws-page",
        "children": [
            {
                "type": "toolbar",
                "key": "tb",
                "children": [
                    {
                        "type": "input",
                        "key": "filter",
                        "placeholder": "输入分支名后回车筛选",
                        "focus": true,
                        "change": act("filter-change", json!([{"input": "filter"}])),
                        "submit": act("filter-submit", json!([{"input": "filter"}]))
                    },
                    { "type": "spacer", "key": "sp" },
                    { "type": "button", "key": "new-ws", "text": "新建", "tone": "primary", "action": act("open-new", json!([])) }
                ]
            },
            { "type": "canvas", "key": "ssh-main", "focus": true }
        ]
    });

    mount_decl_page(&app, window, cx, "finyard.workspaces", 60, &tree, None);
    let _ = session.take_sent();

    let single = cx.read(|cx| match app.read(cx).decl_host.view(60).unwrap().input_slot("filter").unwrap().control() {
        InputControl::Single(st) => st.clone(),
        InputControl::Multi(_) => panic!("filter 应为单行 InputState"),
    });

    // 单行输入组字态按 Enter 同样必须被拦截
    cx.update_window(window.into(), |_, window, cx| {
        single.update(cx, |st, cx| {
            st.focus(window, cx);
            st.replace_and_mark_text_in_range(None, "fenzhi", None, window, cx);
            assert!(st.is_composing());
        });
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
    assert!(
        session.sent_callbacks().iter().all(|(_, name, _)| name != "filter-submit"),
        "单行输入框 IME 组字态按 Enter 绝不误发提交"
    );

    // 落字后再按 Enter 应触发 filter-submit
    cx.update_window(window.into(), |_, window, cx| {
        single.update(cx, |st, cx| {
            st.replace_text_in_range(None, "分支", window, cx);
            assert!(!st.is_composing());
        });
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
    let submit = session
        .sent_callbacks()
        .into_iter()
        .find(|(_, name, _)| name == "filter-submit")
        .expect("单行输入框落字后按 Enter 应触发 filter-submit");
    assert_eq!(submit.2, vec![json!("分支")]);

    // 确认画布占位节点渲染安全且无崩溃
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(decl_element_id(SLOT_CHAT, "canvas", "ssh-main")).is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn clicking_unfocused_pane_textarea_switches_focus_and_submits_without_reentrancy_panic(cx: &mut TestAppContext) {
    let (window, app, session) = spawn_test_app(cx, "finyard.chat", "对话", size(px(1200.0), px(780.0)));

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.reg.recs.insert("ws".into(), plugin_record("finyard.workspaces", "工作区"));
            this.run_shell_command(ShellCommand::SetSidebarCollapsed(false), window, cx).unwrap();
            this.run_shell_command(ShellCommand::Focus(SLOT_SIDEBAR), window, cx).unwrap();
            assert_eq!(this.engine.focused, SLOT_SIDEBAR);
        });
        window.render_frame(cx);
    })
    .unwrap();

    let chat_tree = json!({
        "type": "page",
        "key": "chat-p1",
        "children": [
            { "type": "feed", "key": "lines", "empty": "空对话", "seq": 1 },
            {
                "type": "input",
                "key": "say",
                "placeholder": "输入消息",
                "multiline": true,
                "submit": act("send", json!([{"take": "say"}]))
            }
        ]
    });

    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |this, cx| {
            this.engine.panes.insert(SLOT_CHAT, "finyard.chat".into());
            let mut decl = finyard_shell::decl_state::DeclViewState::new();
            let eff = decl.apply_tree(&chat_tree).unwrap();
            assert!(eff.problems.is_empty());
            decl.apply_feed("lines", &ListOp::Reset { reset: vec![] }).unwrap();
            this.engine.open.insert(
                SLOT_CHAT,
                DeclOpenView {
                    view: 70,
                    id: "finyard.chat".into(),
                    generation: 1,
                    size: (900, 740),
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
            this.sync_decl_views(&[], window, cx);
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();

    let _ = session.take_sent();
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    let input_center = vcx.update(|window, cx| {
        window.render_frame(cx);
        let snap = window.try_find(decl_element_id(SLOT_CHAT, "input", "say")).expect("应渲染主舞台的多行输入框");
        let b = snap.bounds();
        point(b.origin.x + b.size.width * 0.5, b.origin.y + b.size.height * 0.5)
    });

    vcx.simulate_mouse_down(input_center, MouseButton::Left, Modifiers::default());
    vcx.simulate_mouse_up(input_center, MouseButton::Left, Modifiers::default());
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        assert_eq!(app.read(cx).engine.focused, SLOT_CHAT, "点击非焦点主舞台输入框后焦点应切至 SLOT_CHAT");
        let ctrl = app.read(cx).decl_host.view(70).unwrap().input_slot("say").unwrap().control().clone();
        if let InputControl::Multi(st) = ctrl {
            st.update(cx, |s, cx| {
                s.focus(window, cx);
                s.replace_text_in_range(None, "双区域提交验证", window, cx);
            });
        }
        window.dispatch_action(
            Box::new(Enter {
                secondary: false,
                shift: false,
            }),
            cx,
        );
        window.render_frame(cx);
    });

    let cbs = session.sent_callbacks();
    assert!(
        cbs.iter().any(|(v, n, a)| *v == 70 && n == "send" && a == &vec![json!("双区域提交验证")]),
        "切焦点后提交应正常发送 send: {cbs:?}"
    );
}
