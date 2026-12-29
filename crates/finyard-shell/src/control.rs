//! 外部探针测试控制协议（`FINYARD_CONTROL=1`）：命令解析、标准输入读循环与响应格式化。
//!
//! 本模块完全不依赖具体 GUI 框架；应用壳实现命令执行派发器后，
//! 即可完整支持 `finyard-probe` 的全部命令格式与输出行约定。

use std::collections::BTreeMap;
use std::io::BufRead;

use finyard_core::plugins::Action;
use finyard_core::procinfo;
use serde_json::Value as J;

use crate::layout::{Divider, Rect};
use crate::notice::{NoticeItem, SHOWN};
use crate::workbench::{ActiveContext, MainView, SidebarState, TERM_BOTTOM_DEFAULT_RATIO, TERM_RIGHT_DEFAULT_RATIO, TerminalDock};

/// 工作台侧边栏控制动作。
#[derive(Clone, Debug, PartialEq)]
pub enum SidebarAction {
    Toggle,
    Show,
    Hide,
    Width(f32),
}

/// 多标签终端控制动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermTabAction {
    New,
    Switch(u64),
    Close(u64),
}

/// 解析后的控制协议命令。
#[derive(Clone, Debug, PartialEq)]
pub enum ControlCommand {
    ClickXy { x: f32, y: f32 },
    Drag { x1: f32, y1: f32, x2: f32, y2: f32 },
    Key(String),
    Split { pane: u64, lr: bool },
    Close { pane: u64 },
    Theme(Option<String>),
    Pick { pane: u64, plugin_id: String },
    PluginAction { action: Action, plugin_id: String },
    WbState,
    WbView(MainView),
    WbTerm(TerminalDock),
    WbSidebar(SidebarAction),
    WbContext,
    WbSelectWorkspace(ActiveContext),
    WbTermTab(TermTabAction),
    WbCanvasMetrics,
    WbIdle(u64),
    Panic,
    Status,
    Type(String),
    Panes,
    WindowVisible(bool),
    Resize { w: f32, h: f32 },
    WinSize,
    Redraw,
    Invoke { pane: u64, name: String, arg: Option<String> },
    Notices,
    PickAns { pane: u64, path: Option<String> },
    Confirm { pane: u64 },
    Content { pane: u64 },
    QuitCf,
    CfAnswer { key: i32, button: i32 },
    Focused,
    Mem,
    Threads,
    Fds,
    Quit,
    MenuQuit,
    CloseWin,
}

/// 将一行控制协议文本解析为强类型 [`ControlCommand`]。
pub fn parse_command(line: &str) -> Result<ControlCommand, String> {
    let w: Vec<&str> = line.split_whitespace().collect();
    if w.is_empty() {
        return Err("空命令".into());
    }
    let num = |i: usize| w.get(i).and_then(|s| s.parse::<f32>().ok()).ok_or_else(|| format!("第 {i} 个参数不是数"));
    let cmd = match w[0] {
        "clickxy" => ControlCommand::ClickXy { x: num(1)?, y: num(2)? },
        "drag" => ControlCommand::Drag {
            x1: num(1)?,
            y1: num(2)?,
            x2: num(3)?,
            y2: num(4)?,
        },
        "key" => {
            let k = w.get(1).copied().unwrap_or("");
            if k.is_empty() {
                return Err("缺按键".into());
            }
            ControlCommand::Key(k.to_string())
        }
        "split" => {
            let lr = match w.get(2).copied() {
                Some("lr") => true,
                Some("tb") => false,
                _ => return Err("方向是 lr 或 tb".into()),
            };
            ControlCommand::Split { pane: num(1)? as u64, lr }
        }
        "close" => ControlCommand::Close { pane: num(1)? as u64 },
        "theme" => ControlCommand::Theme(w.get(1).map(|s| (*s).to_string())),
        "pick" => ControlCommand::Pick {
            pane: num(1)? as u64,
            plugin_id: w.get(2).ok_or("缺插件 id")?.to_string(),
        },
        "enable" | "disable" | "restart" => {
            let plugin_id = w.get(1).ok_or("缺插件 id")?.to_string();
            let action = match w[0] {
                "enable" => Action::Enable,
                "disable" => Action::Disable,
                _ => Action::Restart,
            };
            ControlCommand::PluginAction { action, plugin_id }
        }
        "wb_state" => ControlCommand::WbState,
        "wb_view" => {
            let raw = w
                .get(1)
                .ok_or("缺视图名（chat|needs|agents|settings:general|settings:plugins|settings:example）")?;
            let view = MainView::parse(raw).ok_or_else(|| format!("不认识的工作台视图：{raw}"))?;
            ControlCommand::WbView(view)
        }
        "wb_term" => {
            let mode = w.get(1).copied().ok_or("缺终端模式（collapsed|bottom|right）")?;
            let ratio = w.get(2).and_then(|s| s.parse::<f32>().ok());
            let dock = match mode {
                "collapsed" | "closed" | "off" => TerminalDock::Collapsed,
                "bottom" => TerminalDock::BottomDrawer {
                    ratio: ratio.unwrap_or(TERM_BOTTOM_DEFAULT_RATIO),
                }
                .clamped(),
                "right" => TerminalDock::RightSplit {
                    ratio: ratio.unwrap_or(TERM_RIGHT_DEFAULT_RATIO),
                }
                .clamped(),
                other => return Err(format!("不认识的终端模式：{other}")),
            };
            ControlCommand::WbTerm(dock)
        }
        "wb_sidebar" => {
            let arg = w.get(1).copied().ok_or("缺侧边栏参数（toggle|show|hide|<width>）")?;
            let action = match arg {
                "toggle" => SidebarAction::Toggle,
                "show" => SidebarAction::Show,
                "hide" => SidebarAction::Hide,
                other => {
                    let width = other.parse::<f32>().map_err(|_| format!("侧边栏参数不对：{other}"))?;
                    SidebarAction::Width(SidebarState::clamp_width(width))
                }
            };
            ControlCommand::WbSidebar(action)
        }
        "wb_context" => ControlCommand::WbContext,
        "wb_canvas_metrics" => ControlCommand::WbCanvasMetrics,
        "wb_idle" => {
            let secs = w.get(1).and_then(|s| s.parse::<u64>().ok()).ok_or("缺空闲回收秒数（300|900|1800|3600）")?;
            if !crate::workbench::IDLE_STOP_PRESETS_SECS.contains(&secs) {
                return Err(format!("不支持的空闲回收档位：{secs}（仅支持 300/900/1800/3600）"));
            }
            ControlCommand::WbIdle(secs)
        }
        "wb_select_workspace" => {
            let rest = line
                .split_once(' ')
                .map(|x| x.1.trim())
                .filter(|s| !s.is_empty())
                .ok_or("缺工作区参数（JSON 或 wt_id [cwd] [branch] [repo_root]）")?;
            let ctx = if rest.starts_with('{') {
                serde_json::from_str::<ActiveContext>(rest).map_err(|e| format!("wb_select_workspace JSON 解析失败：{e}"))?
            } else {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                let opt = |i: usize| parts.get(i).copied().filter(|s| !s.is_empty() && *s != "-").map(str::to_string);
                ActiveContext {
                    wt_id: opt(0),
                    cwd: opt(1),
                    branch: opt(2),
                    repo_root: opt(3),
                    conv: None,
                    active_agent: None,
                }
            };
            ControlCommand::WbSelectWorkspace(ctx)
        }
        "wb_term_tab" => {
            let arg = w.get(1).copied().ok_or("缺终端标签动作（new|switch:<slot>|close:<slot>）")?;
            let act = if arg == "new" {
                TermTabAction::New
            } else if let Some(s) = arg.strip_prefix("switch:") {
                let slot = s.parse::<u64>().map_err(|_| format!("槽位号不对：{s}"))?;
                TermTabAction::Switch(slot)
            } else if let Some(s) = arg.strip_prefix("close:") {
                let slot = s.parse::<u64>().map_err(|_| format!("槽位号不对：{s}"))?;
                TermTabAction::Close(slot)
            } else {
                return Err(format!("不认识的终端标签动作：{arg}"));
            };
            ControlCommand::WbTermTab(act)
        }
        "panic" => ControlCommand::Panic,
        "status" => ControlCommand::Status,
        "type" => {
            let text = line.split_once(' ').map(|x| x.1).ok_or("缺字")?;
            ControlCommand::Type(text.to_string())
        }
        "panes" => ControlCommand::Panes,
        "window" => match w.get(1).copied() {
            Some("hide") => ControlCommand::WindowVisible(false),
            Some("show") => ControlCommand::WindowVisible(true),
            _ => return Err("要 hide 或 show".into()),
        },
        "resize" => ControlCommand::Resize { w: num(1)?, h: num(2)? },
        "winsize" => ControlCommand::WinSize,
        "redraw" => ControlCommand::Redraw,
        "invoke" => {
            let pane = num(1)? as u64;
            let name = w.get(2).ok_or("缺回调名")?.to_string();
            let arg = (w.len() > 3).then(|| w[3..].join(" "));
            ControlCommand::Invoke { pane, name, arg }
        }
        "notices" => ControlCommand::Notices,
        "pickans" => {
            let pane = num(1)? as u64;
            let raw = w.get(2).ok_or("缺路径或 cancel")?;
            let path = (*raw != "cancel").then(|| (*raw).to_string());
            ControlCommand::PickAns { pane, path }
        }
        "confirm" => ControlCommand::Confirm { pane: num(1)? as u64 },
        "content" => ControlCommand::Content { pane: num(1)? as u64 },
        "quitcf" => ControlCommand::QuitCf,
        "cfanswer" => ControlCommand::CfAnswer {
            key: num(1)? as i32,
            button: num(2)? as i32,
        },
        "focused" => ControlCommand::Focused,
        "mem" => ControlCommand::Mem,
        "threads" => ControlCommand::Threads,
        "fds" => ControlCommand::Fds,
        "quit" => ControlCommand::Quit,
        "menuquit" => ControlCommand::MenuQuit,
        "closewin" => ControlCommand::CloseWin,
        other => return Err(format!("不认识的命令 {other}")),
    };
    Ok(cmd)
}

/// 启动标准输入控制读循环：每读到一行非空命令就调用 `dispatch(line, reply_tx)` 投递给界面线程，
/// 等待 `reply_tx` 回传结果后经 `write_line` 输出 `OK <line>` 或 `ERR <line> <reason>`。
pub fn start_stdin_loop<D, W>(dispatch: D, write_line: W)
where
    D: Fn(String, std::sync::mpsc::Sender<Result<(), String>>) -> bool + Send + 'static,
    W: Fn(&str) + Send + 'static,
{
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            if !dispatch(line.clone(), tx) {
                break;
            }
            match rx.recv() {
                Ok(Ok(())) => write_line(&format!("OK {line}")),
                Ok(Err(e)) => write_line(&format!("ERR {line} {e}")),
                Err(_) => break,
            }
        }
    });
}

/// 进程自身资源查询（`mem` / `threads` / `fds`）。
pub fn format_mem() -> Result<String, String> {
    let pid = std::process::id() as i32;
    procinfo::footprint(pid).map(|v| format!("MEM {v}")).ok_or_else(|| "查不到内存".into())
}

pub fn format_threads() -> Result<String, String> {
    let pid = std::process::id() as i32;
    procinfo::threads(pid).map(|v| format!("THREADS {v}")).ok_or_else(|| "查不到线程数".into())
}

pub fn format_fds() -> Result<String, String> {
    let pid = std::process::id() as i32;
    procinfo::fds(pid).map(|v| format!("FDS {v}")).ok_or_else(|| "查不到描述符".into())
}

/// 格式化 `PANES` 与 `DIVIDERS` 两行输出。
pub fn format_panes(area: Rect, panes: &[(u64, Rect)], dividers: &[Divider]) -> (String, String) {
    let p: Vec<String> = panes.iter().map(|(id, r)| format!("{id}:{},{},{},{}", r.x, r.y, r.w, r.h)).collect();
    let d: Vec<String> = dividers
        .iter()
        .enumerate()
        .map(|(i, d)| format!("{i}:{},{},{},{}:{}", d.rect.x, d.rect.y, d.rect.w, d.rect.h, if d.lr { "lr" } else { "tb" }))
        .collect();
    (format!("PANES area={},{} {}", area.w, area.h, p.join(" ")), format!("DIVIDERS {}", d.join(" ")))
}

/// 格式化 `STATUS` 输出行。
pub fn format_status_lines(recs: &BTreeMap<String, J>) -> Vec<String> {
    recs.values()
        .map(|r| {
            format!(
                "STATUS {} {} gen={} pid={} since={} reason={}",
                r["id"].as_str().unwrap_or("-"),
                r["state"].as_str().unwrap_or(""),
                r["generation"],
                r["pid"],
                r["state_since_unix_ms"],
                r["reason"].as_str().unwrap_or("")
            )
        })
        .collect()
}

/// 格式化 `NOTICE` 输出行。
pub fn format_notice_lines<'a>(items: impl IntoIterator<Item = &'a NoticeItem>) -> Vec<String> {
    items
        .into_iter()
        .enumerate()
        .map(|(i, n)| format!("NOTICE {} {:?} shown={} {}", n.key, n.level, i < SHOWN, n.text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::Level;

    #[test]
    fn parse_commands_and_errors() {
        assert_eq!(parse_command("split 0 lr").unwrap(), ControlCommand::Split { pane: 0, lr: true });
        assert_eq!(parse_command("split 2 tb").unwrap(), ControlCommand::Split { pane: 2, lr: false });
        assert!(parse_command("split 0 diag").is_err());

        assert_eq!(parse_command("type hello world").unwrap(), ControlCommand::Type("hello world".into()));
        assert_eq!(
            parse_command("invoke 1 submit foo bar").unwrap(),
            ControlCommand::Invoke {
                pane: 1,
                name: "submit".into(),
                arg: Some("foo bar".into())
            }
        );
        assert_eq!(parse_command("pickans 0 cancel").unwrap(), ControlCommand::PickAns { pane: 0, path: None });
        assert_eq!(
            parse_command("pickans 0 /tmp/demo").unwrap(),
            ControlCommand::PickAns {
                pane: 0,
                path: Some("/tmp/demo".into())
            }
        );
        assert_eq!(parse_command("window hide").unwrap(), ControlCommand::WindowVisible(false));
        assert_eq!(parse_command("window show").unwrap(), ControlCommand::WindowVisible(true));
        assert_eq!(parse_command("wb_state").unwrap(), ControlCommand::WbState);
        assert_eq!(
            parse_command("wb_view settings:plugins").unwrap(),
            ControlCommand::WbView(MainView::Settings(crate::workbench::SettingsTab::Plugins))
        );
        assert_eq!(
            parse_command("wb_term bottom 0.4").unwrap(),
            ControlCommand::WbTerm(TerminalDock::BottomDrawer { ratio: 0.4 })
        );
        assert_eq!(
            parse_command("wb_term right").unwrap(),
            ControlCommand::WbTerm(TerminalDock::RightSplit {
                ratio: TERM_RIGHT_DEFAULT_RATIO
            })
        );
        assert_eq!(parse_command("wb_term collapsed").unwrap(), ControlCommand::WbTerm(TerminalDock::Collapsed));
        assert_eq!(parse_command("wb_sidebar toggle").unwrap(), ControlCommand::WbSidebar(SidebarAction::Toggle));
        assert_eq!(parse_command("wb_sidebar 320").unwrap(), ControlCommand::WbSidebar(SidebarAction::Width(320.0)));
        assert_eq!(parse_command("wb_context").unwrap(), ControlCommand::WbContext);
        assert_eq!(parse_command("wb_canvas_metrics").unwrap(), ControlCommand::WbCanvasMetrics);
        assert_eq!(parse_command("wb_term_tab new").unwrap(), ControlCommand::WbTermTab(TermTabAction::New));
        assert_eq!(
            parse_command("wb_term_tab switch:101").unwrap(),
            ControlCommand::WbTermTab(TermTabAction::Switch(101))
        );
        assert_eq!(
            parse_command("wb_term_tab close:102").unwrap(),
            ControlCommand::WbTermTab(TermTabAction::Close(102))
        );
        assert_eq!(
            parse_command("wb_select_workspace wt-a /tmp/a main /tmp/repo").unwrap(),
            ControlCommand::WbSelectWorkspace(ActiveContext {
                repo_root: Some("/tmp/repo".into()),
                wt_id: Some("wt-a".into()),
                cwd: Some("/tmp/a".into()),
                branch: Some("main".into()),
                conv: None,
                active_agent: None,
            })
        );
        assert!(parse_command("unknown_cmd").is_err());
    }

    #[test]
    fn format_helpers_match_protocol() {
        let area = Rect {
            x: 8.0,
            y: 8.0,
            w: 800.0,
            h: 600.0,
        };
        let (p, d) = format_panes(area, &[(0, area)], &[]);
        assert_eq!(p, "PANES area=800,600 0:8,8,800,600");
        assert_eq!(d, "DIVIDERS ");

        let items = [NoticeItem {
            key: 1,
            from: "finyard".into(),
            text: "ok".into(),
            level: Level::Info,
            shown: true,
        }];
        assert_eq!(format_notice_lines(&items), vec!["NOTICE 1 Info shown=true ok"]);
    }
}
