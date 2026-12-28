//! 主题桥接：将 `finyard-shell` 的 55 项主题令牌完整映射到 GPUI 样式与 `gpui-kit` 主题系统。

use finyard_core::theme::Value as ThemeValue;
use finyard_shell::theme::{self, Theme};
use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::{App, Hsla, Pixels, Rgba, SharedString, px};

const BUILTIN_LIGHT_TOML: &str = include_str!("../../../plugins/light/theme.toml");
const BUILTIN_DARK_TOML: &str = include_str!("../../../plugins/dark/theme.toml");

/// 离线/无主题插件场景下可直接构造内置浅色或深色 55 令牌主题。
pub fn builtin_theme(dark: bool) -> Theme {
    if dark {
        finyard_core::theme::parse("finyard.dark", "深色", BUILTIN_DARK_TOML).0
    } else {
        finyard_core::theme::parse("finyard.light", "浅色", BUILTIN_LIGHT_TOML).0
    }
}

/// 将 `finyard_shell::theme` 的 `0xRRGGBB` 转换为 GPUI `Hsla`。
pub fn hsla_from_rgb(v: u32) -> Hsla {
    let (r, g, b) = theme::rgb(v);
    Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
    .into()
}

/// 55 项 finyard 主题令牌的 GPUI 强类型投影（1 个 `dark` + 27 色 + 2 字体 + 25 尺寸）。
#[derive(Clone, Debug)]
pub struct ThemePalette {
    pub id: String,
    pub name: String,
    pub dark: bool,

    // 27 项色彩令牌
    pub desk: Hsla,
    pub sheet: Hsla,
    pub sheet_focus: Hsla,
    pub well: Hsla,
    pub card: Hsla,
    pub edge: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_2: Hsla,
    pub text_3: Hsla,
    pub ink: Hsla,
    pub on_ink: Hsla,
    pub on_ink_2: Hsla,
    pub ink_line: Hsla,
    pub ink_hover: Hsla,
    pub ink_press: Hsla,
    pub call: Hsla,
    pub on_call: Hsla,
    pub call_on_ink: Hsla,
    pub call_hover: Hsla,
    pub call_press: Hsla,
    pub alert: Hsla,
    pub on_alert: Hsla,
    pub alert_on_ink: Hsla,
    pub alert_hover: Hsla,
    pub alert_press: Hsla,

    // 2 项字体令牌
    pub font_family: SharedString,
    pub font_mono: SharedString,

    // 25 项字号、行高与间距尺寸令牌
    pub font_small: Pixels,
    pub line_small: Pixels,
    pub font_size: Pixels,
    pub line_size: Pixels,
    pub font_read: Pixels,
    pub line_read: Pixels,
    pub font_strong: Pixels,
    pub line_strong: Pixels,
    pub font_title: Pixels,
    pub line_title: Pixels,
    pub font_big: Pixels,
    pub line_big: Pixels,
    pub font_line_base: f32,
    pub unit: Pixels,
    pub line_width: Pixels,
    pub edge_width: Pixels,
    pub radius_ctl: Pixels,
    pub radius_card: Pixels,
    pub radius_sheet: Pixels,
    pub title_bar_height: Pixels,
    pub divider_width: Pixels,
    pub row_height: Pixels,
    pub row_height_small: Pixels,
    pub control_height: Pixels,
    pub field_height: Pixels,
}

impl ThemePalette {
    /// 从 `finyard_shell::theme::Theme` 完整解析全部 55 项令牌。
    pub fn from_theme(t: &Theme) -> Self {
        let c = |k: &str| hsla_from_rgb(t.color(k).unwrap_or(0));
        let n = |k: &str| px(t.number(k));
        let text = |k: &str, fallback: &str| match t.get(k) {
            Some(ThemeValue::Text(s)) if !s.is_empty() => s.clone(),
            _ => fallback.to_string(),
        };
        let dark = matches!(t.get("dark"), Some(ThemeValue::Bool(true)));
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            dark,

            desk: c("desk"),
            sheet: c("sheet"),
            sheet_focus: c("sheet-focus"),
            well: c("well"),
            card: c("card"),
            edge: c("edge"),
            border: c("border"),
            border_strong: c("border-strong"),
            text: c("text"),
            text_2: c("text-2"),
            text_3: c("text-3"),
            ink: c("ink"),
            on_ink: c("on-ink"),
            on_ink_2: c("on-ink-2"),
            ink_line: c("ink-line"),
            ink_hover: c("ink-hover"),
            ink_press: c("ink-press"),
            call: c("call"),
            on_call: c("on-call"),
            call_on_ink: c("call-on-ink"),
            call_hover: c("call-hover"),
            call_press: c("call-press"),
            alert: c("alert"),
            on_alert: c("on-alert"),
            alert_on_ink: c("alert-on-ink"),
            alert_hover: c("alert-hover"),
            alert_press: c("alert-press"),

            font_family: SharedString::from(text("font-family", "PingFang SC")),
            font_mono: SharedString::from(text("font-mono", "Menlo")),

            font_small: n("font-small"),
            line_small: n("line-small"),
            font_size: n("font-size"),
            line_size: n("line-size"),
            font_read: n("font-read"),
            line_read: n("line-read"),
            font_strong: n("font-strong"),
            line_strong: n("line-strong"),
            font_title: n("font-title"),
            line_title: n("line-title"),
            font_big: n("font-big"),
            line_big: n("line-big"),
            font_line_base: t.number("font-line-base"),
            unit: n("unit"),
            line_width: n("line-width"),
            edge_width: n("edge-width"),
            radius_ctl: n("radius-ctl"),
            radius_card: n("radius-card"),
            radius_sheet: n("radius-sheet"),
            title_bar_height: n("title-bar-height"),
            divider_width: n("divider-width"),
            row_height: n("row-height"),
            row_height_small: n("row-height-small"),
            control_height: n("control-height"),
            field_height: n("field-height"),
        }
    }

    /// 供测试或外围校验核对 55 项令牌覆盖完整性。
    pub const fn token_count() -> usize {
        1 + theme::COLOR_KEYS.len() + theme::FONT_KEYS.len() + theme::NUMBER_KEYS.len()
    }
}

/// 将 `ThemePalette` 同步写入 `gpui-kit` 全局主题，确保所有组件库控件与壳层共用同一套令牌。
pub fn sync_gpui_kit_theme(palette: &ThemePalette, cx: &mut App) {
    let target_mode = if palette.dark { ThemeMode::Dark } else { ThemeMode::Light };

    // 按 gpui-kit 契约：切换 mode 时会重载该模式的默认配色，因此分两次 update，
    // 先切模式，再把 finyard 专属令牌覆写上去。
    KitTheme::update(cx, |t| {
        if t.mode != target_mode {
            t.mode = target_mode;
        }
    });

    KitTheme::update(cx, |t| {
        t.font_family = palette.font_family.clone();
        t.mono_font_family = palette.font_mono.clone();
        t.font_size = palette.font_size;
        t.radius = palette.radius_ctl;
        t.radius_lg = palette.radius_card;

        t.colors.background = palette.sheet;
        t.colors.foreground = palette.text;
        t.colors.muted = palette.well;
        t.colors.muted_foreground = palette.text_2;
        t.colors.border = palette.border;
        t.colors.input = palette.border_strong;
        t.colors.ring = palette.call;

        t.colors.primary = palette.call;
        t.colors.primary_hover = palette.call_hover;
        t.colors.primary_active = palette.call_press;
        t.colors.primary_foreground = palette.on_call;

        t.colors.secondary = palette.card;
        t.colors.secondary_hover = palette.well;
        t.colors.secondary_active = palette.desk;
        t.colors.secondary_foreground = palette.text;

        t.colors.accent = palette.well;
        t.colors.accent_foreground = palette.text;

        t.colors.danger = palette.alert;
        t.colors.danger_hover = palette.alert_hover;
        t.colors.danger_active = palette.alert_press;
        t.colors.danger_foreground = palette.on_alert;

        t.colors.popover = palette.card;
        t.colors.popover_foreground = palette.text;
        t.colors.title_bar = palette.desk;
        t.colors.title_bar_border = palette.edge;
        t.colors.sidebar = palette.sheet;
        t.colors.sidebar_foreground = palette.text;
        t.colors.sidebar_border = palette.border;

        t.colors.link = palette.call;
        t.colors.link_hover = palette.call_hover;
        t.colors.link_active = palette.call_press;
        t.colors.table = palette.sheet;
        t.colors.table_even = palette.well;
        t.colors.table_head = palette.well;
        t.colors.table_head_foreground = palette.text_2;
        t.colors.table_hover = palette.card;
        t.colors.selection = palette.call.opacity(if palette.dark { 0.35 } else { 0.22 });
        t.highlight_theme = if palette.dark {
            HighlightTheme::default_dark()
        } else {
            HighlightTheme::default_light()
        };
    });
}
