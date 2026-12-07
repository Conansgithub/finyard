//! 任务 19 的离屏检查：插件的界面文件画很大的直角矩形（宽或高 40000），主程序不崩、画得对。
//! Slint 1.18.1 的软件渲染器在这里 panic，仓库带了一份改过的（`third_party/`）。
//! 做法同任务 12（`wire_checks.rs`）：离屏窗口加真的核心、真的插件进程（testkit），都标了 `ignore`，
//! 由 `scripts/wiring.sh` 一项一项跑。给了 FINYARD_DUMP 时 2 倍缩放的几项存图。
use std::path::PathBuf;

use slint_interpreter::Value;

use super::wire_checks::{Rig, note, ui_of};
use super::*;
use crate::plugui;

const FILL: [u8; 3] = [0x30, 0x60, 0xc0];
const BORDER: [u8; 3] = [0xc0, 0x30, 0x30];
const MID: [u8; 3] = [0x30, 0xa0, 0x40];
const END: [u8; 3] = [0xe0, 0xa0, 0x00];

/// 装 bigrect、放进分区 0，设 mode，转 300 毫秒（画几帧）。
fn up(name: &str, scale: f32, mode: i32) -> Rig {
    let mut r = Rig::new(name);
    r.scale = scale;
    r.install("bigrect", "test.bigrect", &["ticker"], "bigrect.slint");
    r.open();
    r.bring_up(0, "test.bigrect", "seq");
    plugui::instance_of(0)
        .unwrap()
        .set_global_property("Bridge", "mode", Value::Number(mode as f64))
        .unwrap();
    r.spin(300);
    r
}

/// 逻辑坐标处的颜色（这一次的缩放）。
fn at(s: &Shot, scale: f32, x: f32, y: f32) -> [u8; 3] {
    s.px((x * scale) as usize, (y * scale) as usize)
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 6)
}

/// 一串点：(说明, x, y, 该是这个颜色 / 不该是这个颜色)。有一个不对就失败。
fn expect(s: &Shot, scale: f32, pts: &[(&str, f32, f32, [u8; 3], bool)]) {
    for &(what, x, y, c, want) in pts {
        let got = at(s, scale, x, y);
        assert!(
            near(got, c) == want,
            "{what}（{x}, {y}）：是 {got:?}，{}{c:?}",
            if want { "该是 " } else { "不该是 " }
        );
    }
    note(&format!("RESULT 看了 {} 个点，都对", pts.len()));
}

/// 分区内容区的下边和右边（逻辑像素）。
fn content_end(r: &Rig) -> (f32, f32) {
    let c = super::card_checks::content_rect(r, 0);
    (c.x + c.w, c.y + c.h)
}

fn save(s: &Shot, name: &str) {
    if let Some(dir) = std::env::var_os("FINYARD_DUMP").map(PathBuf::from) {
        let p = dir.join(format!("{name}.png"));
        s.save(&p);
        note(&format!("DUMP {}", p.display()));
    }
}

fn tall_fill(scale: f32) {
    let r = up(&format!("btall{}", scale as u32), scale, 1);
    let b = ui_of(&r).rect_of("大矩形");
    let (right, bottom) = content_end(&r);
    note(&format!("RESULT {scale} 倍：大矩形 {b:?}，内容区到 ({right}, {bottom})"));
    assert_eq!(b.h, 40000.0);
    let s = r.ui().shot();
    expect(
        &s,
        scale,
        &[
            ("左上角", b.x + 1.0, b.y + 1.0, FILL, true),
            ("中间", b.x + 200.0, (b.y + bottom) / 2.0, FILL, true),
            ("内容区最下一行", b.x + 200.0, bottom - 1.0, FILL, true),
            ("右边外面", b.x + 401.0, b.y + 200.0, FILL, false),
            ("上边外面", b.x + 200.0, b.y - 1.0, FILL, false),
            ("内容区下面（分区外，裁掉了）", b.x + 200.0, bottom + 1.0, FILL, false),
        ],
    );
    if scale == 2.0 {
        save(&s, "zn-big-rect-light");
    }
    r.check_gap();
    r.finish();
}

fn tall_border(scale: f32) {
    let r = up(&format!("bbord{}", scale as u32), scale, 2);
    let b = ui_of(&r).rect_of("大矩形");
    let (_, bottom) = content_end(&r);
    let mid = (b.y + bottom) / 2.0;
    let s = r.ui().shot();
    expect(
        &s,
        scale,
        &[
            ("上边线", b.x + 200.0, b.y + 1.0, BORDER, true),
            ("左边线", b.x + 1.0, mid, BORDER, true),
            ("右边线", b.x + 398.0, mid, BORDER, true),
            ("左边线到最下", b.x + 1.0, bottom - 1.0, BORDER, true),
            ("里面没有边线色", b.x + 200.0, mid, BORDER, false),
            ("边线里面一格", b.x + 6.0, mid, BORDER, false),
            ("右边外面", b.x + 402.0, mid, BORDER, false),
        ],
    );
    r.check_gap();
    r.finish();
}

fn wide(scale: f32) {
    let r = up(&format!("bwide{}", scale as u32), scale, 3);
    let f = ui_of(&r).rect_of("大矩形");
    let e = ui_of(&r).rect_of("带边线");
    let (right, _) = content_end(&r);
    assert_eq!((f.w, e.w), (40000.0, 40000.0));
    let s = r.ui().shot();
    expect(
        &s,
        scale,
        &[
            ("底色：左", f.x + 1.0, f.y + 20.0, FILL, true),
            ("底色：内容区最右一列", right - 1.0, f.y + 20.0, FILL, true),
            ("底色：下面外面", f.x + 200.0, f.y + 41.0, FILL, false),
            ("底色：内容区右边外面（裁掉了）", right + 1.0, f.y + 20.0, FILL, false),
            ("边线：左", e.x + 1.0, e.y + 20.0, BORDER, true),
            ("边线：上", e.x + 300.0, e.y + 1.0, BORDER, true),
            ("边线：下，到内容区最右", right - 1.0, e.y + 38.0, BORDER, true),
            ("边线：里面", e.x + 300.0, e.y + 20.0, BORDER, false),
        ],
    );
    r.check_gap();
    r.finish();
}

/// 任务 23（R3-2）：高 40000、0 度线性渐变（下边 FILL、上边 END），上边在分区外面 20000，看得见的是中段。不崩；看得见的每一点都是照位置算出来的渐变色，
/// 左右一样。改渲染器之前：调试版加法溢出 panic，发行版回绕、画错（给了 FINYARD_DUMP 存图）。
/// 任务 25（S5）：`mode` 6 是原文的例子：上边在 −39000、色标 0%（FILL）、75%（MID）、100%（END），看得见的是最下面那一段。
/// 后一段（75% 到 100%）上面裁掉 39000、下面裁掉 −30000，总和放得进 16 位，从左往右加的中间和放不下：调试版溢出 panic。
fn tall_gradient(scale: f32, mode: i32) {
    let tag = if mode == 5 { String::new() } else { format!("m{mode}-") };
    let r = up(&format!("bgrad{tag}{}", scale as u32), scale, mode);
    let b = ui_of(&r).rect_of("大矩形");
    let top = super::card_checks::content_rect(&r, 0).y;
    let (_, bottom) = content_end(&r);
    let bottom = bottom.min(b.y + b.h);
    assert_eq!(b.h, 40000.0);
    let far = if mode == 5 { 19000.0 } else { 38000.0 };
    assert!(b.y < top - far, "上边该在分区外面很远：{b:?}");
    let s = r.ui().shot();
    save(&s, &format!("zq-big-gradient-{tag}{}x", scale as u32));
    // 离上边 d 的地方：0 度从下往上，上边是 END
    let want = |y: f32| {
        let (from, to, t) = if mode == 5 {
            (END, FILL, (y - b.y) / b.h)
        } else {
            // 最下面那一段：下边 FILL，往上 30000（75%）是 MID
            (FILL, MID, (b.y + b.h - y) / 30000.0)
        };
        let mix = |i: usize| (from[i] as f32 + (to[i] as f32 - from[i] as f32) * t).round() as u8;
        [mix(0), mix(1), mix(2)]
    };
    let mut pts = vec![];
    let mut y = top + 1.0;
    while y < bottom - 1.0 {
        pts.push((y, want(y)));
        y += 37.0;
    }
    pts.push((bottom - 1.0, want(bottom - 1.0)));
    for &(y, c) in &pts {
        for x in [b.x + 1.0, b.x + 200.0, b.x + 398.0] {
            let got = at(&s, scale, x, y);
            assert!(near(got, c), "（{x}, {y}）：是 {got:?}，该是 {c:?}");
        }
    }
    let outside = at(&s, scale, b.x + 401.0, top + 200.0);
    assert!(!near(outside, want(top + 200.0)), "右边外面也画上了：{outside:?}");
    note(&format!("RESULT {scale} 倍：渐变看了 {} 行、每行 3 个点，都对", pts.len()));
    r.check_gap();
    r.finish();
}

/// 高 40000、0 度线性渐变，1 倍。
#[test]
#[ignore]
fn b_tall_gradient() {
    tall_gradient(1.0, 5);
}

/// 同上，2 倍。
#[test]
#[ignore]
fn b_tall_gradient_2x() {
    tall_gradient(2.0, 5);
}

/// 任务 25（S5）：高 40000、上边在 −39000、三个色标，1 倍。
#[test]
#[ignore]
fn b_tall_gradient_3stops() {
    tall_gradient(1.0, 6);
}

/// 同上，2 倍。
#[test]
#[ignore]
fn b_tall_gradient_3stops_2x() {
    tall_gradient(2.0, 6);
}

/// 能滚动的区域：滚到中间，看「中间」那一条；滚到底，看「底」那一条贴着滚动区的下边。
fn scroll(scale: f32) {
    let mut r = up(&format!("bscroll{}", scale as u32), scale, 4);
    let v = ui_of(&r).rect_of("滚动区");
    let (cx, cy) = (v.x + 200.0, v.y + v.h / 2.0);
    // 往下滚到「中间」那一条落在滚动区正中
    ui_of(&r).scroll(cx, cy, -(20000.0 + 20.0 - v.h / 2.0));
    r.spin(300);
    let m = ui_of(&r).rect_of("中间");
    note(&format!("RESULT {scale} 倍：滚动区 {v:?}，滚到中间后「中间」在 {m:?}"));
    assert!(m.y > v.y && m.y + m.h < v.y + v.h, "「中间」那一条不在滚动区里：{m:?}");
    let s = r.ui().shot();
    expect(
        &s,
        scale,
        &[
            ("滚动区顶上", cx, v.y + 1.0, FILL, true),
            ("中间那一条", cx, m.y + 20.0, MID, true),
            ("中间那一条上面", cx, m.y - 2.0, FILL, true),
            ("中间那一条下面", cx, m.y + 42.0, FILL, true),
            ("滚动区最下", cx, v.y + v.h - 1.0, FILL, true),
            ("滚动区右边外面", v.x + 401.0, cy, FILL, false),
        ],
    );
    if scale == 2.0 {
        save(&s, "zo-big-scroll-mid-light");
    }
    ui_of(&r).scroll(cx, cy, -50000.0);
    r.spin(300);
    let e = ui_of(&r).rect_of("底");
    note(&format!("RESULT {scale} 倍：滚到底后「底」在 {e:?}"));
    assert!((e.y + e.h - (v.y + v.h)).abs() < 0.5, "没滚到底：「底」{e:?}，滚动区 {v:?}");
    let s = r.ui().shot();
    expect(
        &s,
        scale,
        &[
            ("滚动区顶上", cx, v.y + 1.0, FILL, true),
            ("底那一条", cx, e.y + 20.0, END, true),
            ("滚动区最下一行", cx, v.y + v.h - 1.0, END, true),
            ("底那一条上面", cx, e.y - 2.0, FILL, true),
            ("滚动区下面", cx, v.y + v.h + 1.0, END, false),
        ],
    );
    if scale == 2.0 {
        save(&s, "zp-big-scroll-end-light");
    }
    r.check_gap();
    r.finish();
}

/// 高 40000、带底色，1 倍：不崩，画出来的点对，界面线程两轮之间不超过 50 毫秒。
#[test]
#[ignore]
fn b_tall_fill() {
    tall_fill(1.0);
}

/// 同上，2 倍。给了 FINYARD_DUMP 时存图。
#[test]
#[ignore]
fn b_tall_fill_2x() {
    tall_fill(2.0);
}

/// 高 40000、带边线，1 倍。
#[test]
#[ignore]
fn b_tall_border() {
    tall_border(1.0);
}

/// 同上，2 倍。
#[test]
#[ignore]
fn b_tall_border_2x() {
    tall_border(2.0);
}

/// 宽 40000，带底色的和带边线的各一个，1 倍。
#[test]
#[ignore]
fn b_wide() {
    wide(1.0);
}

/// 同上，2 倍。
#[test]
#[ignore]
fn b_wide_2x() {
    wide(2.0);
}

/// 能滚动的区域里 40000 高的内容，滚到中间、滚到底，1 倍。
#[test]
#[ignore]
fn b_scroll() {
    scroll(1.0);
}

/// 同上，2 倍。给了 FINYARD_DUMP 时存两张图。
#[test]
#[ignore]
fn b_scroll_2x() {
    scroll(2.0);
}
