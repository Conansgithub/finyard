//! 数像素（设计说明 E9「数像素」）。finyard-app 的离屏测试也用这一份（`#[path]` 引进去）。
//! 一个像素算彩色：OKLCH 的彩度不低于 0.05。色相两段：松绿 160°–205°，朱红 15°–60°，别的算第三种颜色。

/// 图里的像素：一行接一行，每像素 4 字节 RGBA（不透明）。
pub struct Image<'a> {
    pub rgba: &'a [u8],
    pub w: usize,
    pub h: usize,
}

#[derive(Debug, Default, PartialEq)]
pub struct Count {
    /// 彩色像素一共几个
    pub colored: usize,
    pub green: usize,
    pub red: usize,
    /// 落在两段以外的彩色像素
    pub third: usize,
    /// 第三种颜色里色相最常见的那一格（10° 一格的起点），没有时是 None
    pub third_hue: Option<u32>,
    /// 占窗口 0.5% 以上的底色有几种（同一个 RGB 值算一种）
    pub big_colors: usize,
}

/// sRGB 0–255 → OKLCH 的彩度和色相（度）。
pub fn oklch(r: u8, g: u8, b: u8) -> (f64, f64) {
    let lin = |c: u8| {
        let v = c as f64 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let (r, g, b) = (lin(r), lin(g), lin(b));
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    let c = (a * a + bb * bb).sqrt();
    let h = bb.atan2(a).to_degrees().rem_euclid(360.0);
    (c, h)
}

pub fn count(img: &Image) -> Count {
    let mut out = Count::default();
    let mut hist = [0usize; 36];
    let mut colors: std::collections::HashMap<[u8; 3], usize> = Default::default();
    for p in img.rgba.as_chunks::<4>().0.iter().take(img.w * img.h) {
        *colors.entry([p[0], p[1], p[2]]).or_default() += 1;
    }
    for (rgb, n) in &colors {
        let (c, h) = oklch(rgb[0], rgb[1], rgb[2]);
        if c < 0.05 {
            continue;
        }
        out.colored += n;
        if (160.0..=205.0).contains(&h) {
            out.green += n;
        } else if (15.0..=60.0).contains(&h) {
            out.red += n;
        } else {
            out.third += n;
            hist[(h / 10.0) as usize % 36] += n;
        }
    }
    if out.third > 0 {
        out.third_hue = hist.iter().enumerate().max_by_key(|(_, n)| **n).map(|(i, _)| i as u32 * 10);
    }
    let total = img.w * img.h;
    out.big_colors = colors.values().filter(|n| **n * 200 >= total).count();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAPER: [u8; 3] = [0xFC, 0xFB, 0xF7];

    /// 一张纸，上面一个松绿的圆、一个朱红的圆，边上按覆盖面积混色（抗锯齿）。
    fn two_color_image() -> (Vec<u8>, usize, usize) {
        let (w, h) = (200, 100);
        let mut px = vec![0u8; w * h * 4];
        let disc = |x: f64, y: f64, cx: f64, cy: f64| -> f64 {
            // 4×4 超采样算覆盖面积
            let mut n = 0;
            for i in 0..4 {
                for j in 0..4 {
                    let (sx, sy) = (x + (i as f64 + 0.5) / 4.0, y + (j as f64 + 0.5) / 4.0);
                    if (sx - cx).powi(2) + (sy - cy).powi(2) <= 30.0f64.powi(2) {
                        n += 1;
                    }
                }
            }
            n as f64 / 16.0
        };
        for y in 0..h {
            for x in 0..w {
                let mut c = PAPER.map(|v| v as f64);
                for (cx, col) in [(50.0, [0x0D, 0x6E, 0x66]), (150.0, [0xC0, 0x2E, 0x17])] {
                    let a = disc(x as f64, y as f64, cx, 50.0);
                    for k in 0..3 {
                        c[k] = c[k] * (1.0 - a) + col[k] as f64 * a;
                    }
                }
                let i = (y * w + x) * 4;
                px[i..i + 3].copy_from_slice(&c.map(|v| v.round() as u8));
                px[i + 3] = 255;
            }
        }
        (px, w, h)
    }

    fn with_block(mut px: Vec<u8>, w: usize, rgb: [u8; 3]) -> Vec<u8> {
        for y in 5..15 {
            for x in 95..105 {
                let i = (y * w + x) * 4;
                px[i..i + 3].copy_from_slice(&rgb);
            }
        }
        px
    }

    #[test]
    fn two_colors_with_antialiasing_pass() {
        let (px, w, h) = two_color_image();
        let c = count(&Image { rgba: &px, w, h });
        assert!(c.green > 2000 && c.red > 2000, "{c:?}");
        assert_eq!(c.third, 0, "{c:?}");
        // 纸、松绿、朱红三种各占 0.5% 以上
        assert_eq!(c.big_colors, 3, "{c:?}");
    }

    #[test]
    fn blue_yellow_purple_are_third_colors() {
        let (px, w, h) = two_color_image();
        for (name, rgb) in [("蓝", [0x25, 0x63, 0xEB]), ("黄", [0xE0, 0xB0, 0x10]), ("紫", [0x8B, 0x3F, 0xD9])] {
            let c = count(&Image {
                rgba: &with_block(px.clone(), w, rgb),
                w,
                h,
            });
            assert_eq!(c.third, 100, "{name}：{c:?}");
            assert!(c.third_hue.is_some());
        }
    }

    #[test]
    fn theme_greys_are_not_colored() {
        // 两套主题里最灰的底色和字，彩度最高是 0.019（E9）
        for hex in [
            0xE2DED4u32,
            0xF2F0E9,
            0xFCFBF7,
            0xE9E6DD,
            0xCBC6B9,
            0x837E74,
            0x625E56,
            0x0B0A09,
            0x7A766C,
            0xECE8DF,
        ] {
            let (c, _) = oklch((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
            assert!(c < 0.03, "#{hex:06X} 彩度 {c}");
        }
        let (c, h) = oklch(0x0D, 0x6E, 0x66);
        assert!(c > 0.05 && (160.0..=205.0).contains(&h), "{c} {h}");
        let (c, h) = oklch(0xFF, 0x6A, 0x4D);
        assert!(c > 0.05 && (15.0..=60.0).contains(&h), "{c} {h}");
    }
}
