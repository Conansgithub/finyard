//! 主题插件（B1、B2、E4）：主程序旁边 `plugins/` 下清单里有 `[theme]` 的文件夹。
//! `theme.toml` 读成一份普通数据；少写的、写错的用内置浅色值补，并记日志。
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// `0xRRGGBB`
    Color(u32),
    Text(String),
    /// 逻辑像素
    Number(f32),
    Bool(bool),
}

#[derive(Clone, Copy)]
enum Kind {
    Color,
    Text,
    Number,
    Bool,
}

/// 全部主题项和内置浅色值（E4：颜色 27、字 15、尺寸 12，加 `dark`）。顺序就是 `Theme::values` 的顺序。
/// 必须和 `plugins/light/theme.toml` 一致，单元测试核对。
const SPEC: &[(&str, &str, Kind, Builtin)] = &[
    ("colors", "desk", Kind::Color, Builtin::C(0xE2DED4)),
    ("colors", "sheet", Kind::Color, Builtin::C(0xF2F0E9)),
    ("colors", "sheet-focus", Kind::Color, Builtin::C(0xFCFBF7)),
    ("colors", "well", Kind::Color, Builtin::C(0xE9E6DD)),
    ("colors", "card", Kind::Color, Builtin::C(0xFFFFFF)),
    ("colors", "edge", Kind::Color, Builtin::C(0xCBC6B9)),
    ("colors", "border", Kind::Color, Builtin::C(0xD8D4C9)),
    ("colors", "border-strong", Kind::Color, Builtin::C(0x837E74)),
    ("colors", "text", Kind::Color, Builtin::C(0x1C1B18)),
    ("colors", "text-2", Kind::Color, Builtin::C(0x55514A)),
    ("colors", "text-3", Kind::Color, Builtin::C(0x625E56)),
    ("colors", "ink", Kind::Color, Builtin::C(0x1C1B18)),
    ("colors", "on-ink", Kind::Color, Builtin::C(0xFCFBF7)),
    ("colors", "on-ink-2", Kind::Color, Builtin::C(0xB5B0A4)),
    ("colors", "ink-line", Kind::Color, Builtin::C(0x45423C)),
    ("colors", "ink-hover", Kind::Color, Builtin::C(0x34322D)),
    ("colors", "ink-press", Kind::Color, Builtin::C(0x000000)),
    ("colors", "call", Kind::Color, Builtin::C(0x0D6E66)),
    ("colors", "on-call", Kind::Color, Builtin::C(0xFFFFFF)),
    ("colors", "call-on-ink", Kind::Color, Builtin::C(0x3CCFBE)),
    ("colors", "call-hover", Kind::Color, Builtin::C(0x0B625B)),
    ("colors", "call-press", Kind::Color, Builtin::C(0x09544E)),
    ("colors", "alert", Kind::Color, Builtin::C(0xC02E17)),
    ("colors", "on-alert", Kind::Color, Builtin::C(0xFFFFFF)),
    ("colors", "alert-on-ink", Kind::Color, Builtin::C(0xFF6A4D)),
    ("colors", "alert-hover", Kind::Color, Builtin::C(0xAB2814)),
    ("colors", "alert-press", Kind::Color, Builtin::C(0x962311)),
    ("fonts", "font-family", Kind::Text, Builtin::T("PingFang SC")),
    ("fonts", "font-mono", Kind::Text, Builtin::T("Menlo")),
    ("fonts", "font-small", Kind::Number, Builtin::N(12.0)),
    ("fonts", "line-small", Kind::Number, Builtin::N(16.0)),
    ("fonts", "font-size", Kind::Number, Builtin::N(13.0)),
    ("fonts", "line-size", Kind::Number, Builtin::N(20.0)),
    ("fonts", "font-read", Kind::Number, Builtin::N(14.0)),
    ("fonts", "line-read", Kind::Number, Builtin::N(24.0)),
    ("fonts", "font-strong", Kind::Number, Builtin::N(16.0)),
    ("fonts", "line-strong", Kind::Number, Builtin::N(24.0)),
    ("fonts", "font-title", Kind::Number, Builtin::N(20.0)),
    ("fonts", "line-title", Kind::Number, Builtin::N(28.0)),
    ("fonts", "font-big", Kind::Number, Builtin::N(40.0)),
    ("fonts", "line-big", Kind::Number, Builtin::N(40.0)),
    ("fonts", "font-line-base", Kind::Number, Builtin::N(1.4)),
    ("sizes", "unit", Kind::Number, Builtin::N(4.0)),
    ("sizes", "line-width", Kind::Number, Builtin::N(1.0)),
    ("sizes", "edge-width", Kind::Number, Builtin::N(2.0)),
    ("sizes", "radius-ctl", Kind::Number, Builtin::N(6.0)),
    ("sizes", "radius-card", Kind::Number, Builtin::N(8.0)),
    ("sizes", "radius-sheet", Kind::Number, Builtin::N(12.0)),
    ("sizes", "title-bar-height", Kind::Number, Builtin::N(32.0)),
    ("sizes", "divider-width", Kind::Number, Builtin::N(8.0)),
    ("sizes", "row-height", Kind::Number, Builtin::N(52.0)),
    ("sizes", "row-height-small", Kind::Number, Builtin::N(28.0)),
    ("sizes", "control-height", Kind::Number, Builtin::N(28.0)),
    ("sizes", "field-height", Kind::Number, Builtin::N(32.0)),
    ("", "dark", Kind::Bool, Builtin::B(false)),
];

enum Builtin {
    C(u32),
    T(&'static str),
    N(f32),
    B(bool),
}

impl Builtin {
    fn value(&self) -> Value {
        match self {
            Builtin::C(c) => Value::Color(*c),
            Builtin::T(t) => Value::Text((*t).into()),
            Builtin::N(n) => Value::Number(*n),
            Builtin::B(b) => Value::Bool(*b),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// 主题插件的 `id`。内置浅色值没有插件时是 `finyard.light`。
    pub id: String,
    pub name: String,
    pub values: Vec<(&'static str, Value)>,
}

impl Theme {
    /// 内置浅色值：`--no-builtin`、主题插件缺失时用它。
    pub fn builtin_light() -> Theme {
        Theme {
            id: crate::settings::DEFAULT_THEME.into(),
            name: "浅色（内置）".into(),
            values: SPEC.iter().map(|(_, k, _, b)| (*k, b.value())).collect(),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    pub fn number(&self, key: &str) -> f32 {
        match self.get(key) {
            Some(Value::Number(n)) => *n,
            _ => 0.0,
        }
    }

    /// 发给插件的样子（C2）：平铺的对象，颜色写成 `"#RRGGBB"`。
    pub fn to_json(&self) -> serde_json::Map<String, serde_json::Value> {
        self.values
            .iter()
            .map(|(k, v)| {
                let j = match v {
                    Value::Color(c) => format!("#{c:06X}").into(),
                    Value::Text(s) => s.clone().into(),
                    Value::Number(n) => serde_json::Number::from_f64(f64::from(*n)).map_or(serde_json::Value::Null, Into::into),
                    Value::Bool(b) => (*b).into(),
                };
                (k.to_string(), j)
            })
            .collect()
    }

    /// 颜色项，`0xRRGGBB`。没有这一项或不是颜色时是 `None`。
    pub fn color(&self, key: &str) -> Option<u32> {
        match self.get(key) {
            Some(Value::Color(c)) => Some(*c),
            _ => None,
        }
    }
}

/// 读一份 `theme.toml`。返回主题和要记日志的问题（少写、写错各一条）。
pub fn parse(id: &str, name: &str, text: &str) -> (Theme, Vec<String>) {
    let mut warns = vec![];
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(e) => {
            warns.push(format!("theme.toml 读不出来，全部用内置浅色值：{e}"));
            toml::Table::new()
        }
    };
    let values = SPEC
        .iter()
        .map(|(section, key, kind, builtin)| {
            let raw = if section.is_empty() {
                table.get(*key)
            } else {
                table.get(*section).and_then(|s| s.get(*key))
            };
            let where_ = if section.is_empty() { key.to_string() } else { format!("[{section}] {key}") };
            let v = match raw {
                None => {
                    warns.push(format!("少写了 {where_}，用内置浅色值"));
                    None
                }
                Some(r) => {
                    let v = convert(*kind, r);
                    if v.is_none() {
                        warns.push(format!("{where_} 写错了（{r}），用内置浅色值"));
                    }
                    v
                }
            };
            (*key, v.unwrap_or_else(|| builtin.value()))
        })
        .collect();
    (
        Theme {
            id: id.into(),
            name: name.into(),
            values,
        },
        warns,
    )
}

fn convert(kind: Kind, v: &toml::Value) -> Option<Value> {
    match kind {
        Kind::Color => {
            let hex = v.as_str()?.strip_prefix('#')?;
            (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok().map(Value::Color)).flatten()
        }
        Kind::Text => v.as_str().map(|s| Value::Text(s.into())),
        Kind::Number => {
            let n = v.as_float().or_else(|| v.as_integer().map(|i| i as f64))?;
            (n.is_finite() && (0.0..=1000.0).contains(&n)).then_some(Value::Number(n as f32))
        }
        Kind::Bool => v.as_bool().map(Value::Bool),
    }
}

/// WCAG 2 的对比度：(亮的相对亮度 + 0.05) / (暗的 + 0.05)。
pub fn contrast(a: u32, b: u32) -> f64 {
    fn lum(c: u32) -> f64 {
        let ch = |s: u32| {
            let v = ((c >> s) & 0xff) as f64 / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
    }
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// E9 配对表：(前景, 底色, 线)。字 4.5，正文 7，记号和控件的边 3。
pub const PAIRS: &[(&[&str], &[&str], f64)] = &[
    (&["text"], &["sheet", "sheet-focus", "well", "card"], 7.0),
    (&["text-2", "text-3", "call", "alert"], &["sheet", "sheet-focus", "well", "card"], 4.5),
    // 按下的普通按钮
    (&["text"], &["border"], 4.5),
    (&["on-ink", "on-ink-2", "call-on-ink", "alert-on-ink"], &["ink"], 4.5),
    (&["on-ink"], &["ink-hover", "ink-press"], 4.5),
    (&["on-call"], &["call", "call-hover", "call-press"], 4.5),
    (&["on-alert"], &["alert", "alert-hover", "alert-press"], 4.5),
    (&["border-strong"], &["sheet", "sheet-focus", "well", "card"], 3.0),
    // 选中行里的按钮和开关：字 on-ink（上面已算），边 on-ink-2
    (&["on-ink-2"], &["ink"], 3.0),
];

/// B1 的 `id` 规则。
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && id.as_bytes()[0].is_ascii_alphanumeric()
}

/// 读主程序旁边 `plugins/` 下的主题插件。读不出来的记日志、跳过。按 `id` 排序；重名的只留第一个。
pub fn scan(dir: &Path) -> Vec<Theme> {
    let mut out: Vec<Theme> = vec![];
    let Ok(entries) = std::fs::read_dir(dir) else {
        crate::log::log(&format!("内置插件目录读不出来：{}", dir.display()));
        return out;
    };
    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for d in dirs {
        match read_theme_plugin(&d) {
            Ok(Some((theme, warns))) => {
                for w in warns {
                    crate::log::log(&format!("主题 {}：{w}", theme.id));
                }
                if out.iter().any(|t| t.id == theme.id) {
                    crate::log::log(&format!("主题 {} 重名，跳过 {}", theme.id, d.display()));
                } else {
                    out.push(theme);
                }
            }
            Ok(None) => {}
            Err(e) => crate::log::log(&format!("插件 {} 清单有错：{e}", d.display())),
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// 读一个主题插件文件夹。不是主题插件返回 `Ok(None)`。
pub fn read_theme_plugin(dir: &Path) -> Result<Option<(Theme, Vec<String>)>, String> {
    let text = crate::manifest::read_text(dir)?.ok_or("读不出 plugin.toml：没有这个文件")?;
    let m: toml::Table = text.parse().map_err(|e| format!("plugin.toml：{e}"))?;
    let Some(theme) = m.get("theme") else { return Ok(None) };
    let field = |k: &str| m.get(k).and_then(|v| v.as_str()).ok_or_else(|| format!("缺 {k}"));
    let id = field("id")?;
    if !valid_id(id) {
        return Err(format!("id 不合规则：{id}"));
    }
    let name = field("name")?;
    field("version")?;
    let file = theme.get("file").and_then(|v| v.as_str()).ok_or("缺 [theme] file")?;
    // 主题值文件必须落在插件文件夹里（解开软链接后）。
    let base = dir.canonicalize().map_err(|e| e.to_string())?;
    let path = base.join(file).canonicalize().map_err(|e| format!("[theme] file {file}：{e}"))?;
    if !path.starts_with(&base) {
        return Err(format!("[theme] file 不在插件文件夹里：{file}"));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{file}：{e}"))?;
    Ok(Some(parse(id, name, &text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: &str = include_str!("../../../plugins/light/theme.toml");
    const DARK: &str = include_str!("../../../plugins/dark/theme.toml");

    #[test]
    fn shipped_light_matches_builtin() {
        let (t, warns) = parse("finyard.light", "浅色", LIGHT);
        assert!(warns.is_empty(), "{warns:?}");
        assert_eq!(t.values, Theme::builtin_light().values);
    }

    #[test]
    fn shipped_dark_is_complete_and_dark() {
        let (t, warns) = parse("finyard.dark", "深色", DARK);
        assert!(warns.is_empty(), "{warns:?}");
        assert_eq!(t.get("dark"), Some(&Value::Bool(true)));
        assert_ne!(t.get("desk"), Theme::builtin_light().get("desk"));
    }

    #[test]
    fn missing_and_wrong_fall_back_to_light_with_warnings() {
        let text = DARK.replace("desk = \"#0B0A09\"\n", "").replace("radius-ctl = 6", "radius-ctl = \"big\"");
        let (t, warns) = parse("x", "x", &text);
        let light = Theme::builtin_light();
        assert_eq!(t.get("desk"), light.get("desk"));
        assert_eq!(t.get("radius-ctl"), light.get("radius-ctl"));
        assert_eq!(warns.len(), 2, "{warns:?}");
        assert!(warns[0].contains("[colors] desk"));
        let (t, warns) = parse("x", "x", "not = [toml");
        assert_eq!(t.values, light.values);
        assert!(warns[0].contains("读不出来"));
    }

    /// F4「两套主题过线」：E9 配对表里每一对都过各自的线（不能点的控件字用 text-3、边用 border，
    /// 字已在表里，边不受 3:1 管）；字号、格子、可点的高度。
    #[test]
    fn shipped_themes_pass_lines() {
        assert!((contrast(0xffffff, 0x000000) - 21.0).abs() < 1e-9);
        assert!((contrast(0x777777, 0xffffff) - 4.478).abs() < 0.01);
        for (id, text) in [("light", LIGHT), ("dark", DARK)] {
            let (t, warns) = parse(id, id, text);
            assert!(warns.is_empty(), "{warns:?}");
            let mut lowest = (f64::MAX, "", "");
            for (fgs, bgs, line) in PAIRS {
                for fg in *fgs {
                    for bg in *bgs {
                        let c = contrast(t.color(fg).unwrap(), t.color(bg).unwrap());
                        assert!(c >= *line, "{id}：{fg} 在 {bg} 上 {c:.2}，线 {line}");
                        if c < lowest.0 {
                            lowest = (c, fg, bg);
                        }
                    }
                }
            }
            println!("{id}：最低一对 {} 在 {} 上 {:.2}", lowest.1, lowest.2, lowest.0);
            assert!(t.number("font-small") >= 12.0);
            assert_eq!(t.number("unit"), 4.0);
            assert!(t.number("control-height") >= 24.0 && t.number("field-height") >= 24.0);
        }
    }

    #[test]
    fn id_rules() {
        assert!(valid_id("finyard.light") && valid_id("a") && valid_id("9-x"));
        for bad in ["", ".", "..", ".x", "-x", "A", "a_b", &"a".repeat(65)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn scan_reads_theme_plugins_only() {
        let dir = std::env::temp_dir().join(format!("fy-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (d, id, theme) in [("l", "finyard.light", true), ("x", "other", false), ("bad", "..", true)] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            let t = if theme { "[theme]\nfile = \"theme.toml\"\n" } else { "" };
            std::fs::write(dir.join(d).join("plugin.toml"), format!("id = \"{id}\"\nname = \"n\"\nversion = \"1\"\n{t}")).unwrap();
            std::fs::write(dir.join(d).join("theme.toml"), LIGHT).unwrap();
        }
        let themes = scan(&dir);
        assert_eq!(themes.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["finyard.light"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
