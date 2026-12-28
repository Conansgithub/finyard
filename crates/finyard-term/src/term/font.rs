//! 字体加载：主等宽字体的四种样式 + 回退链（中日韩、其它文字、emoji），以及由字体算出的格子尺寸。

use std::collections::HashSet;
use std::fmt;

use fontique::{Blob, Collection, CollectionOptions, FallbackKey, FamilyInfo, FontStyle, FontWeight, FontWidth, GenericFamily, Language, Script, SourceCache};
use swash::{CacheKey, FontRef};

/// `faces[..PRIMARY]` 依次是主字体的常规、粗体、斜体、粗斜体。
pub(crate) const PRIMARY: usize = 4;

/// 没指定字体时依次尝试的等宽字体；系统的“默认等宽字体”在 macOS 上是 Courier，缺框线字符。
const PREFERRED_MONOSPACE: &[&str] = &["Menlo", "Cascadia Mono", "Consolas", "DejaVu Sans Mono", "Noto Sans Mono", "Liberation Mono"];

/// 按文字查系统推荐的回退字体；顺序即优先级。
const FALLBACK_SCRIPTS: &[(&str, Option<&str>)] = &[
    ("Hani", Some("zh-Hans")),
    ("Hira", Some("ja")),
    ("Hang", Some("ko")),
    ("Zsym", None),
    ("Thai", None),
    ("Arab", None),
    ("Hebr", None),
    ("Deva", None),
];

#[derive(Debug)]
pub enum FontError {
    NoMonospace,
    Load(String),
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMonospace => write!(f, "系统里找不到等宽字体"),
            Self::Load(name) => write!(f, "无法加载字体：{name}"),
        }
    }
}

impl std::error::Error for FontError {}

pub(crate) struct Face {
    data: Blob<u8>,
    offset: u32,
    key: CacheKey,
    pub(crate) synth_bold: bool,
    pub(crate) synth_italic: bool,
}

impl Face {
    pub(crate) fn font(&self) -> FontRef<'_> {
        FontRef {
            data: self.data.as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }
}

/// 一组已加载的字体及其格子度量，单位都是物理像素。会话之间共享（只读）。
pub struct FontSet {
    pub(crate) faces: Vec<Face>,
    pub(crate) emoji: Option<usize>,
    pub family: String,
    pub px: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    /// 行顶到基线的距离。
    pub baseline: i32,
    pub underline_y: i32,
    pub strike_y: i32,
    pub stroke: u32,
}

impl FontSet {
    /// `family` 为 `None` 时用系统默认等宽字体；`size` 是逻辑像素字号，`scale` 是屏幕缩放倍数。
    pub fn load(family: Option<&str>, size: f32, scale: f32) -> Result<Self, FontError> {
        let mut coll = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: true,
        });
        let mut cache = SourceCache::default();
        let primary = family
            .and_then(|name| coll.family_id(name))
            .or_else(|| PREFERRED_MONOSPACE.iter().find_map(|name| coll.family_id(name)))
            .or_else(|| coll.generic_families(GenericFamily::Monospace).next())
            .ok_or(FontError::NoMonospace)?;
        let fam = coll.family(primary).ok_or(FontError::NoMonospace)?;

        let mut faces = Vec::new();
        for (bold, italic) in [(false, false), (true, false), (false, true), (true, true)] {
            let weight = if bold { FontWeight::BOLD } else { FontWeight::NORMAL };
            let style = if italic { FontStyle::Italic } else { FontStyle::Normal };
            let face = load_face(&fam, &mut cache, style, weight, bold, italic).ok_or_else(|| FontError::Load(fam.name().to_owned()))?;
            faces.push(face);
        }

        let mut seen = HashSet::from([primary]);
        for &(script, lang) in FALLBACK_SCRIPTS {
            let Ok(script) = Script::parse(script) else {
                continue;
            };
            let lang = lang.and_then(|l| Language::parse(l).ok());
            let id = coll.fallback_families(FallbackKey::new(script, lang.as_ref())).next();
            if let Some(id) = id
                && seen.insert(id)
                && let Some(fam) = coll.family(id)
                && let Some(face) = load_regular(&fam, &mut cache)
            {
                faces.push(face);
            }
        }
        let mut emoji = None;
        let emoji_id = coll.generic_families(GenericFamily::Emoji).next();
        if let Some(id) = emoji_id
            && let Some(fam) = coll.family(id)
            && let Some(face) = load_regular(&fam, &mut cache)
        {
            emoji = Some(faces.len());
            faces.push(face);
        }

        let px = size * scale;
        let font = faces[0].font();
        let m = font.metrics(&[]).scale(px);
        let advance = font.glyph_metrics(&[]).scale(px).advance_width(font.charmap().map('M'));
        let cell_h = (m.ascent + m.descent + m.leading).ceil().max(1.0);
        let baseline = (m.ascent + (cell_h - m.ascent - m.descent) / 2.0).round();
        Ok(Self {
            faces,
            emoji,
            family: fam.name().to_owned(),
            px,
            cell_w: advance.round().max(1.0) as u32,
            cell_h: cell_h as u32,
            baseline: baseline as i32,
            underline_y: (baseline - m.underline_offset).round() as i32,
            strike_y: (baseline - m.strikeout_offset).round() as i32,
            stroke: m.stroke_size.round().max(1.0) as u32,
        })
    }

    /// 找能显示 `c` 的字体：`style` 是主字体样式下标（0–3），`prefer_emoji` 时先查 emoji 字体。
    /// 返回（字体下标，字形 id）；都找不到时返回字形 0（缺字框）。
    pub(crate) fn lookup(&self, c: char, style: usize, prefer_emoji: bool) -> (usize, u16) {
        let try_face = |i: usize| {
            let glyph = self.faces[i].font().charmap().map(c);
            (glyph != 0).then_some((i, glyph))
        };
        prefer_emoji
            .then_some(self.emoji)
            .flatten()
            .and_then(try_face)
            .or_else(|| try_face(style))
            .or_else(|| (PRIMARY..self.faces.len()).find_map(try_face))
            .unwrap_or((style, 0))
    }
}

fn load_face(fam: &FamilyInfo, cache: &mut SourceCache, style: FontStyle, weight: FontWeight, want_bold: bool, want_italic: bool) -> Option<Face> {
    let info = &fam.fonts()[fam.match_index(FontWidth::NORMAL, style, weight, false)?];
    let data = info.load(Some(cache))?;
    let font = FontRef::from_index(data.as_ref(), info.index() as usize)?;
    Some(Face {
        offset: font.offset,
        key: font.key,
        synth_bold: want_bold && info.weight() < FontWeight::SEMI_BOLD,
        synth_italic: want_italic && info.style() == FontStyle::Normal,
        data,
    })
}

fn load_regular(fam: &FamilyInfo, cache: &mut SourceCache) -> Option<Face> {
    load_face(fam, cache, FontStyle::Normal, FontWeight::NORMAL, false, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_fonts_cover_latin_cjk_and_emoji() {
        // 依赖系统字体：没有等宽字体的环境（如精简 CI 镜像）直接跳过。
        let Ok(fonts) = FontSet::load(None, 13.0, 2.0) else {
            return;
        };
        assert!(fonts.cell_w > 10 && fonts.cell_h > fonts.cell_w);
        assert_eq!(fonts.lookup('A', 0, false).0, 0);
        let (face, glyph) = fonts.lookup('中', 0, false);
        assert!(face >= PRIMARY && glyph != 0, "no CJK fallback");
        if let Some(emoji) = fonts.emoji {
            assert_eq!(fonts.lookup('😀', 0, false).0, emoji);
        }
    }
}
