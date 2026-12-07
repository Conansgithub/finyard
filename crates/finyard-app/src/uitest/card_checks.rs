//! 任务 13 的离屏检查：分区里出问题时的卡片、确认框、通知条。做法同任务 12（`wire_checks.rs`）：
//! 离屏窗口加真的核心、真的插件进程（testkit），都标了 `ignore`，由 `scripts/wiring.sh` 一项一项跑。
//! 每一条都写成「承诺不成立时会失败」。每项收尾按标记查全系统进程列表。
use std::time::Instant;

use serde_json::json;
use slint::Model;
use slint::platform::{Key, WindowEvent};

use super::pixels;
use super::wire_checks::{RH, RW, Rig, note, ps_tagged, testui, ui_of};
use super::*;
use crate::wire;
use finyard_core::plugins::Action;

// ---------------- 小工具 ----------------

/// 窗口坐标里一块（逻辑像素）。
fn pane_rect(r: &Rig, pane: u64) -> Rect {
    let p = r.app(|a| a.arrange().0.into_iter().find(|p| p.0 == pane).unwrap().1);
    Rect {
        x: p.x,
        y: p.y,
        w: p.w,
        h: p.h,
    }
}

/// 分区的内容区：标题栏下面，左右下各缩 4（E1）。
pub(super) fn content_rect(r: &Rig, pane: u64) -> Rect {
    let p = pane_rect(r, pane);
    Rect {
        x: p.x + 4.0,
        y: p.y + 32.0,
        w: p.w - 8.0,
        h: p.h - 36.0,
    }
}

/// 一张图里一块的彩色像素（E9 的数法）。
pub(super) fn colors(s: &Shot, scale: f32, rc: Rect) -> pixels::Count {
    let (x0, y0) = ((rc.x * scale).max(0.0) as usize, (rc.y * scale).max(0.0) as usize);
    let x1 = (((rc.x + rc.w) * scale) as usize).min(s.w);
    let y1 = (((rc.y + rc.h) * scale) as usize).min(s.h);
    let mut rgba = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for y in y0..y1 {
        rgba.extend_from_slice(&s.rgba[(y * s.w + x0) * 4..(y * s.w + x1) * 4]);
    }
    pixels::count(&pixels::Image {
        rgba: &rgba,
        w: x1 - x0,
        h: y1 - y0,
    })
}

fn whole() -> Rect {
    Rect { x: 0.0, y: 0.0, w: RW, h: RH }
}

fn theme_rgb(r: &Rig, key: &str) -> [u8; 3] {
    let c = r.app(|a| a.theme.color(key)).unwrap();
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

/// 点插件界面里一个按钮（按 accessible-label 找）。
fn click_in(r: &Rig, pane: u64, label: &str) {
    let u = ui_of(r);
    let rc = Ui::rect(&u.in_inst(pane, label));
    u.click(rc.cx(), rc.cy());
}

/// 主程序画的、落在某个分区内容区里的元件（标题栏的不算）。
pub(super) fn host_elems(r: &Rig, pane: u64, label: &str) -> Vec<Rect> {
    let c = content_rect(r, pane);
    let mut v: Vec<Rect> = ui_of(r)
        .all(label)
        .iter()
        .map(Ui::rect)
        .filter(|e| e.cx() >= c.x && e.cx() < c.x + c.w && e.cy() >= c.y && e.cy() < c.y + c.h)
        .collect();
    // 一个元件按名字会查出好几个元素（按钮和它里面的字）：中心落在已留下的那个里面的算同一个
    v.sort_by(|a, b| (b.w * b.h).total_cmp(&(a.w * a.h)));
    let mut out: Vec<Rect> = vec![];
    for e in v {
        if !out.iter().any(|o| e.cx() >= o.x && e.cx() < o.x + o.w && e.cy() >= o.y && e.cy() < o.y + o.h) {
            out.push(e);
        }
    }
    out
}

fn cf(r: &Rig, pane: u64) -> crate::ConfirmData {
    ui_of(r).chrome(pane).cf
}

/// 确认框现在选中的是第几个按钮：看哪个按钮的 accessible-value 是「选中」。
fn selected(r: &Rig, pane: u64) -> Option<usize> {
    let c = cf(r, pane);
    let u = ui_of(r);
    let pr = content_rect(r, pane);
    c.buttons.iter().position(|b| {
        u.all(&format!("确认框:{b}")).iter().any(|e| {
            let rc = Ui::rect(e);
            rc.cx() >= pr.x && rc.cx() < pr.x + pr.w && e.accessible_value().is_some_and(|v| v == "选中")
        })
    })
}

fn last(r: &Rig, pane: u64) -> String {
    r.get(pane, "last").as_str().unwrap_or("").to_string()
}

fn asked(r: &Rig, pane: u64) -> u64 {
    r.get(pane, "asked").as_u64().unwrap_or(0)
}

/// 弹一个确认框：点插件界面里的按钮，等它开出来。返回插件给的 req。
fn ask(r: &mut Rig, pane: u64, button: &str) -> u64 {
    let before = asked(r, pane);
    r.resume();
    click_in(r, pane, button);
    r.until(&format!("分区 {pane} 开出确认框（{button}）"), 3000, |r| {
        cf(r, pane).open && asked(r, pane) != before
    });
    asked(r, pane)
}

fn answers() -> Vec<wire::Answer> {
    wire::ANSWERS.with(|a| a.borrow().clone())
}

/// 显示着的通知条：(key, 来源, 正文)，从上到下。
pub(super) fn shown_notes(r: &Rig) -> Vec<(i32, String, String)> {
    r.app(|a| {
        a.notes
            .list
            .iter()
            .take(crate::notice::SHOWN)
            .map(|n| (n.key, n.from.clone(), n.text.clone()))
            .collect()
    })
}

fn all_notes(r: &Rig) -> Vec<String> {
    r.app(|a| a.notes.list.iter().map(|n| n.text.clone()).collect())
}

/// 通知条的位置（按正文找）。
pub(super) fn note_rect(r: &Rig, text: &str) -> Option<Rect> {
    ui_of(r).all(&format!("通知条:{text}")).first().map(Ui::rect)
}

/// 点通知条的关闭按钮：右上角 24×24（元件库 Notice 的排法）。
pub(super) fn close_note(r: &mut Rig, text: &str) {
    let n = note_rect(r, text).unwrap_or_else(|| panic!("没有通知条「{text}」"));
    ui_of(r).click(n.x + n.w - 33.0 + 12.0, n.y + 9.0 + 12.0);
    r.spin(50);
}

fn shift_tab(u: &Ui) {
    u.window.dispatch_event(WindowEvent::KeyPressed { text: Key::Shift.into() });
    u.key(Key::Tab);
    u.window.dispatch_event(WindowEvent::KeyReleased { text: Key::Shift.into() });
    u.pump();
}

/// asker 在分区 0，form 在分区 1（左右各一块）。
fn asker_and_form(name: &str) -> (Rig, u64) {
    let mut r = Rig::new(name);
    r.install("asker", "test.asker", &["asker"], "asker.slint");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.asker", "title");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    r.spin(200);
    (r, p1)
}

fn asker_only(name: &str) -> Rig {
    let mut r = Rig::new(name);
    r.install("asker", "test.asker", &["asker"], "asker.slint");
    r.open();
    r.bring_up(0, "test.asker", "title");
    r.spin(200);
    r
}

/// 卡片的头、身子留白那几条带：头是 `alert`（或 `call`），身子是 `card`，一个像素都不许是别的。
/// 下面的插件界面要是透上来，这几条带里就会有别的颜色。返回量了几个像素。
fn card_is_solid(s: &Shot, rc: Rect, head_key: [u8; 3], card: [u8; 3]) -> usize {
    let (x, y, w, h) = (rc.x.ceil() as usize, rc.y.ceil() as usize, rc.w.floor() as usize, rc.h.floor() as usize);
    let mut n = 0;
    let mut check = |xs: std::ops::Range<usize>, ys: std::ops::Range<usize>, want: [u8; 3], what: &str| {
        for yy in ys {
            for xx in xs.clone() {
                let p = s.px(xx, yy);
                assert_eq!(p, want, "卡片{what}在 ({xx},{yy}) 是 {p:?}，不是 {want:?}：下面的东西透上来了");
                n += 1;
            }
        }
    };
    // 头：28 高，图标和字在中间，量上下各 3 行，避开圆角
    check(x + 10..x + w - 10, y + 1..y + 4, head_key, "的头");
    check(x + 10..x + w - 10, y + 24..y + 27, head_key, "的头");
    // 身子：左右边 1 像素是头的颜色，往里 13 是留白；头下面到内容上沿留白 12
    check(x + 2..x + w - 2, y + 29..y + 39, card, "的身子");
    check(x + 2..x + 12, y + 29..y + h - 12, card, "的身子");
    check(x + w - 12..x + w - 2, y + 29..y + h - 12, card, "的身子");
    check(x + 10..x + w - 10, y + h - 12..y + h - 5, card, "的身子");
    n
}

// ---------------- 检查 ----------------

/// 没响应的卡片：遮罩正中一张不透明的卡片（头 alert、身子 card），点「重启」起新一代；SIGCONT 卡片和遮罩撤掉、字还在。
#[test]
#[ignore]
fn c_hang_card() {
    let mut r = Rig::new("hangcard");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.form", "title");
    r.spin(200);
    ui_of(&r).type_into(0, "还在");
    let g = r.generation("test.form");
    r.resume();
    r.signal("test.form", "-STOP");
    r.until("盖上没响应", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    r.spin(100);
    let cards = host_elems(&r, 0, "没响应卡片");
    assert_eq!(cards.len(), 1, "没响应时分区里没有卡片");
    let card = cards[0];
    let c = content_rect(&r, 0);
    // 正中：左右、上下的空当差不过 1 像素
    let (dl, dr) = (card.x - c.x, c.x + c.w - card.x - card.w);
    let (dt, db) = (card.y - c.y, c.y + c.h - card.y - card.h);
    assert!(
        (dl - dr).abs() <= 1.0 && (dt - db).abs() <= 1.0,
        "卡片不在正中：左 {dl} 右 {dr} 上 {dt} 下 {db}"
    );
    let s = r.ui().shot();
    let n = card_is_solid(&s, card, theme_rgb(&r, "alert"), theme_rgb(&r, "card"));
    // 反过来证明下面确实有东西：卡片上方的遮罩里能看到插件界面（颜色不止一种）
    let mut seen = std::collections::BTreeSet::new();
    for yy in c.y as usize + 2..card.y as usize - 2 {
        for xx in c.x as usize + 2..(c.x + c.w) as usize - 2 {
            seen.insert(s.px(xx, yy));
        }
    }
    assert!(
        seen.len() > 3,
        "卡片上方的遮罩里只有 {} 种颜色：下面没有插件界面，这条检查量不出透没透",
        seen.len()
    );
    let k = colors(&s, 1.0, c);
    assert!(k.red > 0 && k.green == 0 && k.third == 0, "没响应的卡片彩色不对：{k:?}");
    let restart = host_elems(&r, 0, "重启");
    note(&format!(
        "RESULT 没响应：卡片 {:.0}×{:.0} 在内容区正中；头和身子留白的 {n} 个像素全是 alert / card；卡片上方遮罩里 {} 种颜色（插件界面透在遮罩下）；彩色只有朱红 {}；「重启」{} 个",
        card.w,
        card.h,
        seen.len(),
        k.red,
        restart.len()
    ));
    assert_eq!(restart.len(), 1, "卡片上没有「重启」");
    r.resume();
    r.signal("test.form", "-CONT");
    r.until("遮罩撤掉", 3000, |r| r.app(|a| a.pane_ui(0)) == 1);
    r.spin(100);
    assert!(host_elems(&r, 0, "没响应卡片").is_empty(), "SIGCONT 后卡片还在");
    assert_eq!(ui_of(&r).field(0), "还在", "SIGCONT 后输入框的字没了");
    assert_eq!(r.generation("test.form"), g);
    note("RESULT SIGCONT：卡片和遮罩撤掉，字还在，同一代");
    r.resume();
    r.signal("test.form", "-STOP");
    r.until("又盖上没响应", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    r.spin(100);
    let b = host_elems(&r, 0, "重启")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.resume();
    let ms = r.until("点重启后新一代在跑", 8000, |r| {
        r.generation("test.form") > g && r.state("test.form") == "running"
    });
    note(&format!("RESULT 点卡片上的「重启」：{:.1} ms 后新一代在跑", ms.as_secs_f64() * 1e3));
    r.check_gap();
    r.finish();
}

/// 有 7 条错误的界面文件。
const BAD7: &str = "import { Theme } from \"@finyard\";\nexport global Bridge { in property <int> n; }\nexport component Main inherits FocusScope {\n    Rectangle { background: nope1; }\n    Rectangle { background: nope2; }\n    Rectangle { background: nope3; }\n    Rectangle { background: nope4; }\n    Rectangle { background: nope5; }\n    Rectangle { background: nope6; }\n    Rectangle { background: nope7; }\n}\n";

/// 出问题的卡片：出错、界面文件有错、清单有错、重名、不在了，各造一个。原因对，按钮对、点了管用。界面文件有错恰好显示前 5 条。
#[test]
#[ignore]
fn c_problem_cards() {
    let mut r = Rig::new("problem");
    r.install("flood", "test.flood", &["flood"], "form.slint");
    r.install("bad", "test.bad", &["form"], "form.slint");
    std::fs::write(r.home.join("plugins/bad/ui/main.slint"), BAD7).unwrap();
    r.install("mf", "test.mf", &["asker"], "asker.slint");
    r.install("dupa", "test.dup", &["asker"], "asker.slint");
    r.install("dupb", "test.dup", &["asker"], "asker.slint");
    r.install("gone", "test.gone", &["asker"], "asker.slint");
    r.open();
    let p1 = r.split(0, true);
    let p2 = r.split(0, false);
    let p3 = r.split(p1, false);
    let p4 = r.split(p2, true);
    // 清单有错、不在了：先在跑，再把清单写坏、把文件夹删掉
    r.bring_up(p2, "test.mf", "title");
    r.bring_up(p4, "test.gone", "title");
    let mf = r.home.join("plugins/mf/plugin.toml");
    let t = std::fs::read_to_string(&mf).unwrap().replace("protocol = 1", "protocol = 2");
    std::fs::write(&mf, t).unwrap();
    std::fs::remove_dir_all(r.home.join("plugins/gone")).unwrap();
    r.pick(p3, "test.dup");
    r.act(Action::Enable, "test.bad");
    r.pick(p1, "test.bad");
    r.act(Action::Enable, "test.flood");
    r.pick(0, "test.flood");
    r.until("五种都到了", 25000, |r| {
        r.state("test.flood") == "error"
            && r.app(|a| a.pane_ui(p1)) == 2
            && r.state("test.mf") == "manifest_error"
            && r.state("test.dup") == "duplicate"
            && r.state("test.gone") == "gone"
    });
    r.spin(200);
    let s = r.ui().shot();
    // 每一种：(分区, 头, 原因里该有的, 处理按钮)
    let cases = [
        (0, "出错", "发得太多", Some("重启")),
        (p1, "界面文件有错", "nope1", Some("重新加载")),
        (p2, "清单有错", "protocol", None),
        (p3, "重名", "重名", None),
        (p4, "不在了", "不在了", None),
    ];
    for (pane, head, why, act) in cases {
        let c = ui_of(&r).chrome(pane);
        assert!(c.bad, "分区 {pane}（{head}）没标成出了问题");
        assert_eq!(c.head, head, "分区 {pane} 的头");
        assert!(c.note.contains(why), "分区 {pane}（{head}）的原因「{}」里没有「{why}」", c.note);
        assert_eq!(host_elems(&r, pane, "分区卡片").len(), 1, "分区 {pane}（{head}）没有卡片");
        for b in ["重启", "重新加载"] {
            let n = host_elems(&r, pane, b).len();
            assert_eq!(n, usize::from(act == Some(b)), "分区 {pane}（{head}）的「{b}」有 {n} 个");
        }
        assert_eq!(host_elems(&r, pane, "换插件").len(), 1, "分区 {pane}（{head}）卡片上没有「换插件」");
        let k = colors(&s, 1.0, content_rect(&r, pane));
        assert!(k.red > 0 && k.green == 0 && k.third == 0, "分区 {pane}（{head}）彩色不对：{k:?}");
        note(&format!(
            "RESULT {head}：卡片在，原因「{}」，处理按钮 {:?}，有「换插件」；内容区彩色只有朱红 {}",
            c.note.lines().next().unwrap_or(""),
            act,
            k.red
        ));
    }
    // 界面文件有错：恰好前 5 条
    let total = r.app(|a| a.core.as_ref().unwrap().uis["test.bad"].errors.len());
    let shown = ui_of(&r).chrome(p1).note.lines().count();
    note(&format!("RESULT 界面文件有错：共 {total} 条，卡片上 {shown} 条"));
    assert!(total >= 6, "造的界面文件只有 {total} 条错误，量不出「前 5 条」");
    assert_eq!(shown, 5);
    let first5 = r.app(|a| a.core.as_ref().unwrap().uis["test.bad"].errors[..5].join("\n"));
    assert_eq!(ui_of(&r).chrome(p1).note.as_str(), first5, "卡片上的不是前 5 条");
    // 按钮管用：出错点「重启」起了新一代；界面文件改好点「重新加载」在跑；「换插件」进了选插件
    let g = r.generation("test.flood");
    let b = host_elems(&r, 0, "重启")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.until("flood 点重启后起了新一代", 5000, |r| {
        r.generation("test.flood") > g || r.state("test.flood") != "error"
    });
    std::fs::copy(testui("form.slint"), r.home.join("plugins/bad/ui/main.slint")).unwrap();
    let b = host_elems(&r, p1, "重新加载")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.until("改好后点重新加载：在跑、界面出来", 5000, |r| {
        r.state("test.bad") == "running" && r.app(|a| a.pane_ui(p1)) == 1
    });
    let b = host_elems(&r, p3, "换插件")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.until("点换插件进了选插件", 2000, |r| ui_of(r).chrome(p3).picking);
    note("RESULT 点了管用：出错的「重启」起了新一代；界面文件改好后「重新加载」到在跑；「换插件」进了选插件");
    r.check_gap();
    r.finish();
}

/// 不是问题的状态没有彩色：已停、还没启用、启动中、太窄、空分区、选插件，这些分区范围内彩色像素 0 个。
/// 还没启用的那一块只数内容区：标题栏的状态记号照 E3 是「等你」（松绿），见报告。
#[test]
#[ignore]
fn c_plain_no_color() {
    let mut r = Rig::new("plain");
    r.install("form", "test.form", &["form"], "form.slint");
    r.install("disc", "test.disc", &["asker"], "asker.slint");
    r.install("mute", "test.mute", &["mute"], "ticker.slint");
    r.install_min("wide", "test.wide", &["ticker"], "ticker.slint", (700, 120));
    r.open();
    let p1 = r.split(0, true);
    let p2 = r.split(0, false);
    let p3 = r.split(p1, false);
    let p4 = r.split(p2, true);
    let p5 = r.split(p3, true);
    r.bring_up(0, "test.form", "title");
    r.act(Action::Disable, "test.form");
    r.until("form 已停", 5000, |r| r.app(|a| a.pane_ui(0)) == 6);
    r.pick(p1, "test.disc");
    r.act(Action::Enable, "test.wide");
    r.pick(p3, "test.wide");
    r.until("太窄", 5000, |r| r.app(|a| a.pane_ui(p3)) == 3);
    r.app(|a| a.act(p5, "pick"));
    // 启动中：mute 不握手，1.5 秒里一直是启动中。最后做
    r.act(Action::Enable, "test.mute");
    r.pick(p2, "test.mute");
    r.until("启动中", 3000, |r| r.app(|a| a.pane_ui(p2)) == 4);
    let s = r.ui().shot();
    assert_eq!(r.app(|a| a.pane_ui(p2)), 4, "存图时已经不是启动中了");
    let cases = [
        (0, "已停", 6),
        (p1, "还没启用", 9),
        (p2, "启动中", 4),
        (p3, "太窄", 3),
        (p4, "空分区", 0),
        (p5, "选插件", 0),
    ];
    for (pane, what, code) in cases {
        assert_eq!(r.app(|a| a.pane_ui(pane)), code, "分区 {pane} 不是{what}");
        assert!(!ui_of(&r).chrome(pane).bad, "{what}被标成了出了问题");
        let rc = if pane == p1 { content_rect(&r, pane) } else { pane_rect(&r, pane) };
        let k = colors(&s, 1.0, rc);
        let extra = if pane == p1 {
            format!(
                "（只数内容区；标题栏彩色 {}，是「等你」记号）",
                colors(&s, 1.0, pane_rect(&r, pane)).colored - k.colored
            )
        } else {
            String::new()
        };
        note(&format!("RESULT {what}：彩色像素 {}{extra}", k.colored));
        assert_eq!(k.colored, 0, "{what}的分区里有彩色：{k:?}");
    }
    assert!(ui_of(&r).chrome(p5).picking);
    r.check_gap();
    r.finish();
}

/// 确认框画在插件上面：遮罩和卡片在插件界面上面；点被盖住的插件按钮插件收不到；标题栏的按钮照常能点。
/// 彩色：默认的只有松绿，带危险按钮的两种都有。
#[test]
#[ignore]
fn c_confirm_mouse() {
    let (mut r, p1) = asker_and_form("cfmouse");
    let covered = Ui::rect(&ui_of(&r).in_inst(0, "点我"));
    ask(&mut r, 0, "问一下");
    r.spin(100);
    let card = host_elems(&r, 0, "确认框");
    assert_eq!(card.len(), 1, "分区里没有确认框的卡片");
    let s = r.ui().shot();
    let card = card[0];
    assert_eq!(s.px(card.x as usize + 12, card.y as usize + 2), theme_rgb(&r, "call"), "确认框的头不是松绿");
    let k = colors(&s, 1.0, whole());
    note(&format!(
        "RESULT 默认的确认框：整窗彩色 {}，松绿 {}，朱红 {}，第三种 {}",
        k.colored, k.green, k.red, k.third
    ));
    assert!(k.green > 0 && k.red == 0 && k.third == 0, "默认的确认框彩色不对：{k:?}");
    // 遮罩在插件上面：被盖住的「点我」在遮罩下面，点它插件收不到
    r.resume();
    ui_of(&r).click(covered.cx(), covered.cy());
    r.spin(400);
    assert_eq!(r.get(0, "got"), json!(""), "隔着遮罩点到了插件的按钮");
    note("RESULT 隔着遮罩点插件的「点我」：插件收到 0 次");
    // 另一个分区照常能点
    click_in(&r, p1, "点我");
    r.until("另一个分区的按钮能点", 2000, |r| r.get(p1, "got") != json!(""));
    // 标题栏照常能点：左右切
    let n0 = r.app(|a| a.tree.leaves().len());
    let pr = pane_rect(&r, 0);
    let tb = ui_of(&r)
        .all("左右切")
        .iter()
        .map(Ui::rect)
        .find(|e| e.cx() >= pr.x && e.cx() < pr.x + pr.w && e.cy() < pr.y + 32.0)
        .expect("标题栏没有左右切");
    ui_of(&r).click(tb.cx(), tb.cy());
    r.until("标题栏的左右切点得动", 2000, |r| r.app(|a| a.tree.leaves().len()) == n0 + 1);
    assert!(cf(&r, 0).open, "点了标题栏，确认框没了");
    note("RESULT 确认框开着时：另一个分区的按钮能点，这一块标题栏的「左右切」点得动，确认框还在");
    // 带危险按钮的：两种彩色
    ui_of(&r).key(Key::Return);
    r.until("答了", 2000, |r| !cf(r, 0).open);
    ask(&mut r, 0, "危险");
    r.spin(100);
    let k = colors(&r.ui().shot(), 1.0, whole());
    note(&format!("RESULT 带危险按钮的确认框：松绿 {}，朱红 {}，第三种 {}", k.green, k.red, k.third));
    assert!(k.green > 0 && k.red > 0 && k.third == 0, "带危险按钮的确认框彩色不对：{k:?}");
    r.check_gap();
    r.finish();
}

/// 确认框的键盘：默认选第一个不是 danger 的；Tab、Shift-Tab 只在按钮之间转；回车答当前的；
/// Esc 给了 cancel 时答它、没给时没反应；这期间打字被盖住的输入框收不到。
#[test]
#[ignore]
fn c_confirm_keys() {
    let mut r = asker_only("cfkeys");
    ui_of(&r).type_into(0, "ab");
    r.until("asker 收到 ab", 2000, |r| r.get(0, "echo").as_str().is_some_and(|s| s.ends_with(":ab")));
    let echo = r.get(0, "echo");
    let req = ask(&mut r, 0, "问一下");
    assert_eq!(selected(&r, 0), Some(0), "默认没选中第一个");
    let u = ui_of(&r);
    let mut seq = vec![];
    for step in ["Tab", "Tab", "Backtab", "Shift-Tab", "Tab"] {
        match step {
            "Tab" => u.key(Key::Tab),
            "Backtab" => u.key(Key::Backtab),
            _ => shift_tab(u),
        }
        seq.push(selected(&r, 0).unwrap_or(99));
    }
    note(&format!("RESULT 两个按钮：Tab、Tab、Backtab、Shift-Tab、Tab 以后选中依次是 {seq:?}"));
    assert_eq!(seq, vec![1, 0, 1, 0, 1], "Tab 没有只在两个按钮之间转");
    ui_of(&r).typing("zz");
    r.spin(300);
    assert_eq!(ui_of(&r).field(0), "ab", "确认框开着时打的字进了插件的输入框");
    assert_eq!(r.get(0, "echo"), echo, "确认框开着时插件收到了打字");
    ui_of(&r).key(Key::Return);
    r.until("回车答了", 2000, |r| last(r, 0) == format!("{req} a=1"));
    note(&format!("RESULT 回车答的是当前的第 1 个（req {req}）；期间打的 zz 插件和输入框都没收到"));
    // 有危险按钮：默认选第一个不是 danger 的；Esc 答 cancel
    let req = ask(&mut r, 0, "危险");
    assert_eq!(selected(&r, 0), Some(1), "danger 是第 0 个，默认该选第 1 个");
    ui_of(&r).key(Key::Escape);
    r.until("Esc 答了 cancel", 2000, |r| last(r, 0) == format!("{req} a=1"));
    note("RESULT 危险按钮是第 0 个：默认选中第 1 个；Esc 答 cancel（第 1 个）");
    // 没给 cancel：Esc 没反应
    let req = ask(&mut r, 0, "无取消");
    ui_of(&r).key(Key::Escape);
    r.spin(400);
    assert!(cf(&r, 0).open, "没给 cancel，Esc 却把框关了");
    assert_ne!(last(&r, 0), format!("{req} a=0"));
    ui_of(&r).key(Key::Return);
    r.until("回车答了", 2000, |r| last(r, 0) == format!("{req} a=0"));
    note("RESULT 没给 cancel：Esc 后 400 ms 框还在、没回答；回车答第 0 个");
    r.check_gap();
    r.finish();
}

/// 任务 18（审查 4-6，E5）：只有一个按钮、又是危险的确认框，什么都不圈，回车不答；Tab 到它再回车才答。
/// `cancel` 指向危险按钮时 Esc 不答。
#[test]
#[ignore]
fn c_confirm_danger_only() {
    let mut r = asker_only("cfdanger");
    let req = ask_kind(&mut r, 0, "dangeronly");
    r.until("框开出来", 2000, |r| cf(r, 0).open);
    assert_eq!(cf(&r, 0).default, -1, "没有不危险的按钮，却有默认的");
    assert_eq!(selected(&r, 0), None, "只有一个危险按钮，它却被圈着");
    ui_of(&r).key(Key::Return);
    r.spin(400);
    let after_enter = last(&r, 0);
    assert!(cf(&r, 0).open, "回车把框关了");
    assert_ne!(after_enter, format!("{req} a=0"), "回车答了危险按钮");
    ui_of(&r).key(Key::Tab);
    r.spin(100);
    assert_eq!(selected(&r, 0), Some(0), "Tab 以后没圈上它");
    ui_of(&r).key(Key::Return);
    r.until("Tab 到它再回车，答了", 2000, |r| last(r, 0) == format!("{req} a=0"));
    note(&format!(
        "RESULT 只有一个危险按钮：打开时没圈任何按钮，回车后 400 ms 框还在、插件收到的最后一个回答是「{after_enter}」；Tab 以后圈上它，回车答了 a=0"
    ));
    let req = ask_kind(&mut r, 0, "dangercancel");
    r.until("框开出来", 2000, |r| cf(r, 0).open);
    assert_eq!(cf(&r, 0).cancel, -1, "cancel 指向危险按钮，却还当 Esc 用");
    ui_of(&r).key(Key::Escape);
    r.spin(400);
    assert!(cf(&r, 0).open, "Esc 把框关了");
    assert_ne!(last(&r, 0), format!("{req} a=0"), "Esc 答了危险按钮");
    assert_eq!(selected(&r, 0), Some(1), "默认该圈第一个不危险的（第 1 个）");
    ui_of(&r).key(Key::Return);
    r.until("回车答了圈着的「保留」", 2000, |r| last(r, 0) == format!("{req} a=1"));
    note("RESULT cancel 指向危险按钮：Esc 后 400 ms 框还在、没回答；默认圈着第 1 个，回车答了 a=1");
    r.check_gap();
    r.finish();
}

/// 点分区内容区里的一个按钮（按它的字找）。
fn click_pane_button(r: &mut Rig, pane: u64, text: &str) {
    let b = *host_elems(r, pane, text).first().unwrap_or_else(|| panic!("分区 {pane} 里没有「{text}」"));
    r.resume();
    ui_of(r).click(b.cx(), b.cy());
}

/// 任务 18（审查 5-2、5-1，E10）：分区上「还没启用」那张说明上的「启用」和插件管理走同一条路。
/// 你放进来的插件第一次启用：先弹确认框，点取消不启用，答「启用」才启用；框开着时文件夹换成另一个同 id 的，答「启用」也不启用，有通知条。
/// 内置的（停用以后）不弹，直接启用。
#[test]
#[ignore]
fn c_pane_enable() {
    let mut r = Rig::new("cpaneen");
    r.builtin = true;
    r.install("kit", "test.kit", &["form"], "form.slint");
    r.open();
    let p1 = r.split(0, true);
    r.pick(0, "test.kit");
    r.until("分区写还没启用", 5000, |r| r.app(|a| a.pane_ui(0)) == 9);
    // 取消
    click_pane_button(&mut r, 0, "启用");
    r.until("分区上点启用开出确认框", 3000, |r| cf(r, 0).open);
    let c = cf(&r, 0);
    note(&format!(
        "RESULT 分区上点「启用」：确认框来自「{}」，标题「{}」，正文「{}」",
        c.from,
        c.title,
        c.text.replace('\n', " / ")
    ));
    assert_eq!(c.title.as_str(), "启用「kit」？");
    assert!(
        c.text.contains("它是一个独立的程序") && c.text.contains("作者：没写"),
        "正文不是插件管理那一份：{}",
        c.text
    );
    assert_eq!((c.danger, c.cancel, c.default), (-1, 1, 0));
    click_pane_button(&mut r, 0, "确认框:取消");
    r.until("确认框关了", 2000, |r| !cf(r, 0).open);
    r.spin(1500);
    let procs = ps_tagged(&r.tag).iter().filter(|(_, c)| c.contains("/plugins/kit/")).count();
    assert_eq!((r.state("test.kit"), procs), ("discovered".to_string(), 0), "点取消以后启用了");
    note("RESULT 点取消：还是已发现，没有进程");
    // 框开着时换成另一个同 id 的文件夹（作者、路径不同）
    click_pane_button(&mut r, 0, "启用");
    r.until("又开出确认框", 3000, |r| cf(r, 0).open);
    let old = r.home.join("plugins/kit");
    let new = r.home.join("plugins/kit2");
    std::fs::rename(&old, &new).unwrap();
    let t = std::fs::read_to_string(new.join("plugin.toml")).unwrap();
    std::fs::write(new.join("plugin.toml"), t.replace("name = \"kit\"", "name = \"kit\"\nauthor = \"别人\"")).unwrap();
    r.until("核心认出换成了 kit2", 5000, |r| r.rec("test.kit")["dir"] == "kit2");
    assert!(cf(&r, 0).open, "换了文件夹，框没了");
    ui_of(&r).key(Key::Return);
    r.until("通知条说变了", 5000, |r| {
        shown_notes(r).iter().any(|(_, _, t)| t.contains("插件在确认期间变了"))
    });
    r.spin(1500);
    let procs = ps_tagged(&r.tag).iter().filter(|(_, c)| c.contains("/plugins/kit")).count();
    note(&format!(
        "RESULT 框开着时换了文件夹，答「启用」：状态 {}，进程 {procs} 个，通知条 {:?}",
        r.state("test.kit"),
        shown_notes(&r).iter().map(|n| n.2.clone()).collect::<Vec<_>>()
    ));
    assert_eq!((r.state("test.kit"), procs), ("discovered".to_string(), 0), "换过的那一份被启用了");
    // 不换：答「启用」才启用
    click_pane_button(&mut r, 0, "启用");
    r.until("再开出确认框", 3000, |r| cf(r, 0).open);
    assert!(cf(&r, 0).text.contains("作者：别人"), "框上不是现在这一份");
    ui_of(&r).key(Key::Return);
    r.until("答启用以后在跑、分区里是它的界面", 8000, |r| {
        r.state("test.kit") == "running" && r.app(|a| a.pane_ui(0)) == 1
    });
    note("RESULT 不换：答「启用」以后到在跑，分区里是它的界面");
    // 内置的：停用以后从分区上点「启用」，不弹，直接启用
    r.act(Action::Disable, "finyard.example");
    r.pick(p1, "finyard.example");
    r.until("示例插件已停", 5000, |r| r.app(|a| a.pane_ui(p1)) == 6);
    click_pane_button(&mut r, p1, "启用");
    r.spin(300);
    assert!(!cf(&r, p1).open, "内置的弹了确认框");
    r.until("内置的直接启用了", 8000, |r| r.state("finyard.example") == "running");
    note("RESULT 内置的停用以后从分区上点「启用」：没弹确认框，直接到在跑");
    r.check_gap();
    r.finish();
}

/// 别的分区照常：确认框开着时另一个分区的输入框能点、能打字；再点回遮罩焦点回到确认框，回车有效。
#[test]
#[ignore]
fn c_confirm_other_pane() {
    let (mut r, p1) = asker_and_form("cfother");
    let req = ask(&mut r, 0, "问一下");
    ui_of(&r).type_into(p1, "别处");
    r.until("另一个分区收到打字", 2000, |r| {
        r.get(p1, "echo").as_str().is_some_and(|s| s.ends_with(":别处"))
    });
    assert_eq!(ui_of(&r).field(p1), "别处");
    assert!(cf(&r, 0).open);
    // 焦点在别的分区时回车不答确认框
    ui_of(&r).key(Key::Return);
    r.spin(300);
    assert!(cf(&r, 0).open && last(&r, 0).is_empty(), "焦点在别的分区，回车却答了确认框");
    note("RESULT 确认框开着：另一个分区的输入框能点、能打字（插件收到「别处」）；焦点在那里时回车不答确认框");
    // 点回遮罩（卡片外面的空处）
    let c = content_rect(&r, 0);
    ui_of(&r).click(c.x + 10.0, c.y + 10.0);
    ui_of(&r).key(Key::Return);
    r.until("点回遮罩后回车答了", 2000, |r| last(r, 0) == format!("{req} a=0"));
    note("RESULT 点回遮罩：焦点回到确认框，回车答了第 0 个");
    r.check_gap();
    r.finish();
}

/// 焦点还回去：确认框关掉后，接着打字进了插件的输入框；焦点已经在别的分区时不抢回来。
#[test]
#[ignore]
fn c_confirm_focus() {
    let (mut r, p1) = asker_and_form("cffocus");
    ui_of(&r).type_into(0, "x");
    let req = ask(&mut r, 0, "问一下");
    let restores = wire::RESTORES.get();
    ui_of(&r).key(Key::Return);
    r.until("答了", 2000, |r| last(r, 0) == format!("{req} a=0"));
    r.spin(100);
    ui_of(&r).typing("yz");
    r.until("接着打的字进了插件的输入框", 2000, |r| ui_of(r).field(0) == "xyz");
    assert_eq!(wire::RESTORES.get(), restores + 1);
    note("RESULT 回车关掉确认框：焦点还给插件界面，接着打的 yz 进了输入框（xyz）");
    // 焦点已经在别的分区：用鼠标点确认框的按钮（不抢焦点）答，焦点留在那里
    let req = ask(&mut r, 0, "问一下");
    ui_of(&r).type_into(p1, "q");
    let restores = wire::RESTORES.get();
    let b = host_elems(&r, 0, "确认框:好")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.until("点按钮答了", 2000, |r| last(r, 0) == format!("{req} a=0"));
    r.spin(100);
    ui_of(&r).typing("w");
    r.spin(200);
    assert_eq!(wire::RESTORES.get(), restores, "焦点在别的分区，关框时却把焦点还给了插件");
    assert_eq!(ui_of(&r).field(p1), "qw", "焦点被抢走了");
    assert_eq!(ui_of(&r).field(0), "xyz");
    note("RESULT 焦点在别的分区时点确认框的按钮：答了，焦点留在那个分区（接着打的进了它的输入框）");
    r.check_gap();
    r.finish();
}

/// 撤框的两种：视图关了插件收到 view_closed；杀掉插件框撤了，新一代收不到旧 req 的回答。这两种都不把焦点抢回来。
#[test]
#[ignore]
fn c_confirm_withdraw() {
    let (mut r, p1) = asker_and_form("cfwithdraw");
    let g = r.generation("test.asker");
    let req = ask(&mut r, 0, "问一下");
    ui_of(&r).type_into(p1, "q");
    let restores = wire::RESTORES.get();
    // 换成别的插件：这个视图关了，分区还在（关分区会让 Slint 丢掉别处的焦点，和确认框无关）
    r.pick(0, "test.form");
    r.until("插件收到 view_closed", 3000, |r| {
        r.plugin_log("test.asker").contains(&format!("req={req} view_closed"))
    });
    let a = answers();
    assert!(
        a.iter()
            .any(|x| x.0 == "test.asker" && x.1 == g && x.2 == req && x.3.is_none() && x.4.as_deref() == Some("view_closed")),
        "主程序没回 view_closed：{a:?}"
    );
    ui_of(&r).typing("w");
    r.spin(200);
    assert_eq!(ui_of(&r).field(p1), "qw");
    note(&format!("RESULT 关掉视图：插件收到 req {req} 的 view_closed；焦点没被抢（另一块接着打字）"));
    // 杀掉插件：框撤了，新一代收不到旧 req 的回答
    let p2 = r.split(p1, true);
    r.pick(p2, "test.asker");
    r.until("asker 放进新分区", 3000, |r| {
        r.view(p2).is_some_and(|(v, _, _)| r.get(p2, "title") == json!(format!("v{v}")))
    });
    let req = ask(&mut r, p2, "问一下");
    let n0 = answers().len();
    r.resume();
    r.signal("test.asker", "-9");
    r.until("新一代起来、框撤了", 5000, |r| {
        r.generation("test.asker") > g && r.state("test.asker") == "running" && !cf(r, p2).open && r.view(p2).is_some()
    });
    r.spin(500);
    let after: Vec<_> = answers().into_iter().skip(n0).collect();
    assert!(after.is_empty(), "插件被杀以后主程序还回了确认框：{after:?}");
    assert_eq!(last(&r, p2), "", "新一代收到了旧 req 的回答");
    assert_eq!(wire::RESTORES.get(), restores, "撤框时把焦点还给了插件");
    note(&format!(
        "RESULT 杀掉插件：框撤了，旧 req {req} 一条回答都没发，新一代的界面上没有回答；两种撤框都没还焦点"
    ));
    r.check_gap();
    r.finish();
}

/// 回答对得上：两个视图各开一个确认框，各答各的，回答带的 req 对、交到了发请求的那一处。
#[test]
#[ignore]
fn c_confirm_two_views() {
    let mut r = Rig::new("cftwo");
    r.install("asker", "test.asker", &["asker"], "asker.slint");
    r.open();
    r.bring_up(0, "test.asker", "title");
    let p1 = r.split(0, true);
    r.pick(p1, "test.asker");
    r.until("两块都显示出来", 3000, |r| {
        r.view(p1).is_some_and(|(v, _, _)| r.get(p1, "title") == json!(format!("v{v}")))
    });
    let r0 = ask(&mut r, 0, "问一下");
    let r1 = ask(&mut r, p1, "问一下");
    assert_ne!(r0, r1);
    // 焦点在后开的那个上：Tab、回车答第 1 个
    ui_of(&r).key(Key::Tab);
    ui_of(&r).key(Key::Return);
    r.until("右边答了", 2000, |r| last(r, p1) == format!("{r1} a=1"));
    assert!(cf(&r, 0).open && last(&r, 0).is_empty(), "答右边的时候左边也被答了");
    let c = content_rect(&r, 0);
    ui_of(&r).click(c.x + 10.0, c.y + 10.0);
    ui_of(&r).key(Key::Return);
    r.until("左边答了", 2000, |r| last(r, 0) == format!("{r0} a=0"));
    let a = answers();
    let mine: Vec<_> = a.iter().filter(|x| x.0 == "test.asker" && x.3.is_some()).map(|x| (x.2, x.3)).collect();
    note(&format!(
        "RESULT 两个视图：右边 req {r1} 答 1、左边 req {r0} 答 0；主程序发出的回答 {mine:?}，各自写回了自己的视图"
    ));
    assert_eq!(mine, vec![(r1, Some(1)), (r0, Some(0))]);
    r.check_gap();
    r.finish();
}

/// 一个视图最多一个：连发 2 个，第 2 个立刻回 busy，第 1 个照常。
#[test]
#[ignore]
fn c_confirm_busy() {
    let mut r = asker_only("cfbusy");
    let g = r.generation("test.asker");
    click_in(&r, 0, "连问两个");
    r.resume();
    r.until("第 2 个回了 busy", 3000, |_| answers().iter().any(|x| x.4.as_deref() == Some("busy")));
    let busy = answers().into_iter().find(|x| x.4.as_deref() == Some("busy")).unwrap();
    let r2 = asked(&r, 0);
    assert_eq!(busy.2, r2, "回 busy 的不是第 2 个");
    assert!(cf(&r, 0).open, "第 1 个没开着");
    r.until("插件收到 busy", 2000, |r| last(r, 0) == format!("{r2} busy"));
    ui_of(&r).key(Key::Return);
    r.until("第 1 个照常答了", 2000, |r| {
        last(r, 0).ends_with(" a=0") && !last(r, 0).starts_with(&format!("{r2} "))
    });
    let first = last(&r, 0);
    assert_eq!(r.generation("test.asker"), g);
    assert_eq!(r.state("test.asker"), "running");
    note(&format!(
        "RESULT 连发 2 个：第 2 个（req {r2}）立刻回了 busy，第 1 个照常答了（{first}）；这一代没被结束"
    ));
    r.check_gap();
    r.finish();
}

/// 通知条的数量和先后：连发 4 条 error，同时显示 3 条、新的在下；点掉一条，第 4 条出来。error 的图只有朱红。
#[test]
#[ignore]
fn c_notice_stack() {
    let mut r = asker_only("ntstack");
    click_in(&r, 0, "error4");
    r.resume();
    r.until("4 条都到了", 3000, |r| all_notes(r).len() == 4);
    r.spin(100);
    let ys: Vec<f32> = (1..=3).map(|k| note_rect(&r, &format!("error4 第 {k} 条")).expect("没显示").y).collect();
    assert!(note_rect(&r, "error4 第 4 条").is_none(), "第 4 条也显示出来了");
    assert!(ys.windows(2).all(|w| w[0] < w[1]), "不是新的在下：{ys:?}");
    let last_rect = note_rect(&r, "error4 第 3 条").unwrap();
    assert!(
        last_rect.x + last_rect.w > RW - 40.0 && last_rect.y + last_rect.h > RH - 40.0,
        "不在右下角：{last_rect:?}"
    );
    let k = colors(&r.ui().shot(), 1.0, whole());
    note(&format!(
        "RESULT 连发 4 条 error：显示 3 条，从上到下第 1、2、3 条（y {ys:?}），第 4 条排着；整窗彩色：朱红 {}，松绿 {}，第三种 {}",
        k.red, k.green, k.third
    ));
    assert!(k.red > 0 && k.green == 0 && k.third == 0, "error 通知条的图彩色不对：{k:?}");
    close_note(&mut r, "error4 第 1 条");
    r.until("点掉一条，第 4 条出来", 2000, |r| note_rect(r, "error4 第 4 条").is_some());
    let shown: Vec<String> = shown_notes(&r).into_iter().map(|n| n.2).collect();
    assert_eq!(shown, vec!["error4 第 2 条", "error4 第 3 条", "error4 第 4 条"]);
    assert!(shown_notes(&r).iter().all(|n| n.1 == "asker"), "来源不是插件名");
    note("RESULT 点掉第 1 条：第 4 条出来，现在是 2、3、4；来源写的是插件名 asker");
    r.check_gap();
    r.finish();
}

/// 通知条怎么消失：info 4 秒、warn 8 秒（各差不超过 0.3 秒）；error 10 秒后还在，点关闭才没。只有 info 的图彩色 0 个。
#[test]
#[ignore]
fn c_notice_timing() {
    let mut r = asker_only("nttiming");
    for (btn, text, secs) in [("info", "info 第 1 条", 4.0), ("warn", "warn 第 1 条", 8.0)] {
        click_in(&r, 0, btn);
        r.resume();
        r.until(&format!("{btn} 显示出来"), 3000, |r| shown_notes(r).iter().any(|n| n.2 == text));
        let t = Instant::now();
        if btn == "info" {
            let k = colors(&r.ui().shot(), 1.0, whole());
            note(&format!("RESULT 只有一条 info 通知条：整窗彩色 {}", k.colored));
            assert_eq!(k.colored, 0, "info 通知条有彩色：{k:?}");
        }
        r.resume();
        r.until(&format!("{btn} 自己消失"), 12000, |r| !shown_notes(r).iter().any(|n| n.2 == text));
        let d = t.elapsed().as_secs_f64();
        note(&format!("RESULT {btn}：显示 {d:.3} 秒后消失（要 {secs} 秒，差不超过 0.3）"));
        assert!((d - secs).abs() <= 0.3, "{btn} 显示了 {d:.3} 秒");
    }
    click_in(&r, 0, "error");
    r.resume();
    r.until("error 显示出来", 3000, |r| shown_notes(r).iter().any(|n| n.2 == "error 第 1 条"));
    r.spin(10_000);
    assert!(shown_notes(&r).iter().any(|n| n.2 == "error 第 1 条"), "error 10 秒后自己没了");
    close_note(&mut r, "error 第 1 条");
    r.until("点关闭以后没了", 1000, |r| shown_notes(r).is_empty());
    note("RESULT error：10 秒后还在，点关闭才没");
    r.check_gap();
    r.finish();
}

/// 通知条接住点击：盖着「角落」时点通知条的身子，插件没收到，通知条还在；点关闭以后再点同一个位置，插件收到 1 次；旁边的按钮照常点得到。
#[test]
#[ignore]
fn c_notice_passthrough() {
    let mut r = asker_only("ntpass");
    click_in(&r, 0, "error");
    r.resume();
    r.until("一条 error", 3000, |r| shown_notes(r).len() == 1);
    r.spin(100);
    let corner = Ui::rect(&ui_of(&r).in_inst(0, "角落"));
    let n = note_rect(&r, "error 第 1 条").unwrap();
    let under = corner.cx() >= n.x && corner.cx() < n.x + n.w && corner.cy() >= n.y && corner.cy() < n.y + n.h;
    assert!(under, "「角落」按钮没在通知条下面，这条检查量不到「盖着的地方」");
    // 通知条旁边：插件左边的按钮
    click_in(&r, 0, "点我");
    r.until("通知条旁边的按钮点得到", 2000, |r| r.get(0, "got") != json!(""));
    // 点通知条的身子（正好是「角落」的位置）
    ui_of(&r).click(corner.cx(), corner.cy());
    r.spin(400);
    assert_eq!(r.get(0, "corner"), json!(""), "点通知条的身子，透到了下面的按钮上");
    assert_eq!(shown_notes(&r).len(), 1, "点通知条的身子把它关了");
    close_note(&mut r, "error 第 1 条");
    r.until("点关闭以后没了", 1000, |r| shown_notes(r).is_empty());
    ui_of(&r).click(corner.cx(), corner.cy());
    r.until("通知条关掉以后「角落」点得到", 2000, |r| r.get(0, "corner") == json!("n=1"));
    r.spin(200);
    assert_eq!(r.get(0, "corner"), json!("n=1"));
    note("RESULT 通知条盖着「角落」：点通知条的身子，插件收到 0 次，通知条还在；旁边的「点我」点得到；点关闭以后再点同一个位置，插件收到 1 次");
    r.check_gap();
    r.finish();
}

/// 通知条过量：10 秒内发 6 条，第 6 条回 warn busy，这一代没被结束。
#[test]
#[ignore]
fn c_notice_quota() {
    let mut r = asker_only("ntquota");
    let g = r.generation("test.asker");
    click_in(&r, 0, "info6");
    r.resume();
    r.until("插件收到 warn busy", 3000, |r| r.plugin_log("test.asker").contains("code=busy"));
    r.spin(500);
    let n = all_notes(&r);
    note(&format!(
        "RESULT 一下发 6 条：收下 {} 条（{}），第 6 条回了 warn busy；这一代 {} → {}，{}",
        n.len(),
        n.join("、"),
        g,
        r.generation("test.asker"),
        r.state("test.asker")
    ));
    assert_eq!(n.len(), 5);
    assert!(!n.iter().any(|t| t.contains("第 6 条")));
    assert_eq!(r.generation("test.asker"), g);
    assert_eq!(r.state("test.asker"), "running");
    r.check_gap();
    r.finish();
}

/// 主程序自己的三条通知：layout.json 坏了、settings.json 坏了、正在用的主题文件夹删掉再开。来源是「finyard」，正文里有原文件的名字或现在用的主题。
#[test]
#[ignore]
fn c_host_notices() {
    let mut r = Rig::new("hostnote");
    std::fs::write(r.home.join("layout.json"), "{坏").unwrap();
    std::fs::write(r.home.join("settings.json"), "{坏").unwrap();
    r.open();
    r.until("两条通知", 3000, |r| shown_notes(r).len() == 2);
    let n = shown_notes(&r);
    for n in &n {
        note(&format!("RESULT 来源「{}」：{}", n.1, n.2));
        assert_eq!(n.1, "finyard");
    }
    assert!(n.iter().any(|x| x.2.contains("layout.json.bad-")), "没有说 layout.json 改名到哪：{n:?}");
    assert!(n.iter().any(|x| x.2.contains("settings.json.bad-")), "没有说 settings.json 改名到哪：{n:?}");
    r.quit();
    // 主题：用户目录里一套深色，用上，关掉，删掉它的文件夹，再开
    let d = r.home.join("plugins/mydark");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::copy(repo().join("plugins/dark/theme.toml"), d.join("theme.toml")).unwrap();
    std::fs::write(
        d.join("plugin.toml"),
        "id = \"test.mydark\"\nname = \"我的深色\"\nversion = \"0.1.0\"\n\n[theme]\nfile = \"theme.toml\"\n",
    )
    .unwrap();
    r.open();
    r.until("看到主题插件", 3000, |r| r.state("test.mydark") == "discovered");
    r.act(Action::Enable, "test.mydark");
    r.until("主题插件启用了", 3000, |r| r.state("test.mydark") == "enabled");
    r.app(|a| a.core.as_ref().unwrap().plugs.set_theme("test.mydark"));
    r.until("用上了", 3000, |r| r.app(|a| a.theme.id == "test.mydark"));
    r.quit();
    std::fs::remove_dir_all(&d).unwrap();
    r.open();
    r.until("主题找不到的通知", 3000, |r| shown_notes(r).iter().any(|n| n.2.contains("test.mydark")));
    let n = shown_notes(&r).into_iter().find(|n| n.2.contains("test.mydark")).unwrap();
    note(&format!("RESULT 主题文件夹删掉再开：来源「{}」：{}", n.1, n.2));
    assert_eq!(n.1, "finyard");
    assert!(n.2.contains("内置浅色"));
    r.check_gap();
    r.finish();
}

// ---------------- 任务 13 补一轮：放不下、看不见的时候（E5） ----------------

/// 让 asker 发一种确认框（不点它界面上的按钮：分区很窄时按钮可能排到外面）。返回这次的 req。
fn ask_kind(r: &mut Rig, pane: u64, kind: &str) -> u64 {
    let before = asked(r, pane);
    let inst = crate::plugui::instance_of(pane).unwrap();
    inst.invoke_global("Bridge", "ask", &[slint_interpreter::Value::String(kind.into())]).unwrap();
    r.resume();
    r.until(&format!("asker 发了 {kind}"), 3000, |r| asked(r, pane) != before);
    asked(r, pane)
}

/// a 的四边都在 b 里面（让半个像素）。
fn inside(a: Rect, b: Rect) -> bool {
    a.x >= b.x - 0.5 && a.y >= b.y - 0.5 && a.x + a.w <= b.x + b.w + 0.5 && a.y + a.h <= b.y + b.h + 0.5
}

/// 开着的确认框放得下：卡片（连硬边）在内容区里、四边留着 12 的留白；每个按钮在卡片里、互相不叠。返回卡片和各个按钮。
fn fits(r: &mut Rig, pane: u64) -> (Rect, Vec<Rect>) {
    r.until("确认框开出来", 3000, |r| cf(r, pane).open && !host_elems(r, pane, "确认框").is_empty());
    r.spin(100);
    let c = content_rect(r, pane);
    let card = host_elems(r, pane, "确认框")[0];
    let room = Rect {
        x: c.x + 12.0,
        y: c.y + 12.0,
        w: c.w - 24.0,
        h: c.h - 24.0 - 2.0,
    };
    assert!(inside(card, room), "卡片 {card:?} 不在内容区留白以内 {room:?}");
    let names: Vec<String> = cf(r, pane).buttons.iter().map(|b| b.to_string()).collect();
    let mut btns = vec![];
    for b in &names {
        let v = host_elems(r, pane, &format!("确认框:{b}"));
        assert_eq!(v.len(), 1, "按钮「{b}」找到 {} 个", v.len());
        assert!(inside(v[0], card), "按钮「{b}」{:?} 不在卡片 {card:?} 里", v[0]);
        btns.push(v[0]);
    }
    for (i, a) in btns.iter().enumerate() {
        for b in &btns[i + 1..] {
            let apart = a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y;
            assert!(apart, "两个按钮叠在一起：{a:?} {b:?}");
        }
    }
    (card, btns)
}

/// 长标题长正文：放得下，真用鼠标点第 2 个按钮，插件收到的是第 2 个。
fn long_fits(r: &mut Rig, pane: u64) -> String {
    let req = ask_kind(r, pane, "long");
    let (card, btns) = fits(r, pane);
    let c = content_rect(r, pane);
    ui_of(r).click(btns[1].cx(), btns[1].cy());
    r.until("点第 2 个按钮，插件收到第 2 个", 2000, |r| last(r, pane) == format!("{req} a=1"));
    format!(
        "内容区 {:.0}×{:.0}，卡片 {:.0}×{:.0}，按钮宽 {:?}",
        c.w,
        c.h,
        card.w,
        card.h,
        btns.iter().map(|b| b.w).collect::<Vec<_>>()
    )
}

/// 4 个 20 字的按钮：放得下、不叠；逐个用鼠标点，回答的号对。
fn four_fits(r: &mut Rig, pane: u64) -> String {
    let mut out = String::new();
    for i in 0..4 {
        let req = ask_kind(r, pane, "four");
        let (card, btns) = fits(r, pane);
        assert_eq!(btns.len(), 4);
        if i == 0 {
            let c = content_rect(r, pane);
            let stacked = btns.windows(2).all(|w| w[1].y > w[0].y);
            out = format!(
                "内容区 {:.0}×{:.0}，卡片 {:.0}×{:.0}，按钮{}，宽 {:?}，提示 {} 个",
                c.w,
                c.h,
                card.w,
                card.h,
                if stacked { "竖着排" } else { "横着排" },
                btns.iter().map(|b| b.w).collect::<Vec<_>>(),
                host_elems(r, pane, "确认框的提示").len()
            );
            if stacked {
                assert!(host_elems(r, pane, "确认框的提示").is_empty(), "按钮竖着排的时候还有提示");
            }
        }
        ui_of(r).click(btns[i].cx(), btns[i].cy());
        r.until(&format!("点第 {i} 个按钮，插件收到第 {i} 个"), 2000, |r| {
            last(r, pane) == format!("{req} a={i}")
        });
    }
    out
}

/// 长标题、长正文：卡片四边都在内容区里，按钮都在卡片里，鼠标点第 2 个答的是第 2 个。
#[test]
#[ignore]
fn c_confirm_long() {
    let mut r = asker_only("cflong");
    let s = long_fits(&mut r, 0);
    note(&format!("RESULT 标题 300 字、正文 3200 字：{s}；卡片和按钮都放得下，鼠标点第 2 个答了第 2 个"));
    r.check_gap();
    r.finish();
}

/// 按钮多、按钮长：4 个 20 字的按钮放得下、不叠，逐个点回答的号对；5 个不弹，插件收到 invalid。提示：带危险按钮时没有「回车确认」、有 cancel 的字。
#[test]
#[ignore]
fn c_confirm_buttons() {
    let mut r = asker_only("cfbuttons");
    let s = four_fits(&mut r, 0);
    note(&format!("RESULT 4 个 20 字的按钮：{s}；逐个用鼠标点，回答依次是 0、1、2、3"));
    let g = r.generation("test.asker");
    let req = ask_kind(&mut r, 0, "five");
    r.until("5 个按钮：插件收到 invalid", 2000, |r| last(r, 0) == format!("{req} invalid"));
    assert!(!cf(&r, 0).open && host_elems(&r, 0, "确认框").is_empty(), "5 个按钮的确认框弹出来了");
    assert_eq!(r.generation("test.asker"), g);
    note(&format!("RESULT 5 个按钮：不弹，插件收到 req {req} 的 invalid"));
    // 提示
    ask(&mut r, 0, "危险");
    r.spin(100);
    let hint = cf(&r, 0).hint.to_string();
    assert!(!hint.contains("回车确认"), "提示里还有「回车确认」：{hint}");
    assert!(hint.contains("Esc：取消"), "提示里没有 cancel 那个按钮的字：{hint}");
    assert_eq!(host_elems(&r, 0, "确认框的提示").len(), 1, "带危险按钮的那一张没显示提示");
    note(&format!("RESULT 带危险按钮的提示：「{hint}」，显示着"));
    r.check_gap();
    r.finish();
}

/// 分区窄的时候：把放着 asker 的分区拖到 240 宽、再拖到最小宽度（160），上面两条照样成立。
#[test]
#[ignore]
fn c_confirm_narrow() {
    let mut r = Rig::new("cfnarrow");
    r.install_min("asker", "test.asker", &["asker"], "asker.slint", (160, 100));
    r.open();
    r.bring_up(0, "test.asker", "title");
    r.split(0, true);
    r.spin(200);
    for want in [240.0, 160.0] {
        // 分隔线的中线：分区 0 从 8 起，缝宽 8。160 那一次往左拖过头，停在最小宽度
        let pos = if want > 200.0 { 8.0 + want + 4.0 } else { -400.0 };
        r.app(|a| a.drag(0, pos));
        r.spin(300);
        let w = pane_rect(&r, 0).w;
        assert_eq!(w, want, "分区没拖到 {want} 宽");
        assert_eq!(r.app(|a| a.pane_ui(0)), 1, "{want} 宽时 asker 显示的不是插件界面");
        let a = long_fits(&mut r, 0);
        let b = four_fits(&mut r, 0);
        note(&format!("RESULT 分区 {w} 宽：长标题长正文：{a}"));
        note(&format!("RESULT 分区 {w} 宽：4 个长按钮：{b}"));
    }
    r.check_gap();
    r.finish();
}

/// 长通知条：3 条各 600 字的 error，每条的四边都在窗口里，正文不超过 4 行，每条的关闭按钮点了管用。
#[test]
#[ignore]
fn c_notice_long() {
    let mut r = asker_only("ntlong");
    let inst = crate::plugui::instance_of(0).unwrap();
    inst.invoke_global("Bridge", "note", &[slint_interpreter::Value::String("long3".into())])
        .unwrap();
    r.resume();
    r.until("3 条长通知条", 3000, |r| shown_notes(r).len() == 3);
    r.spin(100);
    let texts: Vec<String> = shown_notes(&r).into_iter().map(|n| n.2).collect();
    let mut hs = vec![];
    for t in &texts {
        let n = note_rect(&r, t).expect("长通知条没显示");
        assert!(inside(n, whole()), "通知条 {n:?} 不在窗口里");
        // 一行正文高 20，上下的留白和来源那一行共 42
        assert!(n.h > 62.5 && n.h <= 4.0 * 20.0 + 42.5, "通知条高 {}，正文不是 2 到 4 行", n.h);
        hs.push((n.y, n.h));
    }
    assert!(r.host_log().contains(&"很长的通知".repeat(119)), "全文没进 host.log");
    note(&format!(
        "RESULT 3 条各 600 字的 error：（y, 高）依次 {hs:?}，都在窗口 {RW}×{RH} 里，正文 4 行；全文进了 host.log"
    ));
    for (i, t) in texts.iter().enumerate() {
        close_note(&mut r, t);
        r.until("点关闭管用", 1000, |r| shown_notes(r).len() == 2 - i);
    }
    note("RESULT 三条的关闭按钮逐个点，都关掉了");
    r.check_gap();
    r.finish();
}

/// 没响应时确认框藏起来：盖上没响应以后分区里没有确认框的元素，回车、Esc、Tab 都不答；SIGCONT 确认框回来，req 没变，回车答了它。
#[test]
#[ignore]
fn c_confirm_hang() {
    let mut r = asker_only("cfhang");
    let g = r.generation("test.asker");
    let req = ask(&mut r, 0, "问一下");
    let key = cf(&r, 0).key;
    let n0 = answers().len();
    r.resume();
    r.signal("test.asker", "-STOP");
    r.until("盖上没响应", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    r.spin(200);
    assert!(host_elems(&r, 0, "确认框").is_empty(), "没响应时确认框的卡片还在");
    assert!(
        host_elems(&r, 0, "确认框:好").is_empty() && host_elems(&r, 0, "确认框:算了").is_empty(),
        "没响应时确认框的按钮还在"
    );
    assert_eq!(host_elems(&r, 0, "没响应卡片").len(), 1);
    for k in [Key::Return, Key::Escape, Key::Tab, Key::Return] {
        ui_of(&r).key(k);
    }
    r.spin(500);
    assert_eq!(answers().len(), n0, "没响应期间主程序发出了回答：{:?}", &answers()[n0..]);
    assert!(cf(&r, 0).open, "没响应期间确认框被撤了");
    note("RESULT 确认框开着时 SIGSTOP：盖上没响应以后分区里没有确认框的元素；按回车、Esc、Tab、回车，主程序发出回答 0 条");
    r.resume();
    r.signal("test.asker", "-CONT");
    r.until("确认框回来", 3000, |r| {
        r.app(|a| a.pane_ui(0)) == 1 && !host_elems(r, 0, "确认框").is_empty()
    });
    r.spin(100);
    assert_eq!(cf(&r, 0).key, key, "回来的不是原来那个确认框");
    assert_eq!(asked(&r, 0), req);
    ui_of(&r).key(Key::Return);
    r.until("恢复以后回车答了它", 2000, |r| last(r, 0) == format!("{req} a=0"));
    assert_eq!(r.generation("test.asker"), g);
    note(&format!(
        "RESULT SIGCONT：确认框回来，还是 req {req}，焦点在它上面，回车答了第 0 个，插件收到；同一代"
    ));
    r.check_gap();
    r.finish();
}

/// 没响应时重启：确认框开着时卡住，点「重启」，框撤了，旧 req 没有回答，新一代界面上的 last 是空的。
#[test]
#[ignore]
fn c_confirm_hang_restart() {
    let mut r = asker_only("cfhangrs");
    let g = r.generation("test.asker");
    let req = ask(&mut r, 0, "问一下");
    let n0 = answers().len();
    r.resume();
    r.signal("test.asker", "-STOP");
    r.until("盖上没响应", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    r.spin(100);
    let b = host_elems(&r, 0, "重启")[0];
    ui_of(&r).click(b.cx(), b.cy());
    r.resume();
    r.until("点重启后新一代在跑、界面出来", 8000, |r| {
        r.generation("test.asker") > g && r.state("test.asker") == "running" && r.view(0).is_some_and(|(v, _, _)| r.get(0, "title") == json!(format!("v{v}")))
    });
    r.spin(500);
    assert!(!cf(&r, 0).open && host_elems(&r, 0, "确认框").is_empty(), "重启以后确认框还在");
    assert_eq!(answers().len(), n0, "旧 req 有了回答：{:?}", &answers()[n0..]);
    assert_eq!(last(&r, 0), "", "新一代收到了旧 req 的回答");
    note(&format!(
        "RESULT 确认框开着时卡住、点「重启」：框撤了，旧 req {req} 回答 0 条，新一代界面上的 last 是空的"
    ));
    r.check_gap();
    r.finish();
}

/// 每个 confirm 都有回答：不存在的视图回 view_closed；空按钮、5 个按钮回 invalid。三种都没弹框，这一代没被结束。
#[test]
#[ignore]
fn c_confirm_answered() {
    let mut r = asker_only("cfanswered");
    let g = r.generation("test.asker");
    let req = ask_kind(&mut r, 0, "ghost");
    let want = format!("没人等的确认框回答 req={req} ViewClosed");
    r.until("不存在的视图：插件收到 view_closed", 3000, |r| {
        r.plugin_log("test.asker").contains(&want)
    });
    assert!(answers().iter().any(|x| x.2 == req && x.3.is_none() && x.4.as_deref() == Some("view_closed")));
    assert!(!cf(&r, 0).open);
    note(&format!("RESULT 给不存在的视图发 confirm（req {req}）：插件收到 view_closed，没有弹框"));
    for kind in ["none", "five"] {
        let req = ask_kind(&mut r, 0, kind);
        r.until(&format!("{kind}：插件收到 invalid"), 3000, |r| last(r, 0) == format!("{req} invalid"));
        r.spin(100);
        assert!(!cf(&r, 0).open && host_elems(&r, 0, "确认框").is_empty(), "{kind} 弹出了确认框");
        note(&format!(
            "RESULT {}（req {req}）：插件收到 invalid，没有弹框",
            if kind == "none" { "空按钮" } else { "5 个按钮" }
        ));
    }
    assert_eq!(r.generation("test.asker"), g);
    assert_eq!(r.state("test.asker"), "running");
    note("RESULT 三种之后还是同一代、在跑");
    r.check_gap();
    r.finish();
}

/// 存图（任务 13）：确认框（默认的浅色、深色，带危险按钮的浅色）、三条通知条叠着。没响应、出错、界面文件有错的卡片在 `w_dump` 里。
#[test]
#[ignore]
fn c_dump() {
    let Some(dir) = std::env::var_os("FINYARD_DUMP").map(std::path::PathBuf::from) else {
        note("没给 FINYARD_DUMP，不存图");
        return;
    };
    let dir = dir.canonicalize().unwrap();
    let mut r = Rig::new("cdump");
    r.builtin = true;
    r.scale = 2.0;
    r.install("asker", "test.asker", &["asker"], "asker.slint");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.asker", "title");
    let p1 = r.split(0, true);
    r.bring_up(p1, "test.form", "title");
    ui_of(&r).type_into(p1, "打的字");
    ask(&mut r, 0, "问一下");
    r.dump(&dir, "j-confirm-light");
    let theme = |r: &mut Rig, id: &str| {
        let want = theme_of(id).color("sheet").unwrap();
        r.app(|a| a.core.as_ref().unwrap().plugs.set_theme(id));
        r.until("换主题", 5000, |r| {
            let c = r.ui().ui.global::<crate::Theme>().get_sheet();
            (((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32) == want
        });
    };
    theme(&mut r, "finyard.dark");
    r.dump(&dir, "j-confirm-dark");
    theme(&mut r, "finyard.light");
    ui_of(&r).key(Key::Return);
    r.until("答了", 2000, |r| !cf(r, 0).open);
    ask(&mut r, 0, "危险");
    r.dump(&dir, "k-confirm-danger-light");
    ui_of(&r).key(Key::Escape);
    r.until("答了", 2000, |r| !cf(r, 0).open);
    click_in(&r, 0, "info");
    click_in(&r, 0, "warn");
    click_in(&r, 0, "error");
    r.until("三条通知条", 3000, |r| shown_notes(r).len() == 3);
    r.dump(&dir, "l-notices-light");
    // 任务 13 补一轮：长的
    for t in all_notes(&r) {
        close_note(&mut r, &t);
    }
    ask_kind(&mut r, 0, "long");
    fits(&mut r, 0);
    r.dump(&dir, "m-confirm-long-light");
    ui_of(&r).key(Key::Return);
    r.until("答了", 2000, |r| !cf(r, 0).open);
    ask_kind(&mut r, 0, "four");
    fits(&mut r, 0);
    r.dump(&dir, "n-confirm-buttons-light");
    ui_of(&r).key(Key::Return);
    r.until("答了", 2000, |r| !cf(r, 0).open);
    // 前面 10 秒里已经发过 3 条：等配额那 10 秒过去
    r.spin(10_000);
    let inst = crate::plugui::instance_of(0).unwrap();
    inst.invoke_global("Bridge", "note", &[slint_interpreter::Value::String("long3".into())])
        .unwrap();
    r.until("三条长通知条", 3000, |r| shown_notes(r).len() == 3);
    r.dump(&dir, "o-notices-long-light");
    note("RESULT 存图 7 张");
    r.finish();
}
