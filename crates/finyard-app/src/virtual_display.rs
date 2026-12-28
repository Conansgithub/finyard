//! 虚拟屏零抢焦点窗口定位：支持 `FINYARD_TEST_DISPLAY`（及兼容 `FINYARD_TEST_SCREEN`）。
//!
//! 设置 `FINYARD_TEST_DISPLAY=virtual` 时，优先枚举名称含 `虚拟` 或 `Virtual` 的显示器，
//! 若无显式命名则回退到首个非主显示器，并以 `WindowOptions { focus: false, show: true, display_id: Some(id), .. }`
//! 在虚拟屏上打开真窗口，确保自动化验证全程不抢占物理屏幕前台焦点。

use gpui_kit::{App, Bounds, DisplayId, Pixels, Point, Size, TitlebarOptions, WindowBounds, WindowOptions, point, px, size};

use crate::macos;

/// 解析后的窗口启动参数与展示目标描述。
pub struct ResolvedWindow {
    pub options: WindowOptions,
    pub virtual_mode: bool,
    pub target_label: String,
    pub initial_size: (f32, f32),
}

/// 从环境变量读取显式窗口尺寸覆写（`FINYARD_PROBE_WINSIZE=1280x800`）。
pub fn parse_size_env(raw: Option<&str>, fallback: (f32, f32)) -> (f32, f32) {
    let Some(s) = raw else {
        return fallback;
    };
    let Some((w, h)) = s.split_once(['x', 'X']) else {
        return fallback;
    };
    match (w.trim().parse::<f32>(), h.trim().parse::<f32>()) {
        (Ok(w), Ok(h)) if w >= 320.0 && h >= 240.0 => (w, h),
        _ => fallback,
    }
}

/// 读取虚拟屏目标开关：`FINYARD_TEST_DISPLAY` 优先，其次兼容旧变量 `FINYARD_TEST_SCREEN`。
pub fn virtual_display_query() -> Option<String> {
    for key in ["FINYARD_TEST_DISPLAY", "FINYARD_TEST_SCREEN"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// 在已枚举的显示器列表中为查询串挑选目标 `DisplayId`。
pub fn pick_virtual_display(query: &str, displays: &[(DisplayId, Bounds<Pixels>)], named: &[(u32, String)]) -> Option<(DisplayId, Bounds<Pixels>, String)> {
    let find_by_cg = |substr: &str| -> Option<(DisplayId, Bounds<Pixels>, String)> {
        let needle = substr.to_lowercase();
        let (cg_id, label) = named.iter().find(|(_, n)| n.to_lowercase().contains(&needle))?;
        let target = DisplayId::new(u64::from(*cg_id));
        displays.iter().find(|(id, _)| *id == target).map(|(id, bounds)| (*id, *bounds, label.clone()))
    };

    if query.eq_ignore_ascii_case("virtual") || query == "1" || query.eq_ignore_ascii_case("true") {
        if let Some(hit) = find_by_cg("虚拟").or_else(|| find_by_cg("virtual")) {
            return Some(hit);
        }
        // 回退到首个非主屏
        if let Some((id, bounds)) = displays.get(1) {
            return Some((*id, *bounds, format!("secondary-{id:?}")));
        }
    } else if let Some(hit) = find_by_cg(query) {
        return Some(hit);
    }

    // 兜底：仅有单屏时仍留在第 0 屏且保持 focus: false
    displays.first().map(|(id, bounds)| (*id, *bounds, format!("fallback-{id:?}")))
}

/// 构造最终的 GPUI `WindowOptions`。
pub fn resolve_window_options(default_size: (f32, f32), cx: &App) -> ResolvedWindow {
    let initial_size = parse_size_env(std::env::var("FINYARD_PROBE_WINSIZE").ok().as_deref(), default_size);
    let win_size: Size<Pixels> = size(px(initial_size.0), px(initial_size.1));
    let no_focus = std::env::var("FINYARD_NO_FOCUS").is_ok_and(|v| v == "1");

    let titlebar = Some(TitlebarOptions {
        title: Some("finyard".into()),
        appears_transparent: false,
        traffic_light_position: None,
    });

    if let Some(query) = virtual_display_query() {
        let gpui_displays: Vec<(DisplayId, Bounds<Pixels>)> = cx.displays().into_iter().map(|d| (d.id(), d.bounds())).collect();
        let named = macos::list_displays();

        if let Some((display_id, display_bounds, label)) = pick_virtual_display(&query, &gpui_displays, &named) {
            let origin: Point<Pixels> = point(display_bounds.origin.x + px(48.0), display_bounds.origin.y + px(48.0));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, win_size))),
                titlebar,
                focus: false,
                show: true,
                display_id: Some(display_id),
                ..Default::default()
            };
            return ResolvedWindow {
                options,
                virtual_mode: true,
                target_label: format!("{label} ({display_id:?})"),
                initial_size,
            };
        }
    }

    let bounds = Bounds::centered(None, win_size, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar,
        focus: !no_focus,
        show: true,
        ..Default::default()
    };
    ResolvedWindow {
        options,
        virtual_mode: false,
        target_label: "primary".into(),
        initial_size,
    }
}
