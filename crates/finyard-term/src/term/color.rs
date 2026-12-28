//! 终端配色：ANSI 16 色 + 6×6×6 色立方 + 24 级灰 + 默认前景/背景/光标。

use alacritty_terminal::term::color::COUNT;
use alacritty_terminal::vte::ansi::{NamedColor, Rgb};

#[derive(Clone, Debug)]
pub struct Palette {
    colors: [Rgb; COUNT],
    pub selection: Rgb,
}

impl Default for Palette {
    fn default() -> Self {
        Self::dark()
    }
}

impl Palette {
    /// Darcula 风格深色，和界面的深色主题配套。
    pub fn dark() -> Self {
        let ansi = [
            0x1E1F22, 0xF0524F, 0x5C962C, 0xA68A0D, 0x3993D4, 0xA771BF, 0x00A3A3, 0x808080, 0x595959, 0xFF4050, 0x4FC414, 0xE5BF00, 0x1FB0FF, 0xED7EED,
            0x00E5E5, 0xFFFFFF,
        ];
        Self::new(&ansi, 0xA9B7C6, 0x2B2B2B, 0xBBBBBB, 0x214283)
    }

    /// 白底浅色，和界面的浅色主题配套；基础色压暗过，保证在白底上看得清。
    pub fn light() -> Self {
        let ansi = [
            0x000000, 0xC91B00, 0x00A139, 0x9A7B00, 0x0451A5, 0xBC05BC, 0x0598BC, 0x6E6E6E, 0x5A5A5A, 0xE5372B, 0x14A82E, 0xB08A00, 0x2F6FDB, 0xD130D1,
            0x0BA8C9, 0xA5A5A5,
        ];
        Self::new(&ansi, 0x1E1F22, 0xFFFFFF, 0x1E1F22, 0xA6D2FF)
    }

    /// 按主题选一套（finyard 加，Z1「配色」）：深色、浅色照上面两套，底色、字色换成主题的 `desk`、`text`。
    pub fn themed(dark: bool, desk: Option<u32>, text: Option<u32>) -> Self {
        let mut p = if dark { Self::dark() } else { Self::light() };
        if let Some(bg) = desk {
            p.colors[NamedColor::Background as usize] = rgb(bg);
        }
        if let Some(fg) = text {
            p.colors[NamedColor::Foreground as usize] = rgb(fg);
            p.colors[NamedColor::BrightForeground as usize] = rgb(fg);
            p.colors[NamedColor::DimForeground as usize] = dim(rgb(fg));
            p.colors[NamedColor::Cursor as usize] = rgb(fg);
        }
        p
    }

    pub fn new(ansi: &[u32; 16], fg: u32, bg: u32, cursor: u32, selection: u32) -> Self {
        let mut colors = [rgb(0); COUNT];
        for (slot, &c) in colors.iter_mut().zip(ansi) {
            *slot = rgb(c);
        }
        const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
        for i in 0..216 {
            colors[16 + i] = Rgb {
                r: LEVELS[i / 36],
                g: LEVELS[i / 6 % 6],
                b: LEVELS[i % 6],
            };
        }
        for i in 0..24 {
            let v = 8 + 10 * i as u8;
            colors[232 + i] = Rgb { r: v, g: v, b: v };
        }
        colors[NamedColor::Foreground as usize] = rgb(fg);
        colors[NamedColor::Background as usize] = rgb(bg);
        colors[NamedColor::Cursor as usize] = rgb(cursor);
        for i in 0..8 {
            colors[NamedColor::DimBlack as usize + i] = dim(colors[i]);
        }
        colors[NamedColor::BrightForeground as usize] = rgb(fg);
        colors[NamedColor::DimForeground as usize] = dim(rgb(fg));
        Self {
            colors,
            selection: rgb(selection),
        }
    }

    /// 按 alacritty 的颜色下标取色（0–255 为索引色，256 起为前景/背景/光标等命名色）。
    pub fn rgb(&self, index: usize) -> Rgb {
        self.colors.get(index).copied().unwrap_or(self.colors[NamedColor::Foreground as usize])
    }
}

fn rgb(v: u32) -> Rgb {
    Rgb {
        r: (v >> 16) as u8,
        g: (v >> 8) as u8,
        b: v as u8,
    }
}

pub(crate) fn dim(c: Rgb) -> Rgb {
    Rgb {
        r: (u16::from(c.r) * 2 / 3) as u8,
        g: (u16::from(c.g) * 2 / 3) as u8,
        b: (u16::from(c.b) * 2 / 3) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_colors_follow_xterm_layout() {
        let p = Palette::default();
        assert_eq!(p.rgb(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(p.rgb(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(p.rgb(231), Rgb { r: 255, g: 255, b: 255 });
        assert_eq!(p.rgb(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(p.rgb(255), Rgb { r: 238, g: 238, b: 238 });
        assert_eq!(p.rgb(NamedColor::Background as usize), rgb(0x2B2B2B));
    }
}
