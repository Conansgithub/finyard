//! 逐行光栅化：把终端视口的一行画进紧密排列的 RGBA 缓冲（宽 = 列数 × 格宽，高 = 格高）。

use std::collections::HashMap;
use std::sync::Arc;

use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::TermDamage;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Format, Transform};

use crate::term::color::dim;
use crate::term::font::PRIMARY;
use crate::term::{FontSet, Palette, Terminal};

struct Glyph {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    advance: f32,
    color: bool,
    data: Vec<u8>,
}

/// 每个会话一个；持有字形缓存，字体本身在会话之间共享。
pub struct Renderer {
    fonts: Arc<FontSet>,
    palette: Arc<Palette>,
    scaler: ScaleContext,
    /// (字体下标, 字形 id, 合成粗/斜标志) → 位图；`None` 表示该字形画不出来。
    glyphs: HashMap<(usize, u16, u8), Option<Glyph>>,
    /// (字符, 样式标志) → (字体下标, 字形 id)。
    chars: HashMap<(char, u8), (usize, u16)>,
    selection: Option<SelectionRange>,
    cursor: Option<(Point, CursorShape)>,
    focused: bool,
}

impl Renderer {
    pub fn new(fonts: Arc<FontSet>, palette: Arc<Palette>) -> Self {
        Self {
            fonts,
            palette,
            scaler: ScaleContext::new(),
            glyphs: HashMap::new(),
            chars: HashMap::new(),
            selection: None,
            cursor: None,
            focused: true,
        }
    }

    pub fn fonts(&self) -> &FontSet {
        &self.fonts
    }

    /// 换配色（切换主题时）；调用方要整屏重画。
    pub fn set_palette(&mut self, palette: Arc<Palette>) {
        self.palette = palette;
    }

    /// 开始一帧：返回要重画的视口行，并清掉终端记录的脏区。
    /// 选择区域或焦点变化时整屏重画；`full` 用于尺寸变化、切换标签等场合。
    pub fn begin_frame(&mut self, t: &mut Terminal, full: bool, focused: bool) -> Vec<usize> {
        let rows = t.size().rows;
        let selection = t.term.selection.as_ref().and_then(|s| s.to_range(&t.term));
        let full = full || selection != self.selection || focused != self.focused;
        self.selection = selection;
        self.focused = focused;
        let cursor = t.term.renderable_content().cursor;
        self.cursor = Some((cursor.point, cursor.shape));

        let damaged: Vec<usize> = match t.term.damage() {
            TermDamage::Full => (0..rows).collect(),
            TermDamage::Partial(lines) => lines.map(|d| d.line).filter(|&l| l < rows).collect(),
        };
        t.term.reset_damage();
        if full { (0..rows).collect() } else { damaged }
    }

    /// 把视口第 `row` 行画进 `out`。必须在 [`Self::begin_frame`] 之后调用。
    pub fn render_row(&mut self, t: &Terminal, row: usize, out: &mut [u8]) {
        let fonts = Arc::clone(&self.fonts);
        let (cw, ch) = (fonts.cell_w as usize, fonts.cell_h as usize);
        let cols = t.size().cols;
        let width = cols * cw;
        assert_eq!(out.len(), width * ch * 4, "row buffer size mismatch");

        let term = &t.term;
        let colors = term.colors();
        let line = Line(row as i32 - t.display_offset() as i32);
        let cells = &term.grid()[line];
        let default_bg = self.resolve(Color::Named(NamedColor::Background), colors);
        let cursor_color = self.resolve(Color::Named(NamedColor::Cursor), colors);
        let cursor = self.cursor.filter(|(p, shape)| p.line == line && *shape != CursorShape::Hidden);
        let block_cursor_col = cursor
            .filter(|(_, shape)| self.focused && *shape == CursorShape::Block)
            .map(|(p, _)| p.column.0);

        // 第一遍：背景。宽字符和越界字形要等所有背景铺完再画，否则会被右边的格子盖掉。
        fill_rect(out, width, 0, 0, width, ch, default_bg);
        let mut fgs = Vec::with_capacity(cols);
        for col in 0..cols {
            let cell = &cells[Column(col)];
            let (mut fg, mut bg) = self.cell_colors(cell, colors);
            let selected = self.selection.is_some_and(|s| s.contains(Point::new(line, Column(col))));
            if selected {
                bg = self.palette.selection;
            }
            let under_cursor = block_cursor_col.is_some_and(|c| c == col || (c + 1 == col && cell.flags.contains(Flags::WIDE_CHAR_SPACER)));
            if under_cursor {
                fg = bg;
                bg = cursor_color;
            }
            if bg != default_bg {
                fill_rect(out, width, col * cw, 0, cw, ch, bg);
            }
            fgs.push(fg);
        }

        // 第二遍：字形与装饰线。
        for col in 0..cols {
            let cell = &cells[Column(col)];
            let flags = cell.flags;
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let fg = fgs[col];
            let span = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            let x = (col * cw) as i32;
            if !flags.contains(Flags::HIDDEN) && cell.c != ' ' && cell.c != '\t' {
                let zerowidth = cell.zerowidth().unwrap_or(&[]);
                let emoji = zerowidth.contains(&'\u{FE0F}');
                let bold = flags.contains(Flags::BOLD);
                let italic = flags.contains(Flags::ITALIC);
                self.draw_char(out, width, x, span * cw, cell.c, bold, italic, emoji, fg);
                for &z in zerowidth.iter().filter(|z| !matches!(z, '\u{FE0F}' | '\u{200D}')) {
                    self.draw_char(out, width, x, span * cw, z, bold, italic, false, fg);
                }
            }
            let stroke = fonts.stroke as usize;
            let line_color = cell.underline_color().map_or(fg, |c| self.resolve(c, colors));
            if flags.intersects(Flags::ALL_UNDERLINES) {
                let y = fonts.underline_y.max(0) as usize;
                fill_rect(out, width, col * cw, y, span * cw, stroke, line_color);
                if flags.contains(Flags::DOUBLE_UNDERLINE) {
                    fill_rect(out, width, col * cw, y + 2 * stroke, span * cw, stroke, line_color);
                }
            }
            if flags.contains(Flags::STRIKEOUT) {
                let y = fonts.strike_y.max(0) as usize;
                fill_rect(out, width, col * cw, y, span * cw, stroke, fg);
            }
        }

        // 光标（块状光标已在第一遍反色处理）。
        if let Some((point, shape)) = cursor {
            let x = point.column.0 * cw;
            let span = if cells[point.column].flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            let thick = (fonts.px / 12.0).round().max(1.0) as usize;
            match shape {
                _ if !self.focused => stroke_rect(out, width, x, 0, span * cw, ch, thick, cursor_color),
                CursorShape::Beam => fill_rect(out, width, x, 0, thick, ch, cursor_color),
                CursorShape::Underline => fill_rect(out, width, x, ch - thick, span * cw, thick, cursor_color),
                CursorShape::HollowBlock => stroke_rect(out, width, x, 0, span * cw, ch, thick, cursor_color),
                CursorShape::Block | CursorShape::Hidden => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_char(&mut self, out: &mut [u8], width: usize, x: i32, box_w: usize, c: char, bold: bool, italic: bool, prefer_emoji: bool, fg: Rgb) {
        let style = usize::from(bold) | usize::from(italic) << 1;
        let key = (c, style as u8 | u8::from(prefer_emoji) << 2);
        let fonts = Arc::clone(&self.fonts);
        let (face, glyph_id) = *self.chars.entry(key).or_insert_with(|| fonts.lookup(c, style, prefer_emoji));
        let synth = if face < PRIMARY {
            let f = &fonts.faces[face];
            u8::from(f.synth_bold) | u8::from(f.synth_italic) << 1
        } else {
            u8::from(bold) | u8::from(italic) << 1
        };
        let Some(glyph) = self
            .glyphs
            .entry((face, glyph_id, synth))
            .or_insert_with(|| rasterize(&mut self.scaler, &fonts, face, glyph_id, synth))
        else {
            return;
        };
        let height = fonts.cell_h as usize;
        if glyph.color {
            // emoji：在格子里居中。
            let gx = x + (box_w as i32 - glyph.width as i32) / 2;
            let gy = (height as i32 - glyph.height as i32) / 2;
            blend_color(out, width, height, gx, gy, glyph);
        } else {
            // 回退字体的字宽和主字体不一样，按字宽在格子里水平居中，避免中日韩字符挤在左边。
            let pad = if face < PRIMARY { 0.0 } else { (box_w as f32 - glyph.advance) / 2.0 };
            let gx = x + pad.round() as i32 + glyph.left;
            let gy = fonts.baseline - glyph.top;
            blend_mask(out, width, height, gx, gy, glyph, fg);
        }
    }

    fn cell_colors(&self, cell: &Cell, colors: &Colors) -> (Rgb, Rgb) {
        let mut fg = self.resolve(cell.fg, colors);
        let mut bg = self.resolve(cell.bg, colors);
        if cell.flags.contains(Flags::DIM) {
            fg = dim(fg);
        }
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if cell.flags.contains(Flags::HIDDEN) {
            fg = bg;
        }
        (fg, bg)
    }

    fn resolve(&self, color: Color, colors: &Colors) -> Rgb {
        let index = match color {
            Color::Spec(rgb) => return rgb,
            Color::Named(n) => n as usize,
            Color::Indexed(i) => usize::from(i),
        };
        colors[index].unwrap_or_else(|| self.palette.rgb(index))
    }
}

fn rasterize(ctx: &mut ScaleContext, fonts: &FontSet, face: usize, glyph_id: u16, synth: u8) -> Option<Glyph> {
    let font = fonts.faces[face].font();
    let is_emoji = Some(face) == fonts.emoji;
    let advance = font.glyph_metrics(&[]).scale(fonts.px).advance_width(glyph_id);
    let mut size = fonts.px;
    loop {
        let mut scaler = ctx.builder(font).size(size).hint(!is_emoji).build();
        let mut render = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline]);
        render.format(Format::Alpha);
        if synth & 1 != 0 {
            render.embolden(fonts.px / 32.0);
        }
        if synth & 2 != 0 {
            render.transform(Some(Transform::skew(Angle::from_degrees(12.0), Angle::ZERO)));
        }
        let image = render.render(&mut scaler, glyph_id)?;
        let color = image.content == Content::Color;
        let p = image.placement;
        // 彩色 emoji 比格子高时按比例缩小重画一次。
        if color && p.height > fonts.cell_h && size == fonts.px {
            size = fonts.px * fonts.cell_h as f32 / p.height as f32;
            continue;
        }
        return Some(Glyph {
            left: p.left,
            top: p.top,
            width: p.width,
            height: p.height,
            advance,
            color,
            data: image.data,
        });
    }
}

fn fill_rect(out: &mut [u8], width: usize, x: usize, y: usize, w: usize, h: usize, c: Rgb) {
    let height = out.len() / 4 / width;
    let px = [c.r, c.g, c.b, 255];
    for row in y.min(height)..(y + h).min(height) {
        let start = (row * width + x.min(width)) * 4;
        let end = (row * width + (x + w).min(width)) * 4;
        for dst in out[start..end].as_chunks_mut::<4>().0 {
            *dst = px;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rect(out: &mut [u8], width: usize, x: usize, y: usize, w: usize, h: usize, t: usize, c: Rgb) {
    fill_rect(out, width, x, y, w, t, c);
    fill_rect(out, width, x, y + h.saturating_sub(t), w, t, c);
    fill_rect(out, width, x, y, t, h, c);
    fill_rect(out, width, x + w.saturating_sub(t), y, t, h, c);
}

/// 按覆盖率把前景色混到背景上（sRGB 空间直接混合，M0 不做 gamma 校正）。
fn blend_mask(out: &mut [u8], width: usize, height: usize, x0: i32, y0: i32, g: &Glyph, fg: Rgb) {
    let fg = [u32::from(fg.r), u32::from(fg.g), u32::from(fg.b)];
    for gy in 0..g.height as i32 {
        let y = y0 + gy;
        if y < 0 || y >= height as i32 {
            continue;
        }
        for gx in 0..g.width as i32 {
            let x = x0 + gx;
            if x < 0 || x >= width as i32 {
                continue;
            }
            let a = u32::from(g.data[(gy * g.width as i32 + gx) as usize]);
            if a == 0 {
                continue;
            }
            let i = (y as usize * width + x as usize) * 4;
            for k in 0..3 {
                out[i + k] = ((u32::from(out[i + k]) * (255 - a) + fg[k] * a) / 255) as u8;
            }
        }
    }
}

fn blend_color(out: &mut [u8], width: usize, height: usize, x0: i32, y0: i32, g: &Glyph) {
    for gy in 0..g.height as i32 {
        let y = y0 + gy;
        if y < 0 || y >= height as i32 {
            continue;
        }
        for gx in 0..g.width as i32 {
            let x = x0 + gx;
            if x < 0 || x >= width as i32 {
                continue;
            }
            let s = ((gy * g.width as i32 + gx) * 4) as usize;
            let a = u32::from(g.data[s + 3]);
            if a == 0 {
                continue;
            }
            let i = (y as usize * width + x as usize) * 4;
            for k in 0..3 {
                out[i + k] = ((u32::from(out[i + k]) * (255 - a) + u32::from(g.data[s + k]) * a) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::GridSize;

    #[test]
    fn renders_text_cjk_and_cursor_into_row() {
        let Ok(fonts) = FontSet::load(None, 13.0, 2.0) else {
            return;
        };
        let fonts = Arc::new(fonts);
        let palette = Arc::new(Palette::default());
        let mut t = Terminal::new(GridSize { cols: 8, rows: 2 }, Arc::clone(&palette), 100);
        t.feed("A中\x1b[31mB".as_bytes());
        let mut r = Renderer::new(Arc::clone(&fonts), palette);
        assert_eq!(r.begin_frame(&mut t, true, true), vec![0, 1]);
        let (cw, ch) = (fonts.cell_w as usize, fonts.cell_h as usize);
        let mut row = vec![0; 8 * cw * ch * 4];
        r.render_row(&t, 0, &mut row);
        let bg = [0x2B, 0x2B, 0x2B, 255];
        let inked = |col: usize, span: usize| (0..ch).any(|y| (col * cw..(col + span) * cw).any(|x| row[(y * 8 * cw + x) * 4..][..4] != bg));
        assert!(inked(0, 1), "'A' not drawn");
        assert!(inked(1, 2), "'中' not drawn");
        assert!(inked(3, 1), "'B' not drawn");
        assert!(inked(4, 1), "cursor not drawn");
        assert!(!inked(6, 2), "empty cells should stay background");
        // 再画一帧只有光标所在行是脏的。
        t.feed(b"x");
        assert_eq!(r.begin_frame(&mut t, false, true), vec![0]);
    }
}
