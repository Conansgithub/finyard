//! 任务 14 的离屏检查：内置插件管理（`finyard.manager`，设计说明 E10）。做法同任务 12、13：
//! 离屏窗口加真的核心、真的插件进程（插件管理、testkit），都标了 `ignore`，由 `scripts/wiring.sh` 一项一项跑。
//! 内置插件照 `scripts/stage.sh` 的摆法摆到临时目录（`Rig::builtin_dir`）。
//! 每一条都写成「承诺不成立时会失败」。看界面的地方读的是插件管理界面实例里的值和元件，不是核心。
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use i_slint_backend_testing::ElementHandle;
use serde_json::{Value as J, json};
use slint::Model;
use slint::platform::Key;

use super::wire_checks::{Rig, note, ps_tagged, testui, ui_of};
use super::*;
use crate::wire;
use finyard_core::plugins::Action;

pub(super) const MGR: &str = "finyard.manager";

// ---------------- 小工具 ----------------

/// 带内置插件（插件管理、两套主题）、照主程序默认排法开的一次检查：分区 0 放着插件管理。
pub(super) fn mrig(name: &str) -> Rig {
    let mut r = Rig::new(name);
    r.builtin = true;
    r.real_default = true;
    r
}

/// 开起来，等插件管理在跑、它的列表里有它自己。
pub(super) fn up(r: &mut Rig) {
    r.open();
    r.until("插件管理在跑、列表里有它自己", 8000, |r| {
        r.state(MGR) == "running" && row(r, 0, "插件管理").is_some()
    });
    // 启动这一段另记一行，好看出编插件管理的界面文件、第一次画它占了多少；它也算进最后的 50 毫秒
    note(&format!(
        "STARTUP 起到插件管理列出来：界面线程两轮之间最长 {:.1} ms，不算编界面文件的那几轮 {:.1} ms",
        r.gap.as_secs_f64() * 1e3,
        r.gap_nc.as_secs_f64() * 1e3
    ));
}

pub(super) fn rows(r: &Rig, pane: u64) -> Vec<J> {
    r.get(pane, "rows").as_array().cloned().unwrap_or_default()
}

/// 界面上的一行（插件管理列表里，按名字）。
pub(super) fn row(r: &Rig, pane: u64, title: &str) -> Option<J> {
    rows(r, pane).into_iter().find(|x| x["group"] == false && x["title"] == title)
}

/// 这一行在哪一组。
pub(super) fn group(r: &Rig, pane: u64, title: &str) -> Option<String> {
    let mut g = None;
    for x in rows(r, pane) {
        if x["group"] == true {
            g = x["gtext"].as_str().map(String::from);
        } else if x["title"] == title {
            return g;
        }
    }
    None
}

/// 各组和组里的行：组名 → 行名。
pub(super) fn groups(r: &Rig, pane: u64) -> Vec<(String, String, Vec<String>)> {
    let mut out: Vec<(String, String, Vec<String>)> = vec![];
    for x in rows(r, pane) {
        if x["group"] == true {
            out.push((x["gtext"].as_str().unwrap().into(), x["gcount"].as_str().unwrap().into(), vec![]));
        } else if let Some(g) = out.last_mut() {
            g.2.push(x["title"].as_str().unwrap().into());
        }
    }
    out
}

pub(super) fn detail(r: &Rig, pane: u64) -> J {
    r.get(pane, "d")
}

pub(super) fn counts(r: &Rig, pane: u64) -> String {
    r.get(pane, "counts").as_str().unwrap_or("").to_string()
}

pub(super) fn uniq(mut v: Vec<ElementHandle>) -> Vec<ElementHandle> {
    let mut seen: Vec<Rect> = vec![];
    v.retain(|e| {
        let rc = Ui::rect(e);
        if seen.contains(&rc) {
            false
        } else {
            seen.push(rc);
            true
        }
    });
    v
}

pub(super) fn inside(rc: &Rect, a: &Rect) -> bool {
    rc.cx() >= a.x && rc.cx() < a.x + a.w && rc.cy() >= a.y && rc.cy() < a.y + a.h
}

/// 分区的内容区：标题栏下面，左右下各缩 4（E1）。
pub(super) fn content(r: &Rig, pane: u64) -> Rect {
    let p = r.app(|a| a.arrange().0.into_iter().find(|p| p.0 == pane).unwrap().1);
    Rect {
        x: p.x + 4.0,
        y: p.y + 32.0,
        w: p.w - 8.0,
        h: p.h - 36.0,
    }
}

/// 插件管理列表里那一行（元件），按名字找，落在这个分区的内容区里、看得见的。
pub(super) fn row_rects(r: &Rig, pane: u64, title: &str) -> Vec<Rect> {
    let u = ui_of(r);
    u.inst(pane);
    let c = content(r, pane);
    let lv = uniq(u.of_type("ListView")).iter().map(Ui::rect).find(|e| inside(e, &c));
    uniq(u.all(title))
        .iter()
        .filter(|e| e.type_name().as_deref() == Some("ListRow"))
        .map(Ui::rect)
        .filter(|rc| inside(rc, &c) && lv.is_none_or(|l| inside(rc, &l)))
        .collect()
}

/// 那一行不在列表看得见的地方时，用滚轮滚过去（先滚到顶，再一格格往下）。
pub(super) fn reveal(r: &mut Rig, pane: u64, title: &str) {
    if !row_rects(r, pane, title).is_empty() {
        return;
    }
    let c = content(r, pane);
    let lv = uniq(ui_of(r).of_type("ListView"))
        .iter()
        .map(Ui::rect)
        .find(|e| inside(e, &c))
        .expect("没有列表");
    r.resume();
    ui_of(r).scroll(lv.cx(), lv.cy(), 100_000.0);
    r.spin(30);
    for _ in 0..200 {
        if !row_rects(r, pane, title).is_empty() {
            return;
        }
        r.resume();
        ui_of(r).scroll(lv.cx(), lv.cy(), -52.0);
        r.spin(10);
    }
    let t: Vec<J> = rows(r, pane).iter().map(|x| x["title"].clone()).collect();
    panic!("滚遍了列表也没看见「{title}」；列表里有 {t:?}");
}

pub(super) fn row_rect(r: &Rig, pane: u64, title: &str) -> Rect {
    let v = row_rects(r, pane, title);
    assert_eq!(v.len(), 1, "分区 {pane} 里「{title}」这一行找到 {} 个", v.len());
    v[0]
}

/// 一行里某种元件（开关、按钮）。
pub(super) fn in_row(r: &Rig, pane: u64, title: &str, ty: &str) -> Option<Rect> {
    let rr = row_rect(r, pane, title);
    uniq(ui_of(r).of_type(ty)).iter().map(Ui::rect).find(|e| inside(e, &rr))
}

pub(super) fn click(r: &mut Rig, rc: Rect) {
    r.resume();
    ui_of(r).click(rc.cx(), rc.cy());
}

pub(super) fn click_switch(r: &mut Rig, pane: u64, title: &str) {
    let s = in_row(r, pane, title, "Switch").unwrap_or_else(|| panic!("「{title}」这一行没有开关"));
    click(r, s);
}

/// 点一行（点在名字上，不点开关）。
pub(super) fn select(r: &mut Rig, pane: u64, title: &str) {
    reveal(r, pane, title);
    let rr = row_rect(r, pane, title);
    r.resume();
    ui_of(r).click(rr.x + 40.0, rr.cy());
    r.until(&format!("选中「{title}」"), 2000, |r| detail(r, pane)["name"] == title);
}

/// 详情（列表右边）里的按钮，按字找。
pub(super) fn detail_button(r: &Rig, pane: u64, text: &str) -> Option<Rect> {
    let c = content(r, pane);
    let list_right = c.x + 4.0 + 372.0f32.min((c.w - 16.0) / 2.0);
    uniq(ui_of(r).all(text))
        .iter()
        .filter(|e| e.type_name().as_deref() == Some("Button"))
        .map(Ui::rect)
        .find(|e| inside(e, &c) && e.x > list_right)
}

pub(super) fn cf(r: &Rig, pane: u64) -> crate::ConfirmData {
    ui_of(r).chrome(pane).cf
}

/// 装一个插件：清单自己给（`toml` 里不用写 exec 的参数，标记由这里加），testkit 硬链接进 `bin/`。
pub(super) fn install_raw(r: &Rig, base: &Path, dir: &str, toml: &str, ui: Option<&str>) -> PathBuf {
    let d = base.join(dir);
    std::fs::create_dir_all(d.join("bin")).unwrap();
    let exe = d.join("bin/testkit");
    if std::fs::hard_link(super::wire_checks::bin("testkit"), &exe).is_err() {
        std::fs::copy(super::wire_checks::bin("testkit"), &exe).unwrap();
    }
    if let Some(ui) = ui {
        std::fs::create_dir_all(d.join("ui")).unwrap();
        std::fs::copy(testui(ui), d.join("ui/main.slint")).unwrap();
    }
    std::fs::write(d.join("plugin.toml"), toml.replace("@TAG@", &r.tag)).unwrap();
    d
}

/// 带界面的 testkit 插件的清单。
pub(super) fn ui_toml(id: &str, name: &str, role: &str) -> String {
    format!(
        "id = \"{id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\nauthor = \"测试\"\ndescription = \"测试用的 {role}\"\nprotocol = 1\n\n[process]\nexec = \"bin/testkit\"\nargs = [\"{role}\", \"@TAG@\"]\n\n[ui]\nfile = \"ui/main.slint\"\nmin_width = 200\nmin_height = 120\n"
    )
}

/// 只有进程的 testkit 插件的清单。
pub(super) fn proc_toml(id: &str, name: &str, role: &str) -> String {
    format!("id = \"{id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\nprotocol = 1\n\n[process]\nexec = \"bin/testkit\"\nargs = [\"{role}\", \"@TAG@\"]\n")
}

fn theme_toml(id: &str, name: &str) -> String {
    format!("id = \"{id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[theme]\nfile = \"theme.toml\"\n")
}

pub(super) fn user(r: &Rig) -> PathBuf {
    r.home.join("plugins")
}

/// 这个插件文件夹下的进程（命令行里带着这次的标记和文件夹路径）。
fn procs_of(r: &Rig, dir: &str) -> usize {
    let needle = format!("/plugins/{dir}/bin/");
    ps_tagged(&r.tag).iter().filter(|(_, c)| c.contains(&needle)).count()
}

/// 插件管理发过的某个方法的 call 次数。
pub(super) fn calls(r: &Rig, method: &str) -> u64 {
    r.app(|a| {
        a.core
            .as_ref()
            .unwrap()
            .plugs
            .call_counts()
            .into_iter()
            .filter(|((id, m), _)| id == MGR && (method.is_empty() || m == method))
            .map(|(_, n)| n)
            .sum()
    })
}

fn all_calls(r: &Rig) -> BTreeMap<(String, String), u64> {
    r.app(|a| a.core.as_ref().unwrap().plugs.call_counts())
}

pub(super) fn notes(r: &Rig) -> Vec<(String, String)> {
    r.app(|a| a.notes.list.iter().map(|n| (n.from.clone(), n.text.clone())).collect())
}

pub(super) fn set_theme(r: &mut Rig, id: &str) {
    let want = theme_of(id).color("desk").unwrap();
    r.app(|a| a.core.as_ref().unwrap().plugs.set_theme(id));
    r.until("换主题", 5000, |r| {
        let c = r.ui().ui.global::<crate::Theme>().get_desk();
        (((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32) == want
    });
}

/// 窗口画面的彩色像素（E9 的数法）。
pub(super) fn colored(r: &mut Rig) -> super::pixels::Count {
    r.spin(150);
    r.ui().shot().pixels()
}

/// 等插件管理的界面把一个插件放进某一组。
pub(super) fn wait_group(r: &mut Rig, pane: u64, title: &str, g: &str, ms: u64) -> Duration {
    r.until(&format!("「{title}」到「{g}」一组"), ms, |r| group(r, pane, title).as_deref() == Some(g))
}

/// 点开一个已发现插件的开关，等确认框开出来。
pub(super) fn ask_enable(r: &mut Rig, pane: u64, title: &str) {
    click_switch(r, pane, title);
    r.until(&format!("「{title}」的确认框开出来"), 3000, |r| cf(r, pane).open);
}

/// 视图里的元件（库里的几种），看得见的：在列表、日志框里滚出去的不算。
pub(super) fn visible_parts(r: &Rig, pane: u64) -> Vec<(String, Rect, String, Option<Rect>)> {
    let c = content(r, pane);
    // 这个视图的元件：从插件界面的根 Main（大小就是这个分区的内容区）往下找，分区标题栏、别的分区都不在里面
    let main = uniq(ui_of(r).of_type("Main"))
        .into_iter()
        .find(|e| {
            let m = Ui::rect(e);
            (m.x - c.x).abs() < 0.5 && (m.y - c.y).abs() < 0.5 && (m.w - c.w).abs() < 0.5
        })
        .expect("找不到这个分区里插件界面的根");
    let q = |t: &str| uniq(main.query_descendants().match_type_name(t).find_all());
    let clips: Vec<(Rect, Vec<Rect>)> = ["ListView", "LogView"]
        .iter()
        .flat_map(|t| q(t))
        .map(|e| (Ui::rect(&e), e.query_descendants().find_all().iter().map(Ui::rect).collect()))
        .collect();
    let mut out = vec![];
    for ty in ["Label", "Button", "Switch", "StatusMark", "GroupLabel", "Card", "LogView", "ListView", "Kv"] {
        for e in q(ty) {
            let rc = Ui::rect(&e);
            if e.computed_opacity() == 0.0 || rc.w <= 0.0 || rc.h <= 0.0 {
                continue;
            }
            let holder = clips.iter().find(|(k, kids)| *k != rc && kids.contains(&rc)).map(|c| c.0);
            let text = e.accessible_label().map(|s| s.to_string()).unwrap_or_default();
            out.push((ty.to_string(), rc, text, holder));
        }
    }
    out
}

/// 每个元件都在内容区里，字（Label）互相不叠。返回查了几个元件。
pub(super) fn layout_ok(r: &Rig, pane: u64, what: &str) -> usize {
    let c = content(r, pane);
    let parts = visible_parts(r, pane);
    let fits = |rc: &Rect, a: &Rect| rc.x >= a.x - 0.5 && rc.y >= a.y - 0.5 && rc.x + rc.w <= a.x + a.w + 0.5 && rc.y + rc.h <= a.y + a.h + 0.5;
    let mut shown = vec![];
    for (ty, rc, t, holder) in &parts {
        match holder {
            // 框里的：横着要在框里；竖着滚出框的不算画出来
            Some(k) => {
                assert!(
                    rc.x >= k.x - 0.5 && rc.x + rc.w <= k.x + k.w + 0.5,
                    "[{what}] {ty}「{t}」{rc:?} 横着出了框 {k:?}"
                );
                if rc.y >= k.y - 0.5 && rc.y + rc.h <= k.y + k.h + 0.5 {
                    shown.push((ty, rc, t));
                }
            }
            // 这个视图里画出来的元件：有一边在内容区外面就不行
            None => {
                assert!(fits(rc, &c), "[{what}] {ty}「{t}」{rc:?} 有一边在内容区 {c:?} 外面");
                shown.push((ty, rc, t));
            }
        }
    }
    let labels: Vec<_> = shown.iter().filter(|p| p.0 == "Label" && !p.2.is_empty()).collect();
    for (i, a) in labels.iter().enumerate() {
        for b in &labels[i + 1..] {
            let (x, y) = (a.1, b.1);
            let ox = x.x.max(y.x) < (x.x + x.w).min(y.x + y.w) - 0.5;
            let oy = x.y.max(y.y) < (x.y + x.h).min(y.y + y.h) - 0.5;
            if ox && oy && x != y {
                panic!("[{what}] 字叠在一起：「{}」{x:?} 和「{}」{y:?}", a.2, b.2);
            }
        }
    }
    parts.len()
}

// ---------------- 检查 ----------------

/// 第一次打开：一块分区放着插件管理；在跑 2（插件管理、示例插件）、主题 2；浅色正在用带对勾，深色带「用这套」；顶上那行数对；两套主题下彩色 0。
#[test]
#[ignore]
fn m_first_open() {
    let mut r = mrig("mfirst");
    up(&mut r);
    let panes = r.app(|a| a.panes.clone());
    assert_eq!(
        panes.into_iter().collect::<Vec<_>>(),
        vec![(0, MGR.to_string())],
        "第一次打开不是一块分区放插件管理"
    );
    assert_eq!(r.app(|a| a.pane_ui(0)), 1, "分区不是在显示插件管理的界面");
    r.until("列表齐了", 3000, |r| groups(r, 0).len() == 2);
    let g = groups(&r, 0);
    note(&format!("RESULT 第一次打开：组 {g:?}，顶上「{}」", counts(&r, 0)));
    assert_eq!(
        g,
        vec![
            ("在跑".to_string(), "2".to_string(), vec!["插件管理".to_string(), "示例插件".to_string()]),
            ("主题".to_string(), "2".to_string(), vec!["浅色".to_string(), "深色".to_string()])
        ]
    );
    assert_eq!(counts(&r, 0), "4 个 · 2 个在跑");
    let light = row(&r, 0, "浅色").unwrap();
    let dark = row(&r, 0, "深色").unwrap();
    assert_eq!(
        (light["status"].as_i64(), light["button"].as_str()),
        (Some(3), Some("")),
        "浅色正在用：要对勾、没有按钮"
    );
    assert_eq!(
        (dark["status"].as_i64(), dark["button"].as_str()),
        (Some(2), Some("用这套")),
        "深色要有「用这套」"
    );
    assert!(in_row(&r, 0, "深色", "Button").is_some() && in_row(&r, 0, "浅色", "Button").is_none());
    // 固定的插件（任务 15 追加）：自己那一行不画开关
    let mine = row(&r, 0, "插件管理").unwrap();
    assert_eq!(mine["sw"].as_bool(), Some(false), "自己那一行不该有开关");
    assert!(in_row(&r, 0, "插件管理", "Switch").is_none(), "自己那一行画了开关");
    let c1 = colored(&mut r);
    set_theme(&mut r, "finyard.dark");
    r.until("深色那一行带对勾", 3000, |r| row(r, 0, "深色").is_some_and(|x| x["status"] == 3));
    let c2 = colored(&mut r);
    note(&format!("RESULT 彩色像素：浅色 {}，深色 {}", c1.colored, c2.colored));
    assert_eq!((c1.colored, c2.colored), (0, 0), "没有事时有彩色");
    r.check_gap();
    r.finish();
}

/// 放进新插件：mv 进用户插件目录，2 秒内插件管理的界面上「等你」一组有它（每 50 毫秒查界面）；之后 10 秒没有它的进程；整窗彩色只有松绿。
#[test]
#[ignore]
fn m_dropin() {
    let mut r = mrig("mdrop");
    up(&mut r);
    let stage = r.home.join("stage");
    install_raw(&r, &stage, "drop", &ui_toml("test.drop", "放进来的", "form"), Some("form.slint"));
    r.spin(300);
    let t0 = Instant::now();
    std::fs::rename(stage.join("drop"), user(&r).join("drop")).unwrap();
    // 界面线程照常一轮一轮转，每 50 毫秒看一次界面
    r.resume();
    let mut looked = Instant::now();
    loop {
        r.round();
        if looked.elapsed() >= Duration::from_millis(50) {
            looked = Instant::now();
            if group(&r, 0, "放进来的").as_deref() == Some("等你") {
                break;
            }
            // 看界面是测试自己的事，同 Rig::until：不算进两轮之间的间隔
            r.last += looked.elapsed();
        }
        assert!(t0.elapsed() < Duration::from_secs(2), "2 秒内没出现在「等你」：{:?}", groups(&r, 0));
        std::thread::sleep(Duration::from_millis(4));
    }
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    let x = row(&r, 0, "放进来的").unwrap();
    assert_eq!(
        (x["sub"].as_str(), x["hl"].as_str(), x["on"].as_bool()),
        (Some("新放进来的"), Some("等你启用"), Some(false))
    );
    note(&format!("RESULT mv 到界面上「等你」一组有它 {ms:.1} ms（限 2000，每 50 ms 查一次界面）"));
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        r.spin(500);
        assert_eq!(procs_of(&r, "drop"), 0, "没启用就起了进程");
        // 跑 ps 是测试自己的时间，不算界面线程的
        r.resume();
    }
    let c = colored(&mut r);
    note(&format!(
        "RESULT 之后 10 秒没有它的进程；整窗彩色 {}：松绿 {}，朱红 {}，第三种 {}",
        c.colored, c.green, c.red, c.third
    ));
    assert!(c.green > 0 && c.red == 0 && c.third == 0, "彩色不只松绿：{c:?}");
    r.check_gap();
    r.finish();
}

/// 启用前问一声：点开关弹确认框（来源、标题、正文三行、完整路径）；取消、Esc 都不起；再点答启用到在跑。
/// 加上详情里的「启用」走同一个确认框。
#[test]
#[ignore]
fn m_confirm_enable() {
    let mut r = mrig("mask");
    up(&mut r);
    let d = install_raw(&r, &user(&r), "asky", &ui_toml("test.asky", "要问的", "form"), Some("form.slint"));
    wait_group(&mut r, 0, "要问的", "等你", 3000);
    ask_enable(&mut r, 0, "要问的");
    let c = cf(&r, 0);
    let text = c.text.to_string();
    let lines: Vec<&str> = text.lines().collect();
    note(&format!(
        "RESULT 确认框：来自「{}」，标题「{}」，正文 {lines:?}，按钮 {:?}",
        c.from,
        c.title,
        c.buttons.iter().collect::<Vec<_>>()
    ));
    assert_eq!(c.from.as_str(), "插件管理");
    assert_eq!(c.title.as_str(), "启用「要问的」？");
    assert_eq!(
        lines,
        vec![
            "它是一个独立的程序。启用以后，它能读写你电脑上的文件，也能上网。".to_string(),
            "作者：测试".to_string(),
            format!("文件夹：{}", d.display())
        ]
    );
    assert_eq!(c.buttons.iter().map(|b| b.to_string()).collect::<Vec<_>>(), vec!["启用", "取消"]);
    assert_eq!((c.danger, c.cancel, c.default), (-1, 1, 0));
    // 取消：点「取消」
    let u = ui_of(&r);
    let b = uniq(u.all("确认框:取消")).first().map(Ui::rect).expect("确认框上没有取消");
    click(&mut r, b);
    r.until("确认框关了", 2000, |r| !cf(r, 0).open);
    r.spin(1500);
    assert_eq!((r.state("test.asky"), procs_of(&r, "asky")), ("discovered".to_string(), 0), "取消以后起了");
    assert_eq!(row(&r, 0, "要问的").unwrap()["on"], false, "取消以后开关没回到关着");
    note("RESULT 点取消：没有进程，还是已发现，开关关着");
    // Esc
    ask_enable(&mut r, 0, "要问的");
    ui_of(&r).key(Key::Escape);
    r.until("确认框关了", 2000, |r| !cf(r, 0).open);
    r.spin(1500);
    assert_eq!((r.state("test.asky"), procs_of(&r, "asky")), ("discovered".to_string(), 0), "Esc 以后起了");
    assert_eq!(row(&r, 0, "要问的").unwrap()["on"], false, "Esc 以后开关没回到关着");
    note("RESULT 按 Esc：没有进程，还是已发现，开关关着");
    // 详情里的「启用」走同一个确认框
    select(&mut r, 0, "要问的");
    let d0 = detail(&r, 0);
    assert_eq!(
        (d0["card"].as_i64(), d0["ctitle"].as_str(), d0["b1"].as_str(), d0["b1kind"].as_i64()),
        (Some(1), Some("等你启用"), Some("启用"), Some(2))
    );
    assert_eq!(d0["ctext"], "新放进来的，还没有运行过。");
    let b = detail_button(&r, 0, "启用").expect("详情里没有启用");
    click(&mut r, b);
    r.until("详情里的启用开出确认框", 3000, |r| cf(r, 0).open);
    assert_eq!(cf(&r, 0).title.as_str(), "启用「要问的」？");
    note("RESULT 详情里是等你的卡片，点「启用」开出同一个确认框");
    // 答启用：回车（圈着的是启用）
    ui_of(&r).key(Key::Return);
    wait_group(&mut r, 0, "要问的", "在跑", 5000);
    r.until("在跑", 5000, |r| {
        r.state("test.asky") == "running" && row(r, 0, "要问的").is_some_and(|x| x["status"] == 0)
    });
    assert_eq!(procs_of(&r, "asky"), 1);
    note("RESULT 答启用：到在跑，这一行到了「在跑」一组");
    r.check_gap();
    r.finish();
}

/// 任务 18（审查 5-1）：确认框和被确认的那一份绑住。框开着时把文件夹换成另一个同 id 的（作者、路径不同），答「启用」：
/// 不启用，插件管理弹一条通知条。同一个文件夹里换了作者，同样。不换的照旧启用（`m_confirm_enable`）。
#[test]
#[ignore]
fn m_confirm_bound() {
    let mut r = mrig("mbound");
    up(&mut r);
    let toml = |author: &str| ui_toml("test.same", "同名的", "form").replace("author = \"测试\"", &format!("author = \"{author}\""));
    let a = install_raw(&r, &user(&r), "aa", &toml("甲"), Some("form.slint"));
    wait_group(&mut r, 0, "同名的", "等你", 3000);
    ask_enable(&mut r, 0, "同名的");
    assert!(cf(&r, 0).text.contains("作者：甲"));
    std::fs::remove_dir_all(&a).unwrap();
    install_raw(&r, &user(&r), "bb", &toml("乙"), Some("form.slint"));
    r.until("核心认出换成了 bb", 5000, |r| r.rec("test.same")["dir"] == "bb");
    assert!(cf(&r, 0).open, "换了文件夹，框没了");
    ui_of(&r).key(Key::Return);
    let changed = |r: &Rig| notes(r).iter().filter(|(_, t)| t.contains("插件在确认期间变了")).count();
    r.until("通知条说变了", 5000, |r| changed(r) == 1);
    r.spin(1500);
    note(&format!(
        "RESULT 框上是 aa（作者甲），答之前换成 bb（作者乙）：状态 {}，进程 {} 个，通知条 {:?}",
        r.state("test.same"),
        procs_of(&r, "bb"),
        notes(&r)
    ));
    assert_eq!((r.state("test.same"), procs_of(&r, "bb")), ("discovered".to_string(), 0), "启用了换过的那一份");
    // 同一个文件夹，换了作者
    ask_enable(&mut r, 0, "同名的");
    assert!(cf(&r, 0).text.contains("作者：乙"));
    std::fs::write(user(&r).join("bb/plugin.toml"), toml("丙").replace("@TAG@", &r.tag)).unwrap();
    r.until("核心认出作者变了", 5000, |r| r.rec("test.same")["author"] == "丙");
    ui_of(&r).key(Key::Return);
    r.until("又一条通知条", 5000, |r| changed(r) == 2);
    r.spin(1500);
    assert_eq!((r.state("test.same"), procs_of(&r, "bb")), ("discovered".to_string(), 0), "启用了改过的那一份");
    note("RESULT 同一个文件夹换了作者：同样不启用，又一条通知条");
    r.check_gap();
    r.finish();
}

/// 不该问的不问：停用再启用不弹；内置的停用再启用不弹；只有数据的用户主题第一次启用要弹，正文第一行是「只有主题数据」。
#[test]
#[ignore]
fn m_no_ask() {
    let mut r = mrig("mnoask");
    // 内置来源的带进程插件：摆进内置目录
    let b = r.builtin_dir();
    install_raw(&r, &b, "bkit", &ui_toml("test.bkit", "内置的", "form"), Some("form.slint"));
    install_raw(&r, &user(&r), "uk", &ui_toml("test.uk", "用户的", "form"), Some("form.slint"));
    let t = user(&r).join("mytheme");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::copy(repo().join("plugins/dark/theme.toml"), t.join("theme.toml")).unwrap();
    std::fs::write(t.join("plugin.toml"), theme_toml("test.mytheme", "我的主题")).unwrap();
    up(&mut r);
    r.until("内置的在跑", 5000, |r| row(r, 0, "内置的").is_some_and(|x| x["status"] == 0));
    let title = "内置的";
    click_switch(&mut r, 0, title);
    wait_group(&mut r, 0, title, "已停", 5000);
    click_switch(&mut r, 0, title);
    r.spin(300);
    assert!(!cf(&r, 0).open, "{title}：停用再启用弹了确认框");
    wait_group(&mut r, 0, title, "在跑", 5000);
    note("RESULT 内置的插件停用再启用：没弹");
    // 用户的：第一次要问；之后停用再启用不问
    wait_group(&mut r, 0, "用户的", "等你", 3000);
    ask_enable(&mut r, 0, "用户的");
    ui_of(&r).key(Key::Return);
    r.until("用户的在跑", 5000, |r| r.state("test.uk") == "running");
    click_switch(&mut r, 0, "用户的");
    wait_group(&mut r, 0, "用户的", "已停", 5000);
    click_switch(&mut r, 0, "用户的");
    r.spin(300);
    assert!(!cf(&r, 0).open, "停用再启用弹了确认框");
    r.until("用户的在跑", 5000, |r| r.state("test.uk") == "running");
    note("RESULT 你停用的再启用：没弹");
    // 用户主题第一次启用
    wait_group(&mut r, 0, "我的主题", "等你", 3000);
    ask_enable(&mut r, 0, "我的主题");
    let first = cf(&r, 0).text.lines().next().unwrap_or("").to_string();
    note(&format!("RESULT 用户主题第一次启用：弹了，正文第一行「{first}」"));
    assert_eq!(first, "它只有主题数据，不带程序。");
    ui_of(&r).key(Key::Return);
    wait_group(&mut r, 0, "我的主题", "主题", 5000);
    r.check_gap();
    r.finish();
}

/// 停用、重启：关掉开关进程没了、到「已停」写「你停用的」；选中点「重启」代次加 1、进程号变了、界面上的「进程」跟着变。
/// 不能停的：插件管理自己那一行的开关点了不发任何 call。内存和进程：数对得上，停用以后写「没在跑」。
#[test]
#[ignore]
fn m_stop_restart() {
    let mut r = mrig("mstop");
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    r.until("小插件在跑", 5000, |r| {
        r.state("test.kit") == "running" && group(r, 0, "小插件").as_deref() == Some("在跑")
    });
    // 内存和进程
    select(&mut r, 0, "小插件");
    let pid = r.pid("test.kit");
    r.until("详情的进程一行", 3000, |r| {
        detail(r, 0)["proc"].as_str().is_some_and(|p| p.contains(&pid.to_string()))
    });
    let d = detail(&r, 0);
    assert_eq!(d["proc"], format!("进程号 {pid} · 第 {} 代", r.generation("test.kit")));
    // 等一次 5 秒的问询，内存显示出来，和自己量的比
    r.until("内存显示出数", 7000, |r| detail(r, 0)["mem"].as_str().is_some_and(|m| m.ends_with("MB")));
    // 刚起来那一下量到的数还没长上去：再等一次问询，拿进程起稳以后的数比
    r.spin(5500);
    assert_eq!(r.pid("test.kit"), pid, "等的时候小插件换了进程");
    let shown: f64 = detail(&r, 0)["mem"].as_str().unwrap().trim_end_matches(" MB").parse().unwrap();
    let real = finyard_core::procinfo::footprint(pid).unwrap() as f64 / 1048576.0;
    note(&format!("RESULT 内存：界面 {shown} MB，自己量的 {real:.2} MB；进程「{}」", d["proc"]));
    assert!((shown - real).abs() <= 0.5, "内存差 {:.2} MB", (shown - real).abs());
    // 重启
    let g = r.generation("test.kit");
    let b = detail_button(&r, 0, "重启").expect("在跑的详情里没有重启");
    click(&mut r, b);
    r.until("新一代在跑", 5000, |r| {
        r.generation("test.kit") == g + 1 && r.state("test.kit") == "running"
    });
    let pid2 = r.pid("test.kit");
    assert_ne!(pid, pid2, "重启后进程号没变");
    r.until("界面上的进程跟着变", 3000, |r| {
        detail(r, 0)["proc"] == format!("进程号 {pid2} · 第 {} 代", g + 1)
    });
    note(&format!("RESULT 重启：第 {g} 代 → 第 {} 代，进程号 {pid} → {pid2}，界面上跟着变", g + 1));
    // 停用
    click_switch(&mut r, 0, "小插件");
    wait_group(&mut r, 0, "小插件", "已停", 5000);
    r.until("停了", 5000, |r| r.state("test.kit") == "stopped");
    assert_eq!(procs_of(&r, "kit"), 0, "停用以后还有进程");
    assert_eq!(row(&r, 0, "小插件").unwrap()["sub"], "你停用的");
    r.until("详情写没在跑", 3000, |r| {
        detail(r, 0)["mem"] == "没在跑" && detail(r, 0)["proc"] == "没在跑"
    });
    note("RESULT 停用：进程没了，在「已停」，写「你停用的」；内存、进程两行都写「没在跑」");
    // 不能停的（任务 15 追加：固定的插件不画开关）：开关原来的位置点一下，什么都不发
    let before = all_calls(&r);
    assert!(in_row(&r, 0, "插件管理", "Switch").is_none(), "自己那一行画了开关");
    let rr = row_rect(&r, 0, "插件管理");
    click(
        &mut r,
        Rect {
            x: rr.x + rr.w - 44.0,
            y: rr.y + 14.0,
            w: 40.0,
            h: 24.0,
        },
    );
    r.spin(400);
    let after = all_calls(&r);
    let acts = |m: &BTreeMap<(String, String), u64>| {
        m.iter()
            .filter(|((_, x), _)| matches!(x.as_str(), "enable" | "disable" | "restart"))
            .map(|(_, n)| n)
            .sum::<u64>()
    };
    assert_eq!(acts(&before), acts(&after), "点了插件管理自己的开关，发出了动作");
    let other: u64 = after.iter().filter(|((_, m), _)| m != "list" && m != "logs").map(|(_, n)| *n).sum::<u64>()
        - before.iter().filter(|((_, m), _)| m != "list" && m != "logs").map(|(_, n)| *n).sum::<u64>();
    assert_eq!(other, 0, "点了插件管理自己的开关，发出了 call");
    assert_eq!(r.state(MGR), "running");
    note("RESULT 插件管理自己那一行没有开关；点原来开关的位置没有发 call（定时的 list、logs 除外），还在跑");
    r.check_gap();
    r.finish();
}

/// 手脚要快：点开关到那一行显示成新状态 ≤ 0.3 秒；握手慢的插件，那 1 秒里那一行是启动中，别的行照常选得中。
#[test]
#[ignore]
fn m_fast() {
    let mut r = mrig("mfast");
    install_raw(&r, &user(&r), "slow", &ui_toml("test.slow", "慢的", "slow"), Some("ticker.slint"));
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.slow":{"enabled":false,"dir":"slow"},"test.kit":{"enabled":true,"dir":"kit"}}}"#,
    )
    .unwrap();
    up(&mut r);
    r.until("两个都到位", 5000, |r| {
        group(r, 0, "慢的").as_deref() == Some("已停") && r.state("test.kit") == "running"
    });
    // 停用：点到那一行显示「已停」。先找好开关在哪，从点下去算起
    let sw = in_row(&r, 0, "小插件", "Switch").unwrap();
    let t = Instant::now();
    click(&mut r, sw);
    r.until("那一行显示已停", 2000, |r| group(r, 0, "小插件").as_deref() == Some("已停"));
    let off = t.elapsed();
    // 启用慢的：点到那一行显示启动中
    let sw = in_row(&r, 0, "慢的", "Switch").unwrap();
    let t = Instant::now();
    click(&mut r, sw);
    r.until("那一行显示启动中", 2000, |r| row(r, 0, "慢的").is_some_and(|x| x["status"] == 1));
    let on = t.elapsed();
    note(&format!(
        "RESULT 点开关到那一行显示新状态：停用 {:.1} ms，启用 {:.1} ms（限 300）",
        off.as_secs_f64() * 1e3,
        on.as_secs_f64() * 1e3
    ));
    assert!(off <= Duration::from_millis(300) && on <= Duration::from_millis(300));
    // 那 1 秒里：还是启动中，别的行选得中
    let t = Instant::now();
    select(&mut r, 0, "浅色");
    let sel = t.elapsed();
    assert!(r.state("test.slow") == "starting", "选别的行时慢的已经不是启动中了：{}", r.state("test.slow"));
    assert_eq!(row(&r, 0, "慢的").unwrap()["status"], 1, "握手那 1 秒里那一行不是启动中");
    note(&format!(
        "RESULT 慢的握手期间：那一行是启动中，选中「浅色」用了 {:.1} ms",
        sel.as_secs_f64() * 1e3
    ));
    assert!(sel <= Duration::from_millis(300));
    r.until("慢的到在跑", 5000, |r| row(r, 0, "慢的").is_some_and(|x| x["status"] == 0));
    r.check_gap();
    r.finish();
}

/// 动作没成（任务 15 追加改）：启用一个界面文件有错的插件，回包是 failed，插件管理不弹；
/// 一共只有 1 条通知条，是主程序那条「出错」：来源是这个插件，正文是原因。那一行在「出了问题」。
#[test]
#[ignore]
fn m_action_failed() {
    let mut r = mrig("mfail");
    install_raw(&r, &user(&r), "bad", &ui_toml("test.bad", "界面坏的", "form"), Some("badui.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.bad":{"enabled":false,"dir":"bad"}}}"#).unwrap();
    up(&mut r);
    wait_group(&mut r, 0, "界面坏的", "已停", 3000);
    click_switch(&mut r, 0, "界面坏的");
    r.until("弹了一条 error 通知", 6000, |r| !notes(r).is_empty());
    wait_group(&mut r, 0, "界面坏的", "出了问题", 3000);
    // 等插件管理收到 failed 的回包，看它有没有再弹
    r.until("启用的回包回来了", 6000, |r| calls(r, "enable") >= 1);
    r.spin(1500);
    let n = notes(&r);
    let lv = r.app(|a| a.notes.list.iter().map(|x| x.level == crate::notice::Level::Error).collect::<Vec<_>>());
    let reason = r.rec("test.bad")["reason"].as_str().unwrap_or("").to_string();
    note(&format!("RESULT 通知条 {n:?}，error={lv:?}；list 的原因「{reason}」"));
    assert_eq!(n.len(), 1, "通知条不是 1 条：{n:?}");
    assert_eq!(n[0], ("界面坏的".to_string(), reason), "不是主程序那条");
    assert_eq!(lv, vec![true]);
    r.check_gap();
    r.finish();
}

/// 出错的插件：flood 到出错，在「出了问题」，第二行有短原因；详情卡片的原因和 list 的 reason 一样；点重启起新一代；点停用到已停。
#[test]
#[ignore]
fn m_error_plugin() {
    let mut r = mrig("merr");
    install_raw(&r, &user(&r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.flood":{"enabled":true,"dir":"flood"}}}"#).unwrap();
    up(&mut r);
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    wait_group(&mut r, 0, "发太多", "出了问题", 3000);
    let x = row(&r, 0, "发太多").unwrap();
    let reason = r.rec("test.flood")["reason"].as_str().unwrap().to_string();
    note(&format!("RESULT 那一行：{} · {}；list 的原因「{reason}」", x["hl"], x["sub"]));
    assert_eq!(x["hl"], "出错");
    assert!(!x["sub"].as_str().unwrap().is_empty(), "第二行没写原因");
    select(&mut r, 0, "发太多");
    let d = detail(&r, 0);
    assert_eq!(
        (d["card"].as_i64(), d["ctext"].as_str()),
        (Some(2), Some(reason.as_str())),
        "卡片里的原因和 list 的不一样"
    );
    assert_eq!(
        (d["b1"].as_str(), d["b1kind"].as_i64(), d["b2"].as_str()),
        (Some("重启"), Some(3), Some("停用"))
    );
    let g = r.generation("test.flood");
    let b = detail_button(&r, 0, "重启").unwrap();
    click(&mut r, b);
    r.until("起了新一代", 5000, |r| r.generation("test.flood") > g);
    note(&format!("RESULT 点重启：第 {g} 代 → 第 {} 代", r.generation("test.flood")));
    r.until("详情还是它", 2000, |r| detail(r, 0)["name"] == "发太多");
    let b = r.until("停用按钮还在（还在出错或在跑）", 25_000, |r| {
        detail_button(r, 0, "停用").is_some() || detail(r, 0)["card"] == 0
    });
    let _ = b;
    match detail_button(&r, 0, "停用") {
        Some(b) => click(&mut r, b),
        None => click_switch(&mut r, 0, "发太多"),
    }
    wait_group(&mut r, 0, "发太多", "已停", 5000);
    r.until("停了", 5000, |r| r.state("test.flood") == "stopped");
    assert_eq!(procs_of(&r, "flood"), 0, "停用以后还有进程");
    note("RESULT 点停用：到已停");
    r.finish();
}

/// 没响应：SIGSTOP 5 秒内到「出了问题」写没响应；SIGCONT 回到在跑。
#[test]
#[ignore]
fn m_hang() {
    let mut r = mrig("mhang");
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    wait_group(&mut r, 0, "小插件", "在跑", 5000);
    r.signal("test.kit", "-STOP");
    let t = wait_group(&mut r, 0, "小插件", "出了问题", 5000);
    assert_eq!(row(&r, 0, "小插件").unwrap()["hl"], "没响应");
    r.signal("test.kit", "-CONT");
    let t2 = wait_group(&mut r, 0, "小插件", "在跑", 5000);
    note(&format!(
        "RESULT SIGSTOP 后 {:.0} ms 到「出了问题」写没响应（限 5000）；SIGCONT 后 {:.0} ms 回到在跑",
        t.as_secs_f64() * 1e3,
        t2.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.finish();
}

/// 不能用的三种：清单有错、重名、不在了都在「出了问题」，没有开关，详情里各有那一句；不在了点停用：这一行没了，
/// settings.json 里没有它的记录，「出了问题」这一组也没了。
#[test]
#[ignore]
fn m_unusable() {
    let mut r = mrig("munuse");
    let u = user(&r);
    std::fs::create_dir_all(u.join("broken")).unwrap();
    std::fs::write(u.join("broken/plugin.toml"), "id = \"test.broken\"\nname = \"坏清单\"\n").unwrap();
    install_raw(&r, &u, "dup1", &ui_toml("test.dup", "重名一", "form"), Some("form.slint"));
    install_raw(&r, &u, "dup2", &ui_toml("test.dup", "重名二", "form"), Some("form.slint"));
    install_raw(&r, &u, "gone", &ui_toml("test.gone", "要删的", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.gone":{"enabled":true,"dir":"gone"}}}"#).unwrap();
    up(&mut r);
    r.until("要删的在跑", 5000, |r| r.state("test.gone") == "running");
    std::fs::remove_dir_all(u.join("gone")).unwrap();
    for (title, word, hint) in [
        ("broken", "清单有错", "改好清单它会自己再认"),
        ("重名一", "重名", "删掉多余的那一份"),
        ("重名二", "重名", "删掉多余的那一份"),
        ("要删的", "不在了", "把文件夹放回来，或者停用它"),
    ] {
        wait_group(&mut r, 0, title, "出了问题", 6000);
        let x = row(&r, 0, title).unwrap();
        assert_eq!((x["hl"].as_str(), x["sw"].as_bool()), (Some(word), Some(false)), "「{title}」");
        select(&mut r, 0, title);
        let d = detail(&r, 0);
        assert_eq!(d["cfix"].as_str(), Some(hint), "「{title}」的详情没有那一句");
        let stop = detail_button(&r, 0, "停用").is_some();
        assert_eq!(stop, word == "不在了", "「{title}」的停用按钮不对");
        note(&format!(
            "RESULT {title}：在「出了问题」，{word}，没有开关，详情「{} / {}」，停用按钮 {stop}",
            d["ctext"].as_str().unwrap(),
            d["cfix"].as_str().unwrap()
        ));
    }
    let b = detail_button(&r, 0, "停用").unwrap();
    click(&mut r, b);
    r.until("不在了那一行没了", 3000, |r| row(r, 0, "要删的").is_none());
    let s = std::fs::read_to_string(r.home.join("settings.json")).unwrap();
    assert!(!s.contains("test.gone"), "settings.json 里还有它：{s}");
    // 剩下的三个还在出了问题；把它们也处理掉，这一组就没了
    std::fs::remove_dir_all(u.join("broken")).unwrap();
    std::fs::remove_dir_all(u.join("dup2")).unwrap();
    r.until("出了问题这一组没了", 5000, |r| !groups(r, 0).iter().any(|g| g.0 == "出了问题"));
    note("RESULT 不在了点停用：这一行没了，settings.json 里没有它；另外两种改好（删掉）以后「出了问题」这一组也没了");
    r.check_gap();
    r.finish();
}

/// 清单变坏只一份：在跑时把清单改坏，list 里这个文件夹只有一份「清单有错」带着 id，没有「不在了」；界面上一行；
/// 它所在的分区是「清单有错」的卡片；改好以后照启用记录又起来。wire.rs 里没有 seen 这个绕法。
#[test]
#[ignore]
fn m_manifest_single() {
    let mut r = mrig("mman");
    let d = install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    let p1 = r.split(0, true);
    r.pick(p1, "test.kit");
    r.until("小插件在跑", 5000, |r| r.state("test.kit") == "running");
    let good = std::fs::read_to_string(d.join("plugin.toml")).unwrap();
    std::fs::write(d.join("plugin.toml"), good.replace("protocol = 1", "protocol = 2")).unwrap();
    r.until("清单有错", 6000, |r| r.state("test.kit") == "manifest_error");
    r.spin(1500);
    let list = r.app(|a| a.core.as_ref().unwrap().plugs.list()).unwrap();
    let mine: Vec<&J> = list.iter().filter(|x| x["id"] == "test.kit" || x["dir"] == "kit").collect();
    note(&format!(
        "RESULT list 里这个文件夹的记录：{:?}",
        mine.iter().map(|x| (x["key"].clone(), x["id"].clone(), x["state"].clone())).collect::<Vec<_>>()
    ));
    assert_eq!(mine.len(), 1, "不是一份");
    assert_eq!((mine[0]["state"].as_str(), mine[0]["id"].as_str()), (Some("manifest_error"), Some("test.kit")));
    let n = rows(&r, 0)
        .iter()
        .filter(|x| x["group"] == false && (x["title"] == "kit" || x["title"] == "小插件"))
        .count();
    assert_eq!(n, 1, "界面上不是一行");
    assert_eq!(group(&r, 0, "kit").as_deref(), Some("出了问题"));
    let c = ui_of(&r).chrome(p1);
    assert!(c.bad && c.head.as_str() == "清单有错", "分区显示的不是清单有错的卡片：{} {}", c.head, c.note);
    note(&format!("RESULT 界面上一行，在「出了问题」；分区 {p1} 是「{}」的卡片", c.head));
    std::fs::write(d.join("plugin.toml"), &good).unwrap();
    r.until("改好以后又在跑", 8000, |r| r.state("test.kit") == "running");
    note("RESULT 清单改好：照启用记录又起来了");
    let src = std::fs::read_to_string(repo().join("crates/finyard-app/src/wire.rs")).unwrap();
    assert!(!src.contains("seen:") && !src.contains(".seen"), "wire.rs 里还有 seen");
    note("RESULT wire.rs 里没有 seen");
    r.check_gap();
    r.finish();
}

/// 换主题：点深色的「用这套」：整窗桌面色换成深色，对勾到深色那一行，settings.json 里的主题变了；正在用的那一套没有按钮。
#[test]
#[ignore]
fn m_theme() {
    let mut r = mrig("mtheme");
    up(&mut r);
    let b = in_row(&r, 0, "深色", "Button").expect("深色那一行没有按钮");
    click(&mut r, b);
    let want = theme_of("finyard.dark").color("desk").unwrap();
    r.until("深色", 5000, |r| {
        r.app(|a| a.theme.color("desk")) == Some(want) && row(r, 0, "深色").is_some_and(|x| x["status"] == 3)
    });
    r.spin(200);
    let s = r.ui().shot();
    let px = s.px(1, 1);
    let got = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32;
    assert_eq!(got, want, "窗口角上的桌面色不是深色的");
    assert!(in_row(&r, 0, "深色", "Button").is_none() && in_row(&r, 0, "浅色", "Button").is_some());
    let set = std::fs::read_to_string(r.home.join("settings.json")).unwrap();
    assert!(set.contains("\"finyard.dark\""), "settings.json：{set}");
    note(&format!(
        "RESULT 点「用这套」：桌面色 #{got:06X}，对勾在深色，按钮在浅色，settings.json 的主题是 finyard.dark"
    ));
    r.check_gap();
    r.finish();
}

/// 日志：最后一行和日志文件一样；往上滚看到更早的；停在底下时新写的 6 秒内出现；往上翻过以后再写，界面不动。
#[test]
#[ignore]
fn m_log() {
    let mut r = mrig("mlog");
    install_raw(&r, &user(&r), "chat", &proc_toml("test.chat", "话多的", "chatter"), None);
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.chat":{"enabled":true,"dir":"chat"}}}"#).unwrap();
    up(&mut r);
    r.until("话多的在跑", 5000, |r| r.state("test.chat") == "running");
    r.spin(2500);
    select(&mut r, 0, "话多的");
    let file_last = |r: &Rig| -> String {
        let t = r.plugin_log("test.chat");
        let l = t.lines().rfind(|l| !l.contains("[主程序]")).unwrap_or("").to_string();
        l.split_once(' ').map_or(l.clone(), |x| x.1.to_string())
    };
    let ui_lines = |r: &Rig| -> Vec<String> {
        r.get(0, "log")
            .as_array()
            .map(|a| a.iter().map(|l| l["text"].as_str().unwrap_or("").to_string()).collect())
            .unwrap_or_default()
    };
    let shown = |r: &Rig| -> Vec<String> {
        let u = ui_of(r);
        u.inst(0);
        let Some(lv) = uniq(u.of_type("LogView")).first().map(Ui::rect) else {
            return vec![];
        };
        let mut v: Vec<(f32, String)> = uniq(u.of_type("Label"))
            .iter()
            .filter_map(|e| {
                let rc = Ui::rect(e);
                let t = e.accessible_label()?.to_string();
                (rc.x >= lv.x && rc.x < lv.x + lv.w && rc.cy() > lv.y && rc.cy() < lv.y + lv.h && t.contains("chatter")).then_some((rc.y, t))
            })
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v.into_iter().map(|x| x.1).collect()
    };
    r.until("日志的最后一行和文件的一样", 8000, |r| {
        let l = ui_lines(r);
        !l.is_empty() && l.last().cloned() == Some(file_last(r)) && shown(r).last() == l.last()
    });
    let n = ui_lines(&r).len();
    note(&format!("RESULT 日志 {n} 行，最后一行「{}」和文件的一样，看得见", file_last(&r)));
    assert_eq!(n, 200, "不是最后 200 行");
    // 停在底下：新写一行，6 秒内看得见
    let before = file_last(&r);
    r.until("插件又写了一行", 4000, |r| file_last(r) != before);
    let newest = file_last(&r);
    let t = r.until("新的一行界面上看得见", 6000, |r| shown(r).last() == Some(&newest));
    note(&format!("RESULT 停在底下：新写的一行 {:.0} ms 后看得见（限 6000）", t.as_secs_f64() * 1e3));
    // 往上滚
    let lv = uniq(ui_of(&r).of_type("LogView")).first().map(Ui::rect).unwrap();
    let bottom = shown(&r);
    r.resume();
    ui_of(&r).scroll(lv.cx(), lv.cy(), 200.0);
    r.spin(100);
    let up_lines = shown(&r);
    assert!(up_lines.first() < bottom.first() || up_lines.first() != bottom.first(), "往上滚看到的没变");
    assert!(!up_lines.contains(bottom.last().unwrap()), "往上滚了最后一行还在");
    note(&format!("RESULT 往上滚：看到的从「{}」变成「{}」", bottom[0], up_lines[0]));
    // 往上翻过以后再写：界面不动
    let before = file_last(&r);
    r.until("插件又写了一行", 4000, |r| file_last(r) != before);
    let newest = file_last(&r);
    // 插件 2 秒写一行、管理 5 秒拉一次，拿到时最后一行可能已经更新了，所以看包不包含
    r.until("插件管理拿到了新的一批", 7000, |r| ui_lines(r).contains(&newest));
    r.spin(300);
    assert_eq!(shown(&r), up_lines, "往上翻过以后新写了一行，看到的动了");
    note("RESULT 往上翻过以后再写：看到的那几行不动");
    r.check_gap();
    r.finish();
}

/// 主程序的毛病：插件目录监听失效时顶上多一行写原因，恢复后没了；看门进程 60 秒内死 3 次，多一行写收不掉。
#[test]
#[ignore]
fn m_health() {
    let mut r = mrig("mhealth");
    up(&mut r);
    let health = |r: &Rig| -> Vec<String> {
        r.get(0, "health")
            .as_array()
            .map(|a| a.iter().map(|h| h["text"].as_str().unwrap_or("").to_string()).collect())
            .unwrap_or_default()
    };
    assert!(health(&r).is_empty(), "平时就有毛病：{:?}", health(&r));
    // 插件目录换成一个文件：监听重建不了
    let u = user(&r);
    std::fs::remove_dir_all(&u).unwrap();
    std::fs::write(&u, "不是目录").unwrap();
    let t = r.until("顶上多一行：监听失效", 8000, |r| {
        health(r).iter().any(|h| h.contains("插件目录监听失效"))
    });
    let h = health(&r);
    note(&format!("RESULT 监听失效 {:.0} ms 后顶上一行「{}」", t.as_secs_f64() * 1e3, h[0]));
    let shown = uniq(ui_of(&r).of_type("StatusMark"))
        .iter()
        .filter(|e| inside(&Ui::rect(e), &content(&r, 0)))
        .count();
    assert!(shown >= 1, "顶上没有画出那一行");
    std::fs::remove_file(&u).unwrap();
    std::fs::create_dir_all(&u).unwrap();
    let t = r.until("恢复以后那一行没了", 70_000, |r| health(r).is_empty());
    note(&format!("RESULT 恢复以后 {:.0} ms 那一行没了", t.as_secs_f64() * 1e3));
    // 看门进程 60 秒内死 3 次
    for i in 0..3 {
        let pid = r.until("有看门进程", 8000, |_| wire::WATCHER_PIDS.with(|w| !w.borrow().is_empty()));
        let _ = pid;
        let pid = wire::WATCHER_PIDS.with(|w| *w.borrow().last().unwrap());
        // 核对身份：是这次的看门进程
        let ps = std::process::Command::new("/bin/ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let cmd = String::from_utf8_lossy(&ps.stdout).to_string();
        assert!(cmd.contains("finyard-watcher") && cmd.contains("--watch"), "进程 {pid} 不是看门进程：{cmd}");
        let n0 = wire::WATCHER_PIDS.with(|w| w.borrow().len());
        std::process::Command::new("/bin/kill").args(["-9", &pid.to_string()]).status().unwrap();
        note(&format!("杀第 {} 次看门进程 {pid}", i + 1));
        if i < 2 {
            r.until("起了新的看门进程", 8000, |_| wire::WATCHER_PIDS.with(|w| w.borrow().len()) > n0);
        }
    }
    let t = r.until("顶上多一行：收不掉", 8000, |r| health(r).iter().any(|h| h.contains("收不掉")));
    note(&format!(
        "RESULT 看门进程死 3 次后 {:.0} ms 顶上一行「{}」",
        t.as_secs_f64() * 1e3,
        health(&r).join(" / ")
    ));
    r.check_gap();
    r.finish();
}

/// 另外两种（线程没结束、回收失败）平时造不出来：用 FINYARD_TEST_HEALTH 让核心一开始就记上，证明 health 里有这一项时界面上有这一行。
#[test]
#[ignore]
fn m_health_rows() {
    // SAFETY: 检查一项一个进程（wiring.sh 一次只跑一项），这时还没有别的线程读环境变量。
    unsafe { std::env::set_var("FINYARD_TEST_HEALTH", "thread_stuck,reap") };
    let mut r = mrig("mhrows");
    up(&mut r);
    unsafe { std::env::remove_var("FINYARD_TEST_HEALTH") };
    r.until("两行毛病", 5000, |r| r.get(0, "health").as_array().is_some_and(|a| a.len() == 2));
    let h = r.get(0, "health");
    let marks = uniq(ui_of(&r).of_type("StatusMark"))
        .iter()
        .filter(|e| inside(&Ui::rect(e), &content(&r, 0)))
        .count();
    note(&format!("RESULT health 里两项时界面上：{h}，顶上状态记号 {marks} 个"));
    assert!(h[0]["text"].as_str().unwrap().contains("线程") && h[1]["text"].as_str().unwrap().contains("没收干净"));
    assert!(marks >= 2);
    r.finish();
}

/// 很长的字、很多插件：每一处的字都在自己的格子里、不叠、不出内容区；60 个插件能滚到最后一行，点得中、开关点得到。
#[test]
#[ignore]
fn m_long() {
    let mut r = mrig("mlong");
    let u = user(&r);
    let name: String = "名".repeat(60);
    let desc: String = "说明很长。".repeat(60);
    let author: String = "作者".repeat(50);
    let dir: String = format!("d{}", "x".repeat(200usize.saturating_sub(u.to_string_lossy().len() + 2)));
    let toml = format!(
        "id = \"test.long\"\nname = \"{name}\"\nversion = \"0.1.0\"\nauthor = \"{author}\"\ndescription = \"{desc}\"\nprotocol = 1\n\n[process]\nexec = \"bin/testkit\"\nargs = [\"chatter\", \"long\", \"@TAG@\"]\n"
    );
    let ld = install_raw(&r, &u, &dir, &toml, None);
    // 原因 500 字：exec 指的文件不在
    // 一节文件名最多 255 字节（一个汉字 3 字节），所以分成几节
    let missing: String = vec!["缺".repeat(80); 7].join("/");
    std::fs::create_dir_all(u.join("why")).unwrap();
    std::fs::write(
        u.join("why/plugin.toml"),
        format!("id = \"test.why\"\nname = \"原因长\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"bin/{missing}\"\n"),
    )
    .unwrap();
    for i in 0..58 {
        install_raw(
            &r,
            &u,
            &format!("p{i:02}"),
            &proc_toml(&format!("test.p{i:02}"), &format!("插件{i:02}"), "kit"),
            None,
        );
    }
    std::fs::write(
        r.home.join("settings.json"),
        format!(r#"{{"plugins":{{"test.long":{{"enabled":true,"dir":"{dir}"}}}}}}"#),
    )
    .unwrap();
    up(&mut r);
    r.until("60 多个都列出来", 8000, |r| {
        rows(r, 0).iter().filter(|x| x["group"] == false).count() >= 63
    });
    r.until("长的在跑", 5000, |r| r.state("test.long") == "running");
    note(&format!("RESULT 路径 {} 字", ld.to_string_lossy().chars().count()));
    select(&mut r, 0, &name);
    r.until("长日志", 8000, |r| {
        r.get(0, "log")
            .as_array()
            .is_some_and(|a| a.iter().any(|l| l["text"].as_str().is_some_and(|t| t.chars().count() >= 2000)))
    });
    let n = layout_ok(&r, 0, "长名字的详情、带日志");
    note(&format!(
        "RESULT 长名字、长说明、长作者、长路径、2000 字一行的日志：{n} 个元件都在内容区里，字不叠"
    ));
    // 清单出错的插件读不出名字，列表里写文件夹名
    select(&mut r, 0, "why");
    let why = detail(&r, 0)["ctext"].as_str().unwrap_or("").chars().count();
    note(&format!("RESULT 原因 {why} 字"));
    assert!(why >= 500, "原因只有 {why} 字");
    let n = layout_ok(&r, 0, "原因很长的详情");
    note(&format!("RESULT 原因 {why} 字：{n} 个元件都在内容区里，字不叠"));
    // 滚到最后一行
    let lv = uniq(ui_of(&r).of_type("ListView"))
        .iter()
        .map(Ui::rect)
        .find(|e| inside(e, &content(&r, 0)))
        .unwrap();
    for _ in 0..80 {
        r.resume();
        ui_of(&r).scroll(lv.cx(), lv.cy(), -200.0);
    }
    r.spin(100);
    let last_title = rows(&r, 0).iter().rev().find(|x| x["group"] == false).unwrap()["title"]
        .as_str()
        .unwrap()
        .to_string();
    let rr = row_rect(&r, 0, &last_title);
    assert!(rr.y + rr.h <= lv.y + lv.h + 0.5, "最后一行没滚进来：{rr:?} 列表 {lv:?}");
    select(&mut r, 0, &last_title);
    let n = layout_ok(&r, 0, "滚到底");
    if let Some(s) = in_row(&r, 0, &last_title, "Switch") {
        click(&mut r, s);
        r.until("最后一行的开关点得到", 3000, |r| {
            cf(r, 0).open || row(r, 0, &last_title).is_some_and(|x| x["status"] != 2 && x["status"] != 4)
        });
        if cf(&r, 0).open {
            ui_of(&r).key(Key::Escape);
        }
    }
    note(&format!(
        "RESULT 60 多个插件：滚到最后一行「{last_title}」，点得中、开关点得到；{n} 个元件在内容区里"
    ));
    r.check_gap();
    r.finish();
}

/// 宽和窄：1200×800 整块、左右对半、上下对半、四块：插件管理每个元件都在内容区里、字不叠，不显示太窄；小于最小尺寸才太窄。
#[test]
#[ignore]
fn m_sizes() {
    let mut r = mrig("msizes");
    r.win = (1200.0, 800.0);
    install_raw(&r, &user(&r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    install_raw(&r, &user(&r), "chat", &proc_toml("test.chat", "话多的", "chatter"), None);
    install_raw(&r, &user(&r), "new", &ui_toml("test.new", "新来的", "form"), Some("form.slint"));
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.flood":{"enabled":true,"dir":"flood"},"test.chat":{"enabled":true,"dir":"chat"}}}"#,
    )
    .unwrap();
    up(&mut r);
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    let check = |r: &mut Rig, panes: &[u64], what: &str| {
        for &p in panes {
            r.app(|a| a.panes.insert(p, MGR.into()));
            r.app(|a| a.relayout());
        }
        r.app(|a| a.sync_views());
        r.until(&format!("{what}：每块都显示插件管理"), 5000, |r| {
            panes.iter().all(|p| r.app(|a| a.pane_ui(*p)) == 1 && !rows(r, *p).is_empty())
        });
        for &p in panes {
            for sel in ["发太多", "话多的", "新来的"] {
                select(r, p, sel);
                r.spin(200);
                let c = content(r, p);
                let n = layout_ok(r, p, &format!("{what} 分区 {p} 选中{sel}"));
                note(&format!(
                    "RESULT {what}：分区 {p} 内容区 {}×{}，选中「{sel}」{n} 个元件都在里面，字不叠",
                    c.w, c.h
                ));
            }
        }
    };
    check(&mut r, &[0], "整块");
    let p1 = r.split(0, true);
    check(&mut r, &[0, p1], "左右对半");
    r.app(|a| a.close(p1));
    let p2 = r.split(0, false);
    check(&mut r, &[0, p2], "上下对半");
    let p3 = r.split(0, true);
    let p4 = r.split(p2, true);
    check(&mut r, &[0, p2, p3, p4], "四块");
    // 再切一刀：小于清单里的最小尺寸，才显示太窄
    let p5 = r.split(0, true);
    r.app(|a| a.panes.insert(p5, MGR.into()));
    r.app(|a| a.relayout());
    r.until("太窄", 3000, |r| r.app(|a| a.pane_ui(0)) == 3);
    let pr = r.app(|a| a.arrange().0.into_iter().find(|p| p.0 == 0).unwrap().1);
    note(&format!("RESULT 再切成 {}×{}（小于 480×380）：显示太窄", pr.w, pr.h));
    r.check_gap();
    r.finish();
}

/// 两种状态叠在一起：① 确认框开着时点另一个已发现的开关不弹、开关回到关着；② 确认框开着时删掉文件夹再答启用：error 通知、没有进程、列表里没有；
/// ③ 选中的插件从出错变成在跑，选中还在、详情跟着变；④ 确认框开着时杀掉插件管理：框撤了，新一代列表对。
#[test]
#[ignore]
fn m_overlap() {
    let mut r = mrig("mover");
    let u = user(&r);
    install_raw(&r, &u, "a", &ui_toml("test.a", "甲", "form"), Some("form.slint"));
    install_raw(&r, &u, "b", &ui_toml("test.b", "乙", "form"), Some("form.slint"));
    install_raw(&r, &u, "c", &ui_toml("test.c", "丙", "form"), Some("form.slint"));
    install_raw(&r, &u, "e", &ui_toml("test.e", "戊", "form"), Some("badui.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.e":{"enabled":true,"dir":"e"}}}"#).unwrap();
    up(&mut r);
    wait_group(&mut r, 0, "甲", "等你", 3000);
    wait_group(&mut r, 0, "乙", "等你", 3000);
    // ①
    ask_enable(&mut r, 0, "甲");
    let key = cf(&r, 0).key;
    click_switch(&mut r, 0, "乙");
    r.until("乙的开关回到关着", 2000, |r| row(r, 0, "乙").is_some_and(|x| x["on"] == false));
    r.spin(500);
    assert_eq!(cf(&r, 0).key, key, "第二个弹了（换了框）");
    assert_eq!(r.state("test.b"), "discovered");
    assert_eq!(row(&r, 0, "乙").unwrap()["on"], false);
    note("RESULT ① 框开着时点乙的开关：不弹，乙的开关回到关着");
    // ②
    std::fs::remove_dir_all(u.join("a")).unwrap();
    r.until("甲从列表里没了", 5000, |r| row(r, 0, "甲").is_none());
    ui_of(&r).key(Key::Return);
    r.until("error 通知", 5000, |r| notes(r).iter().any(|(f, t)| f == "插件管理" && t.contains("甲")));
    r.spin(1000);
    assert_eq!(procs_of(&r, "a"), 0);
    assert!(row(&r, 0, "甲").is_none());
    note(&format!(
        "RESULT ② 框开着时删掉文件夹再答启用：通知「{}」，没有进程，列表里没有它",
        notes(&r).last().unwrap().1
    ));
    // ③ 选中出错的戊，改好界面文件后重启：选中还在、详情跟着变
    r.until("戊出错", 5000, |r| r.state("test.e") == "error");
    select(&mut r, 0, "戊");
    assert_eq!(detail(&r, 0)["card"], 2);
    std::fs::copy(testui("form.slint"), u.join("e/ui/main.slint")).unwrap();
    let b = detail_button(&r, 0, "重启").unwrap();
    click(&mut r, b);
    r.until("戊在跑", 6000, |r| r.state("test.e") == "running");
    r.until("详情跟着变成在跑", 3000, |r| detail(r, 0)["card"] == 0 && detail(r, 0)["name"] == "戊");
    note("RESULT ③ 选中的戊从出错到在跑：还选中它，详情没有卡片了");
    // ④
    ask_enable(&mut r, 0, "丙");
    let before: Vec<String> = groups(&r, 0).into_iter().flat_map(|g| g.2).collect();
    let g = r.generation(MGR);
    r.signal(MGR, "-9");
    r.until("框撤了", 3000, |r| !cf(r, 0).open);
    r.until("新一代列表回来", 5000, |r| {
        r.generation(MGR) > g && r.state(MGR) == "running" && !rows(r, 0).is_empty()
    });
    r.spin(500);
    let after: Vec<String> = groups(&r, 0).into_iter().flat_map(|g| g.2).collect();
    assert_eq!(before, after, "新一代列表不对");
    assert_eq!(row(&r, 0, "丙").unwrap()["on"], false);
    note(&format!("RESULT ④ 框开着时杀掉插件管理：框撤了，新一代列表 {after:?} 和之前一样"));
    r.check_gap();
    r.finish();
}

/// 两块都放插件管理：各选各的；状态变了两块都跟着变。
#[test]
#[ignore]
fn m_two_views() {
    let mut r = mrig("mtwo");
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    let p1 = r.split(0, true);
    r.pick(p1, MGR);
    r.until("两块都列出来", 5000, |r| row(r, p1, "小插件").is_some() && row(r, 0, "小插件").is_some());
    select(&mut r, 0, "小插件");
    select(&mut r, p1, "深色");
    r.spin(300);
    assert_eq!(
        (detail(&r, 0)["name"].as_str(), detail(&r, p1)["name"].as_str()),
        (Some("小插件"), Some("深色")),
        "选中串了"
    );
    r.act(Action::Disable, "test.kit");
    r.until("两块都跟着变", 5000, |r| {
        group(r, 0, "小插件").as_deref() == Some("已停") && group(r, p1, "小插件").as_deref() == Some("已停")
    });
    assert_eq!(
        (detail(&r, 0)["name"].as_str(), detail(&r, p1)["name"].as_str()),
        (Some("小插件"), Some("深色"))
    );
    note("RESULT 两块：左边选小插件、右边选深色，互不影响；小插件停用后两块都到「已停」");
    r.check_gap();
    r.finish();
}

/// 插件管理被杀：kill -9 后 3 秒内回来，列表和之前一样；别的插件的「从几点起」和进程号没变。
#[test]
#[ignore]
fn m_killed() {
    let mut r = mrig("mkill");
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    r.until("小插件在跑", 5000, |r| group(r, 0, "小插件").as_deref() == Some("在跑"));
    r.spin(5500);
    let before = rows(&r, 0);
    let (since, pid) = (r.rec("test.kit")["state_since_unix_ms"].clone(), r.pid("test.kit"));
    let g = r.generation(MGR);
    r.signal(MGR, "-9");
    let t = r.until("插件管理回来、列表回来", 3000, |r| {
        r.generation(MGR) > g && r.state(MGR) == "running" && rows(r, 0).len() == before.len() && r.ready_presented(0).0
    });
    r.spin(5500);
    let strip = |v: &[J]| -> Vec<J> {
        v.iter()
            .map(|x| {
                let mut x = x.clone();
                // 内存的数每 5 秒变
                x["sub"] = json!(x["sub"].as_str().unwrap_or("").split(" · ").next().unwrap_or(""));
                // 插件管理自己重启了，它那一行的钟点本来就该变
                if x["title"] == "插件管理" {
                    x["since"] = json!("");
                }
                x
            })
            .collect()
    };
    assert_eq!(strip(&rows(&r, 0)), strip(&before), "列表和之前不一样");
    assert_eq!(
        (r.rec("test.kit")["state_since_unix_ms"].clone(), r.pid("test.kit")),
        (since.clone(), pid),
        "别的插件的从几点起、进程号变了"
    );
    note(&format!(
        "RESULT kill -9 插件管理：{:.0} ms 回来（限 3000），列表一样；小插件的从几点起 {since}、进程号 {pid} 没变",
        t.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.finish();
}

/// 默认排法：layout.json 写坏再开：有 .bad-<时间> 文件、一条通知、一块分区放着插件管理。
#[test]
#[ignore]
fn m_bad_layout() {
    let mut r = mrig("mbadlay");
    std::fs::write(r.home.join("layout.json"), "{坏的").unwrap();
    up(&mut r);
    let bad: Vec<String> = std::fs::read_dir(&r.home)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("layout.json.bad-"))
        .collect();
    assert_eq!(bad.len(), 1, "没有 .bad 文件");
    let n = notes(&r);
    assert!(n.iter().any(|(f, t)| f == "finyard" && t.contains("layout.json")), "没有通知：{n:?}");
    let panes = r.app(|a| a.panes.clone());
    assert_eq!(panes.into_iter().collect::<Vec<_>>(), vec![(0, MGR.to_string())]);
    note(&format!("RESULT layout.json 写坏：{}，通知 {} 条，一块分区放着插件管理", bad[0], n.len()));
    r.finish();
}

// ---- 任务 21：审查 5-3、5-4（排法文件读不出来、编号太大），2-4 在界面上的通知 ----

fn chmod(p: &Path, m: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

/// 检查中途失败也把目录权限改回来。
struct Restore(PathBuf);
impl Drop for Restore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

/// 两块分区、右边放插件管理的排法：和默认排法（一块）分得开。
const TWO_PANES: &str = r#"{"version":1,"window":{"w":1180,"h":712},"tree":{"split":"lr","ratio":0.5,"first":{"pane":0},"second":{"pane":1}},"panes":{"0":{"plugin":null},"1":{"plugin":"finyard.manager"}},"focused":1}"#;

fn bad_files(r: &Rig, prefix: &str) -> Vec<PathBuf> {
    std::fs::read_dir(&r.home)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path())
        .collect()
}

/// 5-3：layout.json 不可读（chmod 000）：改名留底、一条通知、默认排法；正常退出以后留底那份还在、和原来一样。
#[test]
#[ignore]
fn m_layout_unreadable() {
    let mut r = mrig("mlayunread");
    let path = r.home.join("layout.json");
    std::fs::write(&path, TWO_PANES).unwrap();
    chmod(&path, 0o000);
    up(&mut r);
    let bad = bad_files(&r, "layout.json.bad-");
    assert_eq!(bad.len(), 1, "没有 .bad 文件");
    let n = notes(&r);
    assert!(n.iter().any(|(f, t)| f == "finyard" && t.contains("layout.json.bad-")), "没有通知：{n:?}");
    let panes = r.app(|a| a.panes.clone());
    assert_eq!(panes.into_iter().collect::<Vec<_>>(), vec![(0, MGR.to_string())]);
    r.quit();
    chmod(&bad[0], 0o600);
    let kept = std::fs::read_to_string(&bad[0]).unwrap();
    assert_eq!(kept, TWO_PANES, "留底那份变了");
    assert!(std::fs::read_to_string(&path).is_ok_and(|t| t != TWO_PANES), "退出时没存默认排法");
    note(&format!(
        "RESULT layout.json 不可读：{}，通知「{}」，一块分区放着插件管理；正常退出以后留底那份还在、内容和原来一样（{} 字节）",
        bad[0].file_name().unwrap().to_string_lossy(),
        n.iter().find(|x| x.1.contains("layout.json")).unwrap().1,
        kept.len()
    ));
    let home = r.home.clone();
    r.finish();
    let _ = std::fs::remove_dir_all(&home);
}

/// 任务 23（R3-1）：layout.json 是没人写的管道、指向 /dev/zero 的软链接、比 1 MiB 多 1 字节的普通文件：
/// 建窗口不卡，改名留底、一条通知、默认排法。
#[test]
#[ignore]
fn m_layout_odd_files() {
    for what in ["pipe", "zero", "big"] {
        let mut r = mrig(&format!("mlay{what}"));
        let path = r.home.join("layout.json");
        match what {
            "pipe" => assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&path).status().unwrap().success()),
            "zero" => std::os::unix::fs::symlink("/dev/zero", &path).unwrap(),
            _ => std::fs::File::create(&path).unwrap().set_len((1 << 20) + 1).unwrap(),
        }
        let t0 = std::time::Instant::now();
        up(&mut r);
        let ms = t0.elapsed().as_millis();
        let bad = bad_files(&r, "layout.json.bad-");
        assert_eq!(bad.len(), 1, "{what}：没有 .bad 文件");
        let n = notes(&r);
        assert!(
            n.iter().any(|(f, t)| f == "finyard" && t.contains("layout.json.bad-")),
            "{what}：没有通知：{n:?}"
        );
        let panes = r.app(|a| a.panes.clone());
        assert_eq!(panes.into_iter().collect::<Vec<_>>(), vec![(0, MGR.to_string())]);
        note(&format!(
            "RESULT layout.json {what}：起来用了 {ms} ms，{}，有通知，默认排法",
            bad[0].file_name().unwrap().to_string_lossy()
        ));
        r.quit();
        let home = r.home.clone();
        r.finish();
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// 2-4、5-3：layout.json 和 settings.json 都读不出来，数据目录又不可写（改不了名）：各一条通知；
/// 之后目录又能写了，正常退出、换主题也不覆盖原文件。
#[test]
#[ignore]
fn m_layout_rename_fails() {
    let mut r = mrig("mlaystuck");
    // 先正常开一次，主程序要的锁文件、日志、内置插件、插件的存储目录都建好
    up(&mut r);
    r.quit();
    let (lay, set) = (r.home.join("layout.json"), r.home.join("settings.json"));
    let set_text = r#"{"theme":"finyard.light","plugins":{"x.y":{"enabled":true,"dir":"y"}}}"#;
    std::fs::write(&lay, TWO_PANES).unwrap();
    std::fs::write(&set, set_text).unwrap();
    chmod(&lay, 0o000);
    chmod(&set, 0o000);
    let _back = Restore(r.home.clone());
    chmod(&r.home, 0o500);
    up(&mut r);
    // 目录又能写了：这次运行还是不写这两个文件
    chmod(&r.home, 0o700);
    let n = notes(&r);
    let panes = r.app(|a| a.panes.clone());
    r.app(|a| a.core.as_ref().unwrap().plugs.set_theme("finyard.dark"));
    r.spin(500);
    let dark = r.app(|a| a.theme.id == "finyard.dark");
    r.quit();
    chmod(&r.home, 0o700);
    chmod(&lay, 0o600);
    chmod(&set, 0o600);
    for (file, t) in [("layout.json", "这次运行不存排法"), ("settings.json", "这次运行不改它")] {
        assert!(
            n.iter()
                .any(|(f, x)| f == "finyard" && x.contains(file) && x.contains("没能改名") && x.contains(t)),
            "没有 {file} 的通知：{n:?}"
        );
    }
    assert_eq!(panes.into_iter().collect::<Vec<_>>(), vec![(0, MGR.to_string())]);
    assert!(!dark, "换主题没回失败");
    assert_eq!(std::fs::read_to_string(&lay).unwrap(), TWO_PANES, "layout.json 被盖了");
    assert_eq!(std::fs::read_to_string(&set).unwrap(), set_text, "settings.json 被盖了");
    assert!(bad_files(&r, "layout.json.bad-").is_empty() && bad_files(&r, "settings.json.bad-").is_empty());
    for x in n.iter().filter(|x| x.1.contains("没能改名")) {
        note(&format!("RESULT 通知：{}", x.1));
    }
    note("RESULT 默认排法；换主题没成；正常退出以后 layout.json、settings.json 内容都和原来一样");
    let home = r.home.clone();
    r.finish();
    let _ = std::fs::remove_dir_all(&home);
}

/// 5-4：排法文件里一个分区编号是 2^40：算排法坏了，按 E2 办（改名留底、一条通知、默认排法）。
#[test]
#[ignore]
fn m_layout_big_id() {
    let mut r = mrig("mlaybig");
    let text = r#"{"version":1,"window":{"w":1180,"h":712},"tree":{"split":"lr","ratio":0.5,"first":{"pane":0},"second":{"pane":1099511627776}},"panes":{"0":{"plugin":null},"1099511627776":{"plugin":"finyard.manager"}},"focused":0}"#;
    std::fs::write(r.home.join("layout.json"), text).unwrap();
    up(&mut r);
    let bad = bad_files(&r, "layout.json.bad-");
    assert_eq!(bad.len(), 1, "没有 .bad 文件");
    assert_eq!(std::fs::read_to_string(&bad[0]).unwrap(), text);
    let n = notes(&r);
    assert!(n.iter().any(|(f, t)| f == "finyard" && t.contains("layout.json.bad-")), "没有通知：{n:?}");
    let panes = r.app(|a| a.panes.clone());
    assert_eq!(panes.into_iter().collect::<Vec<_>>(), vec![(0, MGR.to_string())]);
    let log = r.host_log();
    let line = log.lines().find(|l| l.contains("layout.json 坏了")).unwrap_or("").to_string();
    assert!(line.contains("太大"), "日志里没说编号太大：{line}");
    note(&format!(
        "RESULT 编号 2^40：{}，日志「{line}」，一块分区放着插件管理",
        bad[0].file_name().unwrap().to_string_lossy()
    ));
    r.finish();
}

/// 确认框进日志：五种结论各一次，host.log 里各有打开的那一行（没弹的两种没有）和结论的那一行；标题、正文、按钮的字都在，正文的换行在日志里是一行。
#[test]
#[ignore]
fn m_confirm_log() {
    let mut r = Rig::new("mcflog");
    r.install("asker", "test.asker", &["asker"], "asker.slint");
    r.install("form", "test.form", &["form"], "form.slint");
    r.open();
    r.bring_up(0, "test.asker", "title");
    let ask = |r: &mut Rig, kind: &str| {
        let inst = crate::plugui::instance_of(0).unwrap();
        inst.invoke_global("Bridge", "ask", &[slint_interpreter::Value::String(kind.into())]).unwrap();
        r.spin(400);
    };
    // 答了
    ask(&mut r, "plain");
    assert!(cf(&r, 0).open);
    ui_of(&r).key(Key::Return);
    r.spin(200);
    // busy：连发两个，第二个没弹；答掉第一个
    ask(&mut r, "two");
    ui_of(&r).key(Key::Return);
    r.spin(200);
    // invalid
    ask(&mut r, "five");
    // view_closed：开着时换成别的插件
    ask(&mut r, "plain");
    r.act(Action::Enable, "test.form");
    r.until("form 在跑", 5000, |r| r.state("test.form") == "running");
    r.pick(0, "test.form");
    r.spin(500);
    r.pick(0, "test.asker");
    r.until("asker 又放回来", 5000, |r| {
        r.view(0).is_some_and(|v| v.1 == "test.asker") && !r.get(0, "title").is_null()
    });
    // 这一代结束：开着时 kill -9
    ask(&mut r, "danger");
    r.signal("test.asker", "-9");
    r.until("框撤了", 3000, |r| !cf(r, 0).open);
    r.spin(500);
    let log = r.host_log();
    let lines: Vec<&str> = log.lines().filter(|l| l.contains("确认框 test.asker")).collect();
    for l in &lines {
        note(&format!("LOG {l}"));
    }
    let has = |pat: &str| lines.iter().filter(|l| l.contains(pat)).count();
    let opens = has("打开：");
    assert!(has("结论：答了第 0 个「好」") >= 2, "没有「答了」");
    assert_eq!(has("回 busy"), 1, "没有 busy");
    assert_eq!(has("回 invalid"), 1, "没有 invalid");
    assert_eq!(has("视图关了，撤框，回 view_closed"), 1, "没有 view_closed");
    assert_eq!(has("这一代结束了，撤框"), 1, "没有这一代结束");
    // 打开的：plain、two 的第一个、plain、danger；busy 和 invalid 没有打开行
    assert_eq!(opens, 4, "打开行不是 4 行");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("打开：标题「删除这一行？」正文「这是 asker 发的确认框。」按钮 [「删除」 「取消」]"))
    );
    note(&format!(
        "RESULT host.log 里确认框的行 {} 行：打开 {opens}，答了、busy、invalid、view_closed、这一代结束各有结论行",
        lines.len()
    ));
    // 同一个线程里只能有一套界面：先收掉第一个
    r.finish();
    // 正文的换行在日志里是一行：插件管理的确认框正文有三行
    let mut m = mrig("mcflog2");
    install_raw(&m, &user(&m), "x", &ui_toml("test.x", "要问的", "form"), Some("form.slint"));
    up(&mut m);
    wait_group(&mut m, 0, "要问的", "等你", 3000);
    ask_enable(&mut m, 0, "要问的");
    ui_of(&m).key(Key::Escape);
    m.spin(300);
    let log = m.host_log();
    let l = log
        .lines()
        .find(|l| l.contains("确认框 finyard.manager") && l.contains("打开："))
        .expect("没有插件管理的打开行");
    assert!(
        l.contains("正文「它是一个独立的程序。启用以后，它能读写你电脑上的文件，也能上网。\\n作者：测试\\n文件夹："),
        "{l}"
    );
    assert!(log.lines().any(|l| l.contains("确认框 finyard.manager") && l.contains("答了第 1 个「取消」")));
    note(&format!("RESULT 插件管理的确认框：正文的换行写成 \\n，一行写完：{l}"));
    m.finish();
}

/// 轻插件进程：列出 60 个插件、开着日志时，插件管理进程的 footprint ≤ 5 MB。
#[test]
#[ignore]
fn m_footprint() {
    let mut r = mrig("mfoot");
    let u = user(&r);
    install_raw(&r, &u, "chat", &proc_toml("test.chat", "话多的", "chatter"), None);
    for i in 0..59 {
        install_raw(
            &r,
            &u,
            &format!("p{i:02}"),
            &proc_toml(&format!("test.p{i:02}"), &format!("插件{i:02}"), "kit"),
            None,
        );
    }
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.chat":{"enabled":true,"dir":"chat"}}}"#).unwrap();
    up(&mut r);
    r.until("60 多个都列出来", 8000, |r| {
        rows(r, 0).iter().filter(|x| x["group"] == false).count() >= 63
    });
    select(&mut r, 0, "话多的");
    r.until("日志开着", 8000, |r| r.get(0, "log").as_array().is_some_and(|a| a.len() == 200));
    r.spin(11_000);
    let pid = r.pid(MGR);
    let fp = finyard_core::procinfo::footprint(pid).expect("量不到插件管理的 footprint");
    let mb = fp as f64 / 1048576.0;
    note(&format!(
        "RESULT 插件管理 footprint {fp} 字节 = {mb:.2} MB（限 5 MB），列了 {} 行，日志 200 行",
        rows(&r, 0).len()
    ));
    assert!(mb <= 5.0);
    r.finish();
}

/// 一行里的字（Label）：位置、字、截断了没有。
pub(super) fn row_labels(r: &Rig, pane: u64, title: &str) -> Vec<(Rect, String, bool)> {
    let rr = row_rect(r, pane, title);
    let inst = ui_of(r).inst(pane);
    uniq(
        i_slint_backend_testing::ElementQuery::from_root(&inst)
            .match_descendants()
            .match_type_name("Label")
            .find_all(),
    )
    .iter()
    .filter(|e| e.computed_opacity() > 0.0 && Ui::rect(e).w > 0.0 && inside(&Ui::rect(e), &rr))
    .map(|e| {
        let d = e.accessible_description().is_some_and(|d| d == "截断了");
        (Ui::rect(e), e.accessible_label().map(|s| s.to_string()).unwrap_or_default(), d)
    })
    .collect()
}

/// 第二行的宽：1200×800 左右对半切，四句都完整；原因截断时，截断的地方到钟点只有一个间距（unit*2 = 8）。
#[test]
#[ignore]
fn m_row_width() {
    let mut r = mrig("mroww");
    r.win = (1200.0, 800.0);
    let u = user(&r);
    install_raw(&r, &u, "new", &ui_toml("test.new", "新来的", "form"), Some("form.slint"));
    install_raw(&r, &u, "run", &proc_toml("test.run", "跑着的", "kit"), None);
    install_raw(&r, &u, "stop", &proc_toml("test.stop", "停了的", "kit"), None);
    std::fs::create_dir_all(u.join("broken")).unwrap();
    std::fs::write(u.join("broken/plugin.toml"), "id = \"test.broken\"\nname = \"坏清单\"\n").unwrap();
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.run":{"enabled":true,"dir":"run"},"test.stop":{"enabled":false,"dir":"stop"}}}"#,
    )
    .unwrap();
    up(&mut r);
    let p1 = r.split(0, true);
    r.until("跑着的显示内存", 8000, |r| {
        row(r, 0, "跑着的").is_some_and(|x| x["sub"].as_str().is_some_and(|s| s.ends_with("MB")))
            && row(r, 0, "停了的").is_some()
            && row(r, 0, "broken").is_some()
    });
    r.spin(200);
    let lw = uniq(ui_of(&r).of_type("ListView"))
        .iter()
        .map(Ui::rect)
        .find(|e| inside(e, &content(&r, 0)))
        .unwrap()
        .w;
    for (title, want) in [
        ("新来的", "新放进来的 · 等你启用"),
        ("跑着的", "你放进来的 · "),
        ("浅色", "内置 · 正在用"),
        ("停了的", "你停用的"),
    ] {
        reveal(&mut r, 0, title);
        let ls = row_labels(&r, 0, title);
        let cut: Vec<&(Rect, String, bool)> = ls.iter().filter(|l| l.2).collect();
        let line2: String = ls
            .iter()
            .filter(|l| l.0.y > row_rect(&r, 0, title).y + 20.0 && !l.1.contains(':'))
            .map(|l| l.1.clone())
            .collect();
        assert!(cut.is_empty(), "列表 {lw} 宽：「{title}」第二行截断了：{cut:?}");
        assert!(line2.replace(' ', "").contains(&want.replace(' ', "")), "「{title}」第二行是「{line2}」");
        note(&format!("RESULT 列表 {lw} 宽：「{title}」第二行「{line2}」完整"));
    }
    reveal(&mut r, 0, "broken");
    let ls = row_labels(&r, 0, "broken");
    let reason = ls.iter().find(|l| l.2).expect("清单有错那一行的原因没截断，试不出间距");
    let since = ls
        .iter()
        .filter(|l| l.1.contains(':'))
        .max_by(|a, b| a.0.x.total_cmp(&b.0.x))
        .expect("没有钟点");
    let gap = since.0.x - (reason.0.x + reason.0.w);
    note(&format!("RESULT 清单有错那一行：原因截断了，截断的地方到钟点 {gap:.1}（限 8）"));
    assert!((0.0..=8.5).contains(&gap), "截断的地方到钟点 {gap}");
    let _ = p1;
    r.check_gap();
    r.finish();
}

/// 没有日志：选中已发现的，详情里没有「日志」组名、没有日志框；启用以后 10 秒内日志框出现，里面有行。
#[test]
#[ignore]
fn m_no_log() {
    let mut r = mrig("mnolog");
    // 会写标准错误的，启用以后才有日志
    install_raw(&r, &user(&r), "x", &proc_toml("test.x", "要问的", "chatter"), None);
    up(&mut r);
    wait_group(&mut r, 0, "要问的", "等你", 3000);
    select(&mut r, 0, "要问的");
    r.spin(1500);
    let has = |r: &Rig| -> (usize, usize) {
        let inst = ui_of(r).inst(0);
        let q = |t: &str| {
            i_slint_backend_testing::ElementQuery::from_root(&inst)
                .match_descendants()
                .match_type_name(t)
                .find_all()
        };
        let lv = q("LogView").len();
        let gl = q("GroupLabel")
            .iter()
            .filter(|e| {
                e.query_descendants()
                    .find_all()
                    .iter()
                    .any(|d| d.accessible_label().is_some_and(|l| l == "日志"))
            })
            .count();
        (gl, lv)
    };
    assert_eq!(has(&r), (0, 0), "已发现的详情里有日志那一块");
    note("RESULT 选中已发现的：没有「日志」组名，没有日志框");
    ask_enable(&mut r, 0, "要问的");
    ui_of(&r).key(Key::Return);
    // 同一个元件查出来不止一个句柄，只看有没有
    let t = r.until("日志框出现、里面有行", 10_000, |r| {
        let (gl, lv) = has(r);
        gl > 0 && lv > 0 && r.get(0, "log").as_array().is_some_and(|a| !a.is_empty())
    });
    let lv = uniq(ui_of(&r).of_type("LogView")).first().map(Ui::rect).unwrap();
    let n = uniq(ui_of(&r).of_type("Label"))
        .iter()
        .filter(|e| inside(&Ui::rect(e), &lv) && e.computed_opacity() > 0.0)
        .count();
    assert!(n > 0, "日志框里没有行");
    note(&format!(
        "RESULT 启用以后 {:.0} ms 日志框出现（限 10000），框里 {n} 个字",
        t.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.finish();
}

/// 没有短横：正在用的主题那一行，开关的位置和它左边都没有画东西；别的行的「多久」照旧。
#[test]
#[ignore]
fn m_no_dash() {
    let mut r = mrig("mdash");
    up(&mut r);
    r.until("主题在列表里", 3000, |r| row(r, 0, "浅色").is_some_and(|x| x["status"] == 3));
    // 鼠标放到窗外，行不画移上的底色
    ui_of(&r).move_to(-10.0, -10.0);
    r.spin(200);
    let rr = row_rect(&r, 0, "浅色");
    let shot = r.ui().shot();
    let bg = shot.px((rr.x + rr.w - 4.0) as usize, (rr.y + 4.0) as usize);
    // 右边 unit*30 宽（开关、短横、钟点的位置），上下各缩 4
    let mut drawn = 0;
    for y in (rr.y + 4.0) as usize..(rr.y + rr.h - 4.0) as usize {
        for x in (rr.x + rr.w - 120.0) as usize..(rr.x + rr.w - 4.0) as usize {
            if shot.px(x, y) != bg {
                drawn += 1;
            }
        }
    }
    assert_eq!(drawn, 0, "正在用的主题那一行右边画了 {drawn} 个像素");
    let mine = row_labels(&r, 0, "插件管理");
    let since = mine.iter().find(|l| l.1.contains(':')).map(|l| l.1.clone());
    assert!(since.is_some(), "插件管理那一行没有钟点");
    note(&format!(
        "RESULT 正在用的主题那一行：右边 116×{} 里 0 个像素画了东西；插件管理那一行的钟点「{}」照旧",
        rr.h - 8.0,
        since.unwrap()
    ));
    r.check_gap();
    r.finish();
}

/// 消息不丢：一起来就连发 50 条设属性的插件，界面上的值是最后一条的。
#[test]
#[ignore]
fn m_burst() {
    let mut r = mrig("mburst");
    install_raw(&r, &user(&r), "burst", &ui_toml("test.burst", "连发的", "burst"), Some("ticker.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.burst":{"enabled":true,"dir":"burst"}}}"#).unwrap();
    up(&mut r);
    let p1 = r.split(0, true);
    r.pick(p1, "test.burst");
    let t = r.until("界面上是第 50 条", 5000, |r| r.get(p1, "seq") == 50);
    r.spin(1000);
    assert_eq!(r.get(p1, "seq"), 50, "之后又变了");
    let shown = ui_of(&r).all("序号 50").len();
    assert!(shown >= 1, "界面上没画出「序号 50」");
    note(&format!(
        "RESULT 连发 50 条：{:.0} ms 后界面上是第 50 条，画出来「序号 50」",
        t.as_secs_f64() * 1e3
    ));
    r.check_gap();
    r.finish();
}

/// 画不全的不画：顶上 3 行主程序的毛病、四分之一的分区，选中一个出错的：这个视图里没有一个元件有一边在内容区外面；
/// 「重启」起新一代，「停用」到已停。
#[test]
#[ignore]
fn m_cramped() {
    // SAFETY: 一项一个进程，这时还没有别的线程读环境变量。
    unsafe { std::env::set_var("FINYARD_TEST_HEALTH", "thread_stuck,reap") };
    let mut r = mrig("mcramp");
    r.win = (1200.0, 800.0);
    // 用户目录要换成文件（监听失效），出错的插件放进内置目录
    let b = r.builtin_dir();
    install_raw(&r, &b, "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    up(&mut r);
    unsafe { std::env::remove_var("FINYARD_TEST_HEALTH") };
    let u = user(&r);
    std::fs::remove_dir_all(&u).unwrap();
    std::fs::write(&u, "不是目录").unwrap();
    r.until("三行毛病", 8000, |r| r.get(0, "health").as_array().is_some_and(|a| a.len() == 3));
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    let p1 = r.split(0, true);
    r.split(0, false);
    r.split(p1, false);
    r.spin(300);
    select(&mut r, 0, "发太多");
    r.spin(300);
    let c = content(&r, 0);
    let n = layout_ok(&r, 0, "三行毛病、四分之一");
    let kv: Vec<String> = ["文件夹", "内存", "进程"]
        .iter()
        .filter(|k| !ui_of(&r).all(k).is_empty())
        .map(|k| k.to_string())
        .collect();
    note(&format!(
        "RESULT 三行毛病、内容区 {}×{}，选中出错的：{n} 个元件都整个在内容区里；画出来的数：{kv:?}",
        c.w, c.h
    ));
    let g = r.generation("test.flood");
    let b1 = detail_button(&r, 0, "重启").expect("「重启」不在内容区里");
    click(&mut r, b1);
    r.until("起了新一代", 5000, |r| r.generation("test.flood") > g);
    note(&format!("RESULT 点重启：第 {g} 代 → 第 {} 代", r.generation("test.flood")));
    r.until("又出错", 25_000, |r| {
        r.state("test.flood") == "error" && detail_button(r, 0, "停用").is_some()
    });
    layout_ok(&r, 0, "又出错");
    let b2 = detail_button(&r, 0, "停用").unwrap();
    click(&mut r, b2);
    r.until("到已停", 5000, |r| r.state("test.flood") == "stopped");
    note("RESULT 点停用：到已停");
    std::fs::remove_file(&u).unwrap();
    r.check_gap();
    r.finish();
}

/// 该怎么办那一句：文件夹名尽量长的两个重名、清单有错、不在了，左右对半切：那一句整行看得见，在卡片里、按钮上面。
#[test]
#[ignore]
fn m_fix_line() {
    let mut r = mrig("mfix");
    r.win = (1200.0, 800.0);
    let u = user(&r);
    // 一节文件名最多 255 字节，一个汉字 3 字节
    let long = |c: &str| format!("{}{}", c, "长".repeat(84));
    let (d1, d2) = (long("一"), long("二"));
    install_raw(&r, &u, &d1, &ui_toml("test.dup", "重名一", "form"), Some("form.slint"));
    install_raw(&r, &u, &d2, &ui_toml("test.dup", "重名二", "form"), Some("form.slint"));
    std::fs::create_dir_all(u.join("broken")).unwrap();
    std::fs::write(u.join("broken/plugin.toml"), "id = \"test.broken\"\nname = \"坏清单\"\n").unwrap();
    install_raw(&r, &u, "gone", &ui_toml("test.gone", "要删的", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.gone":{"enabled":true,"dir":"gone"}}}"#).unwrap();
    up(&mut r);
    r.until("要删的在跑", 5000, |r| r.state("test.gone") == "running");
    std::fs::remove_dir_all(u.join("gone")).unwrap();
    r.split(0, true);
    for (title, hint) in [
        ("重名一", "删掉多余的那一份"),
        ("重名二", "删掉多余的那一份"),
        ("broken", "改好清单它会自己再认"),
        ("要删的", "把文件夹放回来，或者停用它"),
    ] {
        wait_group(&mut r, 0, title, "出了问题", 6000);
        select(&mut r, 0, title);
        r.spin(200);
        assert_eq!(detail(&r, 0)["cfix"].as_str(), Some(hint));
        let inst = ui_of(&r).inst(0);
        let fix = ElementHandle::find_by_accessible_label(&inst, "详情:该怎么办")
            .next()
            .expect("没画出该怎么办那一句");
        let fr = Ui::rect(&fix);
        let card = uniq(ui_of(&r).of_type("Card"))
            .iter()
            .map(Ui::rect)
            .find(|e| inside(e, &content(&r, 0)))
            .unwrap();
        let why = Ui::rect(&ElementHandle::find_by_accessible_label(&inst, "详情:原因").next().unwrap());
        assert!(fix.accessible_description().is_none_or(|d| d != "截断了"), "「{title}」那一句截断了");
        assert!(
            fr.h >= 19.5 && fr.x >= card.x && fr.x + fr.w <= card.x + card.w && fr.y >= why.y + why.h - 0.5 && fr.y + fr.h <= card.y + card.h,
            "「{title}」那一句 {fr:?} 不在卡片 {card:?} 里、原因 {why:?} 下面"
        );
        if let Some(b) = detail_button(&r, 0, "停用") {
            assert!(fr.y + fr.h <= b.y + 0.5, "那一句在按钮下面");
        }
        layout_ok(&r, 0, title);
        note(&format!(
            "RESULT 「{title}」：原因 {} 字占 {:.0} 高，「{hint}」整行在卡片里、原因下面、按钮上面 {fr:?}",
            detail(&r, 0)["ctext"].as_str().unwrap().chars().count(),
            why.h
        ));
    }
    r.check_gap();
    r.finish();
}

/// 超过 200 个：`list` 回 too_many，顶上写「插件超过 200 个，列不出来」，列表是空的。
#[test]
#[ignore]
fn m_too_many() {
    let mut r = mrig("mmany");
    let u = user(&r);
    // 加上内置的插件管理、两套主题，一共 201 个以上
    for i in 0..198 {
        install_raw(
            &r,
            &u,
            &format!("p{i:03}"),
            &proc_toml(&format!("test.p{i:03}"), &format!("插件{i:03}"), "kit"),
            None,
        );
    }
    r.open();
    r.until("核心里超过 200 个", 10_000, |r| {
        r.app(|a| a.core.as_ref().unwrap().plugs.list().map_or(0, |v| v.len())) > 200
    });
    r.until("插件管理在跑、顶上写超过 200 个", 10_000, |r| {
        r.state(MGR) == "running" && counts(r, 0) == "插件超过 200 个，列不出来"
    });
    r.spin(500);
    let n = r.app(|a| a.core.as_ref().unwrap().plugs.list().map_or(0, |v| v.len()));
    assert!(rows(&r, 0).is_empty(), "列表不是空的：{} 行", rows(&r, 0).len());
    note(&format!("RESULT {n} 个插件：顶上「{}」，列表 0 行", counts(&r, 0)));
    r.check_gap();
    r.finish();
}

/// 没人看就不问：插件管理没有视图开着时（换成别的插件），30 秒里它没有发任何 call。
#[test]
#[ignore]
fn m_idle_no_calls() {
    let mut r = mrig("midle");
    install_raw(&r, &user(&r), "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"}}}"#).unwrap();
    up(&mut r);
    r.until("小插件在跑", 5000, |r| r.state("test.kit") == "running");
    select(&mut r, 0, "小插件");
    r.spin(6000);
    let polled = calls(&r, "list");
    assert!(polled >= 2, "开着的时候没有每 5 秒问");
    r.pick(0, "test.kit");
    r.spin(1000);
    let c0 = calls(&r, "");
    r.spin(30_000);
    let c1 = calls(&r, "");
    note(&format!("RESULT 开着时问了 list {polled} 次；换成别的插件以后 30 秒里 call {} 次", c1 - c0));
    assert_eq!(c1, c0, "没人看还在问");
    r.finish();
}

/// 存图（任务 14）：插件管理的各种样子。任务 15 把补一轮的 `m_dump2` 并了进来（离屏时钟改好以后，一个进程里连起几套不再越来越慢）。不算检查、不进金样（图里有钟点）。由 `FINYARD_DUMP=<目录> scripts/wiring.sh` 跑。
#[test]
#[ignore]
fn m_dump() {
    let Some(dir) = std::env::var_os("FINYARD_DUMP").map(PathBuf::from) else {
        note("没给 FINYARD_DUMP，不存图");
        return;
    };
    let dir = dir.canonicalize().unwrap();
    // 第一次打开
    {
        let mut r = mrig("mdump1");
        r.scale = 2.0;
        up(&mut r);
        r.until("列表齐了", 3000, |r| groups(r, 0).len() == 2);
        r.dump(&dir, "p-first-light");
        set_theme(&mut r, "finyard.dark");
        r.dump(&dir, "p-first-dark");
        r.finish();
    }
    // 有一个等你的、一个出错的（带日志）
    let mut r = mrig("mdump2");
    r.scale = 2.0;
    let u = user(&r);
    install_raw(&r, &u, "weather", &ui_toml("test.weather", "天气卡片", "form"), Some("form.slint"));
    install_raw(&r, &u, "notes", &ui_toml("test.notes", "笔记", "flood"), Some("form.slint"));
    install_raw(&r, &u, "chat", &proc_toml("test.chat", "话多的", "chatter"), None);
    install_raw(&r, &u, "table", &ui_toml("test.table", "表格演示", "form"), Some("form.slint"));
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.notes":{"enabled":true,"dir":"notes"},"test.chat":{"enabled":true,"dir":"chat"},"test.table":{"enabled":false,"dir":"table"}}}"#,
    )
    .unwrap();
    up(&mut r);
    wait_group(&mut r, 0, "天气卡片", "等你", 3000);
    select(&mut r, 0, "天气卡片");
    r.dump(&dir, "q-waiting-light");
    r.until("笔记出错", 25_000, |r| r.state("test.notes") == "error");
    select(&mut r, 0, "笔记");
    r.until("笔记的日志", 8000, |r| r.get(0, "log").as_array().is_some_and(|a| !a.is_empty()));
    r.dump(&dir, "r-error-light");
    set_theme(&mut r, "finyard.dark");
    r.dump(&dir, "r-error-dark");
    set_theme(&mut r, "finyard.light");
    ask_enable(&mut r, 0, "天气卡片");
    r.dump(&dir, "s-confirm-light");
    ui_of(&r).key(Key::Escape);
    r.spin(300);
    let p1 = r.split(0, true);
    r.pick(p1, "test.notes");
    r.spin(300);
    r.dump(&dir, "t-half-light");
    r.finish();
    // 60 个插件加很长的字
    let mut r = mrig("mdump3");
    r.scale = 2.0;
    let u = user(&r);
    let toml = format!(
        "id = \"test.long\"\nname = \"{}\"\nversion = \"0.1.0\"\nauthor = \"{}\"\ndescription = \"{}\"\nprotocol = 1\n\n[process]\nexec = \"bin/testkit\"\nargs = [\"chatter\", \"long\", \"@TAG@\"]\n",
        "名".repeat(60),
        "作者".repeat(50),
        "说明很长。".repeat(60)
    );
    install_raw(&r, &u, "long", &toml, None);
    for i in 0..59 {
        install_raw(
            &r,
            &u,
            &format!("p{i:02}"),
            &proc_toml(&format!("test.p{i:02}"), &format!("插件{i:02}"), "kit"),
            None,
        );
    }
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.long":{"enabled":true,"dir":"long"}}}"#).unwrap();
    up(&mut r);
    r.until("长的在跑", 8000, |r| r.state("test.long") == "running" && rows(r, 0).len() > 60);
    select(&mut r, 0, &"名".repeat(60));
    r.until("长日志", 8000, |r| r.get(0, "log").as_array().is_some_and(|a| !a.is_empty()));
    r.dump(&dir, "u-many-long-light");
    // 顶上有主程序的毛病那一行
    let up_dir = user(&r);
    std::fs::remove_dir_all(&up_dir).unwrap();
    std::fs::write(&up_dir, "不是目录").unwrap();
    r.until("毛病", 8000, |r| r.get(0, "health").as_array().is_some_and(|a| !a.is_empty()));
    r.dump(&dir, "v-health-light");
    std::fs::remove_file(&up_dir).unwrap();
    std::fs::create_dir_all(&up_dir).unwrap();
    r.finish();
    // 三种不能用的：左右对半，左边选中清单有错的，右边选中重名的（文件夹名很长）
    let mut r = mrig("mdump4");
    r.scale = 2.0;
    r.win = (1200.0, 800.0);
    let u = user(&r);
    std::fs::create_dir_all(u.join("broken")).unwrap();
    std::fs::write(u.join("broken/plugin.toml"), "id = \"test.broken\"\nname = \"坏清单\"\n").unwrap();
    install_raw(
        &r,
        &u,
        &format!("一{}", "长".repeat(84)),
        &ui_toml("test.dup", "重名一", "form"),
        Some("form.slint"),
    );
    install_raw(
        &r,
        &u,
        &format!("二{}", "长".repeat(84)),
        &ui_toml("test.dup", "重名二", "form"),
        Some("form.slint"),
    );
    up(&mut r);
    let p1 = r.split(0, true);
    r.app(|a| a.panes.insert(p1, MGR.into()));
    r.app(|a| a.relayout());
    r.app(|a| a.sync_views());
    r.until("两块都是插件管理", 5000, |r| r.app(|a| a.pane_ui(p1)) == 1 && !rows(r, p1).is_empty());
    wait_group(&mut r, 0, "broken", "出了问题", 6000);
    select(&mut r, 0, "broken");
    select(&mut r, p1, "重名一");
    r.spin(300);
    r.dump(&dir, "w-unusable-light");
    r.finish();
    // 顶上 3 行毛病、四分之一的分区，选中一个出错的
    // SAFETY: 一项一个进程，这时还没有别的线程读环境变量。
    unsafe { std::env::set_var("FINYARD_TEST_HEALTH", "thread_stuck,reap") };
    let mut r = mrig("mdump5");
    r.scale = 2.0;
    r.win = (1200.0, 800.0);
    let b = r.builtin_dir();
    install_raw(&r, &b, "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    up(&mut r);
    unsafe { std::env::remove_var("FINYARD_TEST_HEALTH") };
    let u = user(&r);
    std::fs::remove_dir_all(&u).unwrap();
    std::fs::write(&u, "不是目录").unwrap();
    r.until("三行毛病", 8000, |r| r.get(0, "health").as_array().is_some_and(|a| a.len() == 3));
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    let p1 = r.split(0, true);
    r.split(0, false);
    r.split(p1, false);
    r.spin(300);
    select(&mut r, 0, "发太多");
    r.spin(300);
    r.dump(&dir, "x-cramped-light");
    std::fs::remove_file(&u).unwrap();
    r.finish();
    // 没有日志：选中一个已发现的，整块
    let mut r = mrig("mdump6");
    r.scale = 2.0;
    install_raw(&r, &user(&r), "weather", &proc_toml("test.weather", "天气卡片", "chatter"), None);
    up(&mut r);
    wait_group(&mut r, 0, "天气卡片", "等你", 3000);
    select(&mut r, 0, "天气卡片");
    r.spin(1000);
    r.dump(&dir, "y-no-log-light");
    note("RESULT 存图 12 张");
    r.finish();
}

#[allow(dead_code)]
fn _unused(_: slint::ModelRc<slint::SharedString>) -> usize {
    0
}

#[allow(dead_code)]
fn _model_len<T: Clone + 'static>(m: &slint::ModelRc<T>) -> usize {
    m.row_count()
}

/// 第 2 步工序 3（P6）：启用确认框多列「会用」「会给别的插件提供」两行；停用 `used_by` 不空的插件先问一声。
/// 三个框都离屏截图，存到 `evidence/step2-03/`。
#[test]
#[ignore]
fn m_p2p_confirms() {
    let mut r = mrig("mp2p");
    up(&mut r);
    let shots = super::repo().join("evidence/step2-03");
    std::fs::create_dir_all(&shots).unwrap();
    let toml = |id: &str, name: &str, line: &str| proc_toml(id, name, "p2p").replace("protocol = 1\n", &format!("protocol = 1\n{line}\n"));
    install_raw(&r, &user(&r), "claude", &toml("test.claude", "Claude Code", "provides = [\"agent\"]"), None);
    install_raw(&r, &user(&r), "chat", &toml("test.chat", "对话", "uses = [\"agent\"]"), None);
    wait_group(&mut r, 0, "Claude Code", "等你", 3000);
    wait_group(&mut r, 0, "对话", "等你", 3000);
    for (title, want, file) in [
        ("Claude Code", "会给别的插件提供：跑 agent", "enable-provider.png"),
        ("对话", "会用：跑 agent", "enable-consumer.png"),
    ] {
        ask_enable(&mut r, 0, title);
        let c = cf(&r, 0);
        let text = c.text.to_string();
        note(&format!("RESULT 启用「{title}」的确认框：{:?}", text.lines().collect::<Vec<_>>()));
        assert_eq!(text.lines().last(), Some(want), "确认框最后一行不对");
        r.spin(200);
        r.ui().shot().save(&shots.join(file));
        ui_of(&r).key(Key::Return);
        wait_group(&mut r, 0, title, "在跑", 5000);
    }
    // 停用 Claude Code：对话在用它，先问
    click_switch(&mut r, 0, "Claude Code");
    r.until("停用的确认框开出来", 3000, |r| cf(r, 0).open);
    let c = cf(&r, 0);
    note(&format!(
        "RESULT 停用「Claude Code」的确认框：标题「{}」，正文「{}」，按钮 {:?}",
        c.title,
        c.text,
        c.buttons.iter().collect::<Vec<_>>()
    ));
    assert_eq!(c.title.as_str(), "停用「Claude Code」？");
    assert_eq!(c.text.as_str(), "对话正在用它。停了以后，对话里会显示「Claude Code 插件停着」。");
    assert_eq!(c.buttons.iter().map(|b| b.to_string()).collect::<Vec<_>>(), vec!["停用", "取消"]);
    r.spin(200);
    r.ui().shot().save(&shots.join("disable-used.png"));
    ui_of(&r).key(Key::Escape);
    r.until("确认框关了", 2000, |r| !cf(r, 0).open);
    r.spin(1000);
    assert_eq!(r.state("test.claude"), "running", "取消以后停了");
    note("RESULT 按 Esc 取消：Claude Code 还在跑。截图在 evidence/step2-03/");
}
