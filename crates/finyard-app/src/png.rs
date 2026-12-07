//! 把 RGBA 像素写成 PNG（`shot` 用）。只用「不压缩」的 deflate 块，不为这一处引入压缩库：
//! 2 倍缩放的整窗图约 13 MB，测试用的图放在临时目录，够用。
use std::io::Write;

fn crc32(data: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for part in data {
        for &b in *part {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
    }
    !c
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// `rgba` 是一行接一行、每像素 4 字节。
pub fn encode(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let row = w as usize * 4;
    // 每行前面一个字节的过滤方式：0 是不过滤。
    let mut raw = Vec::with_capacity((row + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        raw.extend_from_slice(&rgba[y * row..(y + 1) * row]);
    }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push((i + 1 == blocks.len()) as u8);
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = vec![];
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8 位、RGBA
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// 存窗口当前的画面。窗口尺寸还是 0 时报错，不出空图（F1）。
pub fn shot(window: &slint::Window, path: &std::path::Path) -> Result<(), String> {
    let s = window.size();
    if s.width == 0 || s.height == 0 {
        return Err("窗口尺寸还是 0，不出图".into());
    }
    let img = window.take_snapshot().map_err(|e| format!("take_snapshot：{e}"))?;
    let bytes = encode(img.as_bytes(), img.width(), img.height());
    let mut f = std::fs::File::create(path).map_err(|e| format!("{}：{e}", path.display()))?;
    f.write_all(&bytes).map_err(|e| format!("{}：{e}", path.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc_and_roundtrip() {
        // 标准的检验值
        assert_eq!(super::crc32(&[b"123456789"]), 0xCBF4_3926);
        let (w, h) = (300u32, 250u32);
        let px: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let bytes = super::encode(&px, w, h);
        let dec = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        r.next_frame(&mut buf).unwrap();
        assert_eq!(buf, px);
    }
}
