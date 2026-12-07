//! 任务 7 第 6 条的离屏检查。每一条都写成「承诺不成立时会失败」。
//! 看图：`FINYARD_DUMP=<目录> cargo test -p finyard-app dump -- --ignored`。
//! 重出金样：见 `golden` 的注释。
use super::*;
use crate::GALLERY_EVENTS;

fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// 自带主题里一个颜色键的值。
fn theme_color(dark: bool, key: &str) -> [u8; 3] {
    let id = if dark { "finyard.dark" } else { "finyard.light" };
    let t = theme::scan(&repo().join("plugins")).into_iter().find(|t| t.id == id).unwrap();
    let c = t.color(key).unwrap_or_else(|| panic!("主题里没有 {key}"));
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

fn mode(dark: bool) -> &'static str {
    if dark { "深色" } else { "浅色" }
}

#[test]
#[ignore]
fn dump() {
    let dir = PathBuf::from(std::env::var("FINYARD_DUMP").expect("要设 FINYARD_DUMP"));
    std::fs::create_dir_all(&dir).unwrap();
    for dark in [false, true] {
        let u = Ui::open(dark);
        let m = if dark { "dark" } else { "light" };
        u.shot().save(&dir.join(format!("empty-{m}.png")));
        u.gallery(0, 1);
        u.shot().save(&dir.join(format!("gallery1-{m}.png")));
        u.gallery(0, 2);
        u.shot().save(&dir.join(format!("gallery2-{m}.png")));
        three_panes(&u);
        u.shot().save(&dir.join(format!("three-{m}.png")));
    }
}

// ---------------- 每类元件都在 ----------------

/// E3 的每个元件和每个状态在样张里各自的 accessible-label，以及它应该是哪个元件。
const PARTS_1: &[(&str, &str)] = &[
    ("按钮:普通:平时", "ButtonLook"),
    ("按钮:普通:移上", "ButtonLook"),
    ("按钮:普通:按下", "ButtonLook"),
    ("按钮:普通:选中", "ButtonLook"),
    ("按钮:普通:不能点", "ButtonLook"),
    ("按钮:主要:平时", "ButtonLook"),
    ("按钮:主要:移上", "ButtonLook"),
    ("按钮:主要:按下", "ButtonLook"),
    ("按钮:主要:选中", "ButtonLook"),
    ("按钮:主要:不能点", "ButtonLook"),
    ("按钮:回应:平时", "ButtonLook"),
    ("按钮:回应:移上", "ButtonLook"),
    ("按钮:回应:按下", "ButtonLook"),
    ("按钮:回应:选中", "ButtonLook"),
    ("按钮:回应:不能点", "ButtonLook"),
    ("按钮:处理:平时", "ButtonLook"),
    ("按钮:处理:移上", "ButtonLook"),
    ("按钮:处理:按下", "ButtonLook"),
    ("按钮:处理:选中", "ButtonLook"),
    ("按钮:处理:不能点", "ButtonLook"),
    ("开关:关", "SwitchLook"),
    ("开关:开", "SwitchLook"),
    ("开关:不能用", "SwitchLook"),
    ("输入框:空的", "TextFieldLook"),
    ("输入框:正在输入", "TextFieldLook"),
    ("输入框:有字", "TextFieldLook"),
    ("输入框:有错", "TextFieldLook"),
    ("输入框:不能用", "TextFieldLook"),
    ("动静条:在跑", "ActivityStrip"),
    ("动静条:停了", "ActivityStrip"),
    ("状态记号:在跑", "StatusMark"),
    ("状态记号:启动中", "StatusMark"),
    ("状态记号:已停", "StatusMark"),
    ("状态记号:做完", "StatusMark"),
    ("状态记号:等你", "StatusMark"),
    ("状态记号:没响应", "StatusMark"),
    ("状态记号:出错", "StatusMark"),
    ("状态记号:清单有错", "StatusMark"),
    ("列表行:平时", "ListRowLook"),
    ("列表行:鼠标移上", "ListRowLook"),
    ("列表行:选中", "ListRowLook"),
    ("字:大数", "Label"),
    ("字:标题", "Label"),
    ("字:你的话", "Label"),
    ("字:正文", "Label"),
    ("字:界面", "Label"),
    ("字:等宽", "Label"),
];

const PARTS_2: &[(&str, &str)] = &[
    ("分组名:平常", "GroupLabel"),
    ("分组名:等你", "GroupLabel"),
    ("分组名:出了问题", "GroupLabel"),
    ("卡片:等你", "Card"),
    ("卡片:出了问题", "Card"),
    ("通知条:平常", "Notice"),
    ("通知条:出了问题", "Notice"),
    ("日志框", "LogView"),
    ("列表:左", "ListView"),
    ("列表:右", "ListView"),
    ("动静条:大", "ActivityStrip"),
    ("图标:0", "Icon"),
    ("图标:1", "Icon"),
    ("图标:2", "Icon"),
    ("图标:3", "Icon"),
    ("图标:4", "Icon"),
    ("图标:5", "Icon"),
    ("图标:6", "Icon"),
    ("图标:7", "Icon"),
    ("图标:8", "Icon"),
    ("图标:9", "Icon"),
    ("图标:10", "Icon"),
    ("图标:11", "Icon"),
    ("图标:12", "Icon"),
    ("真的:普通", "Button"),
    ("真的:主要", "Button"),
    ("真的:回应", "Button"),
    ("真的:处理", "Button"),
    ("真的:不能点", "Button"),
    ("真的:开关", "Switch"),
    ("真的:输入框", "TextField"),
    ("真的:列表行", "ListRow"),
];

fn check_parts(u: &Ui, parts: &[(&str, &str)], what: &str) {
    for (label, ty) in parts {
        let e = u.find(label);
        let r = Ui::rect(&e);
        let t = e.type_name().map(|s| s.to_string()).unwrap_or_default();
        assert_eq!(&t, ty, "{what}「{label}」是 {t}，要 {ty}");
        assert!(r.w > 0.0 && r.h > 0.0, "{what}「{label}」宽高是 0：{r:?}");
        assert!(r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= W && r.y + r.h <= H, "{what}「{label}」在窗口外：{r:?}");
    }
}

#[test]
fn every_part_is_drawn() {
    for dark in [false, true] {
        let u = Ui::open(dark);
        u.gallery(0, 1);
        check_parts(&u, PARTS_1, &format!("{} 样张 1", mode(dark)));
        // 「颜色」那一块的色号跟着当前主题：桌面的色号是这套主题的，不是另一套的
        assert_eq!(u.all(&hex(theme_color(dark, "desk"))).len(), 1, "{} 样张 1 没写当前主题的桌面色号", mode(dark));
        assert!(u.all(&hex(theme_color(!dark, "desk"))).is_empty(), "{} 样张 1 写着另一套主题的色号", mode(dark));
        u.gallery(0, 2);
        check_parts(&u, PARTS_2, &format!("{} 样张 2", mode(dark)));
        println!("{}：样张 1 {} 项、样张 2 {} 项都在，宽高不为 0", mode(dark), PARTS_1.len(), PARTS_2.len());
    }
}

// ---------------- 关键点的颜色 ----------------

fn expect_px(s: &Shot, px: (usize, usize), want: [u8; 3], what: &str) {
    let got = s.px(px.0, px.1);
    assert_eq!(got, want, "{what}：({},{}) 是 {}，要 {}", px.0, px.1, hex(got), hex(want));
}

/// 逻辑坐标 → 物理像素。直边上的点取那条 1 像素（物理 2 像素）线的第一行或第一列。
fn p(x: f32, y: f32) -> (usize, usize) {
    ((x * SCALE).round() as usize, (y * SCALE).round() as usize)
}

#[test]
fn key_points() {
    for dark in [false, true] {
        let c = |k: &str| theme_color(dark, k);
        let m = mode(dark);
        let u = Ui::open(dark);
        u.gallery(0, 1);
        let s = u.shot();
        // 普通按钮：左边线正中
        let r = u.rect_of("按钮:普通:平时");
        expect_px(&s, p(r.x, r.cy()), c("border-strong"), &format!("{m} 普通按钮的边"));
        // 主要、回应、处理：底色（字左边，离圆角远）
        for (n, k) in [("主要", "ink"), ("回应", "call"), ("处理", "alert")] {
            let r = u.rect_of(&format!("按钮:{n}:平时"));
            expect_px(&s, p(r.x + 4.0, r.cy()), c(k), &format!("{m} {n}按钮的底色"));
        }
        // 键盘选中：外面的墨线，在按钮左边 3 像素处（墨线占 -4 到 -2）
        let r = u.rect_of("按钮:普通:选中");
        expect_px(&s, p(r.x - 3.0, r.cy()), c("ink"), &format!("{m} 键盘选中的墨线"));
        // 输入框：边线、底色
        let r = u.rect_of("输入框:有字");
        expect_px(&s, p(r.x, r.y + 16.0), c("border-strong"), &format!("{m} 输入框的边"));
        expect_px(&s, p(r.x + 4.0, r.y + 16.0), c("well"), &format!("{m} 输入框的底色"));
        // 开关：关着左半边正中是旋钮，右半边正中是 border-strong；开着反过来，左半边是 ink
        let r = u.rect_of("开关:关");
        expect_px(&s, p(r.x + 12.0, r.cy()), c("sheet-focus"), &format!("{m} 关着的开关左半边"));
        expect_px(&s, p(r.x + 28.0, r.cy()), c("border-strong"), &format!("{m} 关着的开关右半边"));
        let r = u.rect_of("开关:开");
        expect_px(&s, p(r.x + 12.0, r.cy()), c("ink"), &format!("{m} 开着的开关左半边"));
        expect_px(&s, p(r.x + 28.0, r.cy()), c("sheet-focus"), &format!("{m} 开着的开关右半边"));

        u.gallery(0, 2);
        let s = u.shot();
        for (label, k) in [("卡片:等你", "call"), ("卡片:出了问题", "alert")] {
            let r = u.rect_of(label);
            expect_px(&s, p(r.cx(), r.y + 3.0), c(k), &format!("{m} {label} 的头"));
            expect_px(&s, p(r.cx(), r.y + r.h - 6.0), c("card"), &format!("{m} {label} 的身子"));
            expect_px(&s, p(r.x, r.cy()), c(k), &format!("{m} {label} 的左边线"));
            expect_px(&s, p(r.cx(), r.y + r.h + 1.0), c("edge"), &format!("{m} {label} 底下的硬边"));
        }
        for (label, k) in [("通知条:平常", "border"), ("通知条:出了问题", "alert")] {
            let r = u.rect_of(label);
            expect_px(&s, p(r.x + 20.0, r.y + r.h - 6.0), c("card"), &format!("{m} {label} 的身子"));
            expect_px(&s, p(r.x, r.cy()), c(k), &format!("{m} {label} 的左边线"));
            expect_px(&s, p(r.cx(), r.y + r.h + 1.0), c("edge"), &format!("{m} {label} 底下的硬边"));
        }

        // 纸：切成两块，左边选中
        u.gallery(0, 0);
        assert!(u.app(|a| a.split(0, true)));
        u.app(|a| a.focus(0));
        let s = u.shot();
        let (panes, divs) = u.app(|a| a.arrange());
        let r0 = panes[0].1;
        let r1 = panes[1].1;
        expect_px(&s, p(r0.x + r0.w / 2.0, r0.y + r0.h / 2.0), c("sheet-focus"), &format!("{m} 选中的纸"));
        expect_px(&s, p(r1.x + r1.w / 2.0, r1.y + r1.h / 2.0), c("sheet"), &format!("{m} 没选中的纸"));
        expect_px(&s, p(r0.x + r0.w / 2.0, r0.y + r0.h + 1.0), c("edge"), &format!("{m} 纸底下的硬边"));
        let d = divs[0].rect;
        expect_px(&s, p(d.x + d.w / 2.0, d.y + d.h / 2.0), c("desk"), &format!("{m} 两张纸之间的缝"));
        println!("{m}：关键点都对");
    }
}

// ---------------- 彩色 ----------------

#[test]
fn no_color_when_nothing_happens() {
    for dark in [false, true] {
        let m = mode(dark);
        let u = Ui::open(dark);
        let c = u.shot().pixels();
        println!("{m} 默认（一块空分区）：彩色 {}，底色 {} 种", c.colored, c.big_colors);
        assert_eq!(c.colored, 0, "{m} 默认窗口有彩色：{c:?}");
        assert!(u.app(|a| a.split(0, true)));
        assert!(u.app(|a| a.split(1, false)));
        let c = u.shot().pixels();
        println!("{m} 切成三块：彩色 {}，底色 {} 种", c.colored, c.big_colors);
        assert_eq!(c.colored, 0, "{m} 三块的窗口有彩色：{c:?}");
        // 只放一个输入框，打字后全选
        u.gallery(0, 3);
        let r = u.rect_of("样张3:输入框");
        u.click(r.cx(), r.cy());
        u.typing("finyard 全选");
        select_all(&u);
        let s = u.shot();
        let c = s.pixels();
        println!("{m} 输入框全选：彩色 {}，底色 {} 种", c.colored, c.big_colors);
        assert_eq!(c.colored, 0, "{m} 输入框全选后有彩色：{c:?}");
        // 选中的底真是墨色：输入框里第一个字左边那格是 ink
        let ink = theme_color(dark, "ink");
        let has_ink = (0..40).any(|dx| s.at(r.x + 13.0 + dx as f32 / 2.0, r.y + 8.0) == ink);
        assert!(has_ink, "{m} 全选后输入框里没有墨色的选中底");
    }
}

/// 全选：Slint 内部认 Control+A（真窗口里 macOS 的 Cmd 由 winit 交成 Control）。
fn select_all(u: &Ui) {
    use slint::platform::Key;
    let meta: slint::SharedString = Key::Control.into();
    u.window.dispatch_event(WindowEvent::KeyPressed { text: meta.clone() });
    u.key("a");
    u.window.dispatch_event(WindowEvent::KeyReleased { text: meta });
    u.pump();
}

#[test]
fn galleries_have_only_two_colors() {
    for dark in [false, true] {
        let u = Ui::open(dark);
        for g in [1, 2] {
            u.gallery(0, g);
            let c = u.shot().pixels();
            println!(
                "{} 样张 {g}：彩色 {}（松绿 {}，朱红 {}），第三种 {}，底色 {} 种",
                mode(dark),
                c.colored,
                c.green,
                c.red,
                c.third,
                c.big_colors
            );
            assert!(c.green > 0 && c.red > 0, "{} 样张 {g} 两种彩色没都出现：{c:?}", mode(dark));
            assert_eq!(c.third, 0, "{} 样张 {g} 有第三种颜色：{c:?}", mode(dark));
        }
    }
}

// ---------------- 和参照图比 ----------------

/// 与参照图对比：参照图里窗口内容从 (48,104) 开始；三个通道里差得最多的超过 32 算差得多。
/// 返回 (差得多的像素, 一共几个像素)。范围是物理像素 [x0,x1)×[y0,y1)。
fn diff_region(ours: &Shot, reference: &Shot, x0: usize, y0: usize, x1: usize, y1: usize) -> (usize, usize) {
    let mut bad = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let a = ours.px(x, y);
            let b = reference.px(x + 48, y + 104);
            let d = (0..3).map(|i| (a[i] as i32 - b[i] as i32).abs()).max().unwrap();
            if d > 32 {
                bad += 1;
            }
        }
    }
    (bad, (x1 - x0) * (y1 - y0))
}

#[test]
fn gallery1_against_reference() {
    let u = Ui::open(false);
    u.gallery(0, 1);
    let s = u.shot();
    let reference = Shot::load(&repo().join("crates/finyard-app/tests/golden/3-parts-light.png"));
    let (bad, total) = diff_region(&s, &reference, 0, 0, s.w, s.h);
    let all = bad as f64 * 100.0 / total as f64;
    println!("整张：{bad} / {total} 差得多，{all:.2}%（线 3%）");

    let rects: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(repo().join("crates/finyard-app/tests/golden/3-parts-rects.json")).unwrap()).unwrap();
    let g = |k: &str| -> [f64; 4] {
        let v = &rects["groups"][k];
        [0, 1, 2, 3].map(|i| v[i].as_f64().unwrap())
    };
    // 字：从「最大的数」那一行到「等宽」那一行
    let ty = rects["tyrows"].as_array().unwrap();
    let first = ty[0].as_array().unwrap();
    let last = ty[ty.len() - 1].as_array().unwrap();
    let f = |a: &serde_json::Value| a.as_f64().unwrap();
    let text = [f(&first[0]), f(&first[1]), f(&first[2]), f(&last[1]) + f(&last[3]) - f(&first[1])];
    let blocks = [
        ("按钮", g("按钮"), 6.0),
        ("开关", g("开关"), 4.5),
        ("输入框", g("输入框"), 3.5),
        ("动静条", g("动静条"), 5.0),
        ("状态记号", g("状态记号"), 6.0),
        ("列表行", g("列表行"), 5.0),
        ("字", text, 8.0),
        ("颜色", g("颜色"), 5.5),
        ("间距和圆角", g("间距圆角"), 1.0),
    ];
    let mut fails = vec![];
    for (name, r, line) in blocks {
        let px = |v: f64| (v * SCALE as f64).round() as usize;
        let (b, t) = diff_region(&s, &reference, px(r[0]), px(r[1]), px(r[0] + r[2]), px(r[1] + r[3]));
        let pct = b as f64 * 100.0 / t as f64;
        println!("{name}：{b} / {t}，{pct:.2}%（线 {line}%）");
        if pct > line {
            fails.push(format!("{name} {pct:.2}% 超过 {line}%"));
        }
    }
    assert!(all <= 3.0, "整张 {all:.2}% 超过 3%");
    assert!(fails.is_empty(), "{fails:?}");
}

// ---------------- 金样 ----------------

/// 「切成三块」：左边一块空分区；右边上下两块，右上放样张 2，右下空分区；选中的是右上。
/// 看几张纸摆在桌面上的样子用。
fn three_panes(u: &Ui) {
    u.gallery(0, 0);
    assert!(u.app(|a| a.split(0, true)));
    assert!(u.app(|a| a.split(1, false)));
    u.gallery(1, 2);
    u.app(|a| a.focus(1));
}

/// 样张 1、样张 2、切成三块，浅色深色，和 tests/golden/ 里的 6 张逐像素比，一个像素都不许差。
/// 同一台机器、同样的字体下画法是确定的。系统换了字体（或者有意改了样子）以后要重出：
///   FINYARD_GOLDEN_WRITE=1 cargo test -p finyard-app golden
/// 重出时另存一张拼图 corners.png：每种元件的四个角各放大 4 倍，给人对着参照图看圆角、卡片的头和身子；
/// 最后三行是没选中的纸的四个角、竖着的缝的两头、横着的缝的两头。
/// 重出的图要有人看过才算数。
#[test]
fn golden() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let write = std::env::var("FINYARD_GOLDEN_WRITE").is_ok_and(|v| v == "1");
    let mut corners = vec![];
    for dark in [false, true] {
        let u = Ui::open(dark);
        for scene in ["gallery1", "gallery2", "three"] {
            match scene {
                "gallery1" => u.gallery(0, 1),
                "gallery2" => u.gallery(0, 2),
                _ => three_panes(&u),
            }
            let s = u.shot();
            let name = format!("{scene}-{}.png", if dark { "dark" } else { "light" });
            if write {
                s.save(&dir.join(&name));
                println!("写了 {name}");
                if !dark {
                    let rects: Vec<Rect> = match scene {
                        "gallery1" => [
                            "按钮:普通:平时",
                            "按钮:普通:选中",
                            "按钮:回应:平时",
                            "开关:关",
                            "开关:开",
                            "输入框:有字",
                            "输入框:正在输入",
                            "列表行:选中",
                        ]
                        .iter()
                        .map(|l| u.rect_of(l))
                        .collect(),
                        "gallery2" => ["卡片:等你", "卡片:出了问题", "通知条:平常", "通知条:出了问题", "日志框", "真的:处理"]
                            .iter()
                            .map(|l| u.rect_of(l))
                            .collect(),
                        _ => {
                            // 没选中的纸（左边那块）、竖缝、横缝
                            let (panes, divs) = u.app(|a| a.arrange());
                            [panes[0].1, divs[0].rect, divs[1].rect]
                                .iter()
                                .map(|r| Rect {
                                    x: r.x,
                                    y: r.y,
                                    w: r.w,
                                    h: r.h,
                                })
                                .collect()
                        }
                    };
                    for r in rects {
                        corners.push((s.rgba.clone(), s.w, r));
                    }
                }
                continue;
            }
            let want = Shot::load(&dir.join(&name));
            assert_eq!((s.w, s.h), (want.w, want.h), "{name} 尺寸不一样");
            let differ = s
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(want.rgba.as_chunks::<4>().0.iter())
                .filter(|(a, b)| a[..3] != b[..3])
                .count();
            println!("{name}：{differ} 个像素不一样");
            assert_eq!(differ, 0, "{name} 和金样差 {differ} 个像素；有意改了样子或换了字体就重出，见注释");
        }
    }
    if write {
        save_corners(&dir.join("corners.png"), &corners);
    }
}

/// 每个元件四个角各取 14×14 逻辑像素（含外面 4 像素），放大 4 倍，一个元件一行。
fn save_corners(path: &std::path::Path, items: &[(Vec<u8>, usize, Rect)]) {
    const C: usize = 14 * 2; // 一个角，物理像素
    const K: usize = 4;
    let (cw, gap) = (C * K, 8);
    let w = 4 * cw + 3 * gap;
    let h = items.len() * (cw + gap);
    let mut out = vec![255u8; w * h * 4];
    for (row, (rgba, sw, r)) in items.iter().enumerate() {
        let corners = [
            (r.x - 4.0, r.y - 4.0),
            (r.x + r.w - 10.0, r.y - 4.0),
            (r.x - 4.0, r.y + r.h - 10.0),
            (r.x + r.w - 10.0, r.y + r.h - 10.0),
        ];
        for (ci, (cx, cy)) in corners.iter().enumerate() {
            let (sx, sy) = (((cx * SCALE).max(0.0)) as usize, ((cy * SCALE).max(0.0)) as usize);
            for oy in 0..cw {
                for ox in 0..cw {
                    let si = ((sy + oy / K) * sw + sx + ox / K) * 4;
                    let di = ((row * (cw + gap) + oy) * w + ci * (cw + gap) + ox) * 4;
                    if si + 4 <= rgba.len() {
                        out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
                    }
                }
            }
        }
    }
    Shot { rgba: out, w, h }.save(path);
}

// ---------------- 图标的形状 ----------------

/// 13 个图标和 resvg 画的同一个形状比墨迹的交并比：每个图标和自己的标准最像，且不低于 0.6。
#[test]
fn icon_shapes() {
    const SVG: [&str; 13] = [
        "splith", "splitv", "plug", "x", "info", "done", "run", "start", "idle", "ask", "hang", "err", "warn",
    ];
    let u = Ui::open(false);
    u.gallery(0, 2);
    let s = u.shot();
    let paper = theme_color(false, "sheet-focus");
    let ink = theme_color(false, "ink");
    let lum = |c: [u8; 3]| c.iter().map(|v| *v as f32).sum::<f32>();
    let ours: Vec<Vec<bool>> = (0..13)
        .map(|i| {
            let r = u.rect_of(&format!("图标:{i}"));
            assert_eq!((r.w, r.h), (16.0, 16.0));
            assert!((r.x * SCALE).fract() == 0.0 && (r.y * SCALE).fract() == 0.0, "图标 {i} 没落在整像素上：{r:?}");
            let (x0, y0) = p(r.x, r.y);
            (0..32 * 32)
                .map(|k| {
                    let c = s.px(x0 + k % 32, y0 + k / 32);
                    (lum(paper) - lum(c)) / (lum(paper) - lum(ink)) > 0.5
                })
                .collect()
        })
        .collect();
    let refs: Vec<Vec<bool>> = SVG
        .iter()
        .map(|n| {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/icons/{n}.svg"));
            let tree = resvg::usvg::Tree::from_data(&std::fs::read(&path).unwrap(), &Default::default()).unwrap();
            let mut pix = resvg::tiny_skia::Pixmap::new(32, 32).unwrap();
            resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(2.0, 2.0), &mut pix.as_mut());
            pix.data().as_chunks::<4>().0.iter().map(|p| p[3] > 127).collect()
        })
        .collect();
    let iou = |a: &[bool], b: &[bool]| {
        let i = a.iter().zip(b).filter(|(x, y)| **x && **y).count();
        let u = a.iter().zip(b).filter(|(x, y)| **x || **y).count();
        if u == 0 { 0.0 } else { i as f64 / u as f64 }
    };
    let mut fails = vec![];
    for (i, o) in ours.iter().enumerate() {
        let own = iou(o, &refs[i]);
        let (best_other, other) = (0..13)
            .filter(|j| *j != i)
            .map(|j| (iou(o, &refs[j]), SVG[j]))
            .fold((0.0, ""), |m, x| if x.0 > m.0 { x } else { m });
        println!("{:>6}：自己 {own:.3}，别的里最像 {best_other:.3}（{other}）", SVG[i]);
        if own < 0.6 || own <= best_other {
            for y in 0..32 {
                let a: String = (0..32).map(|x| if o[y * 32 + x] { '#' } else { '.' }).collect();
                let b: String = (0..32).map(|x| if refs[i][y * 32 + x] { '#' } else { '.' }).collect();
                println!("{a}  {b}");
            }
            fails.push(format!("{} 自己 {own:.3}，别的最像 {best_other:.3}", SVG[i]));
        }
    }
    assert!(fails.is_empty(), "{fails:?}");
}

// ---------------- 控件是真的 ----------------

fn events() -> Vec<String> {
    GALLERY_EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

/// 一块区域（逻辑矩形，往外多取 4 像素，含键盘选中的墨线）的像素。
fn region(s: &Shot, r: Rect) -> Vec<[u8; 3]> {
    let (x0, y0) = p(r.x - 4.0, r.y - 4.0);
    let (x1, y1) = p(r.x + r.w + 4.0, r.y + r.h + 4.0);
    (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).map(|(x, y)| s.px(x, y)).collect()
}

#[test]
fn controls_are_real() {
    let u = Ui::open(false);
    u.gallery(0, 2);
    events();
    let away = |u: &Ui| u.move_to(2.0, H - 2.0);
    for name in ["普通", "主要", "回应", "处理"] {
        let r = u.rect_of(&format!("真的:{name}"));
        away(&u);
        let rest = region(&u.shot(), r);
        u.move_to(r.cx(), r.cy());
        let hover = region(&u.shot(), r);
        assert_ne!(rest, hover, "{name}：鼠标移上去样子没变");
        u.press(r.cx(), r.cy());
        let pressed = region(&u.shot(), r);
        assert_ne!(hover, pressed, "{name}：按下去样子没变");
        u.release(r.cx(), r.cy());
        assert_eq!(events(), [name], "{name}：点一下回调不是恰好一次");
        away(&u);
        assert_eq!(region(&u.shot(), r), rest, "{name}：点过、移开以后没回到平时的样子（点一下不该抢键盘焦点）");
    }
    // 不能点的：点、Tab 都到不了它，回车 0 次
    let r = u.rect_of("真的:不能点");
    u.click(r.cx(), r.cy());
    u.key(slint::platform::Key::Return);
    assert!(events().is_empty(), "不能点的按钮有了回调");

    // Tab 依次到四个按钮：样子变（墨线），回车、空格各一次
    let first = u.rect_of("真的:普通");
    away(&u);
    let rest = region(&u.shot(), first);
    u.tab();
    let focused = region(&u.shot(), first);
    assert_ne!(rest, focused, "Tab 到第一个按钮样子没变");
    u.key(slint::platform::Key::Return);
    assert_eq!(events(), ["普通"], "回车不是恰好一次");
    u.key(" ");
    assert_eq!(events(), ["普通"], "空格不是恰好一次");
    for name in ["主要", "回应", "处理"] {
        u.tab();
        u.key(slint::platform::Key::Return);
        assert_eq!(events(), [name], "Tab 到{name}后回车");
    }
    // 再 Tab：跳过不能点的，到开关
    u.tab();
    let sw = u.rect_of("真的:开关");
    let sw_before = region(&u.shot(), sw);
    u.key(" ");
    assert_eq!(events(), ["开关:开"], "Tab 到开关后按空格");
    assert_ne!(region(&u.shot(), sw), sw_before, "开关按空格后样子没变");
    // 点开关
    u.click(sw.cx(), sw.cy());
    assert_eq!(events(), ["开关:关"], "点开关不是恰好一次");

    // 输入框：点进去打字，字立刻显示；回调每个字一次；调用方明确设 text 才换掉
    let tf = u.rect_of("真的:输入框");
    let before = region(&u.shot(), tf);
    u.click(tf.cx(), tf.cy());
    let typing = region(&u.shot(), tf);
    assert_ne!(before, typing, "点进输入框样子没变（正在输入）");
    u.typing("abc");
    assert_eq!(events(), ["输入框:a", "输入框:ab", "输入框:abc"], "打字的回调");
    assert_eq!(u.ui.get_field_text(), "abc", "打的字没留在本地");
    assert_ne!(region(&u.shot(), tf), typing, "打的字没显示");
    u.advance(Duration::from_secs(2));
    assert_eq!(u.ui.get_field_text(), "abc", "没人设 text，字却变了");
    u.ui.set_field_text("插件设的".into());
    u.pump();
    assert_eq!(u.find("真的:输入框").accessible_value().as_deref(), Some("插件设的"), "调用方设 text 后没换掉");
    assert!(events().is_empty(), "调用方设 text 不该发 edited");

    // 列表行：移上变底色，点一下回调一次；行里的开关单独算
    let row = u.rect_of("真的:列表行");
    away(&u);
    let rest = region(&u.shot(), row);
    u.move_to(row.x + 60.0, row.cy());
    assert_ne!(region(&u.shot(), row), rest, "列表行移上样子没变");
    u.click(row.x + 60.0, row.cy());
    assert_eq!(events(), ["列表行"], "点列表行不是恰好一次");
    u.click(row.x + row.w - 28.0, row.cy());
    assert_eq!(events(), ["列表行开关:开"], "点行里的开关，回调不对（不该连带算一次点行）");
}

// ---------------- 可点区域 ----------------

#[test]
fn click_targets_at_least_24() {
    let u = Ui::open(false);
    u.gallery(0, 2);
    let mut seen = vec![];
    let mut check = |what: String, r: Rect| {
        assert!(r.w >= 24.0 && r.h >= 24.0, "{what} 可点区域 {}×{}，要都不小于 24", r.w, r.h);
        seen.push(format!("{what} {}×{}", r.w, r.h));
    };
    for l in [
        "真的:普通",
        "真的:主要",
        "真的:回应",
        "真的:处理",
        "真的:不能点",
        "真的:开关",
        "真的:输入框",
        "真的:列表行",
    ] {
        check(l.into(), u.rect_of(l));
    }
    // 列表行里的开关
    for e in u.of_type("Switch") {
        check("开关".into(), Ui::rect(&e));
    }
    for l in ["左右切", "上下切", "换插件", "关"] {
        for e in u.all(l).into_iter().filter(|e| e.type_name().as_deref() == Some("TitleButton")) {
            check(format!("标题栏 {l}"), Ui::rect(&e));
        }
    }
    let closes: Vec<_> = u.all("关").into_iter().filter(|e| e.type_name().as_deref() == Some("TouchArea")).collect();
    assert_eq!(closes.len(), 2, "通知条的关闭应有 2 个");
    for e in closes {
        check("通知条的关闭".into(), Ui::rect(&e));
    }
    println!("{}", seen.join("\n"));
    assert!(seen.iter().filter(|s| s.starts_with("标题栏")).count() == 4);
}

// ---------------- ListView ----------------

/// 实际造出来的行（SmallRow 的实例），分左右两个列表。
fn made_rows(u: &Ui) -> (Vec<i32>, Vec<i32>) {
    // 列表的行在排版、画的时候才造，先画一帧。
    u.shot();
    let mut l = vec![];
    let mut r = vec![];
    for e in u.of_type("SmallRow") {
        let idx: i32 = e.accessible_value().unwrap().parse().unwrap();
        match e.accessible_label().as_deref() {
            Some("左:行") => l.push(idx),
            Some("右:行") => r.push(idx),
            x => panic!("不认识的行 {x:?}"),
        }
    }
    l.sort();
    r.sort();
    // 一行的实例在查询里会按它里面的元素数出现好几次（同一行同一个编号），去重。
    l.dedup();
    r.dedup();
    (l, r)
}

#[test]
fn list_view() {
    let u = Ui::open(false);
    u.gallery(0, 2);
    let lv = u.rect_of("列表:左");
    let rv = u.rect_of("列表:右");
    let row_h = 28.0;
    let visible = (lv.h / row_h).ceil() as usize;
    let limit = visible * 3;
    for n in [0, 1, 1000, 2000] {
        u.ui.set_rows_a(n);
        u.pump();
        let (l, _) = made_rows(&u);
        println!("{n} 行：造了 {} 行 {:?}…", l.len(), l.iter().take(3).collect::<Vec<_>>());
        assert!(l.len() <= limit, "{n} 行时造了 {} 行，超过看得见的 {visible} 行加上下各一屏", l.len());
        assert!(l.len() <= n as usize, "{n} 行时造了 {} 行：{l:?}", l.len());
        if n > 0 {
            assert_eq!(l[0], 0, "{n} 行：第一行没造");
            assert!(l.len() >= visible.min(n as usize), "{n} 行：看得见的行没造全");
        }
    }
    // 2000 行，滚到底：末尾那行造了，个数还在线以内
    for _ in 0..200 {
        u.scroll(lv.cx(), lv.cy(), -1000.0);
    }
    let (l, r) = made_rows(&u);
    println!("2000 行滚到底：左边造了 {} 行，最后一行 {:?}；右边 {:?}…", l.len(), l.last(), r.first());
    assert_eq!(l.last(), Some(&1999), "滚到底后最后一行没造出来");
    assert!(l.len() <= limit);
    // 两个列表各滚各的：右边还在开头
    assert_eq!(r.first(), Some(&0), "滚左边，右边也动了");
    // 右边滚一点，左边不动
    u.scroll(rv.cx(), rv.cy(), -300.0);
    let (l2, r2) = made_rows(&u);
    assert_eq!(l2.last(), Some(&1999), "滚右边，左边也动了");
    assert!(r2.first() > Some(&0), "右边没滚动");
    // 末尾不足一屏：3 行
    u.ui.set_rows_a(3);
    u.pump();
    let (l, _) = made_rows(&u);
    assert_eq!(l, [0, 1, 2], "换成 3 行后（原来滚在 2000 行的底下）造的行不对");
    // 第 0 行在列表顶上，看得见
    let rows: Vec<_> = u
        .of_type("SmallRow")
        .into_iter()
        .filter(|e| e.accessible_label().as_deref() == Some("左:行"))
        .collect();
    let top = rows.iter().map(|e| Ui::rect(e).y).fold(f32::MAX, f32::min);
    assert!((top - lv.y).abs() < 0.5, "换成短表后第一行不在顶上：{top} 对 {}", lv.y);
    // 换成长表再变短
    u.ui.set_rows_a(1000);
    u.pump();
    u.scroll(lv.cx(), lv.cy(), -5000.0);
    u.ui.set_rows_a(10);
    u.pump();
    let (l, _) = made_rows(&u);
    assert!(l.iter().all(|i| *i < 10) && l.contains(&9), "1000 行换成 10 行后造的行不对：{l:?}");
    u.ui.set_rows_a(0);
    u.pump();
    assert!(made_rows(&u).0.is_empty(), "0 行时还有行");
}

// ---------------- LogView ----------------

fn log_lines(u: &Ui) -> Vec<String> {
    let m = u.ui.get_log();
    (0..slint::Model::row_count(&m))
        .map(|i| slint::Model::row_data(&m, i).unwrap().text.to_string())
        .collect()
}

/// 日志里文字是这一行的 Label，最下面那一行的底是不是落在日志框里。
fn last_line_visible(u: &Ui, text: &str) -> bool {
    let lv = u.rect_of("日志框");
    u.shot();
    u.all(text).iter().map(Ui::rect).any(|r| r.y >= lv.y - 0.5 && r.y + r.h <= lv.y + lv.h + 0.5)
}

#[test]
fn log_view() {
    let u = Ui::open(false);
    u.gallery(0, 2);
    let model = Rc::new(slint::VecModel::<crate::LogLine>::default());
    u.ui.set_log(model.clone().into());
    let add = |i: usize| {
        model.push(crate::LogLine {
            time: format!("10:00:{:02}", i % 60).into(),
            text: format!("第 {i} 条").into(),
        });
        u.pump();
    };
    for i in 0..30 {
        add(i);
    }
    assert!(last_line_visible(&u, "第 29 条"), "加了 30 行后没跟到底");
    // 打字改不了内容
    let lv = u.rect_of("日志框");
    u.click(lv.cx(), lv.cy());
    u.typing("xyz");
    u.key(slint::platform::Key::Backspace);
    assert_eq!(log_lines(&u).len(), 30);
    assert!(u.all("xyz").is_empty(), "日志里打的字出现了");
    add(30);
    assert!(last_line_visible(&u, "第 30 条"), "追加一行后没跟到底");
    // 人往上滚以后再追加，不跟
    u.scroll(lv.cx(), lv.cy(), 200.0);
    assert!(!last_line_visible(&u, "第 30 条"), "往上滚了，最后一行还在");
    add(31);
    assert!(!last_line_visible(&u, "第 31 条"), "往上滚过以后追加，不该跟到底");
    // 滚回底下又跟
    u.scroll(lv.cx(), lv.cy(), -5000.0);
    add(32);
    assert!(last_line_visible(&u, "第 32 条"), "滚回底下以后追加，应该跟到底");
}

// ---------------- shot ----------------

/// `shot` 的写图：出的 PNG 和窗口当前画面逐像素一样；窗口尺寸是 0 时报错，不出空图。
/// 真窗口上（含被挡住时）能不能出图要开窗口才能确认，在 scripts/accept.sh 的 shot、shotcovered。
#[test]
fn shot_writes_png_and_refuses_zero_size() {
    let u = Ui::open(false);
    u.gallery(0, 1);
    let path = std::env::temp_dir().join(format!("fy-shot-{}-{:?}.png", std::process::id(), std::thread::current().id()));
    crate::png::shot(u.ui.window(), &path).unwrap();
    let got = Shot::load(&path);
    let want = u.shot();
    let _ = std::fs::remove_file(&path);
    assert_eq!((got.w, got.h), (2360, 1424));
    assert!(got.rgba == want.rgba, "shot 写出的图和窗口画面不一样");
    u.window.set_size(PhysicalSize::new(0, 0));
    let e = crate::png::shot(u.ui.window(), &path).unwrap_err();
    assert!(e.contains("尺寸"), "{e}");
    assert!(!path.exists(), "尺寸为 0 时还是写了文件");
}
