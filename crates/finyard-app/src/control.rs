//! 外部探针控制协议（`FINYARD_CONTROL=1`）派发层。
//!
//! 命令解析与标准输入循环直接复用 `finyard_shell::control`，本模块把 [`ControlCommand`]
//! 映射到 `FinyardApp<S>` 与 `ShellEngine<S>`，并按探针协议输出响应行。

use std::io::Write;
use std::sync::mpsc;

use finyard_shell::closing::Target;
use finyard_shell::control::{
    self, ControlCommand, SidebarAction, TermTabAction, format_fds, format_mem, format_notice_lines, format_panes, format_status_lines, format_threads,
};
use finyard_shell::session::CoreSession;
use finyard_shell::sink::ShellCommand;
use gpui_kit::{Context, Window};
use serde_json::json;

use crate::app::FinyardApp;

fn write_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// 启动标准输入控制协议后台读线程，返回待前端轮询消费的命令通道。
pub fn spawn_stdin_channel() -> mpsc::Receiver<(ControlCommand, mpsc::Sender<Result<String, String>>)> {
    let (tx, rx) = mpsc::channel::<(ControlCommand, mpsc::Sender<Result<String, String>>)>();
    control::start_stdin_loop(
        move |line, done| {
            let cmd = match control::parse_command(&line) {
                Ok(c) => c,
                Err(e) => {
                    let _ = done.send(Err(e));
                    return true;
                }
            };
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx.send((cmd, reply_tx)).is_err() {
                return false;
            }
            match reply_rx.recv() {
                Ok(Ok(body)) => {
                    for out_line in body.lines() {
                        if !out_line.is_empty() {
                            write_line(out_line);
                        }
                    }
                    let _ = done.send(Ok(()));
                    true
                }
                Ok(Err(e)) => {
                    let _ = done.send(Err(e));
                    true
                }
                Err(_) => false,
            }
        },
        write_line,
    );
    rx
}

/// 查找可接收 `Type`/`Key` 直通输入的活跃画布（优先焦点槽位，其次展开态当前工作区活跃终端槽位）。
fn active_canvas_target<S: CoreSession + 'static>(app: &FinyardApp<S>) -> Option<(u64, String)> {
    let pick = |slot: u64| {
        app.engine
            .open
            .get(&slot)
            .and_then(|open| open.decl.canvases().into_iter().find(|(_, _, here)| *here).map(|(k, _, _)| (open.view, k)))
    };
    pick(app.engine.focused).or_else(|| {
        app.engine
            .workbench
            .terminal_dock
            .is_open()
            .then(|| app.engine.workbench.active_term_slot().and_then(pick))
            .flatten()
    })
}

/// 在 GPUI 窗口上下文中执行一条控制协议命令并返回结构化响应正文。
pub fn dispatch<S: CoreSession + 'static>(
    app: &mut FinyardApp<S>,
    cmd: ControlCommand,
    window: &mut Window,
    cx: &mut Context<FinyardApp<S>>,
) -> Result<String, String> {
    match cmd {
        ControlCommand::ClickXy { x, y } => {
            app.run_shell_command(ShellCommand::FocusAt { x, y }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Drag { x1, y1, x2, y2 } => {
            let (_, divs) = app.engine.arrange();
            let hit = divs
                .iter()
                .enumerate()
                .find(|(_, d)| x1 >= d.rect.x && x1 <= d.rect.x + d.rect.w && y1 >= d.rect.y && y1 <= d.rect.y + d.rect.h);
            let Some((index, div)) = hit else {
                return Err("起点不在分隔线上".into());
            };
            let pos = if div.lr { x2 } else { y2 };
            app.run_shell_command(ShellCommand::Drag { index, pos }, window, cx)?;
            app.run_shell_command(ShellCommand::DragDone, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Key(key) => {
            if !app.handle_key_name(&key, window, cx)
                && let Some((view, canvas_key)) = active_canvas_target(app)
            {
                let normalized = match key.to_ascii_lowercase().as_str() {
                    "return" => "enter".to_string(),
                    "esc" => "escape".to_string(),
                    other => other.to_string(),
                };
                app.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "key".into(),
                        args: vec![
                            serde_json::Value::String(normalized),
                            serde_json::Value::Bool(false),
                            serde_json::Value::Bool(false),
                            serde_json::Value::Bool(false),
                            serde_json::Value::Bool(false),
                            serde_json::Value::String(canvas_key),
                        ],
                    },
                    window,
                    cx,
                )?;
            }
            Ok(String::new())
        }
        ControlCommand::Type(text) => {
            if let Some((view, canvas_key)) = active_canvas_target(app) {
                app.run_shell_command(
                    ShellCommand::DeclEvent {
                        view,
                        name: "text".into(),
                        args: vec![serde_json::Value::String(text), serde_json::Value::String(canvas_key)],
                    },
                    window,
                    cx,
                )?;
                Ok(String::new())
            } else {
                Err("当前焦点分区没有活跃画布可接收输入".into())
            }
        }
        ControlCommand::Split { pane, lr } => {
            app.run_shell_command(ShellCommand::Split { pane, lr }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Close { pane } => {
            app.run_shell_command(ShellCommand::Close { pane }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Theme(None) => Ok(format!("THEME {}", app.engine.theme.id)),
        ControlCommand::Theme(Some(id)) => {
            let normalized = match id.as_str() {
                "light" => "finyard.light".to_string(),
                "dark" => "finyard.dark".to_string(),
                _ => id,
            };
            app.switch_theme(&normalized, window, cx)?;
            Ok(format!("THEME {}", app.engine.theme.id))
        }
        ControlCommand::Pick { pane, plugin_id } => {
            app.run_shell_command(ShellCommand::PickPlugin { pane, plugin_id }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::PluginAction { action, plugin_id } => {
            app.run_shell_command(ShellCommand::PluginAction { action, plugin_id }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::WbState => {
            let wb = &app.engine.workbench;
            let lay = app.engine.arrange_workbench();
            let visible_slots: Vec<u64> = lay.visible_slots.iter().map(|(id, _)| *id).collect();
            let mut open_slots: Vec<u64> = app.engine.open.keys().copied().collect();
            open_slots.sort_unstable();
            let term_tabs: Vec<_> = wb
                .active_term_group()
                .map(|g| {
                    g.tabs
                        .iter()
                        .enumerate()
                        .map(|(i, t)| json!({"slot": t.slot, "title": t.title, "cwd": t.cwd, "active": i == g.active}))
                        .collect()
                })
                .unwrap_or_default();
            let payload = json!({
                "main_view": wb.main_view.key(),
                "terminal_dock": wb.terminal_dock.mode_key(),
                "terminal_ratio": wb.terminal_dock.ratio(),
                "sidebar_width": wb.sidebar.width,
                "sidebar_collapsed": wb.sidebar.collapsed,
                "pending_needs": wb.sidebar.pending_needs_count,
                "default_backend": wb.default_backend,
                "idle_stop_secs": wb.idle_stop_secs,
                "visible_slots": visible_slots,
                "open_slots": open_slots,
                "active_term_slot": wb.active_term_slot(),
                "term_group_key": wb.active_term_group_key(),
                "term_tabs": term_tabs,
                "all_term_slots": wb.all_term_slots(),
                "context": wb.context,
                "legacy_pane_chrome": false,
            });
            Ok(format!("WB_STATE {payload}"))
        }
        ControlCommand::WbContext => {
            let wb = &app.engine.workbench;
            let payload = json!({
                "context": wb.context,
                "display_title": wb.context.display_title(),
                "term_group_key": wb.active_term_group_key(),
                "active_term_slot": wb.active_term_slot(),
                "all_term_slots": wb.all_term_slots(),
            });
            Ok(format!("WB_CONTEXT {payload}"))
        }
        ControlCommand::WbSelectWorkspace(ctx) => {
            app.run_shell_command(ShellCommand::SelectContext(ctx), window, cx)?;
            let wb = &app.engine.workbench;
            let payload = json!({
                "context": wb.context,
                "display_title": wb.context.display_title(),
                "term_group_key": wb.active_term_group_key(),
                "active_term_slot": wb.active_term_slot(),
            });
            Ok(format!("WB_CONTEXT {payload}"))
        }
        ControlCommand::WbTermTab(act) => {
            match act {
                TermTabAction::New => app.run_shell_command(ShellCommand::OpenTerminalTab, window, cx)?,
                TermTabAction::Switch(slot) => app.run_shell_command(ShellCommand::SwitchTerminalTab(slot), window, cx)?,
                TermTabAction::Close(slot) => app.run_shell_command(ShellCommand::CloseTerminalTab(slot), window, cx)?,
            }
            let wb = &app.engine.workbench;
            let payload = json!({
                "term_group_key": wb.active_term_group_key(),
                "active_term_slot": wb.active_term_slot(),
                "all_term_slots": wb.all_term_slots(),
            });
            Ok(format!("WB_TERM_TAB {payload}"))
        }
        ControlCommand::WbCanvasMetrics => {
            let m = app.canvas_metrics();
            let payload = json!({
                "frames_applied": m.frames_applied,
                "strips_blitted": m.strips_blitted,
                "images_created": m.images_created,
                "images_dropped": m.images_dropped,
                "live_images": m.live_images(),
                "backing_reallocs": m.backing_reallocs,
            });
            Ok(format!("WB_CANVAS_METRICS {payload}"))
        }
        ControlCommand::WbIdle(secs) => {
            app.run_shell_command(ShellCommand::SetIdleStopSecs(secs), window, cx)?;
            Ok(format!("WB_IDLE {}", app.engine.workbench.idle_stop_secs))
        }
        ControlCommand::WbView(view) => {
            app.run_shell_command(ShellCommand::SwitchMainView(view), window, cx)?;
            Ok(format!("WB_VIEW {}", view.key()))
        }
        ControlCommand::WbTerm(dock) => {
            app.run_shell_command(ShellCommand::SetTerminalDock(dock), window, cx)?;
            Ok(format!("WB_TERM {}", app.engine.workbench.terminal_dock.mode_key()))
        }
        ControlCommand::WbSidebar(action) => {
            match action {
                SidebarAction::Toggle => app.run_shell_command(ShellCommand::ToggleSidebar, window, cx)?,
                SidebarAction::Show => app.run_shell_command(ShellCommand::SetSidebarCollapsed(false), window, cx)?,
                SidebarAction::Hide => app.run_shell_command(ShellCommand::SetSidebarCollapsed(true), window, cx)?,
                SidebarAction::Width(w) => {
                    app.run_shell_command(ShellCommand::ResizeSidebar(w), window, cx)?;
                    app.run_shell_command(ShellCommand::DragDone, window, cx)?;
                }
            }
            Ok(format!(
                "WB_SIDEBAR width={:.0} collapsed={}",
                app.engine.workbench.sidebar.width, app.engine.workbench.sidebar.collapsed
            ))
        }
        ControlCommand::Status => {
            let lines = format_status_lines(&app.engine.reg.recs);
            Ok(lines.join("\n"))
        }
        ControlCommand::Panes => {
            let (panes, divs) = app.engine.arrange();
            let (p_line, d_line) = format_panes(app.engine.area(), &panes, &divs);
            Ok(format!("{p_line}\n{d_line}"))
        }
        ControlCommand::Notices => {
            let lines = format_notice_lines(app.engine.notes.visible());
            Ok(lines.join("\n"))
        }
        ControlCommand::Confirm { pane } => match app.engine.pane_confirm(pane) {
            Some(cf) => Ok(format!(
                "CONFIRM {pane} open key={} title={} buttons={}",
                cf.key,
                cf.title,
                cf.buttons.join("|")
            )),
            None => Ok(format!("CONFIRM {pane} closed")),
        },
        ControlCommand::QuitCf => match app.engine.closing.quit_cf() {
            Some(cf) => Ok(format!("QUITCF open key={} title={} buttons={}", cf.key, cf.title, cf.buttons.join("|"))),
            None => Ok("QUITCF closed".into()),
        },
        ControlCommand::CfAnswer { key, button } => {
            app.run_shell_command(ShellCommand::ConfirmAnswer { key, button, had_focus: true }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::PickAns { pane, path } => {
            let Some(view) = app.engine.open.get(&pane).map(|o| o.view) else {
                return Err(format!("分区 {pane} 没有打开视图"));
            };
            let Some(req) = app.engine.picks.get(&view).map(|p| p.req) else {
                return Err(format!("视图 {view} 没有打开的选择框"));
            };
            app.run_shell_command(ShellCommand::PickDone { view, req, path }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Content { pane } => {
            let (w, h) = app.engine.content_size(pane);
            Ok(format!("CONTENT {pane} {w} {h}"))
        }
        ControlCommand::Resize { w, h } => {
            window.resize(gpui_kit::size(gpui_kit::px(w), gpui_kit::px(h)));
            app.run_shell_command(ShellCommand::ResizeWindow { w, h }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::WinSize => Ok(format!("WINSIZE {:.0} {:.0}", app.engine.window.0, app.engine.window.1)),
        ControlCommand::Focused => Ok(format!("FOCUSED {}", app.engine.focused)),
        ControlCommand::Redraw => {
            cx.notify();
            Ok(String::new())
        }
        ControlCommand::Mem => format_mem(),
        ControlCommand::Threads => format_threads(),
        ControlCommand::Fds => format_fds(),
        ControlCommand::Quit => {
            app.shutdown_and_quit(window, cx);
            Ok(String::new())
        }
        ControlCommand::MenuQuit | ControlCommand::CloseWin => {
            app.run_shell_command(ShellCommand::RequestClose(Target::Quit), window, cx)?;
            Ok(String::new())
        }
        ControlCommand::WindowVisible(v) => {
            app.set_window_shown(v);
            Ok(String::new())
        }
        ControlCommand::Invoke { pane, name, arg } => {
            let Some(view) = app.engine.open.get(&pane).map(|o| o.view) else {
                return Err(format!("分区 {pane} 没有打开视图"));
            };
            let args = arg
                .map(|a| {
                    serde_json::from_str::<serde_json::Value>(&a)
                        .map(|v| match v {
                            serde_json::Value::Array(arr) => arr,
                            other => vec![other],
                        })
                        .unwrap_or_else(|_| vec![serde_json::Value::String(a)])
                })
                .unwrap_or_default();
            app.run_shell_command(ShellCommand::DeclEvent { view, name, args }, window, cx)?;
            Ok(String::new())
        }
        ControlCommand::Panic => panic!("控制命令触发崩溃"),
    }
}
