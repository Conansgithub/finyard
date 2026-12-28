//! 主题数据、55 项 token 清单与壳层布局几何计算。
//!
//! 主题解析和 55 项内置浅色默认值来自 `finyard_core::theme`，
//! 这里提供 GUI 无关的颜色分解、色卡键序和分区几何公式，供不同界面壳层复用。

pub use finyard_core::theme::{PAIRS, Theme, Value, contrast, parse, read_theme_plugin, scan, valid_id};

use crate::layout::Rect;

/// 全部 27 项颜色 token 的键名顺序（与 `finyard_core::theme` 一致）。
pub const COLOR_KEYS: [&str; 27] = [
    "desk",
    "sheet",
    "sheet-focus",
    "well",
    "card",
    "edge",
    "border",
    "border-strong",
    "text",
    "text-2",
    "text-3",
    "ink",
    "on-ink",
    "on-ink-2",
    "ink-line",
    "ink-hover",
    "ink-press",
    "call",
    "on-call",
    "call-on-ink",
    "call-hover",
    "call-press",
    "alert",
    "on-alert",
    "alert-on-ink",
    "alert-hover",
    "alert-press",
];

/// 全部 2 项字体家族 token 的键名。
pub const FONT_KEYS: [&str; 2] = ["font-family", "font-mono"];

/// 全部 25 项数值 token（字号/行高/尺寸）的键名顺序。
pub const NUMBER_KEYS: [&str; 25] = [
    "font-small",
    "line-small",
    "font-size",
    "line-size",
    "font-read",
    "line-read",
    "font-strong",
    "line-strong",
    "font-title",
    "line-title",
    "font-big",
    "line-big",
    "font-line-base",
    "unit",
    "line-width",
    "edge-width",
    "radius-ctl",
    "radius-card",
    "radius-sheet",
    "title-bar-height",
    "divider-width",
    "row-height",
    "row-height-small",
    "control-height",
    "field-height",
];

/// 样张 1「颜色」色块的 12 个色号键序。
pub const SWATCH_KEYS: [&str; 12] = [
    "desk",
    "sheet",
    "sheet-focus",
    "well",
    "card",
    "border",
    "text",
    "text-2",
    "text-3",
    "ink",
    "call",
    "alert",
];

/// 把 `0xRRGGBB` 拆成 `(r, g, b)`。
pub const fn rgb(color: u32) -> (u8, u8, u8) {
    (((color >> 16) & 0xFF) as u8, ((color >> 8) & 0xFF) as u8, (color & 0xFF) as u8)
}

/// 格式化为大写 `#RRGGBB`。
pub fn hex_upper(color: u32) -> String {
    format!("#{color:06X}")
}

/// 格式化为小写 `#rrggbb`。
pub fn hex_lower(color: u32) -> String {
    format!("#{color:06x}")
}

/// 生成主题样张 12 个色块的大写色号列表。
pub fn swatch_hexes(theme: &Theme) -> Vec<String> {
    SWATCH_KEYS.iter().map(|k| hex_upper(theme.color(k).unwrap_or(0))).collect()
}

/// 主题读回字符串：`desk=#e2ded4 ... unit=4 ...`（与 `control` 协议的 `THEME` 行一致）。
pub fn readback(theme: &Theme) -> String {
    COLOR_KEYS
        .iter()
        .map(|k| format!("{k}={}", hex_lower(theme.color(k).unwrap_or(0))))
        .chain(NUMBER_KEYS.iter().map(|k| format!("{k}={}", theme.number(k))))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 窗口四周各留一条缝宽（`divider-width`）后的分区排版区域（E1）。
pub fn pane_area(theme: &Theme, window: (f32, f32)) -> Rect {
    let g = theme.number("divider-width");
    Rect {
        x: g,
        y: g,
        w: (window.0 - 2.0 * g).max(0.0),
        h: (window.1 - 2.0 * g).max(0.0),
    }
}

/// 分区内容区的内缩（逻辑像素）：`ceil(radius-sheet * 0.3 / unit) * unit`。
pub fn content_inset(theme: &Theme) -> f32 {
    let unit = theme.number("unit");
    if unit <= 0.0 {
        return 0.0;
    }
    (theme.number("radius-sheet") * 0.3 / unit).ceil() * unit
}

/// 分区内容区尺寸（逻辑像素）：扣掉标题栏与纸面内缩（E1）。
pub fn content_wh(theme: &Theme, rect: &Rect) -> (f32, f32) {
    let inset = content_inset(theme);
    (rect.w - inset * 2.0, rect.h - theme.number("title-bar-height") - inset)
}

/// 取整后的分区内容区尺寸（至少为 0）。
pub fn content_size(theme: &Theme, rect: &Rect) -> (u32, u32) {
    let (w, h) = content_wh(theme, rect);
    (w.max(0.0) as u32, h.max(0.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_lists_cover_all_55_values() {
        let light = Theme::builtin_light();
        assert_eq!(COLOR_KEYS.len() + FONT_KEYS.len() + NUMBER_KEYS.len() + 1, light.values.len());
        for k in COLOR_KEYS {
            assert!(light.color(k).is_some(), "缺少颜色 token {k}");
        }
        for k in FONT_KEYS {
            assert!(matches!(light.get(k), Some(Value::Text(_))), "缺少字体 token {k}");
        }
        for k in NUMBER_KEYS {
            assert!(matches!(light.get(k), Some(Value::Number(_))), "缺少数值 token {k}");
        }
        assert!(matches!(light.get("dark"), Some(Value::Bool(false))));
    }

    #[test]
    fn rgb_hex_and_geometry_helpers() {
        assert_eq!(rgb(0xE2DED4), (0xE2, 0xDE, 0xD4));
        assert_eq!(hex_upper(0x0D6E66), "#0D6E66");
        assert_eq!(hex_lower(0x0D6E66), "#0d6e66");
        let light = Theme::builtin_light();
        assert_eq!(swatch_hexes(&light).len(), 12);
        assert_eq!(swatch_hexes(&light)[0], "#E2DED4");
        assert!(readback(&light).contains("desk=#e2ded4"));
        assert!(readback(&light).contains("unit=4"));
        let area = pane_area(&light, (1200.0, 800.0));
        assert_eq!(
            area,
            Rect {
                x: 8.0,
                y: 8.0,
                w: 1184.0,
                h: 784.0
            }
        );
        assert_eq!(content_inset(&light), 4.0);
        assert_eq!(content_size(&light, &area), (1176, 748));
    }
}
