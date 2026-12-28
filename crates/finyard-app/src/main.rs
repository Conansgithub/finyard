//! finyard 主程序入口（GPUI + GPUI Kit 单壳）。
//!
//! 用法：`finyard [--no-builtin]`
//! 环境变量：`FINYARD_HOME`、`FINYARD_TEST_DISPLAY`（如 `virtual` 或显示器名称子串）、
//! `FINYARD_PROBE_WINSIZE`、`FINYARD_CONTROL=1`。

use std::path::PathBuf;
use std::time::Duration;

use finyard_app::{FinyardApp, ShellOptions, control, macos, virtual_display};
use finyard_core::log::log;
use finyard_core::plugins::{self, Plugins};
use finyard_core::{home, lock};
use finyard_shell::layout::{self, default_layout};
use finyard_shell::session::LocalSession;
use gpui_kit::{AppContext, Entity, TaskExt};

/// 内置插件目录：主程序旁边的 `plugins/`；装成 .app 后在 `Contents/Resources/plugins/`。
fn builtin_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?;
    [dir.join("plugins"), dir.join("../Resources/plugins")].into_iter().find(|d| d.is_dir())
}

fn main() {
    let mut no_builtin = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--no-builtin" => no_builtin = true,
            "-h" | "--help" => {
                println!("用法：finyard [--no-builtin]");
                return;
            }
            _ => {
                eprintln!("用法：finyard [--no-builtin]");
                std::process::exit(64);
            }
        }
    }

    let root = home::root();
    // 拿锁之前不读写任何配置或状态文件
    let _lock = match lock::acquire(&root) {
        Ok(Some(f)) => f,
        Ok(None) => {
            eprintln!("已经有一个 finyard 在用 {}", root.display());
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("打不开 {}：{e}", root.join("finyard.lock").display());
            std::process::exit(1);
        }
    };

    finyard_core::log::init(&root);
    finyard_core::log::nowait_on_this_thread();
    log(&format!("启动（GPUI），pid {}，根目录 {}", std::process::id(), root.display()));

    if let Err(e) = run(root, no_builtin) {
        log(&format!("退出：{e}"));
        finyard_core::log::flush(Duration::from_secs(1));
        eprintln!("finyard：{e}");
        std::process::exit(1);
    }
    log("正常退出");
    finyard_core::log::flush(Duration::from_secs(1));
}

fn run(root: PathBuf, no_builtin: bool) -> Result<(), Box<dyn std::error::Error>> {
    let builtin = if no_builtin {
        None
    } else {
        let d = builtin_dir();
        if d.is_none() {
            log("主程序旁边没有 plugins/，不加载内置插件");
        }
        d
    };
    let exe_dir = std::env::current_exe()?.canonicalize()?.parent().map(PathBuf::from).unwrap_or_default();

    let control_on = std::env::var("FINYARD_CONTROL").is_ok_and(|v| v == "1");
    let builtin_used = builtin.clone();
    let (plugs, events) = Plugins::start(plugins::Config {
        root: root.clone(),
        watcher: exe_dir.join("finyard-watcher"),
        builtin,
        ui_gate: true,
        user_slint: false,
        count_calls: control_on,
    })?;

    let theme = plugs.theme().clone();
    let loaded = layout::load_layout_with_status(&root, default_layout(builtin_used.as_deref()));
    let persist_layout = !loaded.stuck;
    let init_notice = loaded.notice;
    let saved = loaded.saved;
    let session = LocalSession::new(plugs, events);

    let virtual_query = virtual_display::virtual_display_query();
    if virtual_query.is_some() {
        macos::disable_app_nap();
    }

    let control_rx = control_on.then(control::spawn_stdin_channel);

    let mut session = Some(session);
    let mut control_rx = control_rx;
    let saved_window = saved.window;
    let mut saved = Some(saved);
    let mut theme = Some(theme);
    let mut init_notice = init_notice;
    let root_for_ui = root;

    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);

        let resolved = virtual_display::resolve_window_options(saved_window, cx);
        if resolved.virtual_mode {
            log(&format!(
                "虚拟屏零抢焦点模式：{}，尺寸 {:.0}×{:.0}",
                resolved.target_label, resolved.initial_size.0, resolved.initial_size.1
            ));
        }

        let session = session.take();
        let control_rx = control_rx.take();
        let saved = saved.take().expect("saved layout");
        let theme = theme.take().expect("theme");
        let init_notice = init_notice.take();
        let root = root_for_ui.clone();

        gpui_kit::open_window(resolved.options, cx, move |window, cx| -> Entity<FinyardApp<LocalSession>> {
            cx.new(|cx| {
                let mut app = FinyardApp::new(
                    root,
                    theme,
                    saved,
                    session,
                    ShellOptions {
                        persist_layout,
                        enable_canvas_wake: true,
                        control_rx,
                        on_quit: Some(Box::new(|| {
                            finyard_core::log::flush(Duration::from_secs(1));
                        })),
                    },
                    window,
                    cx,
                );
                if let Some(msg) = init_notice {
                    app.push_notice("finyard", finyard_core::proto::Level::Warn, &msg, window, cx);
                }
                app
            })
        })
        .detach_and_log_err(cx);
    });

    Ok(())
}
