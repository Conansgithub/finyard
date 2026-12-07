//! 任务 28 的离屏检查：窄分区的标题栏、列表的滚动条接鼠标。做法同任务 15：离屏窗口加真的核心、
//! 真的插件进程，都标了 `ignore`，由 `scripts/wiring.sh` 一项一项跑。
//! 鼠标走的是测试命令 `clickxy`、`drag` 那条路（`control::run`），和真窗口上的一样：先喂选中跟随点击，再交给 Slint。
//! 看的是画出来的元件的位置、看得见的行号，不是属性的值。
use std::time::Instant;

use super::manager_checks::*;
use super::wire_checks::{Rig, note, ui_of};
use super::*;

const EX: &str = "finyard.example";

/// 执行一条测试命令，再转几轮让推迟的事做完。命令自己花的时间算进界面线程两轮之间的间隔。
fn cmd(r: &mut Rig, line: &str) {
    let t = Instant::now();
    crate::control::run(line).unwrap_or_else(|e| panic!("{line}：{e}"));
    r.take_gap(t, Instant::now(), std::time::Duration::ZERO);
    r.spin(60);
}

fn pane_ids(r: &Rig) -> Vec<u64> {
    r.app(|a| a.arrange().0.iter().map(|p| p.0).collect())
}

/// 一块分区里的标题栏：名字（Label）、状态记号、4 个按钮，都是画出来的位置。
struct Bar {
    pane: Rect,
    name: Option<Rect>,
    mark: Option<Rect>,
    buttons: Vec<(String, Rect)>,
}

fn bar(r: &Rig, pane: u64, title: &str) -> Bar {
    let u = ui_of(r);
    let p = u.pane_rect(pane);
    let pr = Rect {
        x: p.x,
        y: p.y,
        w: p.w,
        h: p.h,
    };
    let band = Rect { h: 32.0, ..pr };
    let name = uniq(u.all(title))
        .into_iter()
        .filter(|e| e.type_name().as_deref() == Some("Label"))
        .map(|e| Ui::rect(&e))
        .find(|rc| inside(rc, &band) || (rc.w == 0.0 && rc.y >= band.y && rc.y < band.y + band.h && rc.x >= band.x && rc.x < band.x + band.w));
    let mark = uniq(u.of_type("StatusMark"))
        .iter()
        .map(Ui::rect)
        .find(|rc| rc.y >= band.y && rc.y + rc.h <= band.y + band.h && rc.x >= band.x && rc.x <= band.x + band.w);
    let buttons = ["左右切", "上下切", "换插件", "关"]
        .iter()
        .map(|l| {
            let v: Vec<Rect> = uniq(u.all(l))
                .into_iter()
                .filter(|e| e.type_name().as_deref() == Some("TitleButton"))
                .map(|e| Ui::rect(&e))
                .filter(|rc| rc.y >= band.y && rc.y < band.y + band.h && rc.x >= band.x - 50.0 && rc.x < band.x + band.w + 50.0)
                .collect();
            assert_eq!(v.len(), 1, "分区 {pane} 的标题栏里「{l}」找到 {} 个", v.len());
            (l.to_string(), v[0])
        })
        .collect();
    Bar { pane: pr, name, mark, buttons }
}

/// 按钮都在纸里、右边留 8、互不重叠；名字、状态记号不压到按钮上。返回一行说明。
fn check_bar(b: &Bar, what: &str) -> String {
    let first = b.buttons[0].1;
    for (l, rc) in &b.buttons {
        assert!(rc.w == 24.0 && rc.h == 24.0, "{what}：「{l}」不是 24×24：{rc:?}");
        assert!(
            rc.x >= b.pane.x && rc.x + rc.w <= b.pane.x + b.pane.w,
            "{what}：「{l}」出了纸：{rc:?}，纸 {:?}",
            b.pane
        );
    }
    let close = b.buttons[3].1;
    assert!(
        (b.pane.x + b.pane.w - close.x - close.w - 8.0).abs() < 0.5,
        "{what}：「关」右边留白不是 8：关 {close:?}，纸 {:?}",
        b.pane
    );
    for w in b.buttons.windows(2) {
        assert!(w[0].1.x + w[0].1.w <= w[1].1.x + 0.5, "{what}：按钮重叠了：{:?}", b.buttons);
    }
    let name_r = b.name.map_or(b.pane.x, |n| n.x + n.w);
    assert!(name_r <= first.x + 0.5, "{what}：名字 {:?} 压到按钮 {first:?} 上", b.name);
    let mark = b.mark.filter(|m| m.w > 0.0);
    if let Some(m) = mark {
        assert!(m.x + m.w <= first.x + 0.5, "{what}：状态记号 {m:?} 压到按钮 {first:?} 上");
        assert!(name_r <= m.x + 0.5, "{what}：名字 {:?} 和状态记号 {m:?} 重叠", b.name);
    }
    format!(
        "{what}：纸 x={}..{}；名字 {}；状态记号 {}；按钮 x={}..{}",
        b.pane.x,
        b.pane.x + b.pane.w,
        b.name.map_or("没有".into(), |n| format!("x={}..{}（宽 {}）", n.x, n.x + n.w, n.w)),
        mark.map_or("不画".into(), |m| format!("x={}..{}", m.x, m.x + m.w)),
        first.x,
        close.x + close.w
    )
}

fn rect_of(b: &Bar, l: &str) -> Rect {
    b.buttons.iter().find(|x| x.0 == l).unwrap().1
}

/// 一块分区开在 (pw+16)×256 的窗口里：分区就是 pw×240。
fn narrow_rig(name: &str, pw: f32, plugin: Option<&str>) -> Rig {
    let mut r = if plugin.is_some() { mrig(name) } else { Rig::new(name) };
    r.win = (pw + 16.0, 256.0);
    let p = plugin.map_or("null".to_string(), |id| format!("\"{id}\""));
    std::fs::write(
        r.home.join("layout.json"),
        format!(
            r#"{{"version":1,"window":{{"w":{},"h":256}},"tree":{{"pane":0}},"panes":{{"0":{{"plugin":{p}}}}},"focused":0}}"#,
            pw + 16.0
        ),
    )
    .unwrap();
    r.open();
    let pr = ui_of(&r).pane_rect(0);
    assert_eq!((pr.w, pr.h), (pw, 240.0), "分区不是 {pw}×240");
    r
}

/// 标题栏，空分区 160、200、240 宽。做法见 [`title_at`]。
#[test]
#[ignore]
fn e_title_empty() {
    for pw in [160.0, 200.0, 240.0] {
        title_at(pw, None);
    }
}

/// 标题栏，示例插件分区 160、200、480 宽。做法见 [`title_at`]。
#[test]
#[ignore]
fn e_title_plugin() {
    for pw in [160.0, 200.0, 480.0] {
        title_at(pw, Some(EX));
    }
}

/// 用 `clickxy` 点「关」的正中，分区关掉；点「左右切」的正中，480 宽的切出一块，窄的（不到 2×160+8）主程序记一行「太小，不能再切」
/// （点到了，按 E1 不让切）；窄的再点「上下切」的正中，切出一块。名字、状态记号和按钮不重叠，按钮都在纸里。
fn title_at(pw: f32, plugin: Option<&str>) {
    {
        let what = format!("{}分区 {pw} 宽", if plugin.is_some() { "示例插件" } else { "空" });
        let title = if plugin.is_some() { "示例插件" } else { "空分区" };
        // 关
        let mut r = narrow_rig(&format!("etn{pw}{}", plugin.is_some() as u8), pw, plugin);
        if plugin.is_some() {
            r.until("示例插件在跑", 8000, |r| r.state(EX) == "running");
            // 窄的时候状态记号不画，等不到它；转一会儿让标题栏排好
            r.spin(500);
        } else {
            r.spin(200);
        }
        let b = bar(&r, 0, title);
        note(&format!("RESULT {}", check_bar(&b, &what)));
        if pw >= 480.0 {
            assert!(b.mark.is_some_and(|m| m.w > 0.0), "{what}：宽的时候状态记号没画");
        }
        let c = rect_of(&b, "关");
        cmd(&mut r, &format!("clickxy {} {}", c.cx(), c.cy()));
        let ids = pane_ids(&r);
        assert!(ids.len() == 1 && ids[0] != 0, "{what}：点「关」以后分区是 {ids:?}，没关掉");
        assert!(
            r.view(ids[0]).is_none() && r.app(|a| !a.panes.contains_key(&ids[0])),
            "{what}：关掉以后还有插件"
        );
        note(&format!("RESULT {what}：点「关」({}, {}) → 分区 0 关掉，换成空分区 {}", c.cx(), c.cy(), ids[0]));
        r.check_gap();
        r.finish();

        // 左右切、上下切
        let mut r = narrow_rig(&format!("ets{pw}{}", plugin.is_some() as u8), pw, plugin);
        r.spin(200);
        let b = bar(&r, 0, title);
        let s = rect_of(&b, "左右切");
        cmd(&mut r, &format!("clickxy {} {}", s.cx(), s.cy()));
        let ids = pane_ids(&r);
        if pw >= 328.0 {
            assert_eq!(ids.len(), 2, "{what}：点「左右切」以后分区是 {ids:?}");
            note(&format!("RESULT {what}：点「左右切」({}, {}) → 切出一块，分区 {ids:?}", s.cx(), s.cy()));
        } else {
            assert_eq!(ids, vec![0], "{what}：窄的不该切开");
            let n = r.host_log().matches("分区 0 太小，不能再切").count();
            assert_eq!(n, 1, "{what}：点「左右切」没点到（主程序没记「太小，不能再切」，记了 {n} 次）");
            let t = rect_of(&b, "上下切");
            cmd(&mut r, &format!("clickxy {} {}", t.cx(), t.cy()));
            let ids = pane_ids(&r);
            assert_eq!(ids.len(), 2, "{what}：点「上下切」以后分区是 {ids:?}");
            note(&format!(
                "RESULT {what}：点「左右切」({}, {}) → 点到了，主程序记「太小，不能再切」1 次；点「上下切」→ 切出一块，分区 {ids:?}",
                s.cx(),
                s.cy()
            ));
        }
        r.check_gap();
        r.finish();
    }
}

// ---------------- 列表的滚动条 ----------------

/// 示例插件在右边一块：分区 0 插件管理，分区 1 示例插件。
fn ex_rig(name: &str) -> (Rig, u64) {
    let mut r = mrig(name);
    up(&mut r);
    r.until("示例插件在跑", 5000, |r| r.state(EX) == "running");
    let p = r.split(0, true);
    r.pick(p, EX);
    r.until("示例插件的列表出来", 5000, |r| {
        r.ready_presented(p) == (true, true) && r.app(|a| a.pane_ui(p)) == 1 && !ui_of(r).rows(p).is_empty()
    });
    (r, p)
}

fn list_rect(r: &Rig, pane: u64) -> Rect {
    Ui::rect(&ui_of(r).typed(pane, "ListView", false)[0])
}

/// 画出来的滑块：列表里贴着右边、宽 unit（4）的那一块。
fn thumb(r: &Rig, pane: u64) -> Rect {
    let u = ui_of(r);
    let lv = list_rect(r, pane);
    let e = &u.typed(pane, "ListView", false)[0];
    let v: Vec<Rect> = e
        .query_descendants()
        .find_all()
        .iter()
        .map(Ui::rect)
        .filter(|b| (b.w - 4.0).abs() < 0.1 && (b.x + b.w - lv.x - lv.w).abs() < 0.5 && b.h >= 24.0 - 0.1)
        .collect();
    assert!(!v.is_empty(), "分区 {pane} 的列表里找不到滑块");
    v[0]
}

/// 看得见的行（整行在列表框里）的行号，从小到大；还有它们的位置。
fn seen(r: &Rig, pane: u64) -> Vec<(i32, Rect)> {
    let u = ui_of(r);
    let lv = list_rect(r, pane);
    let mut v: Vec<(i32, Rect)> = u
        .typed(pane, "Row", true)
        .iter()
        .filter_map(|e| {
            let rc = Ui::rect(e);
            let n: i32 = e.accessible_value()?.parse().ok()?;
            (rc.y >= lv.y - 0.5 && rc.y + rc.h <= lv.y + lv.h + 0.5).then_some((n, rc))
        })
        .collect();
    v.sort_by_key(|x| x.0);
    v.dedup_by_key(|x| x.0);
    v
}

fn first_seen(r: &Rig, pane: u64) -> i32 {
    seen(r, pane).first().map_or(-1, |x| x.0)
}

/// 拖滑块：示例插件 1000 行，从顶拖到底（拖过头），看得见第 1000 行、不越界；拖回顶（拖过头）看得见第 1 行；
/// 拖到一半附近，看得见的行号在 400 到 600 之间。另外在离列表右边 6 像素处（画出来的滑块外面）按下去拖，照样能拖。
#[test]
#[ignore]
fn e_list_drag() {
    let (mut r, p) = ex_rig("eldrag");
    let lv = list_rect(&r, p);
    let made0 = super::plugui_checks::made();
    let t = thumb(&r, p);
    note(&format!("RESULT 列表 {lv:?}，滑块 {t:?}"));
    assert_eq!(first_seen(&r, p), 1, "一开始不在顶上");

    // 拖到底，拖过头 200
    cmd(&mut r, &format!("drag {} {} {} {}", t.cx(), t.cy(), t.cx(), lv.y + lv.h + 200.0));
    let v = seen(&r, p);
    let t2 = thumb(&r, p);
    let last = v.last().copied().unwrap();
    note(&format!(
        "RESULT 拖到底：看得见第 {}..{} 行，最后一行底边 {}，列表底边 {}；滑块 y={}..{}",
        v[0].0,
        last.0,
        last.1.y + last.1.h,
        lv.y + lv.h,
        t2.y,
        t2.y + t2.h
    ));
    assert_eq!(last.0, 1000, "拖到底看不见第 1000 行");
    assert!((last.1.y + last.1.h - lv.y - lv.h).abs() < 0.5, "拖过头越界了：最后一行底边不贴着列表底边");
    assert!((t2.y + t2.h - lv.y - lv.h).abs() < 0.5, "滑块不在底上：{t2:?}");

    // 拖回顶，拖过头 200
    cmd(&mut r, &format!("drag {} {} {} {}", t2.cx(), t2.cy(), t2.cx(), lv.y - 200.0));
    let v = seen(&r, p);
    let t3 = thumb(&r, p);
    note(&format!(
        "RESULT 拖回顶：看得见第 {}..{} 行，第一行顶边 {}，列表顶边 {}；滑块 y={}",
        v[0].0,
        v.last().unwrap().0,
        v[0].1.y,
        lv.y,
        t3.y
    ));
    assert_eq!(v[0].0, 1, "拖回顶看不见第 1 行");
    assert!((v[0].1.y - lv.y).abs() < 0.5, "拖过头越界了：第一行顶边不贴着列表顶边");
    assert!((t3.y - lv.y).abs() < 0.5, "滑块不在顶上：{t3:?}");

    // 拖到一半：滑块中心拖到列表正中
    cmd(&mut r, &format!("drag {} {} {} {}", t3.cx(), t3.cy(), t3.cx(), lv.cy()));
    let v = seen(&r, p);
    let (a, b) = (v[0].0, v.last().unwrap().0);
    note(&format!("RESULT 拖到一半：看得见第 {a}..{b} 行"));
    assert!(a >= 400 && b <= 600, "拖到一半看得见的是第 {a}..{b} 行，不在 400..600 里");

    // 点得中的范围：离列表右边 6 像素（画出来的滑块是右边 4 像素）按在滑块那一段的高上，往下拖 100
    let t4 = thumb(&r, p);
    let x = lv.x + lv.w - 6.0;
    let before = first_seen(&r, p);
    cmd(&mut r, &format!("drag {x} {} {x} {}", t4.cy(), t4.cy() + 100.0));
    let after = first_seen(&r, p);
    note(&format!("RESULT 离右边 6 像素按下拖 100：第一行可见的从 {before} 变成 {after}"));
    assert!(after > before + 50, "离右边 6 像素按下去拖不动：{before} → {after}");

    let made = super::plugui_checks::made();
    assert_eq!(made, made0, "拖的时候造了新的界面实例");
    let rows = ui_of(&r).rows(p).len();
    assert!(rows <= v.len() + 4, "造出 {rows} 行，看得见 {} 行", v.len());
    r.check_gap();
    r.finish();
}

/// 点空槽：点滑块下面的空槽一次，第一行可见的行号往下翻一屏（列表高 ÷ 行高），误差一行以内；点上面翻回来。
/// 翻过头停在两头。顺带看选中跟随点击：点之前选中的是插件管理那块，点完是示例插件这块，翻的只有一屏（只算一次点）。
#[test]
#[ignore]
fn e_list_page() {
    let (mut r, p) = ex_rig("elpage");
    let lv = list_rect(&r, p);
    let made0 = super::plugui_checks::made();
    r.app(|a| a.focus(0));
    r.spin(60);
    assert_eq!(r.app(|a| a.focused), 0);
    let row_h = seen(&r, p)[0].1.h;
    let page = lv.h / row_h;
    let t = thumb(&r, p);
    let x = lv.x + lv.w - 4.0;
    let below = (t.y + t.h + lv.y + lv.h) / 2.0;
    cmd(&mut r, &format!("clickxy {x} {below}"));
    let f = r.app(|a| a.focused);
    let n1 = first_seen(&r, p);
    note(&format!(
        "RESULT 点滑块下面的空槽 ({x}, {below})：第一行可见的 1 → {n1}，一屏 {page:.2} 行（列表高 {} ÷ 行高 {row_h}）；选中 0 → {f}",
        lv.h
    ));
    assert_eq!(f, p, "点滚动条以后选中的不是这块分区");
    assert!(((n1 - 1) as f32 - page).abs() <= 1.0, "点下面的空槽翻了 {} 行，一屏是 {page:.2} 行", n1 - 1);

    let t = thumb(&r, p);
    let above = (lv.y + t.y) / 2.0;
    assert!(t.y - lv.y > 4.0, "滑块上面没有空槽：{t:?}");
    cmd(&mut r, &format!("clickxy {x} {above}"));
    let n2 = first_seen(&r, p);
    note(&format!("RESULT 点滑块上面的空槽 ({x}, {above})：第一行可见的 {n1} → {n2}"));
    assert_eq!(n2, 1, "点上面的空槽没翻回来");

    // 翻过头：在顶上再点上面（这时滑块在顶，点不到上面；点下面翻到底附近再多点几次）
    for _ in 0..80 {
        let t = thumb(&r, p);
        if t.y + t.h >= lv.y + lv.h - 0.5 {
            break;
        }
        let y = (t.y + t.h + lv.y + lv.h) / 2.0;
        cmd(&mut r, &format!("clickxy {x} {y}"));
    }
    let t = thumb(&r, p);
    let v = seen(&r, p);
    let last = v.last().copied().unwrap();
    note(&format!(
        "RESULT 一屏一屏翻到底：最后看得见第 {} 行，底边 {}，列表底边 {}",
        last.0,
        last.1.y + last.1.h,
        lv.y + lv.h
    ));
    assert_eq!(last.0, 1000, "翻到底看不见第 1000 行");
    assert!((last.1.y + last.1.h - lv.y - lv.h).abs() < 0.5, "翻过头越界了");
    // 滑块贴底时点它下面那 0 高的槽：点在最后 1 像素上算点在滑块上，不动
    assert!((t.y + t.h - lv.y - lv.h).abs() < 0.5);
    assert_eq!(super::plugui_checks::made(), made0, "点的时候造了新的界面实例");
    r.check_gap();
    r.finish();
}

/// 插件管理的开关照旧点得到：插件多到出滚动条时，量开关右边离列表右边多远（要不小于接鼠标的那 8 像素），
/// 再点开关（点在它的正中和它最右边 1 像素里），都开出启用的确认框。
#[test]
#[ignore]
fn e_list_switch() {
    let mut r = mrig("elsw");
    let u = user(&r);
    for i in 0..30 {
        install_raw(
            &r,
            &u,
            &format!("p{i:02}"),
            &proc_toml(&format!("test.p{i:02}"), &format!("插件{i:02}"), "kit"),
            None,
        );
    }
    up(&mut r);
    r.until("30 个都列出来", 10_000, |r| row(r, 0, "插件29").is_some());
    let c = content(&r, 0);
    let lv = uniq(ui_of(&r).of_type("ListView")).iter().map(Ui::rect).find(|e| inside(e, &c)).unwrap();
    // 有滚动条：列表里贴右边宽 4 的滑块
    let has_bar = uniq(ui_of(&r).of_type("ListView"))
        .iter()
        .find(|e| inside(&Ui::rect(e), &c))
        .unwrap()
        .query_descendants()
        .find_all()
        .iter()
        .map(Ui::rect)
        .any(|b| (b.w - 4.0).abs() < 0.1 && (b.x + b.w - lv.x - lv.w).abs() < 0.5 && b.h >= 23.9);
    assert!(has_bar, "插件多了也没出滚动条");
    for (title, dx) in [("插件00", 0.0), ("插件01", 1.0)] {
        reveal(&mut r, 0, title);
        let s = in_row(&r, 0, title, "Switch").unwrap_or_else(|| panic!("「{title}」这一行没有开关"));
        let gap = lv.x + lv.w - s.x - s.w;
        note(&format!("RESULT 「{title}」的开关 {s:?}，列表 {lv:?}：开关右边离列表右边 {gap}"));
        assert!(gap >= 8.0 - 0.01, "开关离列表右边只有 {gap}，接鼠标的那 8 像素盖住了它");
        // dx=0 点正中；dx=1 点开关最右边那 1 像素
        let x = if dx == 0.0 { s.cx() } else { s.x + s.w - 0.5 };
        cmd(&mut r, &format!("clickxy {x} {}", s.cy()));
        r.until(&format!("「{title}」的确认框开出来"), 3000, |r| cf(r, 0).open);
        note(&format!("RESULT 点「{title}」的开关 ({x}, {})：开出确认框「{}」", s.cy(), cf(&r, 0).title));
        let b = uniq(ui_of(&r).all("确认框:取消")).first().map(Ui::rect).expect("确认框上没有取消");
        click(&mut r, b);
        r.until("确认框关上", 3000, |r| !cf(r, 0).open);
    }
    r.check_gap();
    r.finish();
}
