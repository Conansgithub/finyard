//! 测试命令（F1，`FINYARD_CONTROL=1`）：从标准输入一行读一条，在界面线程上执行。
//! 每条命令的回答写到标准输出，最后一行是 `OK <命令>` 或 `ERR <命令> <原因>`。
//! 命令里推迟到下一轮的动作（选中跟随点击、按钮）都做完了才回 `OK`，脚本的先后就是执行的先后。
use std::io::BufRead;

use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, SharedString};

use crate::{out, with_app};
use finyard_core::plugins::Action;
use finyard_core::procinfo;

pub fn start() {
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let l = line.clone();
            let posted = slint::invoke_from_event_loop(move || {
                let r = run(&l);
                // 回答也排进推迟队列，排两次：命令推迟的动作、以及它们再推迟的，都做完才回答。
                crate::later(move |_| {
                    crate::later(move |_| {
                        let _ = tx.send(r);
                    })
                });
            });
            if posted.is_err() {
                break;
            }
            match rx.recv() {
                Ok(Ok(())) => out(&format!("OK {line}")),
                Ok(Err(e)) => out(&format!("ERR {line} {e}")),
                Err(_) => break,
            }
        }
    });
}

pub(crate) fn run(line: &str) -> Result<(), String> {
    let w: Vec<&str> = line.split_whitespace().collect();
    let num = |i: usize| w.get(i).and_then(|s| s.parse::<f32>().ok()).ok_or_else(|| format!("第 {i} 个参数不是数"));
    match w[0] {
        "clickxy" => {
            let p = LogicalPosition::new(num(1)?, num(2)?);
            winit_press(p);
            dispatch(WindowEvent::PointerMoved { position: p });
            dispatch(WindowEvent::PointerPressed {
                position: p,
                button: PointerEventButton::Left,
            });
            dispatch(WindowEvent::PointerReleased {
                position: p,
                button: PointerEventButton::Left,
            });
        }
        // 真的鼠标拖动：在 (x1,y1) 按下，分 10 步移到 (x2,y2)，松开。
        "drag" => {
            let (a, b) = (LogicalPosition::new(num(1)?, num(2)?), LogicalPosition::new(num(3)?, num(4)?));
            winit_press(a);
            dispatch(WindowEvent::PointerMoved { position: a });
            dispatch(WindowEvent::PointerPressed {
                position: a,
                button: PointerEventButton::Left,
            });
            for k in 1..=10 {
                let t = k as f32 / 10.0;
                dispatch(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t),
                });
            }
            dispatch(WindowEvent::PointerReleased {
                position: b,
                button: PointerEventButton::Left,
            });
        }
        "key" => {
            let text: SharedString = match w.get(1).copied().unwrap_or("") {
                "enter" => Key::Return.into(),
                "tab" => Key::Tab.into(),
                "esc" => Key::Escape.into(),
                "backtab" => Key::Backtab.into(),
                "backspace" => Key::Backspace.into(),
                "up" => Key::UpArrow.into(),
                "down" => Key::DownArrow.into(),
                "" => return Err("缺按键".into()),
                ch => ch.into(),
            };
            dispatch(WindowEvent::KeyPressed { text: text.clone() });
            dispatch(WindowEvent::KeyReleased { text });
        }
        "split" => {
            let lr = match w.get(2).copied() {
                Some("lr") => true,
                Some("tb") => false,
                _ => return Err("方向是 lr 或 tb".into()),
            };
            let id = num(1)? as u64;
            if !with_app(|a| a.split(id, lr)).unwrap_or(false) {
                return Err("切不了".into());
            }
        }
        "close" => {
            let id = num(1)? as u64;
            if !with_app(|a| a.close(id)).unwrap_or(false) {
                return Err("没有这块".into());
            }
        }
        // 换主题由核心办（写设置、通知插件），界面照核心交来的画；画上了打 THEME。不给 id 只打当前的。
        "theme" => match w.get(1) {
            Some(id) => with_app(|a| match a.core.as_mut() {
                Some(c) => {
                    c.theme_echo = true;
                    c.plugs.set_theme(id);
                    Ok(())
                }
                None => Err("没接核心".to_string()),
            })
            .ok_or("界面正忙")??,
            None => {
                with_app(|a| out(&format!("THEME {} {}", a.theme.id, a.theme_readback())));
            }
        },
        // 把插件放进分区；启用、停用、重启（B3）
        "pick" => {
            let pane = num(1)? as u64;
            let id = w.get(2).ok_or("缺插件 id")?;
            with_app(|a| a.pick(pane, id)).ok_or("界面正忙")??;
        }
        "enable" | "disable" | "restart" => {
            let id = w.get(1).ok_or("缺插件 id")?;
            let act = match w[0] {
                "enable" => Action::Enable,
                "disable" => Action::Disable,
                _ => Action::Restart,
            };
            with_app(|a| a.core_act(act, id)).ok_or("界面正忙")?;
        }
        // F1：在主线程上 panic。发行版是 panic = "abort"（D9），主程序立刻死掉，由看门进程收掉插件（F4）
        "panic" => panic!("测试命令 panic"),
        // 分区里插件界面的 Bridge 属性，打 `GET <分区> <属性> <JSON>`
        "get" => {
            let pane = num(1)? as u64;
            let name = w.get(2).ok_or("缺属性名")?;
            let v = with_app(|a| a.get_prop(pane, name))
                .ok_or("界面正忙")?
                .ok_or("这块没有开着的插件界面，或者没有这个属性")?;
            out(&format!("GET {pane} {name} {v}"));
        }
        // 每个插件一行 STATUS，每个放着插件的分区一行 PANE
        "status" => {
            with_app(|a| {
                if let Some(c) = &a.core {
                    for r in c.recs.values() {
                        out(&format!(
                            "STATUS {} {} gen={} pid={} since={} reason={}",
                            r["id"].as_str().unwrap_or("-"),
                            r["state"].as_str().unwrap_or(""),
                            r["generation"],
                            r["pid"],
                            r["state_since_unix_ms"],
                            r["reason"].as_str().unwrap_or("")
                        ));
                    }
                }
                for (pane, id) in &a.panes {
                    let view = a.core.as_ref().and_then(|c| c.open.get(pane)).map_or(0, |o| o.view);
                    out(&format!("PANE {pane} plugin={id} ui={} view={view}", a.pane_ui(*pane)));
                }
            });
        }
        // 打字：交给当前有焦点的元素
        "type" => {
            let text = line.split_once(' ').map(|x| x.1).ok_or("缺字")?;
            for ch in text.chars() {
                let t: SharedString = ch.to_string().into();
                dispatch(WindowEvent::KeyPressed { text: t.clone() });
                dispatch(WindowEvent::KeyReleased { text: t });
            }
        }
        "scroll" => {
            let p = LogicalPosition::new(num(1)?, num(2)?);
            dispatch(WindowEvent::PointerMoved { position: p });
            dispatch(WindowEvent::PointerScrolled {
                position: p,
                delta_x: 0.0,
                delta_y: num(3)?,
            });
        }
        "panes" => {
            with_app(|a| {
                let (panes, dividers) = a.arrange();
                let p: Vec<String> = panes.iter().map(|(id, r)| format!("{id}:{},{},{},{}", r.x, r.y, r.w, r.h)).collect();
                let d: Vec<String> = dividers
                    .iter()
                    .enumerate()
                    .map(|(i, d)| format!("{i}:{},{},{},{}:{}", d.rect.x, d.rect.y, d.rect.w, d.rect.h, if d.lr { "lr" } else { "tb" }))
                    .collect();
                out(&format!("PANES area={},{} {}", a.area().w, a.area().h, p.join(" ")));
                out(&format!("DIVIDERS {}", d.join(" ")));
            });
        }
        "gallery" => {
            let (id, which) = (num(1)? as u64, num(2)? as i32);
            if !(1..=2).contains(&which) {
                return Err("样张是 1 或 2".into());
            }
            if !with_app(|a| a.set_gallery(id, which)).unwrap_or(false) {
                return Err("没有这块".into());
            }
        }
        // 把一个文件夹里的界面文件查过、编好，放进分区，不起进程（任务 8 的检查用）。
        "load-ui" => {
            let id = num(1)? as u64;
            let dir = w.get(2).ok_or("缺文件夹")?;
            let r = with_app(|a| a.load_ui(id, std::path::Path::new(dir))).ok_or("界面正忙")?;
            match r {
                Ok(ms) => out(&format!("LOADUI pane={id} ok ms={ms:.1}")),
                Err(e) => {
                    for line in &e {
                        out(&format!("LOADUI_ERROR {line}"));
                    }
                    return Err(format!("界面文件有错，{} 条", e.len()));
                }
            }
        }
        // E8 最后一行（PRESENTED 的条件）用：藏起、显示窗口，改窗口大小，要求重画，让下一次绘制慢一点，武装 PRESENTED。
        "window" => {
            let ui = with_app(|a| a.ui.clone_strong()).ok_or("界面正忙")?;
            match w.get(1).copied() {
                Some("hide") => ui.hide().map_err(|e| e.to_string())?,
                Some("show") => ui.show().map_err(|e| e.to_string())?,
                _ => return Err("要 hide 或 show".into()),
            }
        }
        "resize" => {
            let ui = with_app(|a| a.ui.clone_strong()).ok_or("界面正忙")?;
            ui.window().set_size(slint::LogicalSize::new(num(1)?, num(2)?));
        }
        "winsize" => {
            let ui = with_app(|a| a.ui.clone_strong()).ok_or("界面正忙")?;
            let s = ui.window().size();
            out(&format!("WINSIZE {} {} visible={}", s.width, s.height, ui.window().is_visible()));
        }
        "redraw" => {
            let ui = with_app(|a| a.ui.clone_strong()).ok_or("界面正忙")?;
            out(&format!("REDRAW {:.1}", procinfo::mono_ms()));
            crate::request_frame(ui.window());
        }
        "slowdraw" => crate::SLOW_DRAW.set(num(1)? as u64),
        "present" => match w.get(1).copied() {
            Some("on") => crate::PRESENT.set(Some(0)),
            Some("off") => crate::PRESENT.set(None),
            _ => return Err("要 on 或 off".into()),
        },
        "shot" => {
            let path = w.get(1).ok_or("缺路径")?;
            let ui = with_app(|a| a.ui.clone_strong()).ok_or("界面正忙")?;
            crate::png::shot(ui.window(), std::path::Path::new(path))?;
        }
        // 调分区里插件界面的一个 Bridge 回调（参数只有一个字符串，或没有）：让插件发确认框、通知条（任务 13）
        "invoke" => {
            let pane = num(1)? as u64;
            let name = w.get(2).ok_or("缺回调名")?;
            let args: Vec<slint_interpreter::Value> = w.get(3).map(|a| slint_interpreter::Value::String((*a).into())).into_iter().collect();
            let inst = with_app(|a| a.core.as_ref()?.open.get(&pane)?.live.instance())
                .ok_or("界面正忙")?
                .ok_or("这块没有开着的插件界面")?;
            inst.invoke_global("Bridge", name, &args).map_err(|e| e.to_string())?;
        }
        // 显示着和排着的通知条，从上到下：NOTICE <key> <level> shown=<是否显示> <正文>
        "notices" => {
            with_app(|a| {
                for (i, n) in a.notes.list.iter().enumerate() {
                    out(&format!("NOTICE {} {:?} shown={} {}", n.key, n.level, i < crate::notice::SHOWN, n.text));
                }
            });
        }
        // 回答分区里开着的假选择框（FINYARD_TEST_PICK，R2）：pickans <分区> <路径>|cancel
        "pickans" => {
            let pane = num(1)? as u64;
            let path = w.get(2).ok_or("缺路径或 cancel")?;
            let path = (*path != "cancel").then(|| path.to_string());
            if !with_app(|a| a.pick_answer(pane, path)).ok_or("界面正忙")? {
                return Err("这块没有开着的选择框".into());
            }
        }
        // 分区里开着的确认框：CONFIRM <分区> open=<是否> key=<号>
        "confirm" => {
            let pane = num(1)? as u64;
            let open = with_app(|a| {
                let c = a.core.as_ref()?;
                c.confirms.get(&c.open.get(&pane)?.view).map(|p| p.data.key)
            })
            .ok_or("界面正忙")?;
            out(&format!("CONFIRM {pane} open={} key={}", open.is_some(), open.unwrap_or(0)));
        }
        "focused" => {
            with_app(|a| out(&format!("FOCUSED {}", a.focused)));
        }
        "mem" => out(&format!("MEM {}", procinfo::footprint(me()).ok_or("查不到内存")?)),
        "threads" => out(&format!("THREADS {}", procinfo::threads(me()).ok_or("查不到线程数")?)),
        "fds" => out(&format!("FDS {}", procinfo::fds(me()).ok_or("查不到描述符")?)),
        "quit" => {
            slint::quit_event_loop().map_err(|e| e.to_string())?;
        }
        // 给窗口发关闭请求，和人点窗口的关闭按钮走同一条路
        "closewin" => {
            with_app(|a| a.ui.window().dispatch_event(WindowEvent::CloseRequested));
        }
        other => return Err(format!("不认识的命令 {other}")),
    }
    Ok(())
}

fn me() -> i32 {
    std::process::id() as i32
}

fn dispatch(e: WindowEvent) {
    // 不借着 App 派发：派发途中 Slint 会同步调回调。
    if let Some(ui) = with_app(|a| a.ui.clone_strong()) {
        ui.window().dispatch_event(e);
    }
}

/// 测试命令直接把事件交给 Slint，不经过 winit；这里造出 winit 会给的那两条事件（物理像素），喂给同一个处理函数。
fn winit_press(p: LogicalPosition) {
    use slint::winit_030::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent as W};
    let scale = with_app(|a| a.ui.window().scale_factor() as f64).unwrap_or(1.0);
    let device_id = DeviceId::dummy();
    let position = slint::winit_030::winit::dpi::PhysicalPosition::new(p.x as f64 * scale, p.y as f64 * scale);
    crate::pointer_event(&W::CursorMoved { device_id, position }, scale);
    crate::pointer_event(
        &W::MouseInput {
            device_id,
            state: ElementState::Pressed,
            button: MouseButton::Left,
        },
        scale,
    );
}
